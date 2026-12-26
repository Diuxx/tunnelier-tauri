//! Ouverture d'une session SSH : clé, agent, vérification du serveur, messages d'erreur.

use crate::config::{Auth, Server};
use futures_util::future::BoxFuture;
use russh::{
    client::{self, AuthResult, Handle},
    keys::{
        agent::{client::AgentClient, AgentIdentity},
        decode_secret_key, Error as KeyError, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate,
    },
    Channel, ChannelOpenFailure, Disconnect,
};
use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::net::{lookup_host, TcpStream};
use tokio_util::sync::{CancellationToken, DropGuard};

const TIMEOUT: Duration = Duration::from_secs(15);

/// Ce que l'application fournit au moteur.
pub trait Host: Send + Sync + 'static {
    fn server(&self, id: &str) -> Option<Server>;
    fn tunnel(&self, id: &str) -> Option<crate::config::Tunnel>;
    /// Demande s'il faut faire confiance à cette empreinte, et la retient si oui.
    fn confirm_host(&self, server: Server, fingerprint: String) -> BoxFuture<'static, bool>;
    fn ask_passphrase(&self, server: Server, retry: bool) -> BoxFuture<'static, Option<String>>;
    /// Peut bloquer (coffre-fort du système).
    fn saved_passphrase(&self, _server: &Server) -> Option<String> {
        None
    }
    /// Peut bloquer (coffre-fort du système).
    fn passphrase_worked(&self, _server: &Server, _passphrase: &str) {}
    fn changed(&self) {}
}

#[derive(Debug)]
pub enum Failure {
    /// Réessayer n'y changera rien (clé refusée, empreinte modifiée…).
    Fatal(String),
    Ssh(russh::Error),
}

impl From<russh::Error> for Failure {
    fn from(e: russh::Error) -> Self {
        Self::Ssh(e)
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Ssh(e.into())
    }
}

fn fatal<T>(message: impl Into<String>) -> Result<T, Failure> {
    Err(Failure::Fatal(message.into()))
}

pub fn cut_off() -> Failure {
    Failure::Ssh(russh::Error::Disconnect)
}

impl Failure {
    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::Fatal(_))
    }

    pub fn explain(&self, server: &Server) -> String {
        use io::ErrorKind::*;
        let place = format!("{}:{}", server.host, server.port);
        let unreachable = format!("{place} est injoignable. Vérifie le réseau.");
        match self {
            Self::Fatal(message) => message.clone(),
            Self::Ssh(russh::Error::IO(e)) => match e.kind() {
                ConnectionRefused => format!("{place} refuse la connexion. Le service SSH tourne-t-il sur ce port ?"),
                NotFound => format!("Adresse introuvable : {}", server.host),
                TimedOut | HostUnreachable | NetworkUnreachable => unreachable,
                ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof => cut_off().explain(server),
                _ => e.to_string(),
            },
            Self::Ssh(russh::Error::NoCommonAlgo { kind, .. }) => {
                format!("Le serveur ne propose aucun chiffrement compatible ({kind:?}). Sa version de SSH est sans doute trop ancienne.")
            }
            Self::Ssh(
                russh::Error::Disconnect
                | russh::Error::HUP
                | russh::Error::SendError
                | russh::Error::KeepaliveTimeout,
            ) => "La connexion au serveur a été coupée.".into(),
            Self::Ssh(e) => e.to_string(),
        }
    }
}

/// Connexion entrante sur un port ouvert côté serveur.
pub type Incoming = Arc<dyn Fn(Channel<client::Msg>) + Send + Sync>;
type Remotes = Arc<Mutex<HashMap<u32, Incoming>>>;

pub struct Client {
    server: Server,
    host: Arc<dyn Host>,
    asking: Arc<AtomicBool>,
    remotes: Remotes,
    /// Signale la fin de la session quand russh libère ce Client.
    _closed: DropGuard,
}

