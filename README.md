# Tunnelier (Tauri)

Gestionnaire de tunnels SSH pour Windows et Linux. Moteur en Rust
([russh](https://github.com/Eugeny/russh)), interface en HTML/CSS/JS sans framework.

## Développer

Il faut [Rust](https://rustup.rs) 1.92 ou plus, Node, et les
[prérequis de Tauri](https://v2.tauri.app/start/prerequisites/) : Build Tools C++ sous Windows,
`libwebkit2gtk-4.1-dev` et `libayatana-appindicator3-dev` sous Debian/Ubuntu.

```sh
npm install
npm start        # lance l'application
npm test         # le test du moteur demande Linux, sshd, ssh-keygen et curl
npm run build    # installateur pour le système en cours, dans src-tauri/target/release/bundle
```

À chaque push sur `main`, GitHub compile les installateurs Windows et Linux
(`.github/workflows/build.yml`) : onglet Actions, dernière exécution, section Artifacts.

## Organisation

| Fichier | Rôle |
| --- | --- |
| `src-tauri/src/ssh.rs` | Connexion : clé, agent, empreinte du serveur, messages d'erreur |
| `src-tauri/src/engine.rs` | Tunnels, reconnexion, compteurs |
| `src-tauri/src/socks.rs` | Proxy SOCKS5 |
| `src-tauri/src/config.rs` | Validation et enregistrement des réglages |
| `src-tauri/src/app.rs` | Fenêtre, zone de notification, commandes appelées par l'interface |
| `ui/bridge.js` | Relie l'interface aux commandes Rust |
| `ui/app.js`, `ui/app.css` | Interface |
| `ui/tokens.css` | Couleurs : un bloc par thème |

Pour ajouter une commande : une fonction `#[tauri::command]` dans `app.rs`, son nom dans
`generate_handler!`, et une ligne dans `COMMANDS` de `bridge.js`.

## À savoir

- Une seule connexion SSH par serveur, partagée par tous ses tunnels.
- Les ports ouverts n'écoutent que sur `127.0.0.1`.
- Réglages : `%APPDATA%\fr.tunnelier.desktop\config.json` (Windows),
  `~/.config/fr.tunnelier.desktop/config.json` (Linux). Au premier lancement, ceux de la version
  Electron sont repris.
- La clé privée n'est jamais copiée. La phrase secrète n'est retenue que si tu le demandes, dans le
  Gestionnaire d'identification de Windows ou le trousseau Linux.
- Clés acceptées : OpenSSH, PEM et PuTTY (`.ppk` versions 2 et 3).
- Police : Overpass (SIL OFL, voir `ui/overpass-LICENSE.txt`).
