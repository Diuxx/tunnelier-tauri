//! L'application : fenêtre, zone de notification et commandes appelées par l'interface.

use crate::{
    config::{Click, Config, Kind, Server, Store, Tunnel},
    engine::{Engine, State as Running, Status},
    ssh::Host,
};
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    time::Duration,
};
use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WebviewWindow, WindowEvent, Wry,
};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use tokio::sync::{oneshot, Notify};

const ICON_ON: &[u8] = include_bytes!("../icons/tray-on.png");
const ICON_OFF: &[u8] = include_bytes!("../icons/tray-off.png");

type Outcome<T = ()> = Result<T, String>;

struct App {
    handle: AppHandle,
    store: Mutex<Store>,
    engine: OnceLock<Engine>,
    changed: Notify,
    /// Questions affichées, en attente d'une réponse.
    prompts: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    prompt_id: AtomicU64,
    /// Phrases secrètes déjà saisies, par fichier de clé. En mémoire uniquement.
    passphrases: Mutex<HashMap<String, String>>,
    to_remember: Mutex<HashSet<String>>,
    /// Empreintes acceptées pendant un test, avant l'enregistrement du serveur.
    trusted: Mutex<HashMap<String, String>>,
    tray: OnceLock<TrayIcon>,
    tray_shown: Mutex<String>,
    started: AtomicBool,
    told_about_tray: AtomicBool,
}

type Shared<'a> = State<'a, Arc<App>>;

fn place(s: &Server) -> String {
    format!("{}:{}", s.host, s.port)
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n > 1 { "s" } else { "" })
}

// --- Coffre-fort du système ---------------------------------------------------

fn vault(key_path: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new("Tunnelier", key_path)
}

fn vault_works() -> bool {
    matches!(vault("essai").and_then(|e| e.get_password()), Ok(_) | Err(keyring::Error::NoEntry))
}

// --- Ce que le moteur demande à l'application -----------------------------------

struct Bridge(Arc<App>);

impl Host for Bridge {
    fn server(&self, id: &str) -> Option<Server> {
        self.0.store().data.server(id).cloned()
    }

    fn tunnel(&self, id: &str) -> Option<Tunnel> {
        self.0.store().data.tunnel(id).cloned()
    }

    fn confirm_host(&self, server: Server, fingerprint: String) -> BoxFuture<'static, bool> {
        let app = self.0.clone();
        Box::pin(async move {
            let question = json!({ "kind": "host", "server": server.name, "place": place(&server), "fingerprint": fingerprint });
            if app.ask(question).await != Value::Bool(true) {
                return false;
            }
            app.trusted.lock().unwrap().insert(place(&server), fingerprint.clone());
            let known = {
                let mut store = app.store();
                let stored = store.data.servers.iter_mut().find(|s| s.id == server.id);
                stored.map(|s| s.host_key = Some(fingerprint)).is_some() && store.save().is_ok()
            };
            if known {
                app.push_config();
            }
            true
        })
    }

    fn ask_passphrase(&self, server: Server, retry: bool) -> BoxFuture<'static, Option<String>> {
        let app = self.0.clone();
        Box::pin(async move {
            let can_remember = tokio::task::spawn_blocking(vault_works).await.unwrap_or(false);
            let answer = app
                .ask(json!({ "kind": "passphrase", "keyPath": server.key_path, "retry": retry, "canRemember": can_remember }))
                .await;
            let passphrase = answer["passphrase"].as_str()?.to_string();
            let mut to_remember = app.to_remember.lock().unwrap();
            if answer["remember"] == true {
                to_remember.insert(server.key_path);
            } else {
                to_remember.remove(&server.key_path);
            }
            Some(passphrase)
        })
    }

    fn saved_passphrase(&self, server: &Server) -> Option<String> {
        let known = self.0.passphrases.lock().unwrap().get(&server.key_path).cloned();
        known.or_else(|| vault(&server.key_path).ok()?.get_password().ok())
    }

    fn passphrase_worked(&self, server: &Server, passphrase: &str) {
        self.0.passphrases.lock().unwrap().insert(server.key_path.clone(), passphrase.into());
        if self.0.to_remember.lock().unwrap().remove(&server.key_path) {
            let _ = vault(&server.key_path).and_then(|e| e.set_password(passphrase));
        }
    }

    fn changed(&self) {
        self.0.changed.notify_one();
    }
}

