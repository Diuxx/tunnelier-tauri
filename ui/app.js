/* global tunnelier */
const { call, on } = tunnelier;
const $ = (id) => document.getElementById(id);
const THEMES = { auto: 'Comme le système', foret: 'Forêt', nuit: 'Nuit', ardoise: 'Ardoise' };
const darkSystem = matchMedia('(prefers-color-scheme: dark)');

let config = { servers: [], tunnels: [] };
let runtime = {};
const rows = new Map();

// Crée un élément : h('button', { class: 'x', onclick: fn }, 'texte', enfant…)
function h(tag, props = {}, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else if (k === 'class') el.className = v;
    else if (k in el && k !== 'list') el[k] = v;
    else el.setAttribute(k, v);
  }
  el.append(...children.filter((c) => c !== null && c !== undefined));
  return el;
}

function pencil() {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 20 20');
  svg.setAttribute('aria-hidden', 'true');
  const p = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  p.setAttribute('d', 'M3.5 16.5l.8-3.6L13.6 3.6a1.6 1.6 0 0 1 2.3 0l.5.5a1.6 1.6 0 0 1 0 2.3L7.1 15.7z M12 5.2l2.8 2.8');
  svg.append(p);
  return svg;
}

const plural = (n, word) => `${n} ${word}${n > 1 ? 's' : ''}`;
const isLoopback = (host) => ['127.0.0.1', 'localhost', '::1'].includes(host);
const running = (id) => ['opening', 'open', 'waiting'].includes(runtime[id]?.state);

let toastTimer;
function toast(message) {
  $('toast').textContent = message;
  $('toast').hidePopover();
  $('toast').showPopover();
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $('toast').hidePopover(), 3500);
}

const attempt = (fn) => async (...args) => {
  try {
    await fn(...args);
  } catch (err) {
    toast(err.message);
  }
};

// Ce qui s'affiche à chaque bout : le PC à gauche, le serveur à droite.
function ends(t, serverName) {
  const at = (host, own) => (!host || isLoopback(host) ? own : host);
  if (t.type === 'remote') return { pc: [at(t.destHost, 'ce PC'), t.destPort], server: [serverName, t.listenPort] };
  if (t.type === 'socks') return { pc: ['ce PC', t.listenPort], server: ['via', serverName] };
  return { pc: ['ce PC', t.listenPort], server: [at(t.destHost, serverName), t.destPort] };
}

// --- Liste ------------------------------------------------------------------

function render() {
  rows.clear();
  const list = $('list');
  if (!config.servers.length) {
    list.replaceChildren(emptyScreen());
  } else {
    list.replaceChildren(...config.servers.map(group));
  }
  $('new-tunnel').hidden = !config.servers.length;
  update();
}

function emptyScreen() {
  return h('section', { class: 'empty' },
    h('div', { class: 'tube' }),
    h('h2', {}, 'Commence par ajouter ton serveur'),
    h('p', {}, "Il te faut son adresse, ton nom d'utilisateur et ta clé SSH. Tu pourras ensuite y ouvrir autant de tunnels que tu veux."),
    h('div', { class: 'actions' },
      h('button', { class: 'button button-main', onclick: () => editServer() }, 'Ajouter un serveur'),
      h('button', { class: 'button', onclick: importFile }, 'Importer des tunnels')));
}

function group(server) {
  const tunnels = config.tunnels.filter((t) => t.serverId === server.id);
  const incomplete = !server.username || (server.auth === 'key' && !server.keyPath);
  return h('section', { class: 'group', 'aria-label': server.name },
    h('div', { class: 'rows' },
      ...tunnels.map((t) => row(t, server)),
      h('button', { class: 'add', onclick: () => editTunnel({ serverId: server.id }) }, `Ajouter un tunnel vers ${server.name}`)),
    h('button', { class: 'server', title: 'Régler ce serveur', onclick: () => editServer(server) },
      h('strong', {}, server.name),
      h('span', {}, `${server.username ? `${server.username}@` : ''}${server.host}${server.port === 22 ? '' : `:${server.port}`}`),
      incomplete ? h('span', { class: 'missing' }, server.username ? 'Clé SSH à choisir' : 'Connexion à compléter') : null,
      h('span', { class: 'trouble', 'data-server': server.id, role: 'status' })));
}

