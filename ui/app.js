// SCC Replay operator screen. State arrives over /ws; every action is POST /api/do.
'use strict';
const $ = s => document.querySelector(s);
const el = (tag, attrs = {}, ...kids) => {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === 'class') e.className = v;
    else if (k === 'style') e.style.cssText = v;
    else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (v !== undefined && v !== null && v !== false) e.setAttribute(k, v === true ? '' : v);
  }
  for (const k of kids.flat()) if (k !== null && k !== undefined && k !== false) e.append(k.nodeType ? k : document.createTextNode(k));
  return e;
};
const esc = s => String(s ?? '');

const S = { live: null, store: null, settings: null, sources: null };
const UI = {
  sel: +(localStorage.getItem('sccr-sel') || 0),     // channel the transport controls
  page: +(localStorage.getItem('sccr-page') || 0),
  pl: +(localStorage.getItem('sccr-pl') || 0),
  search: '',
  clockOffset: 0,
};
const CH_CLASS = ['chA', 'chB', 'chC', 'chD'];
const CH_COLOR = ['#64d2ff', '#f5c518', '#30d158', '#bf5af2'];
const TEAM = { blue: '#1ba9f5', orange: '#f26522' };

// ---------- helpers ----------
const fps = () => (S.settings && S.settings.fps) || 60;
function tod(ms) {
  if (ms == null) return '--:--:--:--';
  const d = new Date(ms), p = n => String(n).padStart(2, '0');
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}:${p(Math.floor((ms % 1000) / 1000 * fps()))}`;
}
function dur(ms) {
  if (ms == null || !isFinite(ms)) return '';
  const neg = ms < 0; ms = Math.abs(ms);
  const s = Math.floor(ms / 1000), f = Math.floor((ms % 1000) / 1000 * fps());
  const m = Math.floor(s / 60), p = n => String(n).padStart(2, '0');
  return `${neg ? '−' : ''}${m}:${p(s % 60)}:${p(f)}`;
}
function hms(ms) {
  const s = Math.max(0, Math.floor(ms / 1000)), p = n => String(n).padStart(2, '0');
  return `${Math.floor(s / 3600)}:${p(Math.floor(s / 60) % 60)}:${p(s % 60)}`;
}
const now = () => Date.now() + UI.clockOffset;
const chName = i => (S.settings?.channels || ['A', 'B'])[i] || String.fromCharCode(65 + i);
const camName = i => S.live?.cams[i]?.name ?? `Camera ${i + 1}`;
const clipLabel = ev => ev.name || `Clip ${String(ev.id).padStart(4, '0')}`;
const idLabel = id => String(id).padStart(4, '0');

let msgTimer;
function msg(text, err) {
  const m = $('#msg');
  m.textContent = text || '';
  m.className = 'msg' + (err ? ' err' : '');
  clearTimeout(msgTimer);
  if (text) msgTimer = setTimeout(() => (m.textContent = ''), err ? 7000 : 3000);
}
async function act(body, quiet) {
  try {
    const r = await fetch('/api/do', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
    const j = await r.json();
    if (!j.ok) { msg(j.error, true); return null; }
    if (j.result && j.result.note) msg(j.result.note, true);
    else if (!quiet) msg('');
    return j.result ?? true;
  } catch (e) { msg('SCC Replay is not answering', true); return null; }
}
const chAct = (what, extra = {}) => act({ do: what, ch: UI.sel, ...extra });

// ---------- live previews (one request at a time per picture) ----------
function feed(img, url, every = 220) {
  if (img._feed) return;
  img._feed = true;
  const next = () => setTimeout(load, document.hidden ? 1000 : every);
  const load = () => { if (!img.isConnected && !img._keep) { img._feed = false; return; } img.src = `${url}?t=${Date.now()}`; };
  img.onload = next;
  img.onerror = next;
  load();
}

// ---------- websocket ----------
function connect() {
  const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws`);
  ws.onmessage = ev => {
    const m = JSON.parse(ev.data);
    if (m.settings) { S.settings = m.settings; renderSettingsBits(); }
    if (m.store) { S.store = m.store; renderStore(); }
    if (m.live) {
      const camsChanged = !S.live || JSON.stringify(S.live.cams.map(c => [c.name, c.short, c.team])) !== JSON.stringify(m.live.cams.map(c => [c.name, c.short, c.team]));
      S.live = m.live;
      UI.clockOffset = m.live.now - Date.now();
      if (camsChanged) { buildInputs(); buildOuts(); renderStore(); }
      tick();
    }
  };
  ws.onclose = () => { msg('Reconnecting…', true); setTimeout(connect, 1000); };
}