impl App {
    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap()
    }

    fn engine(&self) -> &Engine {
        self.engine.get().expect("moteur démarré")
    }

    fn window(&self) -> Option<WebviewWindow> {
        self.handle.get_webview_window("main")
    }

    fn show(&self) {
        if let Some(w) = self.window() {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
        }
    }

    async fn ask(&self, mut question: Value) -> Value {
        let id = self.prompt_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (answer, wait) = oneshot::channel();
        self.prompts.lock().unwrap().insert(id, answer);
        question["id"] = id.into();
        self.show();
        let _ = self.handle.emit("prompt", question);
        wait.await.unwrap_or(Value::Null)
    }

    /// Modifie la configuration, l'enregistre et la renvoie à l'interface.
    fn edit<T>(&self, change: impl FnOnce(&mut Config) -> Outcome<T>) -> Outcome<T> {
        let result = {
            let mut store = self.store();
            let result = change(&mut store.data)?;
            store.save()?;
            result
        };
        self.push_config();
        Ok(result)
    }

    fn push_config(&self) {
        let data = self.store().data.clone();
        let _ = self.handle.emit("config", data);
        self.changed.notify_one();
    }

    /// Referme puis rouvre les tunnels concernés par une modification.
    fn restarting<T>(&self, ids: &[String], change: impl FnOnce() -> Outcome<T>) -> Outcome<T> {
        let open: Vec<_> = self.engine().wanted().into_iter().filter(|id| ids.contains(id)).collect();
        let result = change()?;
        open.iter().for_each(|id| self.engine().close(id));
        open.iter().for_each(|id| self.engine().open(id));
        Ok(result)
    }

    /// Complète le formulaire avec l'empreinte connue, si l'adresse n'a pas changé.
    fn with_host_key(&self, mut s: Server) -> Server {
        let known = self.store().data.server(&s.id).filter(|old| place(old) == place(&s)).and_then(|old| old.host_key.clone());
        s.host_key = known.or_else(|| self.trusted.lock().unwrap().get(&place(&s)).cloned());
        s
    }

    fn update_tray(&self) {
        let Some(tray) = self.tray.get() else { return };
        let wanted = self.engine().wanted();
        let status = self.engine().snapshot();
        let tunnels = self.store().data.tunnels.clone();
        let open = tunnels.iter().filter(|t| status.get(&t.id).is_some_and(|s| s.state == Running::Open)).count();
        let items: Vec<_> = tunnels
            .iter()
            .map(|t| (t.id.clone(), format!("{} ({})", t.name, t.listen_port), wanted.contains(&t.id)))
            .collect();
        // Reconstruire le menu le referme : on ne le fait que si son contenu change.
        let key = format!("{open} {items:?}");
        if std::mem::replace(&mut *self.tray_shown.lock().unwrap(), key.clone()) == key {
            return;
        }
        let build = || -> tauri::Result<()> {
            let app = &self.handle;
            let menu = Menu::new(app)?;
            menu.append(&MenuItem::with_id(app, "show", "Afficher Tunnelier", true, None::<&str>)?)?;
            menu.append(&PredefinedMenuItem::separator(app)?)?;
            for (id, label, on) in &items {
                menu.append(&CheckMenuItem::with_id(app, format!("tunnel:{id}"), label, true, *on, None::<&str>)?)?;
            }
            menu.append(&PredefinedMenuItem::separator(app)?)?;
            menu.append(&MenuItem::with_id(app, "quit", "Quitter", true, None::<&str>)?)?;
            tray.set_menu(Some(menu))?;
            tray.set_icon(Some(Image::from_bytes(if open > 0 { ICON_ON } else { ICON_OFF })?))?;
            let text = if open > 0 {
                format!("Tunnelier : {} ouvert{}", plural(open, "tunnel"), if open > 1 { "s" } else { "" })
            } else {
                "Tunnelier".into()
            };
            tray.set_tooltip(Some(text))
        };
        if let Err(e) = build() {
            eprintln!("zone de notification : {e}");
        }
    }

    fn create_tray(self: &Arc<Self>) {
        let build = || {
            TrayIconBuilder::<Wry>::new()
                .icon(Image::from_bytes(ICON_OFF)?)
                .show_menu_on_left_click(false)
                .on_menu_event({
                    let app = self.clone();
                    move |handle, event| match event.id().as_ref() {
                        "show" => app.show(),
                        "quit" => handle.exit(0),
                        id => {
                            if let Some(id) = id.strip_prefix("tunnel:") {
                                let on = !app.engine().wanted().iter().any(|w| w == id);
                                app.toggle(id, on);
                            }
                        }
                    }
                })
                .on_tray_icon_event({
                    let app = self.clone();
                    move |_, event| {
                        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                            app.show();
                        }
                    }
                })
                .build(&self.handle)
        };
        // Sous Linux, l'absence de la bibliothèque d'icônes provoque une panique :
        // l'application doit alors fonctionner sans icône.
        if let Ok(Ok(tray)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)) {
            let _ = self.tray.set(tray);
        }
    }

    fn toggle(&self, id: &str, on: bool) {
        if on {
            self.engine().open(id);
        } else {
            self.engine().close(id);
        }
    }

    /// Fermer la fenêtre ne coupe pas les tunnels ouverts.
    fn on_close(&self, event: &WindowEvent) {
        let WindowEvent::CloseRequested { api, .. } = event else { return };
        if self.tray.get().is_none() || self.engine().wanted().is_empty() {
            return;
        }
        api.prevent_close();
        if let Some(w) = self.window() {
            let _ = w.hide();
        }
        if !self.told_about_tray.swap(true, Ordering::Relaxed) {
            let _ = self
                .handle
                .notification()
                .builder()
                .title("Tunnelier reste actif")
                .body("Tes tunnels restent ouverts. Pour tout arrêter : icône Tunnelier, puis « Quitter ».")
                .show();
        }
    }
}

