//! Essai manuel du moteur : essai <hôte> <port> <utilisateur> <clé> <port du service> [nombre]
//! Ouvre des tunnels vers le service, lit une page à travers chacun, puis referme.

use futures_util::future::BoxFuture;
use std::{io::{Read, Write}, net::TcpStream, sync::Arc, time::Duration};
use tunnelier_lib::{config::{Server, Tunnel}, engine::{Engine, State}, ssh::Host};

struct Trial { server: Server, dest_port: u32 }

impl Host for Trial {
    fn server(&self, _: &str) -> Option<Server> { Some(self.server.clone()) }
    fn tunnel(&self, id: &str) -> Option<Tunnel> {
        Some(Tunnel { id: id.into(), listen_port: id.parse().unwrap(), dest_host: "127.0.0.1".into(), dest_port: self.dest_port, ..Default::default() })
    }
    fn confirm_host(&self, _: Server, fingerprint: String) -> BoxFuture<'static, bool> {
        println!("empreinte : {fingerprint}");
        Box::pin(async { true })
    }
    fn ask_passphrase(&self, _: Server, _: bool) -> BoxFuture<'static, Option<String>> { Box::pin(async { None }) }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let server = Server { host: a[1].clone(), port: a[2].parse().unwrap(), username: a[3].clone(), key_path: a[4].clone(), ..Default::default() };
    let count: u32 = a.get(6).map_or(10, |n| n.parse().unwrap());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let engine = Engine::new(Arc::new(Trial { server, dest_port: a[5].parse().unwrap() }), runtime.handle().clone());
    let ports: Vec<u32> = (0..count).map(|i| 25000 + i).collect();
    ports.iter().for_each(|p| engine.open(&p.to_string()));
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        if engine.snapshot().values().all(|s| s.state != State::Opening) { break; }
    }
    for p in &ports {
        let status = &engine.snapshot()[&p.to_string()];
        let mut page = String::new();
        if status.state == State::Open {
            let mut s = TcpStream::connect(("127.0.0.1", *p as u16)).unwrap();
            s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
            s.read_to_string(&mut page).unwrap();
        }
        println!("{p} {:?} {}{}", status.state, status.message, page.lines().last().unwrap_or_default());
    }
    engine.close_all();
    std::thread::sleep(Duration::from_millis(300));
}
