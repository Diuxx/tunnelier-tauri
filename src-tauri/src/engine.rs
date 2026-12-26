//! Moteur de tunnels : une connexion SSH par serveur, partagée par tous ses tunnels.

use crate::{
    config::{Kind, Server, Tunnel},
    socks,
    ssh::{self, Host, Session},
};
use russh::{client::Msg, Channel, ChannelOpenFailure};
use serde::Serialize;
use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex, MutexGuard,
    },
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::sleep,
};
use tokio_util::sync::CancellationToken;

const RETRY_SECONDS: [u64; 5] = [2, 5, 10, 20, 30];
const LOOPBACK: &str = "127.0.0.1";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Closed,
    Opening,
    Open,
    /// Serveur injoignable, un nouvel essai est prévu.
    Waiting,
    Error,
}

/// État d'un tunnel tel que l'interface le reçoit.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub state: State,
    pub message: String,
    pub warning: String,
    /// Heure d'ouverture, en millisecondes Unix.
    pub since: u64,
    pub connections: usize,
    pub bytes: u64,
    pub rate: u64,
}

#[derive(Default)]
struct Traffic {
    connections: AtomicUsize,
    bytes: AtomicU64,
}

#[derive(Default)]
struct Run {
    server_id: String,
    wanted: bool,
    status: Status,
    /// Change à chaque activation : une tâche en retard ne touche plus à l'état.
    epoch: u64,
    stop: CancellationToken,
    traffic: Arc<Traffic>,
}

/// Tâche qui garde la connexion à un serveur tant qu'un tunnel en a besoin.
struct Link {
    id: u64,
    stop: CancellationToken,
    retry_now: Arc<Notify>,
    session: Option<Arc<Session>>,
}

#[derive(Default)]
struct Shared {
    runs: HashMap<String, Run>,
    links: HashMap<String, Link>,
    counter: u64,
}

impl Shared {
    fn next(&mut self) -> u64 {
        self.counter += 1;
        self.counter
    }

    fn wanted_on<'a>(&'a mut self, server_id: &'a str) -> impl Iterator<Item = &'a mut Run> {
        self.runs.values_mut().filter(move |r| r.wanted && r.server_id == server_id)
    }
}

/// Ce qu'une tâche de tunnel garde sous la main.
#[derive(Clone)]
struct Job {
    engine: Engine,
    tunnel: Tunnel,
    session: Arc<Session>,
    epoch: u64,
    stop: CancellationToken,
    traffic: Arc<Traffic>,
}

#[derive(Clone)]
pub struct Engine {
    host: Arc<dyn Host>,
    runtime: tokio::runtime::Handle,
    shared: Arc<Mutex<Shared>>,
}