impl client::Handler for Client {
    type Error = Failure;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Failure> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return fatal("Ce serveur s'identifie par certificat, ce que Tunnelier ne gère pas.");
        };
        let seen = key.fingerprint(HashAlg::Sha256).to_string();
        match &self.server.host_key {
            Some(known) if *known == seen => Ok(true),
            Some(_) => fatal(format!(
                "L'identité de {} a changé ({seen}). Si tu n'as pas réinstallé ce serveur, ne te connecte pas. \
                 Sinon, ouvre ses réglages et oublie l'ancienne empreinte.",
                self.server.host
            )),
            None => {
                self.asking.store(true, Ordering::Relaxed);
                let ok = self.host.confirm_host(self.server.clone(), seen).await;
                self.asking.store(false, Ordering::Relaxed);
                if ok {
                    Ok(true)
                } else {
                    fatal("Connexion annulée : empreinte du serveur non acceptée.")
                }
            }
        }
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        _: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Failure> {
        let handler = self.remotes.lock().unwrap().get(&port).cloned();
        match handler {
            Some(handler) => {
                reply.accept().await;
                handler(channel);
            }
            None => reply.reject(ChannelOpenFailure::ConnectFailed).await,
        }
        Ok(())
    }
}

pub struct Session {
    pub handle: Handle<Client>,
    pub remotes: Remotes,
    pub closed: CancellationToken,
}

impl Session {
    pub async fn disconnect(&self) {
        let _ = self.handle.disconnect(Disconnect::ByApplication, "", "fr").await;
    }
}

enum Credentials {
    Key(Arc<PrivateKey>),
    Agent,
}

/// Ouvre et authentifie une session. Abandonner ce futur ferme tout.
pub async fn dial(host: &Arc<dyn Host>, server: &Server) -> Result<Session, Failure> {
    let credentials = credentials(host, server).await?;
    let asking = Arc::new(AtomicBool::new(false));
    // Le délai est suspendu pendant qu'on attend une réponse de l'utilisateur.
    let timeout = async {
        let step = Duration::from_millis(250);
        let mut left = TIMEOUT;
        while !left.is_zero() {
            tokio::time::sleep(step).await;
            if !asking.load(Ordering::Relaxed) {
                left -= step;
            }
        }
    };
    tokio::select! {
        session = connect(host, server, credentials, asking.clone()) => session,
        () = timeout => Err(io::Error::from(io::ErrorKind::TimedOut).into()),
    }
}

async fn connect(
    host: &Arc<dyn Host>,
    server: &Server,
    credentials: Credentials,
    asking: Arc<AtomicBool>,
) -> Result<Session, Failure> {
    let addresses: Vec<_> = lookup_host((server.host.as_str(), server.port as u16))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::NotFound))?
        .collect();
    let socket = TcpStream::connect(&addresses[..]).await?;
    socket.set_nodelay(true)?;

    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(10));
    config.keepalive_max = 3;
    let closed = CancellationToken::new();
    let remotes = Remotes::default();
    let client = Client {
        server: server.clone(),
        host: host.clone(),
        asking,
        remotes: remotes.clone(),
        _closed: closed.clone().drop_guard(),
    };
    let mut handle = client::connect_stream(Arc::new(config), socket, client).await?;
    let refused = match credentials {
        Credentials::Key(key) => {
            let hash = if key.algorithm().is_rsa() { handle.best_supported_rsa_hash().await?.flatten() } else { None };
            let key = PrivateKeyWithHashAlg::new(key, hash);
            match handle.authenticate_publickey(&server.username, key).await? {
                AuthResult::Success => None,
                AuthResult::Failure { .. } => Some("cette clé"),
            }
        }
        Credentials::Agent => {
            if authenticate_with_agent(&mut handle, &server.username).await? {
                None
            } else {
                Some("les clés de l'agent SSH")
            }
        }
    };
    if let Some(with) = refused {
        return fatal(format!(
            "{} refuse l'utilisateur « {} » avec {with}. Vérifie le nom d'utilisateur et que la clé publique est dans ~/.ssh/authorized_keys.",
            server.host, server.username
        ));
    }
    Ok(Session { handle, remotes, closed })
}

