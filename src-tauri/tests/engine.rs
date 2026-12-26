//! Tests de bout en bout contre un vrai sshd (OpenSSH). Linux uniquement :
//! il faut sshd, ssh-keygen, curl, et puttygen pour les clés .ppk.
#![cfg(target_os = "linux")]

use futures_util::future::{join_all, BoxFuture};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::sleep,
};
use tunnelier_lib::{
    config::{Kind, Server, Tunnel},
    engine::{Engine, State, Status},
    ssh::Host,
};

const SSH_PORT: u32 = 22423;
const WEB_PORT: u32 = 23180;
const BIG: usize = 8 * 1024 * 1024;

struct Fake {
    server: Mutex<Server>,
    tunnels: Mutex<HashMap<String, Tunnel>>,
    fingerprints: Mutex<Vec<String>>,
    passphrases: Mutex<VecDeque<String>>,
}

struct FakeHost(Arc<Fake>);

impl Host for FakeHost {
    fn server(&self, _: &str) -> Option<Server> {
        Some(self.0.server.lock().unwrap().clone())
    }
    fn tunnel(&self, id: &str) -> Option<Tunnel> {
        self.0.tunnels.lock().unwrap().get(id).cloned()
    }
    fn confirm_host(&self, _: Server, fingerprint: String) -> BoxFuture<'static, bool> {
        self.0.server.lock().unwrap().host_key = Some(fingerprint.clone());
        self.0.fingerprints.lock().unwrap().push(fingerprint);
        Box::pin(async { true })
    }
    fn ask_passphrase(&self, _: Server, _: bool) -> BoxFuture<'static, Option<String>> {
        let next = self.0.passphrases.lock().unwrap().pop_front();
        Box::pin(async { next })
    }
}

fn run(program: &str, args: &[&str]) {
    assert!(Command::new(program).args(args).status().unwrap().success(), "{program} {args:?}");
}

fn keygen(dir: &Path, file: &str, passphrase: &str, kind: &str) {
    run("ssh-keygen", &["-q", "-t", kind, "-N", passphrase, "-f", dir.join(file).to_str().unwrap()]);
}

async fn start_sshd(dir: &Path) -> Child {
    let child = Command::new("/usr/sbin/sshd")
        .args(["-D", "-f", dir.join("sshd_config").to_str().unwrap()])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    while TcpStream::connect(("127.0.0.1", SSH_PORT as u16)).await.is_err() {
        sleep(Duration::from_millis(20)).await;
    }
    child
}

/// Arrête sshd et ses sessions en cours.
fn stop_sshd(child: &mut Child) {
    let _ = Command::new("pkill").args(["-P", &child.id().to_string()]).status();
    child.kill().unwrap();
    child.wait().unwrap();
}

async fn web_server() {
    let listener = TcpListener::bind(("127.0.0.1", WEB_PORT as u16)).await.unwrap();
    loop {
        let (mut s, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut request = [0; 1024];
            let n = s.read(&mut request).await.unwrap_or(0);
            let body = if request[..n].starts_with(b"GET /big") { big() } else { b"bonjour".to_vec() };
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
        });
    }
}

fn big() -> Vec<u8> {
    (0..BIG as u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect()
}

async fn get(port: u32, path: &str) -> std::io::Result<Vec<u8>> {
    let mut s = TcpStream::connect(("127.0.0.1", port as u16)).await?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).await?;
    let mut all = Vec::new();
    s.read_to_end(&mut all).await?;
    let start = all.windows(4).position(|w| w == b"\r\n\r\n").ok_or(std::io::ErrorKind::UnexpectedEof)?;
    Ok(all.split_off(start + 4))
}

struct Bench {
    dir: PathBuf,
    fake: Arc<Fake>,
    engine: Engine,
}

impl Bench {
    fn status(&self, id: &str) -> Status {
        self.engine.snapshot().remove(id).unwrap_or_default()
    }