impl Engine {
    pub fn new(host: Arc<dyn Host>, runtime: tokio::runtime::Handle) -> Self {
        let engine = Self { host, runtime, shared: Arc::default() };
        engine.runtime.spawn(engine.clone().measure());
        engine
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    // --- Commandes ---------------------------------------------------------

    pub fn open(&self, id: &str) {
        let Some(tunnel) = self.host.tunnel(id) else { return };
        let server_id = tunnel.server_id.clone();
        let mut shared = self.lock();
        let run = shared.runs.entry(id.into()).or_default();
        if run.wanted {
            return;
        }
        run.wanted = true;
        run.server_id = server_id.clone();
        run.status = Status { state: State::Opening, ..Default::default() };
        let session = match shared.links.get(&server_id) {
            Some(link) => {
                link.retry_now.notify_one();
                link.session.clone()
            }
            None => {
                let link = Link {
                    id: shared.next(),
                    stop: CancellationToken::new(),
                    retry_now: Arc::default(),
                    session: None,
                };
                self.runtime.spawn(self.clone().keep_link(
                    server_id.clone(),
                    link.id,
                    link.stop.clone(),
                    link.retry_now.clone(),
                ));
                shared.links.insert(server_id, link);
                None
            }
        };
        if let Some(session) = session {
            self.activate(&mut shared, id, session);
        }
        drop(shared);
        self.host.changed();
    }

    pub fn close(&self, id: &str) {
        let mut shared = self.lock();
        let Some(run) = shared.runs.get_mut(id) else { return };
        run.wanted = false;
        run.epoch = 0;
        run.stop.cancel();
        run.status = Status::default();
        let server_id = run.server_id.clone();
        Self::drop_link_if_unused(&mut shared, &server_id);
        drop(shared);
        self.host.changed();
    }

    pub fn close_all(&self) {
        let ids: Vec<_> = self.lock().runs.keys().cloned().collect();
        ids.iter().for_each(|id| self.close(id));
    }

    pub fn forget(&self, id: &str) {
        self.close(id);
        self.lock().runs.remove(id);
        self.host.changed();
    }

    /// Tunnels que l'utilisateur veut ouverts, même si la connexion est en cours.
    pub fn wanted(&self) -> Vec<String> {
        self.lock().runs.iter().filter(|(_, r)| r.wanted).map(|(id, _)| id.clone()).collect()
    }

    pub fn snapshot(&self) -> HashMap<String, Status> {
        let status = |r: &Run| Status {
            connections: r.traffic.connections.load(Relaxed),
            ..r.status.clone()
        };
        self.lock().runs.iter().map(|(id, r)| (id.clone(), status(r))).collect()
    }

    /// Vérifie qu'on arrive à se connecter, sans ouvrir de tunnel.
    pub async fn test(&self, server: &Server) -> Result<(), String> {
        let session = ssh::dial(&self.host, server).await.map_err(|e| e.explain(server))?;
        session.disconnect().await;
        Ok(())
    }

    // --- Connexion au serveur ----------------------------------------------

    fn drop_link_if_unused(shared: &mut Shared, server_id: &str) {
        if shared.wanted_on(server_id).next().is_none() {
            if let Some(link) = shared.links.remove(server_id) {
                link.stop.cancel();
            }
        }
    }

    async fn keep_link(self, server_id: String, link_id: u64, stop: CancellationToken, retry_now: Arc<Notify>) {
        let mut retries = 0;
        loop {
            let Some(server) = self.host.server(&server_id) else { return };
            self.lock().wanted_on(&server_id).for_each(|r| r.status = Status { state: State::Opening, ..Default::default() });
            self.host.changed();

            let result = tokio::select! {
                () = stop.cancelled() => return,
                result = ssh::dial(&self.host, &server) => result,
            };
            let failure = match result {
                Err(failure) => failure,
                Ok(session) => {
                    retries = 0;
                    let session = Arc::new(session);
                    {
                        let mut shared = self.lock();
                        match shared.links.get_mut(&server_id) {
                            Some(link) if link.id == link_id => link.session = Some(session.clone()),
                            _ => return,
                        }
                        let ids: Vec<_> = shared
                            .runs
                            .iter()
                            .filter(|(_, r)| r.wanted && r.server_id == server_id)
                            .map(|(id, _)| id.clone())
                            .collect();
                        ids.iter().for_each(|id| self.activate(&mut shared, id, session.clone()));
                    }
                    tokio::select! {
                        () = stop.cancelled() => {
                            session.disconnect().await;
                            return;
                        }
                        () = session.closed.cancelled() => ssh::cut_off(),
                    }
                }
            };

            let message = failure.explain(&server);
            {
                let mut shared = self.lock();
                match shared.links.get_mut(&server_id) {
                    Some(link) if link.id == link_id => link.session = None,
                    _ => return,
                }
                let fatal = failure.is_fatal();
                for run in shared.wanted_on(&server_id) {
                    run.stop.cancel();
                    run.wanted = !fatal;
                    let state = if fatal { State::Error } else { State::Waiting };
                    run.status = Status { state, message: message.clone(), ..Default::default() };
                }
                if fatal {
                    shared.links.remove(&server_id);
                }
            }
            self.host.changed();
            if failure.is_fatal() {
                return;
            }
            let delay = RETRY_SECONDS[retries.min(RETRY_SECONDS.len() - 1)];
            retries += 1;
            tokio::select! {
                () = stop.cancelled() => return,
                () = sleep(Duration::from_secs(delay)) => {}
                () = retry_now.notified() => {}
            }
        }
    }

    // --- Tunnels -------------------------------------------------------------

    fn activate(&self, shared: &mut Shared, id: &str, session: Arc<Session>) {
        let Some(tunnel) = self.host.tunnel(id) else { return };
        let epoch = shared.next();
        let Some(run) = shared.runs.get_mut(id) else { return };
        run.stop.cancel();
        run.epoch = epoch;
        run.stop = CancellationToken::new();
        run.traffic = Arc::default();
        let job = Job {
            engine: self.clone(),
            tunnel,
            session,
            epoch,
            stop: run.stop.clone(),
            traffic: run.traffic.clone(),
        };
        self.runtime.spawn(async move {
            let stop = job.stop.clone();
            tokio::select! {
                () = stop.cancelled() => {}
                () = job.clone().run() => {}
            }
            if job.tunnel.kind == Kind::Remote {
                job.close_remote_port().await;
            }
        });
    }

    /// Recalcule les débits et prévient l'interface quand ils changent.
    async fn measure(self) {
        loop {
            sleep(Duration::from_millis(500)).await;
            let mut changed = false;
            for run in self.lock().runs.values_mut().filter(|r| r.status.state == State::Open) {
                let bytes = run.traffic.bytes.load(Relaxed);
                let rate = bytes.saturating_sub(run.status.bytes) * 2;
                changed |= rate != run.status.rate;
                run.status.bytes = bytes;
                run.status.rate = rate;
            }
            if changed {
                self.host.changed();
            }
        }
    }
}

impl Job {
    /// Modifie l'état du tunnel, sauf s'il a été fermé ou relancé depuis.
    fn update(&self, change: impl FnOnce(&mut Run)) {
        {
            let mut shared = self.engine.lock();
            let Some(run) = shared.runs.get_mut(&self.tunnel.id) else { return };
            if run.epoch != self.epoch || !run.wanted {
                return;
            }
            change(run);
        }
        self.engine.host.changed();
    }