// --- Commandes de l'interface ---------------------------------------------------

#[derive(Serialize)]
struct Init {
    config: Config,
    runtime: HashMap<String, Status>,
    notice: Option<String>,
}

#[tauri::command]
fn init(app: Shared) -> Init {
    let (config, notice) = {
        let mut store = app.store();
        (store.data.clone(), store.notice.take())
    };
    // L'interface est prête à poser des questions : on peut ouvrir les tunnels.
    if !app.started.swap(true, Ordering::Relaxed) {
        config.tunnels.iter().filter(|t| t.auto_open).for_each(|t| app.engine().open(&t.id));
    }
    Init { config, runtime: app.engine().snapshot(), notice }
}

#[tauri::command]
fn answer(app: Shared, id: u64, value: Value) {
    if let Some(prompt) = app.prompts.lock().unwrap().remove(&id) {
        let _ = prompt.send(value);
    }
}

#[tauri::command]
fn toggle(app: Shared, id: String, on: bool) {
    app.toggle(&id, on);
}

#[tauri::command]
fn toggle_all(app: Shared, ids: Vec<String>, on: bool) {
    ids.iter().for_each(|id| app.toggle(id, on));
}

#[tauri::command]
fn save_tunnel(app: Shared, tunnel: Tunnel) -> Outcome<Tunnel> {
    app.restarting(std::slice::from_ref(&tunnel.id.clone()), || app.edit(|c| c.put_tunnel(tunnel)))
}

#[tauri::command]
fn remove_tunnel(app: Shared, id: String) -> Outcome {
    app.engine().forget(&id);
    app.edit(|c| {
        c.remove_tunnel(&id);
        Ok(())
    })
}

#[tauri::command]
fn save_server(app: Shared, server: Server) -> Outcome<String> {
    let server = app.with_host_key(server);
    let ids: Vec<_> = app.store().data.tunnels.iter().filter(|t| t.server_id == server.id).map(|t| t.id.clone()).collect();
    app.restarting(&ids, || app.edit(|c| c.put_server(server).map(|s| s.id)))
}

#[tauri::command]
async fn remove_server(app: Shared<'_>, id: String) -> Outcome {
    let config = app.store().data.clone();
    config.tunnels.iter().filter(|t| t.server_id == id).for_each(|t| app.engine().forget(&t.id));
    app.edit(|c| {
        c.remove_server(&id);
        Ok(())
    })?;
    // La phrase secrète part avec le dernier serveur qui utilise cette clé.
    if let Some(path) = config.server(&id).map(|s| s.key_path.clone()) {
        if !path.is_empty() && !config.servers.iter().any(|s| s.id != id && s.key_path == path) {
            app.passphrases.lock().unwrap().remove(&path);
            let _ = tokio::task::spawn_blocking(move || vault(&path).and_then(|e| e.delete_credential())).await;
        }
    }
    Ok(())
}

#[tauri::command]
fn forget_host(app: Shared, id: String) -> Outcome {
    app.edit(|c| {
        if let Some(s) = c.servers.iter_mut().find(|s| s.id == id) {
            app.trusted.lock().unwrap().remove(&place(s));
            s.host_key = None;
        }
        Ok(())
    })
}

#[tauri::command]
async fn test_server(app: Shared<'_>, server: Server) -> Outcome {
    let server = app.with_host_key(server);
    app.engine().test(&server).await
}

fn ssh_dir(app: &App) -> Option<PathBuf> {
    app.handle.path().home_dir().ok().map(|h| h.join(".ssh")).filter(|p| p.is_dir())
}

#[tauri::command]
async fn pick_key(app: Shared<'_>) -> Outcome<Option<String>> {
    let mut dialog = app.handle.dialog().file().set_title("Choisir la clé privée");
    if let Some(dir) = ssh_dir(&app) {
        dialog = dialog.set_directory(dir);
    }
    if let Some(w) = app.window() {
        dialog = dialog.set_parent(&w);
    }
    Ok(dialog.blocking_pick_file().map(|f| f.to_string()))
}