function row(t, server) {
  const { pc, server: far } = ends(t, server.name);
  const opensBrowser = t.type === 'local' && t.click !== 'copy';
  const parts = {
    toggle: h('button', { class: 'switch', role: 'switch', 'aria-label': `Tunnel ${t.name}`, onclick: attempt(() => call('toggle', t.id, !running(t.id))) }),
    status: h('span', {}),
    visit: h(t.type === 'remote' ? 'span' : 'button', {
      class: 'end end-pc',
      title: opensBrowser ? `Ouvrir ${t.click}://localhost:${t.listenPort}` : "Copier l'adresse",
      onclick: attempt(async () => {
        if (t.type === 'remote') return;
        const copied = await call('visit', t.id);
        if (copied) toast(`Adresse copiée : ${copied}`);
      }),
    }, h('small', {}, pc[0]), h('b', {}, String(pc[1]))),
    note: h('p', { class: 'note', hidden: true }),
  };
  if (t.type === 'remote') parts.visit.removeAttribute('title');
  parts.el = h('div', { class: 'row' },
    parts.toggle,
    h('div', { class: 'name' }, h('strong', { title: t.name }, t.name), parts.status),
    h('button', { class: 'edit', title: 'Modifier', 'aria-label': `Modifier ${t.name}`, onclick: () => editTunnel(t) }, pencil()),
    parts.visit,
    h('div', { class: 'tube' }),
    h('span', { class: 'end' }, h('small', { title: far[0] }, far[0]), h('b', {}, String(far[1]))),
    parts.note);
  parts.remote = t.type === 'remote';
  rows.set(t.id, parts);
  return parts.el;
}

function duration(since) {
  const min = Math.floor((Date.now() - since) / 60000);
  if (min < 1) return "Ouvert à l'instant";
  if (min < 60) return `Ouvert depuis ${min} min`;
  if (min < 1440) return `Ouvert depuis ${Math.floor(min / 60)} h ${String(min % 60).padStart(2, '0')}`;
  return `Ouvert depuis ${plural(Math.floor(min / 1440), 'jour')}`;
}

function statusText(r) {
  switch (r.state) {
    case 'opening': return 'Connexion…';
    case 'waiting': return 'Reconnexion…';
    case 'error': return 'Bloqué';
    case 'open': return r.connections ? `Ouvert, ${plural(r.connections, 'connexion')}` : duration(r.since);
    default: return 'Fermé';
  }
}

// Met à jour l'état sans reconstruire la liste (sinon les animations sautent).
function update() {
  for (const [id, p] of rows) {
    const r = runtime[id] || { state: 'closed' };
    const cls = ['row', `is-${r.state}`];
    if (p.remote) cls.push('from-server');
    if (r.rate > 0) cls.push('is-flowing');
    const next = cls.join(' ');
    if (p.el.className !== next) p.el.className = next;
    p.toggle.setAttribute('aria-checked', String(running(id)));
    p.status.textContent = statusText(r);
    if (p.visit.tagName === 'BUTTON') p.visit.disabled = r.state !== 'open';
    // Une coupure concerne tout le serveur : elle s'affiche sur son panneau.
    const note = r.state === 'waiting' ? '' : r.message || r.warning || '';
    p.note.hidden = !note;
    p.note.textContent = note;
  }
  for (const el of document.querySelectorAll('.trouble')) {
    const down = config.tunnels.find((t) => t.serverId === el.dataset.server && runtime[t.id]?.state === 'waiting');
    el.textContent = down ? runtime[down.id].message : '';
  }
  const open = config.tunnels.filter((t) => runtime[t.id]?.state === 'open').length;
  const active = config.tunnels.some((t) => running(t.id));
  if (!config.servers.length) $('summary').textContent = 'Tunnelier';
  else if (!open) $('summary').textContent = 'Aucun tunnel ouvert';
  else $('summary').textContent = `${plural(open, 'tunnel')} ouvert${open > 1 ? 's' : ''}`;
  $('all').hidden = config.tunnels.length < 2;
  $('all').textContent = active ? 'Tout fermer' : 'Tout ouvrir';
  $('all').onclick = attempt(() => call('toggle-all', config.tunnels.map((t) => t.id), !active));
}
setInterval(update, 20000);

// --- Panneau de réglages ------------------------------------------------------

function field(label, control, hint) {
  return h('label', { class: 'field' }, h('span', {}, label), control, hint ? h('small', {}, hint) : null);
}

function options(select, items, value) {
  select.append(...items.map(([v, label]) => h('option', { value: v, selected: v === value }, label)));
  return select;
}