    fn opened(&self) {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        self.update(|r| r.status = Status { state: State::Open, since, ..Default::default() });
        if self.tunnel.kind != Kind::Socks {
            tokio::spawn(self.clone().probe());
        }
    }

    fn failed(&self, message: String) {
        self.update(|r| {
            r.wanted = false;
            r.stop.cancel();
            r.status = Status { state: State::Error, message, ..Default::default() };
        });
        Engine::drop_link_if_unused(&mut self.engine.lock(), &self.tunnel.server_id);
    }

    fn warn(&self, warning: impl Into<String>) {
        let warning = warning.into();
        self.update(|r| r.status.warning = warning);
    }

    async fn run(self) {
        match self.tunnel.kind {
            Kind::Remote => self.listen_on_server().await,
            _ => self.listen_here().await,
        }
    }

    async fn listen_here(self) {
        let port = self.tunnel.listen_port;
        let mut attempts = 0;
        let listener = loop {
            match TcpListener::bind((LOOPBACK, port as u16)).await {
                Ok(listener) => break listener,
                // Après une modification, l'ancien port met un instant à se libérer.
                Err(e) if e.kind() == io::ErrorKind::AddrInUse && attempts < 8 => {
                    attempts += 1;
                    sleep(Duration::from_millis(50)).await;
                }
                Err(e) => return self.failed(explain_bind(&e, port)),
            }
        };
        self.opened();
        loop {
            match listener.accept().await {
                Ok((socket, _)) => {
                    tokio::spawn(self.clone().serve(socket));
                }
                // Trop de fichiers ouverts, connexion déjà abandonnée… : on continue.
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    }

    async fn serve(self, mut socket: TcpStream) {
        let stop = self.stop.clone();
        let work = async {
            if self.tunnel.kind == Kind::Socks {
                let Ok((host, port)) = socks::read_request(&mut socket).await else { return };
                let channel = self.reach(&host, port.into()).await;
                let code = if channel.is_ok() { socks::OK } else { socks::REFUSED };
                if socks::reply(&mut socket, code).await.is_ok() {
                    if let Ok(channel) = channel {
                        self.join(socket, channel).await;
                    }
                }
                return;
            }
            match self.reach(&self.tunnel.dest_host, self.tunnel.dest_port).await {
                Ok(channel) => {
                    self.warn("");
                    self.join(socket, channel).await;
                }
                Err(e) => self.warn(self.explain_refusal(&e)),
            }
        };
        tokio::select! {
            () = stop.cancelled() => {}
            () = work => {}
        }
    }

    async fn reach(&self, host: &str, port: u32) -> Result<Channel<Msg>, russh::Error> {
        self.session.handle.channel_open_direct_tcpip(host, port, LOOPBACK, 0).await
    }

    async fn listen_on_server(self) {
        let port = self.tunnel.listen_port;
        let mut attempts = 0;
        while self.session.handle.tcpip_forward(LOOPBACK, port).await.is_err() {
            attempts += 1;
            if attempts == 5 {
                return self.failed(format!(
                    "Le serveur refuse d'ouvrir le port {port}. Il est peut-être déjà utilisé, ou interdit par sshd (AllowTcpForwarding)."
                ));
            }
            sleep(Duration::from_millis(150)).await;
        }
        let job = self.clone();
        let incoming = move |channel| {
            let job = job.clone();
            tokio::spawn(async move {
                let stop = job.stop.clone();
                tokio::select! {
                    () = stop.cancelled() => {}
                    () = job.serve_from_server(channel) => {}
                }
            });
        };
        self.session.remotes.lock().unwrap().insert(port, Arc::new(incoming));
        self.opened();
        std::future::pending::<()>().await;
    }

    async fn serve_from_server(&self, channel: Channel<Msg>) {
        match TcpStream::connect((self.tunnel.dest_host.as_str(), self.tunnel.dest_port as u16)).await {
            Ok(socket) => {
                self.warn("");
                self.join(socket, channel).await;
            }
            Err(_) => {
                self.warn(self.nothing_here());
                let _ = channel.close().await;
            }
        }
    }

    async fn close_remote_port(&self) {
        let port = self.tunnel.listen_port;
        self.session.remotes.lock().unwrap().remove(&port);
        let _ = self.session.handle.cancel_tcpip_forward(LOOPBACK, port).await;
    }

    /// Relie les deux bouts jusqu'à ce que l'un se ferme.
    async fn join(&self, socket: TcpStream, channel: Channel<Msg>) {
        let _open = Connection::new(self);
        let _ = socket.set_nodelay(true);
        let mut near = Counted { socket, traffic: self.traffic.clone() };
        let mut far = channel.into_stream();
        let _ = tokio::io::copy_bidirectional_with_sizes(&mut near, &mut far, 32 * 1024, 32 * 1024).await;
    }

    /// Signale tout de suite un service éteint au bout du tunnel.
    async fn probe(self) {
        let (host, port) = (&self.tunnel.dest_host, self.tunnel.dest_port);
        if self.tunnel.kind == Kind::Remote {
            if TcpStream::connect((host.as_str(), port as u16)).await.is_err() {
                self.warn(self.nothing_here());
            }
            return;
        }
        match self.reach(host, port).await {
            Ok(channel) => {
                let _ = channel.close().await;
            }
            Err(e) => self.warn(self.explain_refusal(&e)),
        }
    }

    fn nothing_here(&self) -> String {
        format!("Rien ne répond sur {}:{} côté PC.", self.tunnel.dest_host, self.tunnel.dest_port)
    }

    fn explain_refusal(&self, error: &russh::Error) -> String {
        match error {
            russh::Error::ChannelOpenFailure(ChannelOpenFailure::AdministrativelyProhibited) => {
                "Le serveur interdit les tunnels (AllowTcpForwarding dans sshd_config).".into()
            }
            _ => format!(
                "Rien ne répond sur {}:{} côté serveur. Le service est-il démarré ?",
                self.tunnel.dest_host, self.tunnel.dest_port
            ),
        }
    }
}

fn explain_bind(error: &io::Error, port: u32) -> String {
    match error.kind() {
        io::ErrorKind::AddrInUse => {
            format!("Le port {port} est déjà utilisé sur ce PC. Ferme l'autre programme ou change de port.")
        }
        io::ErrorKind::PermissionDenied => {
            format!("Le système interdit le port {port}. Il est réservé, ou déjà pris par un autre programme.")
        }
        _ => error.to_string(),
    }
}

/// Compte une connexion tant qu'elle vit.
struct Connection<'a>(&'a Job);

impl<'a> Connection<'a> {
    fn new(job: &'a Job) -> Self {
        job.traffic.connections.fetch_add(1, Relaxed);
        job.engine.host.changed();
        Self(job)
    }
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.0.traffic.connections.fetch_sub(1, Relaxed);
        self.0.engine.host.changed();
    }
}

/// Socket qui compte les octets dans les deux sens.
struct Counted {
    socket: TcpStream,
    traffic: Arc<Traffic>,
}

impl AsyncRead for Counted {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.socket).poll_read(cx, buf);
        self.traffic.bytes.fetch_add((buf.filled().len() - before) as u64, Relaxed);
        poll
    }
}

impl AsyncWrite for Counted {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.socket).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = poll {
            self.traffic.bytes.fetch_add(n as u64, Relaxed);
        }
        poll
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