/// Clés privées du dossier ~/.ssh : celles qui ont un « .pub » à côté.
#[tauri::command]
fn find_keys(app: Shared) -> Vec<String> {
    let entries = ssh_dir(&app).and_then(|d| d.read_dir().ok()).into_iter().flatten().flatten();
    let mut keys: Vec<_> = entries
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "pub"))
        .map(|p| p.with_extension(""))
        .filter(|p| p.is_file())
        .map(|p| p.display().to_string())
        .collect();
    keys.sort();
    keys
}

/// Ouvre la page du tunnel, ou copie son adresse et la renvoie.
#[tauri::command]
fn visit(app: Shared, id: String) -> Outcome<Option<String>> {
    if app.engine().snapshot().get(&id).is_none_or(|s| s.state != Running::Open) {
        return Ok(None);
    }
    let Some(t) = app.store().data.tunnel(&id).cloned() else { return Ok(None) };
    let port = t.listen_port;
    let scheme = match (t.kind, t.click) {
        (Kind::Local, Click::Http) => "http",
        (Kind::Local, Click::Https) => "https",
        _ => {
            let address = if t.kind == Kind::Socks { format!("socks5://127.0.0.1:{port}") } else { format!("localhost:{port}") };
            app.handle.clipboard().write_text(&address).map_err(|e| e.to_string())?;
            return Ok(Some(address));
        }
    };
    app.handle.opener().open_url(format!("{scheme}://localhost:{port}"), None::<&str>).map_err(|e| e.to_string())?;
    Ok(None)
}

#[tauri::command]
fn theme(app: Shared, theme: String) -> Outcome {
    let mut store = app.store();
    store.data.theme = theme;
    store.save()
}

#[tauri::command]
async fn import(app: Shared<'_>) -> Outcome<Option<Value>> {
    let dialog = app.handle.dialog().file().set_title("Importer des tunnels").add_filter("Tunnelier", &["json"]);
    let Some(file) = dialog.blocking_pick_file() else { return Ok(None) };
    let path = file.into_path().map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("Impossible de lire ce fichier : {e}"))?;
    let incoming = Config::parse(&text)?;
    let (added, skipped) = app.edit(|c| Ok(c.merge(incoming)))?;
    Ok(Some(json!({ "added": added, "skipped": skipped })))
}

#[tauri::command]
async fn export(app: Shared<'_>) -> Outcome<bool> {
    let dialog = app.handle.dialog().file().set_title("Exporter les tunnels").set_file_name("mes-tunnels.json");
    let Some(file) = dialog.blocking_save_file() else { return Ok(false) };
    let path = file.into_path().map_err(|e| e.to_string())?;
    let text = app.store().data.export();
    std::fs::write(path, text).map_err(|e| format!("Impossible d'écrire ce fichier : {e}"))?;
    Ok(true)
}

// --- Démarrage --------------------------------------------------------------------

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|handle, _, _| handle.state::<Arc<App>>().show()))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            init, answer, toggle, toggle_all, save_tunnel, remove_tunnel, save_server, remove_server, forget_host,
            test_server, pick_key, find_keys, visit, theme, import, export
        ])
        .on_window_event(|window, event| window.state::<Arc<App>>().on_close(event))
        .setup(|tauri| {
            let handle = tauri.handle().clone();
            let file = handle.path().app_config_dir()?.join("config.json");
            let electron = handle.path().config_dir()?.join("Tunnelier").join("config.json");
            let app = Arc::new(App {
                handle: handle.clone(),
                store: Mutex::new(Store::open(file, Some(&electron))),
                engine: OnceLock::new(),
                changed: Notify::new(),
                prompts: Mutex::default(),
                prompt_id: AtomicU64::new(0),
                passphrases: Mutex::default(),
                to_remember: Mutex::default(),
                trusted: Mutex::default(),
                tray: OnceLock::new(),
                tray_shown: Mutex::default(),
                started: AtomicBool::new(false),
                told_about_tray: AtomicBool::new(false),
            });
            let runtime = tauri::async_runtime::handle().inner().clone();
            let _ = app.engine.set(Engine::new(Arc::new(Bridge(app.clone())), runtime));
            app.create_tray();
            app.changed.notify_one();
            tauri::async_runtime::spawn({
                let app = app.clone();
                async move {
                    loop {
                        app.changed.notified().await;
                        let _ = app.handle.emit("runtime", app.engine().snapshot());
                        app.update_tray();
                        // Au plus dix mises à jour par seconde.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            });
            handle.manage(app);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("démarrage de Tunnelier");
    app.run(|handle, event| {
        if let tauri::RunEvent::Exit = event {
            handle.state::<Arc<App>>().engine().close_all();
        }
    });
}