// Bouton de suppression en deux temps : le premier clic demande confirmation.
function removeButton(label, confirmLabel, action) {
  let armed = false;
  const b = h('button', { type: 'button', class: 'button button-danger' }, label);
  b.addEventListener('click', attempt(async () => {
    if (!armed) {
      armed = true;
      b.textContent = confirmLabel;
      return;
    }
    await action();
    $('panel').close();
  }));
  return b;
}

function openPanel(title, body, footer, onSave) {
  const error = h('p', { class: 'result bad', role: 'alert', hidden: true });
  const form = h('form', {
    noValidate: true,
    onsubmit: async (e) => {
      e.preventDefault();
      try {
        await onSave();
      } catch (err) {
        error.textContent = err.message;
        error.hidden = false;
        error.scrollIntoView({ block: 'nearest' });
      }
    },
  },
  h('div', { class: 'body' }, h('h2', {}, title), ...body, error),
  h('footer', {}, ...footer, h('span', { class: 'spacer' }),
    h('button', { type: 'button', class: 'button', onclick: () => $('panel').close() }, 'Annuler'),
    h('button', { class: 'button button-main' }, 'Enregistrer')));
  $('panel').replaceChildren(form);
  if (!$('panel').open) $('panel').showModal();
}

const KINDS = [
  ['local', 'Accéder à un service du serveur', "Une page web, une base de données… s'ouvre depuis ce PC."],
  ['remote', 'Exposer un service de ce PC', 'Le serveur peut joindre un programme qui tourne ici.'],
  ['socks', 'Naviguer via le serveur', 'Un proxy SOCKS5 fait passer ton trafic par le serveur.'],
];

function freePort(from) {
  const used = new Set(config.tunnels.filter((t) => t.type !== 'remote').map((t) => t.listenPort));
  let p = from;
  while (used.has(p)) p += 1;
  return p;
}

function editTunnel(source = {}) {
  const t = { type: 'local', name: '', destHost: '127.0.0.1', destPort: '', listenPort: '', click: 'http', autoOpen: false, serverId: config.servers[0].id, ...source };
  const name = h('input', { value: t.name, placeholder: 'Cockpit' });
  const server = options(h('select'), config.servers.map((s) => [s.id, s.name]), t.serverId);
  const listenPort = h('input', { value: t.listenPort, inputMode: 'numeric', maxLength: 5 });
  const destHost = h('input', { value: t.destHost || '127.0.0.1', spellcheck: false });
  const destPort = h('input', { value: t.destPort || '', inputMode: 'numeric', maxLength: 5 });
  const click = options(h('select'), [['http', 'Ouvre la page dans le navigateur (http)'], ['https', 'Ouvre la page dans le navigateur (https)'], ['copy', "Copie l'adresse"]], t.click);
  const autoOpen = h('input', { type: 'checkbox', checked: t.autoOpen });
  const kinds = h('fieldset', { class: 'kinds', 'aria-label': 'Type de tunnel' }, ...KINDS.map(([v, title, text]) => h('label', {},
    h('input', { type: 'radio', name: 'type', value: v, checked: v === t.type }),
    h('span', {}, h('b', {}, title), h('small', {}, text)))));
  const preview = h('div', { class: 'preview', 'aria-hidden': 'true' });
  const listenField = field('', listenPort, ' ');
  const destFields = h('div', { class: 'pair' }, field('', destHost), field('Port', destPort));
  const clickField = field('Au clic sur le port', click);
  let listenTouched = Boolean(source.id);
  listenPort.addEventListener('input', () => { listenTouched = true; });
  // Par défaut, même port des deux côtés, ou le suivant s'il est déjà pris.
  destPort.addEventListener('input', () => {
    if (listenTouched || type() !== 'local') return;
    const p = Number(destPort.value);
    listenPort.value = p > 0 && p < 65536 ? freePort(p) : '';
  });
  const type = () => kinds.querySelector(':checked').value;
  const read = () => ({
    id: source.id,
    type: type(),
    name: name.value,
    serverId: server.value,
    listenPort: Number(listenPort.value),
    destHost: destHost.value.trim(),
    destPort: Number(destPort.value),
    click: click.value,
    autoOpen: autoOpen.checked,
  });

  const refresh = () => {
    const v = read();
    const { pc, server: far } = ends(v, config.servers.find((s) => s.id === v.serverId).name);
    const end = ([a, b], cls = 'end') => h('span', { class: cls }, h('small', {}, a), h('b', {}, String(b || '…')));
    preview.className = `preview is-open is-flowing${v.type === 'remote' ? ' from-server' : ''}`;
    if (!preview.firstChild) preview.append(h('i'), h('div', { class: 'tube' }), h('i'));
    preview.firstChild.replaceWith(end(pc, 'end end-pc'));
    preview.lastChild.replaceWith(end(far));
    const remote = v.type === 'remote';
    listenField.querySelector('span').textContent = { local: 'Port sur ce PC', remote: 'Port à ouvrir sur le serveur', socks: 'Port du proxy sur ce PC' }[v.type];
    listenField.querySelector('small').textContent = {
      local: "C'est celui que tu utiliseras ici : localhost suivi de ce port.",
      remote: 'Accessible depuis le serveur uniquement.',
      socks: 'À indiquer dans les réglages proxy du navigateur, type SOCKS5.',
    }[v.type];
    destFields.hidden = v.type === 'socks';
    destFields.querySelector('span').textContent = remote ? 'Service sur ce PC' : 'Service, vu du serveur';
    clickField.hidden = v.type !== 'local';
  };

  const footer = source.id ? [removeButton('Supprimer', 'Confirmer la suppression', () => call('remove-tunnel', source.id))] : [];
  openPanel(source.id ? t.name : 'Nouveau tunnel', [
    preview, kinds,
    field('Nom', name),
    destFields, listenField,
    config.servers.length > 1 ? field('Serveur', server) : null,
    clickField,
    h('label', { class: 'check' }, autoOpen, "Ouvrir au démarrage de l'application"),
  ].filter(Boolean), footer, async () => {
    const isNew = !source.id;
    const saved = await call('save-tunnel', read());
    $('panel').close();
    if (isNew) await call('toggle', saved.id, true);
  });
  $('panel').querySelector('form').addEventListener('input', refresh);
  refresh();
  name.focus();
}

