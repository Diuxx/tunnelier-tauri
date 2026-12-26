/* Relie l'interface (app.js) aux commandes Rust de src-tauri/src/app.rs. */
(() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  // Commande : noms de ses arguments, dans l'ordre.
  const COMMANDS = {
    init: [], answer: ['id', 'value'], toggle: ['id', 'on'], 'toggle-all': ['ids', 'on'],
    'save-tunnel': ['tunnel'], 'remove-tunnel': ['id'], 'save-server': ['server'], 'remove-server': ['id'],
    'forget-host': ['id'], 'test-server': ['server'], 'pick-key': [], 'find-keys': [], visit: ['id'],
    theme: ['theme'], import: [], export: [],
  };
  const listening = [];

  window.tunnelier = {
    on: (name, fn) => { listening.push(listen(name, (e) => fn(e.payload))); },
    call: async (name, ...values) => {
      await Promise.all(listening);
      const args = Object.fromEntries(COMMANDS[name].map((key, i) => [key, values[i]]));
      try {
        return await invoke(name.replaceAll('-', '_'), args);
      } catch (err) {
        throw err instanceof Error ? err : new Error(String(err));
      }
    },
  };
})();