async fn authenticate_with_agent(handle: &mut Handle<Client>, username: &str) -> Result<bool, Failure> {
    const DOWN: &str = "L'agent SSH ne répond pas. Démarre-le ou choisis un fichier de clé.";
    #[cfg(windows)]
    let agent = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await;
    #[cfg(unix)]
    let agent = AgentClient::connect_env().await;
    let Ok(mut agent) = agent else { return fatal(DOWN) };
    let Ok(identities) = agent.request_identities().await else { return fatal(DOWN) };
    if identities.is_empty() {
        return fatal("L'agent SSH ne contient aucune clé. Ajoute-la avec ssh-add.");
    }
    for identity in identities {
        let AgentIdentity::PublicKey { key, .. } = identity else { continue };
        let hash = if key.algorithm().is_rsa() { handle.best_supported_rsa_hash().await?.flatten() } else { None };
        if let Ok(AuthResult::Success) = handle.authenticate_publickey_with(username, key, hash, &mut agent).await {
            return Ok(true);
        }
    }
    Ok(false)
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            std::env::home_dir().unwrap_or_default().join(rest.trim_start_matches(['/', '\\']))
        }
        _ => path.into(),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.expect("tâche interrompue")
}

async fn credentials(host: &Arc<dyn Host>, server: &Server) -> Result<Credentials, Failure> {
    if server.username.is_empty() {
        return fatal("Il manque le nom d'utilisateur. Complète les réglages du serveur.");
    }
    if server.auth == Auth::Agent {
        return Ok(Credentials::Agent);
    }
    if server.key_path.is_empty() {
        return fatal("Il manque la clé SSH. Complète les réglages du serveur.");
    }
    let text = match tokio::fs::read(expand_home(&server.key_path)).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return fatal(format!("Clé introuvable : {}", server.key_path)),
        Err(e) => return fatal(format!("Impossible de lire la clé {} ({e}).", server.key_path)),
    };
    if text.starts_with("ssh-") || text.starts_with("ecdsa-") || text.starts_with("---- BEGIN SSH2 PUBLIC KEY") {
        return fatal("Ce fichier est une clé publique. Choisis la clé privée (sans « .pub »).");
    }

    // Vérifier une phrase secrète est lent par construction : hors du fil réseau.
    let decode = |passphrase: Option<String>| {
        let text = text.clone();
        blocking(move || decode_secret_key(&text, passphrase.as_deref()))
    };
    match decode(None).await {
        Ok(key) => return Ok(Credentials::Key(Arc::new(key))),
        Err(e) if !is_encrypted(&text, &e) => return fatal("Ce fichier n'est pas une clé privée reconnue."),
        Err(_) => {}
    }
    let saved = blocking({
        let (host, server) = (host.clone(), server.clone());
        move || host.saved_passphrase(&server)
    });
    if let Some(passphrase) = saved.await {
        if let Ok(key) = decode(Some(passphrase)).await {
            return Ok(Credentials::Key(Arc::new(key)));
        }
    }
    let mut retry = false;
    loop {
        let Some(passphrase) = host.ask_passphrase(server.clone(), retry).await else {
            return fatal("Connexion annulée : phrase secrète non saisie.");
        };
        if let Ok(key) = decode(Some(passphrase.clone())).await {
            let (host, server) = (host.clone(), server.clone());
            blocking(move || host.passphrase_worked(&server, &passphrase)).await;
            return Ok(Credentials::Key(Arc::new(key)));
        }
        retry = true;
    }
}

fn is_encrypted(text: &str, error: &KeyError) -> bool {
    matches!(error, KeyError::KeyIsEncrypted)
        || text.contains("ENCRYPTED")
        || text.lines().any(|l| l.strip_prefix("Encryption: ").is_some_and(|c| c.trim() != "none"))
}