async function editServer(source = {}) {
  const s = { name: '', host: '', port: 22, username: '', auth: 'key', keyPath: '', ...source };
  const found = await call('find-keys').catch(() => []);
  const name = h('input', { value: s.name, placeholder: 'lab' });
  const host = h('input', { value: s.host, placeholder: '192.168.1.84', spellcheck: false });
  const port = h('input', { value: s.port, inputMode: 'numeric', maxLength: 5 });
  const username = h('input', { value: s.username, spellcheck: false });
  const auth = options(h('select'), [['key', 'Un fichier de clé'], ['agent', "L'agent SSH du système"]], s.auth);
  const keyPath = h('input', { value: s.keyPath || (source.id ? '' : found[0] || ''), placeholder: '~/.ssh/id_ed25519', spellcheck: false, list: 'keys' });
  const keyField = h('div', { class: 'field' },
    h('label', {}, h('span', {}, 'Clé privée')),
    h('div', { class: 'with-button' }, keyPath, h('button', {
      type: 'button',
      class: 'button',
      onclick: attempt(async () => {
        const file = await call('pick-key');
        if (file) keyPath.value = file;
      }),
    }, 'Parcourir')),
    h('small', {}, 'Tunnelier retient son emplacement, pas son contenu.'),
    h('datalist', { id: 'keys' }, ...found.map((k) => h('option', { value: k }))));
  keyPath.setAttribute('aria-label', 'Clé privée');
  const result = h('p', { class: 'result', role: 'status', hidden: true });
  const read = () => ({
    id: source.id, name: name.value, host: host.value.trim(), port: Number(port.value) || 22, username: username.value.trim(), auth: auth.value, keyPath: keyPath.value.trim(),
  });
  const test = h('button', {
    type: 'button',
    class: 'button',
    onclick: async () => {
      test.disabled = true;
      result.hidden = false;
      result.className = 'result';
      result.textContent = 'Connexion en cours…';
      try {
        await call('test-server', read());
        result.className = 'result good';
        result.textContent = 'Connexion réussie.';
      } catch (err) {
        result.className = 'result bad';
        result.textContent = err.message;
      }
      test.disabled = false;
      result.scrollIntoView({ block: 'nearest' });
    },
  }, 'Tester la connexion');

  const refresh = () => { keyField.hidden = auth.value !== 'key'; };
  auth.addEventListener('change', refresh);
  refresh();

  const count = config.tunnels.filter((t) => t.serverId === source.id).length;
  const footer = source.id
    ? [removeButton('Supprimer', count ? `Supprimer aussi ${plural(count, 'tunnel')} ?` : 'Confirmer la suppression', () => call('remove-server', source.id))]
    : [];
  const hostKey = s.hostKey ? h('div', { class: 'host-key' }, `Empreinte reconnue : ${s.hostKey} `, h('button', {
    type: 'button',
    class: 'link',
    onclick: attempt(async (e) => {
      await call('forget-host', source.id);
      e.target.parentElement.textContent = 'Empreinte oubliée. Elle te sera redemandée à la prochaine connexion.';
    }),
  }, 'Oublier')) : null;

  openPanel(source.id ? s.name : 'Nouveau serveur', [
    field('Nom', name),
    h('div', { class: 'pair' }, field('Adresse', host), field('Port SSH', port)),
    field("Nom d'utilisateur", username),
    field("S'identifier avec", auth),
    keyField,
    hostKey,
    result,
    test,
  ].filter(Boolean), footer, async () => {
    await call('save-server', read());
    $('panel').close();
  });
  (s.host && !s.username ? username : name).focus();
}