    async fn until(&self, what: &str, check: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !check(self) {
            assert!(start.elapsed() < Duration::from_secs(12), "{what} : {:#?}", self.engine.snapshot());
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn open(&self, id: &str) {
        self.engine.open(id);
        self.until(id, |b| b.status(id).state == State::Open).await;
    }

    fn set_server(&self, change: impl FnOnce(&mut Server)) {
        change(&mut self.fake.server.lock().unwrap());
    }

    async fn test_key(&self, file: &str) -> Result<(), String> {
        let server = Server { key_path: self.dir.join(file).display().to_string(), ..self.fake.server.lock().unwrap().clone() };
        self.engine.test(&server).await
    }

    async fn refused(&self, expected: &str, change: impl FnOnce(&mut Server)) {
        let before = self.fake.server.lock().unwrap().clone();
        self.set_server(change);
        self.engine.open("t1");
        self.until(expected, |b| b.status("t1").state == State::Error).await;
        let message = self.status("t1").message;
        assert!(message.contains(expected), "« {expected} » absent de « {message} »");
        self.set_server(|s| *s = before);
    }
}

// Un seul test : les étapes partagent le serveur et s'enchaînent.
#[tokio::test(flavor = "multi_thread")]
async fn moteur_contre_openssh() {
    let dir = std::env::temp_dir().join(format!("tunnelier-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::create_dir_all("/run/sshd");
    keygen(&dir, "host", "", "ed25519");
    keygen(&dir, "id", "", "ed25519");
    keygen(&dir, "id_pass", "secret", "ed25519");
    keygen(&dir, "id_rsa", "", "rsa");
    keygen(&dir, "id_ecdsa", "", "ecdsa");
    keygen(&dir, "stranger", "", "ed25519");
    let keys: String = ["id", "id_pass", "id_rsa", "id_ecdsa"]
        .iter()
        .map(|k| fs::read_to_string(dir.join(format!("{k}.pub"))).unwrap())
        .collect();
    fs::write(dir.join("authorized_keys"), keys).unwrap();
    let d = dir.display();
    fs::write(
        dir.join("sshd_config"),
        format!("Port {SSH_PORT}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/authorized_keys\nStrictModes no\nPasswordAuthentication no\nPermitRootLogin yes\nPidFile none\n"),
    )
    .unwrap();
    let mut sshd = start_sshd(&dir).await;
    tokio::spawn(web_server());

    let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    let local = |id: &str, listen_port, dest_port| Tunnel {
        id: id.into(),
        server_id: "s".into(),
        listen_port,
        dest_host: "127.0.0.1".into(),
        dest_port,
        ..Default::default()
    };
    let mut tunnels: Vec<_> = (0..12).map(|i| local(&format!("t{i}"), 24400 + i, WEB_PORT)).collect();
    tunnels.push(local("mort", 24500, 9));
    tunnels.push(Tunnel { kind: Kind::Remote, ..local("inverse", 24600, WEB_PORT) });
    tunnels.push(Tunnel { kind: Kind::Socks, ..local("socks", 24700, 0) });
    let fake = Arc::new(Fake {
        server: Mutex::new(Server {
            id: "s".into(),
            name: "lab".into(),
            host: "127.0.0.1".into(),
            port: SSH_PORT,
            username: user.trim().into(),
            key_path: dir.join("id").display().to_string(),
            ..Default::default()
        }),
        tunnels: Mutex::new(tunnels.into_iter().map(|t| (t.id.clone(), t)).collect()),
        fingerprints: Mutex::default(),
        passphrases: Mutex::default(),
    });
    let engine = Engine::new(Arc::new(FakeHost(fake.clone())), tokio::runtime::Handle::current());
    let b = Bench { dir: dir.clone(), fake, engine };
    let ids: Vec<_> = (0..12).map(|i| format!("t{i}")).collect();

    println!("12 tunnels ouverts en même temps, empreinte demandée une seule fois");
    ids.iter().for_each(|id| b.engine.open(id));
    b.until("12 tunnels", |b| ids.iter().all(|id| b.status(id).state == State::Open)).await;
    for page in join_all((0..12).map(|i| get(24400 + i, "/"))).await {
        assert_eq!(page.unwrap(), b"bonjour");
    }
    assert_eq!(b.fake.fingerprints.lock().unwrap().len(), 1);
    let expected = Command::new("ssh-keygen").args(["-lf", dir.join("host.pub").to_str().unwrap()]).output().unwrap();
    assert!(String::from_utf8_lossy(&expected.stdout).contains(&b.fake.fingerprints.lock().unwrap()[0]));

    println!("gros transferts en parallèle, intacts");
    for body in join_all([24400, 24401, 24400].map(|p| get(p, "/big"))).await {
        assert!(body.unwrap() == big());
    }
    b.until("compteur", |b| b.status("t0").bytes > 2 * BIG as u64).await;
    b.until("connexions refermées", |b| b.status("t0").connections == 0).await;

    println!("fermer un tunnel libère son port sans toucher aux autres");
    b.engine.close("t0");
    sleep(Duration::from_millis(100)).await;
    assert!(get(24400, "/").await.is_err());
    assert_eq!(get(24401, "/").await.unwrap(), b"bonjour");

    println!("fermer puis rouvrir aussitôt");
    for _ in 0..20 {
        b.engine.close("t1");
        b.engine.open("t1");
    }
    b.until("réouverture", |b| b.status("t1").state == State::Open).await;
    assert_eq!(get(24401, "/").await.unwrap(), b"bonjour");

    println!("un service éteint est signalé");
    b.engine.open("mort");
    b.until("avertissement", |b| b.status("mort").warning.contains("Rien ne répond")).await;
    assert_eq!(b.status("mort").state, State::Open);
    b.engine.close("mort");

    println!("un port déjà pris donne une erreur claire");
    let squatter = TcpListener::bind("127.0.0.1:24400").await.unwrap();
    b.engine.open("t0");
    b.until("port pris", |b| b.status("t0").state == State::Error).await;
    assert!(b.status("t0").message.contains("24400 est déjà utilisé"));
    drop(squatter);
    b.open("t0").await;

    println!("tunnel inverse, y compris rouvert aussitôt");
    b.open("inverse").await;
    assert_eq!(get(24600, "/").await.unwrap(), b"bonjour");
    b.engine.close("inverse");
    b.open("inverse").await;
    assert_eq!(get(24600, "/").await.unwrap(), b"bonjour");
    b.engine.close("inverse");
    sleep(Duration::from_millis(200)).await;
    assert!(get(24600, "/").await.is_err());

    println!("proxy SOCKS5");
    b.open("socks").await;
    let url = format!("http://localhost:{WEB_PORT}/");
    let curl = tokio::task::spawn_blocking(move || {
        Command::new("curl").args(["-s", "--noproxy", "", "--socks5-hostname", "127.0.0.1:24700", &url]).output().unwrap()
    });
    assert_eq!(curl.await.unwrap().stdout, b"bonjour");

    println!("coupure du serveur : reconnexion automatique");
    stop_sshd(&mut sshd);
    b.until("coupure", |b| b.status("t1").state == State::Waiting).await;
    assert!(!b.status("t1").message.is_empty());
    sshd = start_sshd(&dir).await;
    b.until("retour", |b| ids.iter().all(|id| b.status(id).state == State::Open)).await;
    assert_eq!(get(24401, "/").await.unwrap(), b"bonjour");

    println!("ouvrir puis fermer aussitôt ne laisse rien derrière");
    b.engine.close_all();
    b.engine.open("t1");
    b.engine.close("t1");
    sleep(Duration::from_millis(600)).await;
    assert_eq!(b.status("t1").state, State::Closed);
    assert!(get(24401, "/").await.is_err());

    println!("erreurs de connexion compréhensibles");
    b.refused("refuse l'utilisateur", |s| s.key_path = dir.join("stranger").display().to_string()).await;
    b.refused("introuvable", |s| s.key_path = dir.join("absente").display().to_string()).await;
    b.refused("clé publique", |s| s.key_path = dir.join("id.pub").display().to_string()).await;
    b.refused("pas une clé privée", |s| s.key_path = dir.join("sshd_config").display().to_string()).await;
    b.refused("a changé", |s| s.host_key = Some("SHA256:autre".into())).await;
    b.refused("nom d'utilisateur", |s| s.username.clear()).await;
    let elsewhere = Server { port: 1, ..b.fake.server.lock().unwrap().clone() };
    assert!(b.engine.test(&elsewhere).await.unwrap_err().contains("refuse la connexion"));

    println!("clés RSA, ECDSA, et protégée avec une première saisie fausse");
    b.test_key("id_rsa").await.unwrap();
    b.test_key("id_ecdsa").await.unwrap();
    b.fake.passphrases.lock().unwrap().extend(["faux".into(), "secret".into()]);
    b.test_key("id_pass").await.unwrap();
    assert!(b.test_key("id_pass").await.unwrap_err().contains("annulée"));

    if Path::new("/usr/bin/puttygen").exists() {
        println!("clés PuTTY, anciennes et récentes, avec et sans phrase secrète");
        fs::write(dir.join("pass"), "secret").unwrap();
        fs::write(dir.join("empty"), "").unwrap();
        for (source, version) in [("id", 2), ("id", 3), ("id_rsa", 2), ("id_rsa", 3), ("id_pass", 2), ("id_pass", 3)] {
            let ppk = format!("{source}{version}.ppk");
            let path = |f: &str| dir.join(f).display().to_string();
            let secret = path(if source == "id_pass" { "pass" } else { "empty" });
            run("puttygen", &[&path(source), "-O", "private", "--ppk-param", &format!("version={version}"),
                "--old-passphrase", &secret, "--new-passphrase", &secret, "-o", &path(&ppk)]);
            if source == "id_pass" {
                b.fake.passphrases.lock().unwrap().extend(["faux".into(), "secret".into()]);
            }
            b.test_key(&ppk).await.unwrap_or_else(|e| panic!("{ppk} : {e}"));
        }
    }

    println!("agent SSH");
    let socket = dir.join("agent");
    let mut agent = Command::new("ssh-agent").args(["-D", "-a", socket.to_str().unwrap()]).stdout(Stdio::null()).spawn().unwrap();
    std::env::set_var("SSH_AUTH_SOCK", &socket);
    while !socket.exists() {
        sleep(Duration::from_millis(20)).await;
    }
    let with_agent = Server { auth: tunnelier_lib::config::Auth::Agent, ..b.fake.server.lock().unwrap().clone() };
    assert!(b.engine.test(&with_agent).await.unwrap_err().contains("aucune clé"));
    run("ssh-add", &["-q", dir.join("stranger").to_str().unwrap()]);
    run("ssh-add", &["-q", dir.join("id_rsa").to_str().unwrap()]);
    b.engine.test(&with_agent).await.unwrap();
    agent.kill().unwrap();

    b.engine.close_all();
    stop_sshd(&mut sshd);
    fs::remove_dir_all(&dir).unwrap();
}