// ---------- live pictures: one websocket, binary JPEGs drawn on canvases ----------
function connectVideo() {
  const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws/video`);
  ws.binaryType = 'arraybuffer';
  const busy = {}, pending = {};
  const draw = (key, buf) => {
    busy[key] = true;
    createImageBitmap(new Blob([new Uint8Array(buf, 2)], { type: 'image/jpeg' }))
      .then(bmp => {
        const c = document.querySelector(`canvas[data-v="${key}"]`);
        if (c) {
          if (c.width !== bmp.width || c.height !== bmp.height) { c.width = bmp.width; c.height = bmp.height; }
          c.getContext('2d').drawImage(bmp, 0, 0);
        }
        bmp.close();
      })
      .catch(() => {})
      .finally(() => {
        busy[key] = false;
        const p = pending[key];
        if (p) { pending[key] = null; draw(key, p); }
      });
  };
  ws.onmessage = ev => {
    const b = new Uint8Array(ev.data, 0, 2), key = `${b[0]}:${b[1]}`;
    if (busy[key]) pending[key] = ev.data; else draw(key, ev.data);  // only the newest waits
  };
  ws.onclose = () => setTimeout(connectVideo, 1000);
}

// ---------- top bar + inputs + monitors ----------
function renderSettingsBits() {
  $('#ver').textContent = 'v' + S.settings.version;
  $('#restartNote').hidden = !(S.live && S.live.restart_needed);
  renderSpeeds();
}

function buildInputs() {
  const g = $('#inGrid');
  g.innerHTML = '';
  g.classList.toggle('many', S.live.cams.length > 8);
  S.live.cams.forEach((c, i) => {
    const img = el('canvas', { 'data-v': `0:${i}` });
    const card = el('div', { class: 'cam', 'data-i': i, title: `${c.name} · ${c.desc}`,
      onclick: e => act({ do: 'angle', ch: e.shiftKey ? otherCh() : UI.sel, cam: i }) },
      el('div', { class: 'thumb' }, img, el('span', { class: 'n' }, String(i + 1)), el('span', { class: 'chs' }), el('span', { class: 'rec' }), el('span', { class: 'fps mono' }), el('div', { class: 'off', hidden: true }),
        el('button', { class: 'cog', title: `Change ${c.name}`, onclick: ev => { ev.stopPropagation(); openDrawer('inputs', i); } }, '⚙')),
      el('span', { class: 'nm' }, el('i', { class: 'dot', style: `background:${TEAM[c.team] || '#8e8e93'}` }), c.name));
    g.append(card);
  });
}
const otherCh = () => (UI.sel + 1) % (S.live?.channels.length || 2);

function buildOuts() {
  const o = $('#outs');
  o.innerHTML = '';
  S.live.channels.forEach((ch, i) => {
    const img = el('canvas', { 'data-v': `1:${i}` });
    const box = el('div', { class: 'out', 'data-c': i, style: `--c:${CH_COLOR[i]}`, onclick: () => selectCh(i) },
      el('div', { class: 'row' }, el('span', { class: `tag ${CH_CLASS[i]}` }, chName(i)), el('span', { class: 'state' }), el('span', { class: 'sub', style: 'margin-left:auto' }, `NDI: SCC Replay ${chName(i)}`)),
      el('div', { class: 'screen' }, img),
      el('div', { class: 'bar2' }, el('i')),
      el('div', { class: 'strip' }, el('b', { class: 'title' }), el('span', { class: 'mono r tc' }), el('span', { class: 'cam' }), el('span', { class: 'mono r sp', style: 'font-weight:700' })),
      el('div', { class: 'stats mono' }));
    o.append(box);
  });
  buildChSel();
}

function buildChSel() {
  const s = $('#chSel');
  s.innerHTML = '';
  (S.live?.channels || []).forEach((_, i) => s.append(el('button', { class: i === UI.sel ? 'on' : '', onclick: () => selectCh(i), title: 'Channel the buttons control (Tab)' }, `Channel ${chName(i)}`)));
  $('#plCh').textContent = chName(UI.sel);
}
function selectCh(i) {
  UI.sel = i;
  localStorage.setItem('sccr-sel', i);
  buildChSel();
  tick();
  renderSpeeds();
}

function renderSpeeds() {
  const s = $('#speeds');
  const cur = S.live?.channels[UI.sel]?.speed;
  s.innerHTML = '';
  [[-100, '◀◀'], [25, '25%'], [50, '50%'], [75, '75%'], [100, '100%']].forEach(([v, t]) =>
    s.append(el('button', { class: cur === v ? 'on' : '', title: v < 0 ? 'Reverse (J)' : `${v}% speed`, onclick: () => chAct('speed', { speed: v }) }, t)));
}

let lastSpeedKey = '';
function tick() {
  const L = S.live;
  if (!L) return;
  // top bar
  $('#clock').textContent = tod(now());
  const rec = L.cams.filter(c => c.recording).length;
  $('#camCount').textContent = `${rec}/${L.cams.length}`;
  $('#chipCams .dot').className = 'dot ' + (rec === L.cams.length ? 'green' : rec ? 'gold' : 'red');
  const earliest = Math.min(...L.cams.map(c => c.earliest ?? Infinity));
  $('#recTime').textContent = isFinite(earliest) ? hms(now() - earliest) : '0:00:00';
  $('#chipRec .dot').className = 'dot ' + (rec ? 'red' : '');
  $('#obsState').textContent = L.obs.connected ? (L.obs.program ? `on ${L.obs.program}` : 'linked') : 'off';
  $('#chipObs .dot').className = 'dot ' + (L.obs.connected ? 'green' : 'red');
  $('#chipObs').title = L.obs.status;
  const y = L.sys || {};
  $('#perf').textContent = `CPU ${Math.round(y.cpu || 0)}%` + (y.gpu != null ? ` · GPU ${y.gpu}% · enc ${y.gpu_enc}% · dec ${y.gpu_dec}%` : '');
  $('#chipPerf').title = (y.gpu_name ? y.gpu_name + ' · ' : '') + `playback decode: ${L.hwaccel || 'CPU'}`;
  const os = document.getElementById('obsStatus');
  if (os) { os.textContent = L.obs.status; os.style.color = L.obs.connected ? 'var(--green)' : 'var(--red)'; }
  $('#recSummary').textContent = rec === L.cams.length ? 'all recording' : `${L.cams.length - rec} not recording`;
  $('#restartNote').hidden = !L.restart_needed;
  // marks
  const m = L.marks;
  $('#marks').textContent = m.in_ms ? `In ${tod(m.in_ms)}${m.out_ms ? ` · ${dur(m.out_ms - m.in_ms)}` : ''}` : '';
  // inputs: which channel shows which camera
  document.querySelectorAll('#inGrid .cam').forEach(card => {
    const i = +card.dataset.i, c = L.cams[i];
    if (!c) return;
    const on = L.channels.map((ch, k) => (ch.cam === i ? k : -1)).filter(k => k >= 0);
    const thumb = card.querySelector('.thumb');
    thumb.style.borderColor = on.length ? CH_COLOR[on.includes(UI.sel) ? UI.sel : on[0]] : '';
    const chs = card.querySelector('.chs');
    const want = on.map(k => chName(k)).join(',');
    if (chs.dataset.v !== want) { chs.dataset.v = want; chs.innerHTML = ''; on.forEach(k => chs.append(el('span', { class: `tag ${CH_CLASS[k]}` }, chName(k)))); }
    card.querySelector('.rec').style.display = c.recording ? '' : 'none';
    const f = card.querySelector('.fps');
    f.textContent = c.recording && c.fps ? `${Math.round(c.fps)} fps${c.speed && c.speed < 0.97 ? ` · ${c.speed}x` : ''}` : '';
    f.classList.toggle('bad', !!(c.recording && c.speed && c.speed < 0.97));
    f.title = `Encoding ${c.fps} fps at ${c.speed}x real time · dropped ${c.drop_frames} · duplicated ${c.dup_frames}`;
    const off = card.querySelector('.off');
    off.hidden = c.recording;
    off.textContent = c.message || 'Not recording';
  });
  // monitors
  document.querySelectorAll('#outs .out').forEach(box => {
    const i = +box.dataset.c, ch = L.channels[i];
    if (!ch) return;
    box.classList.toggle('sel', i === UI.sel);
    const ev = ch.event_id != null && S.store ? S.store.events.find(e => e.id === ch.event_id) : null;
    const state = ch.follow_live ? 'Live (following)' : ch.playing ? (ch.speed < 0 ? 'Reverse' : 'Playing') : 'Paused';
    const stEl = box.querySelector('.state'); stEl.title = ch.message || ''; stEl.textContent = state + (ch.queue.length ? ` · ${ch.queue.length} more in playlist` : '') + (ch.message ? ` · ${ch.message}` : '');
    box.querySelector('.title').textContent = ch.follow_live ? 'Live' : ev ? `${idLabel(ev.id)} · ${clipLabel(ev)}` : 'Recorded';
    const left = ch.out_ms != null && ch.pos_ms != null ? ` · ${dur(ch.pos_ms - ch.out_ms)}` : '';
    box.querySelector('.tc').textContent = tod(ch.pos_ms) + left;
    box.querySelector('.cam').textContent = camName(ch.cam);
    box.querySelector('.sp').textContent = ch.follow_live ? '' : `${ch.speed}%`;
    box.querySelector('.strip').classList.toggle('air', ch.playing && !ch.follow_live);
    const st = ch.stats || {}, want = fps();
    const bad = st.out_fps && (st.out_fps < want - 1.5 || st.waits > 3 || st.late > 2);
    const sEl = box.querySelector('.stats');
    sEl.classList.toggle('bad', !!bad);
    sEl.textContent = st.out_fps == null ? '' : `out ${st.out_fps} fps · new pictures ${st.new_fps}/s · decoded ${st.decode_fps}/s · waits ${st.waits} · late ${st.late} · restarts ${st.restarts} · ${st.decoder}`;
    const prog = ch.in_ms != null && ch.out_ms != null && ch.pos_ms != null ? Math.max(0, Math.min(1, (ch.pos_ms - ch.in_ms) / (ch.out_ms - ch.in_ms || 1))) : 0;
    box.querySelector('.bar2 i').style.width = `${prog * 100}%`;
  });
  const ch = L.channels[UI.sel];
  $('#playBtn').textContent = ch && ch.playing ? 'Pause' : 'Play';
  const sk = `${UI.sel}:${ch?.speed}`;
  if (sk !== lastSpeedKey) { lastSpeedKey = sk; renderSpeeds(); }
  // clip list + playlist highlights
  document.querySelectorAll('#clipTbl .cell').forEach(c => {
    const id = +c.dataset.id, cam = +c.dataset.cam;
    c.classList.remove('cueA', 'cueB');
    L.channels.forEach((chx, k) => { if (!chx.follow_live && chx.event_id === id && chx.cam === cam && k < 2) c.classList.add(k ? 'cueB' : 'cueA'); });
  });
  document.querySelectorAll('#plTbl .tr[data-row]').forEach(r => {
    const playing = L.channels.some(c => c.playlist === UI.pl && c.event_id === +r.dataset.ev && !c.follow_live);
    r.classList.toggle('cur', playing);
    const tag = r.querySelector('.pid');
    if (tag) tag.style.background = playing ? 'var(--red)' : '';
  });
}

// ---------- clip list ----------
function renderStore() {
  if (!S.store || !S.live) return;
  renderPages();
  renderClips();
  renderPlaylists();
  tick();
}

function renderPages() {
  const p = $('#pages');
  p.innerHTML = '';
  S.store.pages.forEach((name, i) => {
    if (i > 4 && !name && i !== UI.page) return;
    p.append(el('button', { class: !UI.search && i === UI.page ? 'on' : '', title: 'Double-click to rename',
      onclick: () => { UI.page = i; UI.search = ''; $('#search').value = ''; localStorage.setItem('sccr-page', i); renderStore(); },
      ondblclick: () => { const n = prompt('Page name', name); if (n !== null) act({ do: 'rename_page', page: i, name: n }); } },
      name ? `${i} · ${name}` : String(i)));
  });
  if (UI.search) p.append(el('button', { class: 'on' }, 'Search results'));
}

function renderClips() {
  const t = $('#clipTbl');
  const cams = S.live.cams;
  const cols = `64px 104px 104px 80px repeat(${cams.length}, minmax(0, 1fr)) 76px`;
  t.innerHTML = '';
  t.append(el('div', { class: 'tr h hd', style: `grid-template-columns:${cols}` },
    el('span', {}, 'Event'), el('span', {}, 'In'), el('span', {}, 'Out'), el('span', {}, 'Dur'),
    cams.map(c => el('span', { title: c.name }, el('i', { class: 'dot', style: `width:6px;height:6px;background:${TEAM[c.team] || '#8e8e93'}` }), c.short || c.name)),
    el('span', {})));
  const q = UI.search.toLowerCase();
  const list = S.store.events
    .filter(e => (q ? (clipLabel(e) + ' ' + (e.tags || []).join(' ') + ' ' + idLabel(e.id)).toLowerCase().includes(q) : e.page === UI.page))
    .slice().reverse();
  if (!list.length) t.append(el('div', { class: 'empty' }, q ? 'No clips match.' : 'No clips on this page yet. Mark In / Out and press Save clip, or use 5 s / 10 s / 20 s.'));
  for (const e of list) {
    const row = el('div', { class: 'tr', style: `grid-template-columns:${cols}` },
      el('span', { class: 'mono id', title: 'Cue on every channel (each gets the next angle)', onclick: () => act({ do: 'cue', id: e.id }) }, idLabel(e.id)),
      el('span', { class: 'mono t' }, tod(e.in_ms)), el('span', { class: 'mono t' }, tod(e.out_ms)), el('span', { class: 'mono t' }, dur(e.out_ms - e.in_ms)),
      cams.map((_, ci) => {
        const has = e.angles.includes(ci);
        return el('span', { class: 'cell' + (has ? '' : ' none'), 'data-id': e.id, 'data-cam': ci,
          title: has ? 'Click: cue this angle on the selected channel · Shift: other channel · Double-click: rename' : 'Not ticked for this clip (click to play it anyway)',
          onclick: async ev => { const ch = ev.shiftKey ? otherCh() : UI.sel; if ((await act({ do: 'cue', id: e.id, ch })) !== null) act({ do: 'angle', ch, cam: ci }); },
          ondblclick: () => { const n = prompt('Clip name', e.name); if (n !== null) act({ do: 'update_clip', id: e.id, name: n }); } }, has ? clipLabel(e) : '·');
      }),
      el('span', { class: 'acts' },
        el('button', { class: 'ib', title: 'Add to the open playlist', onclick: () => act({ do: 'playlist_add', id: e.id, playlist: UI.pl }) }, '+ PL'),
        delBtn(() => act({ do: 'delete_clip', id: e.id }))));
    t.append(row);
  }
}

function delBtn(fn) {
  const b = el('button', { class: 'ib', title: 'Delete (click twice)' }, '×');
  b.onclick = () => {
    if (b.classList.contains('warn')) return fn();
    b.classList.add('warn'); b.textContent = 'Delete?';
    setTimeout(() => { b.classList.remove('warn'); b.textContent = '×'; }, 2500);
  };
  return b;
}

// ---------- playlists ----------
function renderPlaylists() {
  const p = $('#pls');
  p.innerHTML = '';
  if (!S.store.playlists.some(x => x.id === UI.pl)) UI.pl = S.store.playlists[0]?.id ?? 0;
  S.store.playlists.forEach((pl, i) => p.append(el('button', { class: pl.id === UI.pl ? 'on' : '',
    onclick: () => { UI.pl = pl.id; localStorage.setItem('sccr-pl', pl.id); renderStore(); } }, `${i} · ${pl.name}`)));
  p.append(el('button', { title: 'New playlist', onclick: async () => { const r = await act({ do: 'playlist_new', name: `Playlist ${S.store.playlists.length + 1}` }); if (r) { UI.pl = r.id; } } }, '+'));

  const pl = S.store.playlists.find(x => x.id === UI.pl);
  const t = $('#plTbl');
  const cams = S.live.cams;
  const cols = '80px minmax(120px,1fr) 150px 110px 90px 90px 120px 90px 104px';
  t.innerHTML = '';
  t.append(el('div', { class: 'tr h hd', style: `grid-template-columns:${cols}` },
    ['Clip', 'Memo', 'Camera', 'In', 'Duration', 'Speed', 'Transition', 'Ends at', ''].map(h => el('span', {}, h))));
  if (!pl || !pl.items.length) { t.append(el('div', { class: 'empty' }, 'Empty playlist. Use “+ PL” on a clip to add it.')); return; }
  let total = 0;
  pl.items.forEach((it, i) => {
    const e = S.store.events.find(x => x.id === it.event_id);
    if (!e) return;
    const d = (e.out_ms - e.in_ms) / Math.max(0.05, Math.abs(it.speed) / 100);
    total += d;
    const camSel = el('select', { onchange: ev => act({ do: 'playlist_item', playlist: pl.id, index: i, cam: ev.target.value === '' ? null : +ev.target.value }) },
      el('option', { value: '' }, `First angle (${camName(e.angles[0] ?? 0)})`),
      cams.map((c, ci) => el('option', { value: ci, selected: it.cam === ci }, c.name)));
    const spSel = el('select', { onchange: ev => act({ do: 'playlist_item', playlist: pl.id, index: i, speed: +ev.target.value }) },
      [25, 33, 50, 66, 75, 100, 150, 200].concat(it.speed).filter((v, k, a) => a.indexOf(v) === k).sort((a, b) => a - b)
        .map(v => el('option', { value: v, selected: v === it.speed }, `${v}%`)));
    const trSel = el('select', { onchange: ev => act({ do: 'playlist_item', playlist: pl.id, index: i, transition: ev.target.value }) },
      [['cut', 'Cut'], ['mix', 'Mix'], ['stinger', 'SCC stinger']].map(([v, n]) => el('option', { value: v, selected: it.transition === v }, n)));
    t.append(el('div', { class: 'tr', 'data-row': i, 'data-ev': e.id, style: `grid-template-columns:${cols}` },
      el('span', { class: 'tag mono pid', style: 'background:rgba(255,255,255,.12);cursor:pointer', title: `Play from here on channel ${chName(UI.sel)}`,
        onclick: () => act({ do: 'playlist_play', ch: UI.sel, playlist: pl.id, from: i }) }, idLabel(e.id)),
      el('span', { style: 'font-weight:500;white-space:nowrap;overflow:hidden;text-overflow:ellipsis' }, clipLabel(e)),
      camSel, el('span', { class: 'mono t' }, tod(e.in_ms)), el('span', { class: 'mono t' }, dur(e.out_ms - e.in_ms)), spSel, trSel,
      el('span', { class: 'mono t' }, dur(total)),
      el('span', { class: 'acts' },
        el('button', { class: 'ib', title: 'Move up', onclick: () => i > 0 && act({ do: 'playlist_move', playlist: pl.id, from: i, to: i - 1 }) }, '↑'),
        el('button', { class: 'ib', title: 'Move down', onclick: () => i < pl.items.length - 1 && act({ do: 'playlist_move', playlist: pl.id, from: i, to: i + 1 }) }, '↓'),
        el('button', { class: 'ib', title: 'Remove from playlist', onclick: () => act({ do: 'playlist_remove', playlist: pl.id, index: i }) }, '×'))));
  });
}

// ---------- drawer: inputs + settings ----------
const KINDS = [
  ['obs_scene', 'OBS Scene (NDI)'],
  ['device', 'Local device'],
  ['ndi', 'NDI source'],
  ['stream', 'Stream (SRT/UDP)'],
  ['ffmpeg', 'Custom (ffmpeg)'],
  ['test', 'Test pattern'],
];
async function loadSources() {
  try { S.sources = await (await fetch('/api/sources')).json(); } catch { S.sources = null; }
}
function datalist(id, items) {
  return el('datalist', { id }, (items || []).map(v => el('option', { value: v })));
}
async function openDrawer(which, only) {
  UI.onlyInput = only ?? null;
  $('#drawer').hidden = false;
  $('#dTitle').textContent = which === 'inputs' ? (only != null ? `Input ${only + 1} · ${camName(only)}` : 'Inputs') : 'Settings';
  const body = $('#dBody');
  body.innerHTML = '';
  body.append(el('div', { class: 'empty' }, 'Loading…'));
  if (which === 'inputs') { await loadSources(); drawInputs(); } else drawSettings();
}

function sourceValueCell(kind, src) {
  const s = S.sources || {};
  const box = el('span', { style: 'display:flex;gap:6px;min-width:0' });
  const inp = (val, list, ph) => el('input', { class: 'sv', value: val || '', list, placeholder: ph });
  if (kind === 'obs_scene') box.append(inp(src.obs_name, 'dl-obs', s.obs_error ? 'Type the OBS scene name (OBS not linked)' : 'Pick an OBS scene'));
  else if (kind === 'device') {
    box.append(inp(src.name, 'dl-dev', 'Pick a capture device'));
    box.append(el('input', { class: 'so', value: src.options || '', placeholder: 'Options, e.g. -video_size 1920x1080 -framerate 60', style: 'flex:1' }));
  } else if (kind === 'ndi') box.append(inp(src.name, 'dl-ndi', 'Pick an NDI source'));
  else if (kind === 'stream') box.append(inp(src.url, null, 'srt://0.0.0.0:9000?mode=listener'));
  else if (kind === 'ffmpeg') box.append(inp(src.args, null, '-f dshow -i video="Cam Link 4K"'));
  else box.append(el('span', { class: 'sub' }, 'Moving test picture'));
  return box;
}
function readSource(kind, row) {
  const v = row.querySelector('.sv')?.value.trim() || '';
  switch (kind) {
    case 'obs_scene': return { kind, obs_name: v };
    case 'device': return { kind, name: v, options: row.querySelector('.so')?.value.trim() || '' };
    case 'ndi': return { kind, name: v };
    case 'stream': return { kind, url: v };
    case 'ffmpeg': return { kind, args: v };
    default: return { kind: 'test' };
  }
}

function drawInputs() {
  const body = $('#dBody');
  const s = S.sources || {};
  body.innerHTML = '';
  body.append(
    datalist('dl-obs', [...(s.obs_scenes || []), ...(s.obs_inputs || [])]),
    datalist('dl-dev', s.devices), datalist('dl-ndi', s.ndi),
    el('p', { class: 'help' },
      'Pick where each input comes from. Camera feeds plugged into this PC: use Local device (recorded directly at full quality, no NDI). ',
      'OBS Scene (NDI) is for prebuilt OBS scenes: SCC Replay switches on an NDI output for that scene in OBS (DistroAV needed). ',
      'NDI source is for cameras already on the network as NDI.'),
    el('div', { style: 'display:flex;gap:8px;margin-bottom:14px;flex-wrap:wrap' },
      el('button', { class: 'pill sm', onclick: async () => { await act({ do: 'camera_add' }); setTimeout(() => openDrawer('inputs'), 300); } }, '+ Add input'),
      el('button', { class: 'pill sm', onclick: () => openDrawer('inputs') }, 'Refresh lists'),
      el('span', { class: 'sub', style: 'align-self:center' },
        `${(s.devices || []).length} local devices · ${(s.ndi || []).length} NDI sources · ` + (s.obs_error ? `OBS: ${s.obs_error}` : `${(s.obs_scenes || []).length} OBS scenes`) + (s.ndi_error ? ` · NDI: ${s.ndi_error}` : ''))));
  const f = el('div', { class: 'form inputs-f' }, ['#', 'Name', 'Short', 'Team', 'Source', 'Pick / address', 'Offset ms', ''].map(h => el('span', { class: 'h' }, h)));
  if (UI.onlyInput != null) body.append(el('button', { class: 'pill sm', style: 'margin-bottom:12px', onclick: () => openDrawer('inputs') }, 'Show all inputs'));
  S.live.cams.forEach((c, i) => {
    if (UI.onlyInput != null && i !== UI.onlyInput) return;
    const src = c.source;
    let kind = src.kind;
    const row = el('div', { style: 'display:contents' });
    const name = el('input', { value: c.name });
    const short = el('input', { value: c.short, maxlength: 8 });
    const team = el('select', {}, [['', '—'], ['blue', 'Blue'], ['orange', 'Orange']].map(([v, n]) => el('option', { value: v, selected: c.team === v }, n)));
    let valCell = sourceValueCell(kind, src);
    const kindSel = el('select', { onchange: ev => { kind = ev.target.value; const nv = sourceValueCell(kind, {}); valCell.replaceWith(nv); valCell = nv; } },
      KINDS.map(([v, n]) => el('option', { value: v, selected: kind === v }, n)));
    const off = el('input', { type: 'number', value: c.offset_ms, step: 10, title: '+ if this feed arrives late' });
    const save = el('button', { class: 'pill sm', onclick: async () => {
      const cam = { id: c.id, name: name.value.trim() || `Camera ${i + 1}`, short: short.value.trim(), team: team.value, offset_ms: +off.value || 0, source: readSource(kind, valCell) };
      const r = await act({ do: 'camera_set', i, cam });
      if (r) { save.textContent = 'Saved'; setTimeout(() => (save.textContent = 'Save'), 1500); }
    } }, 'Save');
    const rm = delBtn(async () => { await act({ do: 'camera_remove', i }); setTimeout(() => openDrawer('inputs'), 300); });
    rm.title = 'Remove input (footage stays on disk). Click twice.';
    row.append(el('span', { class: 'mono' }, String(i + 1)), name, short, team, kindSel, valCell, off, el('span', { style: 'display:flex;gap:4px' }, save, rm),
      el('span', { class: 'st' + (c.recording ? '' : ' err') }, `${c.desc} — ${c.recording ? 'recording' : c.message || 'not recording'}`));
    f.append(row);
  });
  body.append(f);
}

function drawSettings() {
  const st = S.settings, body = $('#dBody');
  body.innerHTML = '';
  const field = (label, input) => [el('label', {}, label), input];
  const obsUrl = el('input', { value: st.obs.url, placeholder: 'OBS PC IP address, e.g. 10.230.5.125' });
  const obsPw = el('input', { type: 'password', placeholder: st.obs.has_password ? '(saved, leave blank to keep)' : 'obs-websocket password' });
  const obsScene = el('input', { value: st.obs.replay_scene, list: 'dl-scenes' });
  const obsTr = el('input', { value: st.obs.transition, placeholder: 'OBS transition name, blank = current' });
  body.append(
    el('div', { class: 'sec' }, 'OBS link'),
    el('p', { class: 'help' }, 'The OBS PC\'s WebSocket server (OBS: Tools > WebSocket Server Settings). TAKE switches OBS to the replay scene; Back returns to the scene before.'),
    datalist('dl-scenes', S.sources?.obs_scenes),
    el('div', { class: 'form kv' },
      field('Address', obsUrl), field('Password', obsPw), field('Replay scene', obsScene), field('Transition', obsTr),
      el('span'), el('span', {}, el('button', { class: 'pill sm', onclick: () => {
        const b = { do: 'obs_settings', url: obsUrl.value, replay_scene: obsScene.value, transition: obsTr.value };
        if (obsPw.value) b.password = obsPw.value;
        act(b).then(r => { if (r !== null) { msg('OBS settings saved, connecting…'); setTimeout(() => { obsUrl.value = S.settings.obs.url; }, 400); } });
      } }, 'Save OBS settings'), ' ', el('span', { class: 'sub', id: 'obsStatus' }, S.live.obs.status))));
  const res = el('select', {}, ['1920x1080', '1280x720', '2560x1440', '3840x2160'].map(v => el('option', { value: v, selected: v === `${st.width}x${st.height}` }, v)));
  const rate = el('select', {}, [25, 30, 50, 60].map(v => el('option', { value: v, selected: v === st.fps }, `${v} fps`)));
  const enc = el('select', {}, [['auto', 'Auto (NVIDIA HEVC, then H.264, then CPU)'], ['hevc_nvenc', 'NVIDIA HEVC'], ['h264_nvenc', 'NVIDIA H.264'], ['libx264', 'CPU (x264)']].map(([v, n]) => el('option', { value: v, selected: v === st.encoder }, n)));
  const br = el('input', { type: 'number', value: st.bitrate_mbps, min: 2, max: 200 });
  const buf = el('input', { type: 'number', value: st.buffer_minutes, min: 0, title: '0 = keep the whole session' });
  body.append(
    el('div', { class: 'sec' }, 'Recording'),
    el('p', { class: 'help' }, `Encoder in use: ${st.encoder_in_use}. Footage and clips are saved in ${st.data_dir}. Changes here apply after SCC Replay is reopened.`),
    el('div', { class: 'form kv' },
      field('Resolution', res), field('Frame rate', rate), field('Encoder', enc), field('Bitrate per input (Mbps)', br), field('Keep footage (minutes, 0 = all)', buf),
      el('span'), el('span', {}, el('button', { class: 'pill sm', onclick: () => {
        const [w, h] = res.value.split('x').map(Number);
        act({ do: 'settings', width: w, height: h, fps: +rate.value, encoder: enc.value, bitrate_mbps: +br.value, buffer_minutes: +buf.value }).then(r => r !== null && msg('Saved. Reopen SCC Replay to apply.'));
      } }, 'Save recording settings'))),
    el('div', { class: 'sec' }, 'Keys'),
    el('p', { class: 'help' }, 'Space play/pause · I / O mark In/Out · Enter save clip · F5/F6/F7 last 5/10/20 s · ← → frame step (Shift = 1 s) · J reverse · Q/W/E/R 25/50/75/100% · 1-9 angle (Shift = other channel) · Tab switch channel · G live · Home/End go to In/Out · T take · Y back'));
}

// ---------- pop out / full screen ----------
async function popOut(name) {
  const panel = document.getElementById(name);
  if (window.documentPictureInPicture && !panel._popped) {
    try {
      const pip = await documentPictureInPicture.requestWindow({ width: Math.min(1400, screen.availWidth - 40), height: 560 });
      const link = pip.document.createElement('link');
      link.rel = 'stylesheet'; link.href = location.origin + '/app.css';
      pip.document.head.append(link);
      pip.document.title = `SCC Replay · ${name === 'clips' ? 'Clip list' : 'Playlist'}`;
      pip.document.body.className = 'pip';
      const marker = document.createComment('panel');
      panel.before(marker);
      panel._popped = true;
      pip.document.body.append(panel);
      pip.document.addEventListener('keydown', onKey);
      pip.addEventListener('pagehide', () => { marker.replaceWith(panel); panel._popped = false; });
      return;
    } catch (e) { /* fall back to a normal window */ }
  }
  window.open(`/?panel=${name}`, `sccr-${name}`, 'popup,width=1300,height=600');
}
function fullScreen(name) {
  const p = document.getElementById(name);
  if (document.fullscreenElement) document.exitFullscreen(); else p.requestFullscreen?.();
}

// ---------- keys ----------
function onKey(e) {
  const t = e.target;
  if (t && (t.tagName === 'INPUT' || t.tagName === 'SELECT' || t.tagName === 'TEXTAREA' || t.isContentEditable)) return;
  if (!$('#drawer').hidden) { if (e.key === 'Escape') $('#drawer').hidden = true; return; }
  const k = e.key;
  const done = () => e.preventDefault();
  if (k === ' ') { done(); chAct('toggle'); }
  else if (k === 'i' || k === 'I') chAct('mark_in');
  else if (k === 'o' || k === 'O') chAct('mark_out');
  else if (k === 'Enter') { done(); chAct('save_clip', { page: UI.page }); }
  else if (k === 'F5' || k === 'F6' || k === 'F7') { done(); chAct('quick', { secs: { F5: 5, F6: 10, F7: 20 }[k], page: UI.page }); }
  else if (k === 'ArrowLeft' || k === 'ArrowRight') { done(); const dir = k === 'ArrowLeft' ? -1 : 1; e.shiftKey ? chAct('seek', { delta_ms: dir * 1000 }) : chAct('step', { frames: dir }); }
  else if (k === 'j' || k === 'J') chAct('play', { speed: -100 });
  else if ('qwerQWER'.includes(k) && k.length === 1) chAct('speed', { speed: { q: 25, w: 50, e: 75, r: 100 }[k.toLowerCase()] });
  else if (/^[1-9]$/.test(k) || (e.shiftKey && /^Digit[1-9]$/.test(e.code))) {
    const n = +(k.match(/[1-9]/) ? k : e.code.slice(5)) - 1;
    act({ do: 'angle', ch: e.shiftKey ? otherCh() : UI.sel, cam: n });
  }
  else if (k === 'Tab') { done(); selectCh(otherCh()); }
  else if (k === 'g' || k === 'G') chAct('live');
  else if (k === 'Home') chAct('to_in');
  else if (k === 'End') chAct('to_out');
  else if (k === 't' || k === 'T') act({ do: 'take' });
  else if (k === 'y' || k === 'Y') act({ do: 'back' });
}

// ---------- wiring ----------
document.addEventListener('keydown', onKey);
document.addEventListener('click', e => {
  const b = e.target.closest('button');
  if (!b) return;
  if (b.dataset.do) chAct(b.dataset.do);
  else if (b.dataset.act) chAct(b.dataset.act, b.dataset.act === 'save_clip' ? { page: UI.page } : {});
  else if (b.dataset.quick) chAct('quick', { secs: +b.dataset.quick, page: UI.page });
  else if (b.dataset.step) chAct('step', { frames: +b.dataset.step });
  else if (b.dataset.pop) popOut(b.dataset.pop);
  else if (b.dataset.full) fullScreen(b.dataset.full);
  else if (b.dataset.open) openDrawer(b.dataset.open);
});
$('#playBtn').onclick = () => chAct('toggle');
$('#takeBtn').onclick = () => act({ do: 'take' });
$('#backBtn').onclick = () => act({ do: 'back' });
$('#plPlay').onclick = () => act({ do: 'playlist_play', ch: UI.sel, playlist: UI.pl });
$('#plRename').onclick = () => {
  const pl = S.store?.playlists.find(p => p.id === UI.pl);
  const n = pl && prompt('Playlist name', pl.name);
  if (n) act({ do: 'playlist_rename', playlist: UI.pl, name: n });
};
$('#search').oninput = e => { UI.search = e.target.value.trim(); renderStore(); };
$('#dClose').onclick = () => ($('#drawer').hidden = true);
$('#drawer').onclick = e => { if (e.target.id === 'drawer') $('#drawer').hidden = true; };

const solo = new URLSearchParams(location.search).get('panel');
if (solo === 'clips' || solo === 'playlist') {
  document.body.classList.add('solo');
  document.getElementById(solo).classList.add('solo-keep');
  document.title = `SCC Replay · ${solo === 'clips' ? 'Clip list' : 'Playlist'}`;
}
connect();
if (!solo) connectVideo();
setInterval(() => { if (S.live) $('#clock').textContent = tod(now()); }, 1000 / 30);