// --- Questions pendant la connexion -------------------------------------------

const questions = [];
function nextQuestion() {
  if ($('question').open || !questions.length) return;
  const q = questions.shift();
  let answer = null;
  const done = (value) => {
    answer = value;
    $('question').close();
  };
  const buttons = (label) => h('div', { class: 'actions' },
    h('button', { type: 'button', class: 'button', onclick: () => done(null) }, 'Annuler'),
    h('button', { class: 'button button-main' }, label));
  if (q.kind === 'host') {
    $('question').replaceChildren(h('form', { onsubmit: (e) => { e.preventDefault(); done(true); } },
      h('h2', {}, `Première connexion à ${q.server || q.place}`),
      h('p', {}, `Voici l'empreinte de ${q.place}. Elle sera vérifiée à chaque connexion.`),
      h('code', {}, q.fingerprint),
      h('p', {}, 'Dans le doute, compare-la sur le serveur : ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub'),
      buttons('Faire confiance')));
  } else {
    const input = h('input', { type: 'password' });
    const remember = h('input', { type: 'checkbox' });
    $('question').replaceChildren(h('form', {
      onsubmit: (e) => {
        e.preventDefault();
        done({ passphrase: input.value, remember: remember.checked });
      },
    },
    h('h2', {}, 'Ta clé est protégée'),
    q.retry ? h('p', { class: 'result bad' }, 'Phrase secrète incorrecte. Réessaie.') : null,
    field('Phrase secrète', input, q.keyPath),
    q.canRemember ? h('label', { class: 'check' }, remember, 'La retenir, chiffrée par le système') : null,
    buttons('Déverrouiller')));
  }
  $('question').onclose = () => {
    call('answer', q.id, answer);
    nextQuestion();
  };
  $('question').showModal();
}

// --- Menu, thème, raccourcis -----------------------------------------------------

function applyTheme() {
  let theme = THEMES[config.theme] ? config.theme : 'auto';
  if (theme === 'auto') theme = darkSystem.matches ? 'nuit' : 'foret';
  document.documentElement.dataset.theme = theme;
}
darkSystem.addEventListener('change', applyTheme);

function buildThemes() {
  $('themes').append(...Object.entries(THEMES).map(([id, label]) => h('label', {},
    h('input', {
      type: 'radio',
      name: 'theme',
      checked: id === (THEMES[config.theme] ? config.theme : 'auto'),
      onchange: attempt(async () => {
        config.theme = id;
        applyTheme();
        await call('theme', id);
      }),
    }), label)));
}

const importFile = attempt(async () => {
  const r = await call('import');
  if (r) toast(`${plural(r.added, 'tunnel')} importé${r.added > 1 ? 's' : ''}${r.skipped ? `, ${r.skipped} ignoré${r.skipped > 1 ? 's' : ''} (port déjà utilisé)` : ''}`);
});

$('menu').addEventListener('click', (e) => {
  const action = e.target.dataset?.do;
  if (!action) return;
  $('menu').hidePopover();
  if (action === 'new-server') editServer();
  if (action === 'import') importFile();
  if (action === 'export') attempt(async () => { if (await call('export')) toast('Tunnels exportés'); })();
});
$('new-tunnel').addEventListener('click', () => editTunnel());
document.addEventListener('keydown', (e) => {
  if (!e.ctrlKey || e.key !== 'n') return;
  e.preventDefault();
  if (config.servers.length && !document.querySelector('dialog[open]')) editTunnel();
});

on('config', (c) => {
  config = c;
  render();
});
on('runtime', (r) => {
  runtime = r;
  update();
});
on('prompt', (q) => {
  questions.push(q);
  nextQuestion();
});

call('init').then((init) => {
  config = init.config;
  runtime = init.runtime;
  applyTheme();
  buildThemes();
  render();
  if (init.notice) toast(init.notice);
});
