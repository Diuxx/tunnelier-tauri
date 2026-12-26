//! Lecture, validation et écriture de la configuration (serveurs + tunnels).
//! Le format est le même que celui de la version Electron.

use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    #[default]
    Key,
    Agent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Un port de ce PC mène à un service vu du serveur.
    #[default]
    Local,
    /// Un port du serveur mène à un service de ce PC.
    Remote,
    /// Proxy SOCKS5 sur ce PC, qui sort par le serveur.
    Socks,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Click {
    #[default]
    Http,
    Https,
    Copy,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Server {
    #[serde(deserialize_with = "null_as_default")]
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u32,
    pub username: String,
    pub auth: Auth,
    pub key_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Tunnel {
    #[serde(deserialize_with = "null_as_default")]
    pub id: String,
    pub server_id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub listen_port: u32,
    pub dest_host: String,
    pub dest_port: u32,
    pub click: Click,
    pub auto_open: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_theme")]
    pub theme: String,
    pub servers: Vec<Server>,
    pub tunnels: Vec<Tunnel>,
}

impl Default for Config {
    fn default() -> Self {
        Self { theme: default_theme(), servers: vec![], tunnels: vec![] }
    }
}

fn default_theme() -> String {
    "auto".into()
}

fn null_as_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn is_port(p: u32) -> bool {
    (1..=65535).contains(&p)
}

impl Server {
    fn clean(mut self) -> Result<Self, String> {
        for field in [&mut self.name, &mut self.host, &mut self.username, &mut self.key_path] {
            *field = field.trim().to_string();
        }
        if self.id.is_empty() {
            self.id = new_id();
        }
        if self.host.is_empty() {
            return Err("Indique l'adresse du serveur.".into());
        }
        if self.port == 0 {
            self.port = 22;
        }
        if !is_port(self.port) {
            return Err("Le port SSH doit être compris entre 1 et 65535.".into());
        }
        if self.name.is_empty() {
            self.name = self.host.clone();
        }
        Ok(self)
    }
}

impl Tunnel {
    fn clean(mut self) -> Result<Self, String> {
        self.name = self.name.trim().to_string();
        self.dest_host = self.dest_host.trim().to_string();
        if self.id.is_empty() {
            self.id = new_id();
        }
        if !is_port(self.listen_port) {
            return Err("Le port d'entrée doit être compris entre 1 et 65535.".into());
        }
        if self.kind == Kind::Socks {
            self.dest_host.clear();
            self.dest_port = 0;
            self.click = Click::Copy;
        } else {
            if !is_port(self.dest_port) {
                return Err("Le port d'arrivée doit être compris entre 1 et 65535.".into());
            }
            if self.dest_host.is_empty() {
                self.dest_host = "127.0.0.1".into();
            }
        }
        if self.name.is_empty() {
            self.name = format!("Port {}", self.listen_port);
        }
        Ok(self)
    }

    /// Machine qui ouvre le port d'entrée : ce PC, ou le serveur pour un tunnel inverse.
    fn listens_on(&self) -> &str {
        if self.kind == Kind::Remote { &self.server_id } else { "" }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, String> {
        let raw: Config = serde_json::from_str(text)
            .map_err(|_| "Ce fichier n'est pas une configuration Tunnelier.".to_string())?;
        let servers = raw.servers.into_iter().map(Server::clean).collect::<Result<Vec<_>, _>>()?;
        let known: HashSet<_> = servers.iter().map(|s| s.id.clone()).collect();
        let mut tunnels = raw.tunnels.into_iter().map(Tunnel::clean).collect::<Result<Vec<_>, _>>()?;
        tunnels.retain(|t| known.contains(&t.server_id));
        Ok(Self { theme: raw.theme, servers, tunnels })
    }

    pub fn server(&self, id: &str) -> Option<&Server> {
        self.servers.iter().find(|s| s.id == id)
    }

    pub fn tunnel(&self, id: &str) -> Option<&Tunnel> {
        self.tunnels.iter().find(|t| t.id == id)
    }

    pub fn put_server(&mut self, raw: Server) -> Result<Server, String> {
        let s = raw.clean()?;
        match self.servers.iter_mut().find(|o| o.id == s.id) {
            Some(old) => *old = s.clone(),
            None => self.servers.push(s.clone()),
        }
        Ok(s)
    }

    pub fn put_tunnel(&mut self, raw: Tunnel) -> Result<Tunnel, String> {
        let t = raw.clean()?;
        if self.server(&t.server_id).is_none() {
            return Err("Choisis un serveur.".into());
        }
        let twin = self.tunnels.iter().find(|o| {
            o.id != t.id && o.listen_port == t.listen_port && o.listens_on() == t.listens_on()
        });
        if let Some(twin) = twin {
            return Err(format!("Le port {} est déjà utilisé par le tunnel « {} ».", t.listen_port, twin.name));
        }
        match self.tunnels.iter_mut().find(|o| o.id == t.id) {
            Some(old) => *old = t.clone(),
            None => self.tunnels.push(t.clone()),
        }
        Ok(t)
    }

    pub fn remove_tunnel(&mut self, id: &str) {
        self.tunnels.retain(|t| t.id != id);
    }

    pub fn remove_server(&mut self, id: &str) {
        self.servers.retain(|s| s.id != id);
        self.tunnels.retain(|t| t.server_id != id);
    }

    /// Ajoute le contenu d'un export. Renvoie (ajoutés, ignorés).
    pub fn merge(&mut self, incoming: Config) -> (usize, usize) {
        let mut ids = HashMap::new();
        for s in incoming.servers {
            let same = self.servers.iter().find(|o| {
                o.host == s.host && o.port == s.port && (s.username.is_empty() || o.username == s.username)
            });
            let id = same.map_or_else(new_id, |o| o.id.clone());
            ids.insert(s.id.clone(), id.clone());
            if same.is_none() {
                // Une empreinte venue d'un fichier n'est jamais acceptée.
                self.servers.push(Server { id, host_key: None, ..s });
            }
        }
        let total = incoming.tunnels.len();
        let added = incoming
            .tunnels
            .into_iter()
            .filter(|t| {
                let server_id = ids[&t.server_id].clone();
                self.put_tunnel(Tunnel { id: String::new(), server_id, auto_open: false, ..t.clone() }).is_ok()
            })
            .count();
        (added, total - added)
    }

    /// Version partageable : sans les empreintes.
    pub fn export(&self) -> String {
        let servers: Vec<_> = self.servers.iter().map(|s| Server { host_key: None, ..s.clone() }).collect();
        serde_json::to_string_pretty(&serde_json::json!({ "servers": servers, "tunnels": self.tunnels })).unwrap()
    }
}

/// La configuration et son fichier.
pub struct Store {
    path: PathBuf,
    pub data: Config,
    /// Message à montrer si le fichier existant n'a pas pu être lu.
    pub notice: Option<String>,
}

impl Store {
    /// `legacy` : fichier de la version Electron, repris au tout premier lancement.
    pub fn open(path: PathBuf, legacy: Option<&Path>) -> Self {
        let mut store = Self { path, data: Config::default(), notice: None };
        if let Ok(text) = fs::read_to_string(&store.path) {
            match Config::parse(&text) {
                Ok(data) => store.data = data,
                Err(_) => {
                    // On garde l'ancien fichier de côté plutôt que de l'écraser.
                    let backup = store.path.with_extension(format!("illisible-{}.json", new_id()));
                    let _ = fs::copy(&store.path, &backup);
                    store.notice = Some(format!(
                        "La configuration était illisible. Une copie est conservée ici : {}",
                        backup.display()
                    ));
                }
            }
        } else if let Some(data) = legacy.and_then(|p| fs::read_to_string(p).ok()).and_then(|t| Config::parse(&t).ok()) {
            store.data = data;
        }
        store
    }

    pub fn save(&self) -> Result<(), String> {
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.path.parent() {
                fs::create_dir_all(dir)?;
            }
            let tmp = self.path.with_extension("tmp");
            fs::write(&tmp, serde_json::to_string_pretty(&self.data)?)?;
            fs::rename(&tmp, &self.path)
        };
        write().map_err(|e| format!("Impossible d'enregistrer les réglages : {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPORT: &str = r#"{"servers":[{"id":"lab","name":"lab","host":"192.168.1.84","port":22}],
        "tunnels":[{"serverId":"lab","name":"Cortex","type":"local","listenPort":3081,"destHost":"127.0.0.1","destPort":3080}]}"#;

    #[test]
    fn importe_un_export_sans_doublon() {
        let mut c = Config::default();
        assert_eq!(c.merge(Config::parse(EXPORT).unwrap()), (1, 0));
        assert_eq!(c.merge(Config::parse(EXPORT).unwrap()), (0, 1));
        assert_eq!((c.servers.len(), c.tunnels.len()), (1, 1));
    }

    #[test]
    fn refuse_un_port_deja_pris_ou_invalide() {
        let mut c = Config::parse(EXPORT).unwrap();
        let t = Tunnel { server_id: "lab".into(), listen_port: 3081, dest_port: 80, ..Default::default() };
        assert!(c.put_tunnel(t.clone()).unwrap_err().contains("Cortex"));
        assert!(c.put_tunnel(Tunnel { listen_port: 70000, ..t.clone() }).is_err());
        // Côté serveur, le même numéro est libre.
        assert!(c.put_tunnel(Tunnel { kind: Kind::Remote, ..t }).is_ok());
    }

    #[test]
    fn garde_une_copie_d_un_fichier_illisible() {
        let dir = std::env::temp_dir().join(new_id());
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, "{oups").unwrap();
        assert!(Store::open(path, None).notice.is_some());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
