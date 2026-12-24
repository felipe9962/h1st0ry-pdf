'use strict';
// The page of the viewer. The server draws and reads the document; what is here decides what is
// needed, when, and where it goes.
//
// Lengths called css are CSS pixels, px are pixels of the screen and pt are points of the page as
// it is viewed before the person turns it. `box` is a page before that turn, `rect` after it.
(() => {

const TILE = 512; // The same as in book.rs.
const POINT = 96 / 72; // css of a point at 100 %.
const MIN_ZOOM = 0.08;
const MAX_ZOOM = 32;
const MAX_SIDE = 1 << 18; // px of the longest side of a page at most.
const GAP = 14;
const MARGIN = 16;
const TALL = 8e6; // css of the tallest element that every browser lays out well.
const FLIGHTS = 4; // Images asked for at once: a browser opens six connections, and text and search need theirs.
const DEEP = 4096; // Pages with more px than this on a side keep a coarse image underneath.
const COARSE = 1024;
const TEXT_UNIT = 4; // css per pt in which the text is laid out, so that no minimum font size gets in the way.
const MAX_HITS = 20000;

const $ = id => document.getElementById(id);
const vista = $('vista');
const hoja = $('hoja');
const clamp = (v, a, b) => Math.min(Math.max(v, a), b);
const make = (tag, name, parent) => {
  const el = document.createElement(tag);
  if (name) el.className = name;
  if (parent) parent.append(el);
  return el;
};
const icon = name => {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  const use = document.createElementNS('http://www.w3.org/2000/svg', 'use');
  use.setAttribute('href', '#' + name);
  svg.append(use);
  return svg;
};
const later = (f, ms) => {
  let timer = 0;
  return (...args) => {
    clearTimeout(timer);
    timer = setTimeout(f, ms, ...args);
  };
};

// Talking to the server --------------------------------------------------------------------------

const tab = [...crypto.getRandomValues(new Uint8Array(12))].map(b => b.toString(16).padStart(2, '0')).join('');
let lost = false;

class Refusal extends Error {
  constructor(status, text) {
    super(text);
    this.status = status;
  }
}

async function ask(what, params = {}, options = {}) {
  const url = what + '?' + new URLSearchParams(params);
  for (let attempt = 0; ; attempt++) {
    let answer;
    try {
      if (lost) throw new Refusal(0, 'cerrado');
      answer = await fetch(url, options);
    } catch (e) {
      if (e.name === 'AbortError' || e instanceof Refusal) throw e;
      if (attempt === 0) {
        await new Promise(done => setTimeout(done, 250));
        continue;
      }
      lost = true;
      note('El visor se ha cerrado. Ábrelo de nuevo con «h1st0ry ver».', 0);
      throw new Refusal(0, 'cerrado');
    }
    if (!answer.ok) throw new Refusal(answer.status, await answer.text());
    return answer;
  }
}

/// Keeps a connection open, by which the server knows that the browser is still there. One of the
/// tabs does it for all: a browser allows six to the same place, and drawings need them.
function holdLine() {
  if (!navigator.locks) return;
  navigator.locks.request('linea ' + location.pathname, () => new Promise(done => {
    const line = new EventSource('linea');
    const end = () => {
      line.close();
      done();
    };
    line.onerror = () => {
      end();
      if (!leaving) ask('documento', { pestana: tab }).then(holdLine, quiet);
    };
    addEventListener('pagehide', end, { once: true });
  }));
}
let leaving = false;

const quiet = e => {
  if (e.name !== 'AbortError' && !(e instanceof Refusal)) console.error(e);
};

const note = (() => {
  const hide = later(() => { $('aviso').hidden = true; }, 4000);
  return (text, ms = 4000) => {
    if (lost && ms) return;
    $('aviso').textContent = text;
    $('aviso').hidden = false;
    if (ms) hide();
  };
})();

// Geometry ---------------------------------------------------------------------------------------

const doc = { name: '', n: 0, w: new Float64Array(0), h: new Float64Array(0), labels: null, outline: false, facts: [] };
const view = {
  zoom: 1,
  fit: 'auto', // auto, ancho, pagina, or nothing for a fixed scale.
  turn: 0, // Quarter turns, clockwise.
  dpr: 1,
  vw: 0, vh: 0, // css of the window onto the pages.
  tops: new Float64Array(1), // css from the top of the first page's margin; one more than pages.
  total: 0,
  middle: 0, // css where pages are centred.
  base: 0, // What scrollTop falls short by in documents taller than TALL.
  page: -1, // The one the person is looking at.
};

const snap = v => Math.round(v * view.dpr) / view.dpr;

function box(i) {
  const w = doc.w[i], h = doc.h[i];
  const side = clamp(Math.round(Math.max(w, h) * POINT * view.zoom * view.dpr), 1, MAX_SIDE);
  // The same rounding as the server's.
  const pw = w >= h ? side : Math.max(1, Math.floor(side * w / h + 0.5));
  const ph = w >= h ? Math.max(1, Math.floor(side * h / w + 0.5)) : side;
  return { side, pw, ph, w: pw / view.dpr, h: ph / view.dpr };
}

function rect(i) {
  const b = box(i);
  const [w, h] = view.turn & 1 ? [b.h, b.w] : [b.w, b.h];
  return { x: snap(Math.max(MARGIN, view.middle - w / 2)), y: view.tops[i], w, h };
}

function layout() {
  view.dpr = window.devicePixelRatio || 1;
  view.vw = vista.clientWidth;
  view.vh = vista.clientHeight;
  let y = snap(MARGIN);
  let wide = 0;
  let w = 0, h = 0;
  for (let i = 0; i < doc.n; i++) {
    if (i === 0 || doc.w[i] !== doc.w[i - 1] || doc.h[i] !== doc.h[i - 1]) {
      const b = box(i);
      [w, h] = view.turn & 1 ? [b.h, b.w] : [b.w, b.h];
      wide = Math.max(wide, w);
    }
    view.tops[i] = y;
    y = snap(y + h + GAP);
  }
  view.tops[doc.n] = y;
  view.total = Math.max(y - GAP + MARGIN, view.vh);
  const width = Math.max(view.vw, Math.ceil(wide) + 2 * MARGIN);
  view.middle = width / 2;
  hoja.style.width = width + 'px';
  hoja.style.height = Math.min(view.total, TALL) + 'px';
}

/// The last page that starts at or above y.
function pageAt(y) {
  let a = 0, b = doc.n - 1;
  while (a < b) {
    const m = (a + b + 1) >> 1;
    if (view.tops[m] <= y) a = m;
    else b = m - 1;
  }
  return a;
}

// Beyond TALL the scroll bar covers the document in proportion, and `base` makes up the difference
// so that small moves are still exact.
const top = () => vista.scrollTop + view.base;
let lastScroll = 0;

function setTop(y) {
  y = clamp(y, 0, Math.max(0, view.total - view.vh));
  if (view.total <= TALL) {
    view.base = 0;
    vista.scrollTop = y;
  } else {
    vista.scrollTop = y / (view.total - view.vh) * (TALL - view.vh);
    view.base = y - vista.scrollTop;
  }
  lastScroll = vista.scrollTop;
}

function onScroll() {
  const now = vista.scrollTop;
  if (view.total > TALL) {
    const y = now + view.base;
    const far = Math.abs(now - lastScroll) > 4 * view.vh;
    const edge = now < view.vh && y > view.vh || now > TALL - 2 * view.vh && y < view.total - 2 * view.vh;
    if (far) setTop(now / (TALL - view.vh) * (view.total - view.vh));
    else if (edge || y < 0 || y > view.total - view.vh) setTop(y);
  }
  lastScroll = vista.scrollTop;
  refresh();
}

/// The place of the document at a point of the window, to come back to when everything has moved.
function anchor(cx = view.vw / 2, cy = view.vh / 3) {
  const y = top() + cy;
  const i = pageAt(y);
  const r = rect(i);
  return { i, fx: (vista.scrollLeft + cx - r.x) / r.w, fy: (y - r.y) / r.h, cx, cy };
}

function restore(a) {
  const r = rect(Math.min(a.i, doc.n - 1));
  setTop(r.y + a.fy * r.h - a.cy);
  vista.scrollLeft = r.x + a.fx * r.w - a.cx;
}

/// A point of a page in pt as css from the corner of its rect.
function turned(i, x, y) {
  const b = box(i);
  x *= b.w / doc.w[i];
  y *= b.h / doc.h[i];
  return [[x, y], [b.h - y, x], [b.w - x, b.h - y], [y, b.w - x]][view.turn];
}

// Pages ------------------------------------------------------------------------------------------

/// The image of a page at one scale, in tiles.
class Layer {
  constructor(page, b) {
    Object.assign(this, { page, side: b.side, pw: b.pw, ph: b.ph, w: b.w, h: b.h, dpr: view.dpr, tiles: new Map() });
    this.el = make('div');
  }

  fit(b) {
    const same = b.side === this.side && view.dpr === this.dpr;
    this.el.style.transform = same ? '' : `scale(${b.w / this.w}, ${b.h / this.h})`;
  }

  /// The tiles that touch the css rectangle [x0, y0, x1, y1] of the page as it is now.
  within([x0, y0, x1, y1], b) {
    const kx = this.pw / b.w / TILE, ky = this.ph / b.h / TILE;
    const cols = Math.ceil(this.pw / TILE), rows = Math.ceil(this.ph / TILE);
    const out = [];
    for (let y = Math.max(0, Math.floor(y0 * ky)); y < Math.min(rows, y1 * ky); y++)
      for (let x = Math.max(0, Math.floor(x0 * kx)); x < Math.min(cols, x1 * kx); x++)
        out.push([x, y, Math.hypot((x + 0.5) / kx - (x0 + x1) / 2, (y + 0.5) / ky - (y0 + y1) / 2)]);
    return out;
  }

  put(x, y, img) {
    const s = img.style;
    s.left = x * TILE / this.dpr + 'px';
    s.top = y * TILE / this.dpr + 'px';
    s.width = img.naturalWidth / this.dpr + 'px';
    s.height = img.naturalHeight / this.dpr + 'px';
    this.tiles.set(x + ',' + y, img);
    this.el.append(img);
  }

  /// Lets go of what has moved well out of sight.
  trim(area, b) {
    if (this.tiles.size < 24) return;
    const keep = new Set(this.within(area, b).map(t => t[0] + ',' + t[1]));
    for (const [key, img] of this.tiles) {
      if (!keep.has(key)) {
        img.remove();
        this.tiles.delete(key);
      }
    }
  }
}

const pages = new Map(); // The ones with an element.

class Page {
  constructor(i) {
    this.i = i;
    this.el = make('div', 'pagina espera');
    this.el.setAttribute('role', 'region');
    this.el.setAttribute('aria-label', 'Página ' + label(i));
    this.inner = make('div', 'giro', this.el);
    this.images = make('div', 'losas', this.inner);
    this.images.setAttribute('aria-hidden', 'true');
    this.marks = make('div', 'marcas', this.inner);
    this.text = make('div', 'texto', this.inner);
    this.links = make('div', 'enlaces', this.inner);
    this.layers = []; // The last one is the one being filled; those before cover for it meanwhile.
    this.coarse = null;
    this.lines = null;
    this.error = null;
    let after = null;
    for (const p of pages.values()) if (p.i > i && (!after || p.i < after.i)) after = p;
    // Selections follow the order of the elements.
    hoja.insertBefore(this.el, after && after.el);
    pages.set(i, this);
    this.place();
    this.mark();
  }

  place() {
    const r = rect(this.i);
    const b = this.box = box(this.i);
    Object.assign(this.el.style, { left: r.x + 'px', top: r.y - view.base + 'px', width: r.w + 'px', height: r.h + 'px' });
    Object.assign(this.inner.style, {
      width: b.w + 'px',
      height: b.h + 'px',
      transform: ['', `translate(${b.h}px, 0) rotate(90deg)`, `translate(${b.w}px, ${b.h}px) rotate(180deg)`, `translate(0, ${b.w}px) rotate(270deg)`][view.turn],
    });
    const kx = b.w / doc.w[this.i], ky = b.h / doc.h[this.i];
    this.marks.style.transform = this.links.style.transform = `scale(${kx}, ${ky})`;
    this.text.style.transform = `scale(${kx / TEXT_UNIT}, ${ky / TEXT_UNIT})`;
    for (const l of this.layers) l.fit(b);
    if (this.coarse) this.coarse.fit(b);
  }

  /// Makes room for the image at the present scale, if there is none.
  sharpen() {
    const b = this.box;
    const now = this.layers.at(-1);
    if (now && now.side === b.side && now.dpr === view.dpr) return;
    if (now && !now.tiles.size) {
      now.el.remove();
      this.layers.pop();
    }
    while (this.layers.length > 2) this.layers.shift().el.remove();
    if (b.side > DEEP && !this.coarse) {
      const k = COARSE / b.side;
      const pw = Math.max(1, Math.floor(b.pw * k + 0.5)), ph = Math.max(1, Math.floor(b.ph * k + 0.5));
      this.coarse = new Layer(this, { side: COARSE, pw, ph, w: pw / view.dpr, h: ph / view.dpr });
      this.coarse.fit({ ...b, side: 0 });
      this.images.prepend(this.coarse.el);
    }
    const next = new Layer(this, b);
    this.layers.push(next);
    this.images.append(next.el);
  }

  /// The part of the page in the window with some more around it, before the turn.
  area(more) {
    const r = rect(this.i);
    const y = r.y - top(), x = r.x - vista.scrollLeft;
    const x0 = Math.max(0, -x - more), y0 = Math.max(0, -y - more);
    const x1 = Math.min(r.w, view.vw - x + more), y1 = Math.min(r.h, view.vh - y + more);
    if (x1 <= x0 || y1 <= y0) return null;
    const { w, h } = this.box;
    return [[x0, y0, x1, y1], [y0, h - x1, y1, h - x0], [w - x1, h - y1, w - x0, h - y0], [w - y1, x0, w - y0, x1]][view.turn];
  }

  /// Adds the tiles it lacks to a list of jobs.
  wants(jobs) {
    if (this.error !== null) return;
    const seen = this.area(0);
    const near = this.area(view.vh * 0.75);
    if (!near) return;
    this.sharpen();
    const now = this.layers.at(-1);
    const add = (layer, area, rush) => {
      for (const [x, y, far] of layer.within(area, this.box))
        if (!layer.tiles.has(x + ',' + y)) jobs.push(new TileJob(layer, x, y, rush, far));
    };
    if (seen) {
      if (this.coarse) add(this.coarse, [0, 0, this.box.w, this.box.h], -1);
      add(now, seen, 0);
    }
    add(now, near, 1);
    const wide = this.area(view.vh * 2) || near;
    now.trim(wide, this.box);
  }

  /// Takes the older images away once the new one covers what can be seen.
  settle() {
    const now = this.layers.at(-1);
    if (!now) return;
    if (this.el.classList.contains('espera') && [this.coarse, ...this.layers].some(l => l && l.tiles.size)) this.el.classList.remove('espera');
    if (this.layers.length < 2) return;
    const seen = this.area(0);
    if (seen && now.within(seen, this.box).some(([x, y]) => !now.tiles.has(x + ',' + y))) return;
    for (const l of this.layers.splice(0, this.layers.length - 1)) l.el.remove();
  }

  fail(why) {
    // The other tiles that were on their way fail too.
    if (this.error !== null) return;
    this.error = why;
    this.el.classList.remove('espera');
    if (this.layers.some(l => l.tiles.size)) return;
    const box = make('div', 'fallo', this.el);
    make('p', '', box).textContent = `No se ha podido dibujar la página ${label(this.i)}.`;
    make('small', '', box).textContent = why;
    const again = make('button', '', box);
    again.type = 'button';
    again.textContent = 'Reintentar';
    again.onclick = () => {
      box.remove();
      this.error = null;
      this.el.classList.add('espera');
      plan();
    };
  }

  /// Draws the matches of the search that are on this page.
  mark() {
    this.marks.replaceChildren();
    for (const hit of search.byPage.get(this.i) || []) {
      for (let k = 0; k < hit.boxes.length; k += 5) {
        const [a, u0, v0, u1, v1] = hit.boxes.slice(k, k + 5);
        const el = make('i', hit === search.now ? 'esta' : '', this.marks);
        el.style.transform = (a ? `rotate(${a}deg) ` : '') + `translate(${u0}px, ${v0}px)`;
        el.style.width = u1 - u0 + 'px';
        el.style.height = v1 - v0 + 'px';
      }
    }
  }

  remove() {
    this.el.remove();
    pages.delete(this.i);
  }
}

// What is drawn ----------------------------------------------------------------------------------

/// Brings the elements up to date with the scroll position and the scale.
function refresh(moved = false) {
  if (!doc.n) return;
  const y = top();
  const first = pageAt(y - view.vh), last = pageAt(y + 2 * view.vh);
  const range = selection();
  for (const p of [...pages.values()]) {
    // The text of a selection has to stay for it to be copied.
    if ((p.i < first || p.i > last) && !(range && range.intersectsNode(p.el))) p.remove();
  }
  for (let i = first; i <= last; i++) if (!pages.has(i)) new Page(i);
  if (moved || refresh.base !== view.base) for (const p of pages.values()) p.place();
  refresh.base = view.base;

  // The page of the person: the first with at least half of it in sight, or whatever fills the middle.
  let now = pageAt(y + view.vh / 2);
  for (let i = pageAt(y); i < now; i++) {
    const h = view.tops[i + 1] - view.tops[i] - GAP;
    if (Math.min(view.tops[i] + h, y + view.vh) - Math.max(view.tops[i], y) >= h / 2) {
      now = i;
      break;
    }
  }
  if (now !== view.page) {
    view.page = now;
    showPage();
  }
  if (!moved) plan();
  fetchText();
  remember();
}

function showPage() {
  if (document.activeElement !== $('numero')) $('numero').value = label(view.page);
  $('total').textContent = doc.labels ? `(${view.page + 1} de ${doc.n})` : `de ${doc.n}`;
  $('b-antes').disabled = view.page <= 0;
  $('b-despues').disabled = view.page >= doc.n - 1;
  thumbs.current();
}

const label = i => doc.labels ? doc.labels[i] : String(i + 1);

// The queue of images. Everything is looked at again on each change: what is no longer wanted is
// called off, what is closest to the eye goes first.

let queue = [];
const flights = new Map();

class TileJob {
  constructor(layer, x, y, rush, far) {
    const page = layer.page;
    Object.assign(this, { layer, page, x, y, rush, far, key: `${page.i}/${layer.side}/${x},${y}` });
    this.params = { p: page.i, lado: layer.side, x, y, prisa: Math.max(0, rush) };
  }
  // Until the first tile of an image arrives the rest wait for the same drawing: two are enough,
  // and leave connections for other pages.
  crowded() {
    if (this.layer.tiles.size) return false;
    let n = 0;
    for (const f of flights.values()) if (f.job.layer === this.layer) n++;
    return n >= 2;
  }
  needed() { return !this.layer.tiles.has(this.x + ',' + this.y) && this.page.error === null; }
  done(img, partial) {
    this.layer.put(this.x, this.y, img);
    this.page.el.classList.toggle('incompleta', partial);
    this.page.settle();
  }
  fail(why) { this.page.fail(why); }
}

function plan() {
  if (!doc.n || lost) return;
  const jobs = [];
  for (const p of pages.values()) p.wants(jobs);
  thumbs.wants(jobs);
  jobs.sort((a, b) => a.rush - b.rush || a.far - b.far);
  const seen = new Set();
  queue = jobs.filter(j => !seen.has(j.key) && seen.add(j.key));
  for (const [key, f] of flights) if (!seen.has(key)) f.stop.abort();
  for (const p of pages.values()) p.settle();
  pump();
}

function pump() {
  for (let k = 0; k < queue.length && flights.size < FLIGHTS; k++) {
    const job = queue[k];
    if (flights.has(job.key) || !job.needed()) queue.splice(k--, 1);
    else if (!job.crowded()) {
      queue.splice(k--, 1);
      fly(job);
    }
  }
}

async function fly(job) {
  const stop = new AbortController();
  flights.set(job.key, { job, stop });
  try {
    const answer = await ask('losa', job.params, { signal: stop.signal });
    const partial = answer.headers.has('X-Incompleta');
    const url = URL.createObjectURL(await answer.blob());
    const img = new Image();
    img.alt = '';
    img.src = url;
    // Decoded before it goes in, or it would show up blank for a moment.
    await img.decode().finally(() => URL.revokeObjectURL(url));
    if (!stop.signal.aborted && job.needed()) job.done(img, partial);
  } catch (e) {
    if (e instanceof Refusal && e.status) job.fail(e.message);
    else quiet(e);
  } finally {
    flights.delete(job.key);
    pump();
  }
}

// Zoom and turn ----------------------------------------------------------------------------------

const planSoon = later(plan, 90);

function fitted(fit) {
  const i = Math.max(0, view.page);
  const [w, h] = view.turn & 1 ? [doc.h[i], doc.w[i]] : [doc.w[i], doc.h[i]];
  const wide = (vista.clientWidth - 2 * MARGIN) / (w * POINT);
  if (fit === 'pagina') return Math.min(wide, (vista.clientHeight - 2 * MARGIN) / (h * POINT));
  return fit === 'auto' ? Math.min(wide, 1.25) : wide;
}

/// What a fit depends on: with the same room the zoom stays, though another page be in view by now.
const room = () => vista.clientWidth + (view.fit === 'pagina' ? 'x' + vista.clientHeight : '');

/// Fits the page in view again if there is more room or less than there was.
function refit(before) {
  if (view.fit && room() !== before) view.zoom = clamp(fitted(view.fit), MIN_ZOOM, MAX_ZOOM);
  view.room = room();
}

function setZoom(zoom, fit = '', at = anchor()) {
  zoom = clamp(zoom, MIN_ZOOM, MAX_ZOOM);
  view.fit = fit;
  view.room = room();
  if (zoom !== view.zoom) {
    view.zoom = zoom;
    layout();
    restore(at);
    refresh(true);
    planSoon();
  }
  showZoom();
}

const setFit = fit => setZoom(fitted(fit), fit);

function showZoom() {
  const other = $('escala-otra');
  other.textContent = Math.round(view.zoom * 100) + ' %';
  other.value = 'x';
  const list = $('escala');
  list.value = view.fit === 'ancho' || view.fit === 'pagina' ? view.fit : String(view.zoom);
  if (list.selectedIndex < 0) list.value = 'x';
  $('b-ancho').setAttribute('aria-pressed', view.fit === 'ancho');
  $('b-entera').setAttribute('aria-pressed', view.fit === 'pagina');
}

/// The next round scale up or down.
function step(up) {
  const stops = [0.08, 0.12, 0.17, 0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4, 5, 6, 8, 11, 16, 23, 32];
  const next = up ? stops.find(s => s > view.zoom * 1.01) : stops.findLast(s => s < view.zoom * 0.99);
  if (next) setZoom(next);
}

function turn() {
  const a = anchor(view.vw / 2, view.vh / 2);
  view.turn = (view.turn + 1) % 4;
  [a.fx, a.fy] = [1 - a.fy, a.fx];
  if (view.fit) view.zoom = clamp(fitted(view.fit), MIN_ZOOM, MAX_ZOOM);
  layout();
  restore(a);
  refresh(true);
  thumbs.layout();
  plan();
  showZoom();
}

const local = e => {
  const r = vista.getBoundingClientRect();
  return [clamp(e.clientX - r.left, 0, view.vw), clamp(e.clientY - r.top, 0, view.vh)];
};

// Wheels send many small steps: they are gathered and applied once per frame.
let pinch = null;
vista.addEventListener('wheel', e => {
  if (!e.ctrlKey && !e.metaKey) return;
  e.preventDefault();
  const delta = clamp(e.deltaY * (e.deltaMode ? 16 : 1), -20, 20);
  if (pinch) {
    pinch.factor *= Math.exp(-delta / 100);
    return;
  }
  pinch = { factor: Math.exp(-delta / 100), at: local(e) };
  requestAnimationFrame(() => {
    const { factor, at } = pinch;
    pinch = null;
    setZoom(view.zoom * factor, '', anchor(...at));
  });
}, { passive: false });

// Two fingers on a screen, and the trackpad in Safari, which has events of its own.
let fingers = null;
const spread = t => [Math.hypot(t[0].clientX - t[1].clientX, t[0].clientY - t[1].clientY),
  local({ clientX: (t[0].clientX + t[1].clientX) / 2, clientY: (t[0].clientY + t[1].clientY) / 2 })];
vista.addEventListener('touchstart', e => {
  if (e.touches.length !== 2) return;
  const [size, at] = spread(e.touches);
  fingers = { size, zoom: view.zoom, at: anchor(...at) };
}, { passive: true });
vista.addEventListener('touchmove', e => {
  if (!fingers || e.touches.length !== 2) return;
  e.preventDefault();
  const [size, [cx, cy]] = spread(e.touches);
  setZoom(fingers.zoom * size / Math.max(1, fingers.size), '', { ...fingers.at, cx, cy });
}, { passive: false });
vista.addEventListener('touchend', () => { fingers = null; }, { passive: true });
vista.addEventListener('gesturestart', e => {
  e.preventDefault();
  fingers = { zoom: view.zoom, at: anchor(...local(e)) };
});
vista.addEventListener('gesturechange', e => {
  e.preventDefault();
  if (fingers) setZoom(fingers.zoom * e.scale, '', fingers.at);
});
vista.addEventListener('gestureend', () => { fingers = null; });

new ResizeObserver(() => {
  if (!doc.n) return;
  const a = anchor();
  refit(view.room);
  layout();
  restore({ ...a, cx: view.vw / 2, cy: view.vh / 3 });
  refresh(true);
  planSoon();
  showZoom();
  thumbs.mount();
}).observe(vista);

(function watchDensity() {
  matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`).addEventListener('change', () => {
    const a = anchor();
    layout();
    restore(a);
    refresh(true);
    thumbs.layout();
    plan();
    watchDensity();
  }, { once: true });
})();

// Going places -----------------------------------------------------------------------------------

/// Shows a page, or the point x, y of it in pt, near the top of the window.
function goTo(i, x = null, y = null) {
  i = clamp(i, 0, doc.n - 1);
  const r = rect(i);
  if (x === null && y === null) {
    setTop(r.y - (r.h + 2 * MARGIN <= view.vh ? (view.vh - r.h) / 2 : MARGIN / 2));
  } else {
    const [dx, dy] = turned(i, x || 0, y || 0);
    setTop(r.y + dy - MARGIN);
    if (r.w > view.vw) vista.scrollLeft = r.x + dx - MARGIN;
  }
  refresh();
}

/// The same, leaving a way back in the history of the browser.
function jump(...to) {
  remember.now();
  history.pushState(null, '');
  goTo(...to);
  remember.now();
}

const remember = later(() => remember.now(), 400);
remember.now = () => {
  if (!doc.n) return;
  const panel = $('lateral').hidden ? '' : $('indice').hidden ? 'miniaturas' : 'indice';
  history.replaceState({ at: anchor(0, 0), zoom: view.zoom, fit: view.fit, room: room(), turn: view.turn, panel }, '');
};
history.scrollRestoration = 'manual';
addEventListener('popstate', e => {
  if (e.state && e.state.at && doc.n) {
    restore(e.state.at);
    refresh();
  }
});

function scrollBy(dx, dy) {
  if (dx) vista.scrollLeft += dx;
  if (dy) vista.scrollTop += dy;
}

// Text, links and selection ----------------------------------------------------------------------

const layers = new Map(); // What the server said about each page, the most recent last.
let reading = null;

const fetchText = later(async () => {
  if (reading || !doc.n || lost) return;
  const y = top();
  const near = [...pages.values()].filter(p => !p.lines);
  const far = p => Math.max(0, view.tops[p.i] - (y + view.vh), y - view.tops[p.i + 1]);
  near.sort((a, b) => far(a) - far(b));
  const page = near[0];
  if (!page) return;
  try {
    reading = layer(page.i, far(page) ? 1 : 0);
    const data = await reading;
    if (pages.get(page.i) === page) fill(page, data);
  } catch (e) {
    quiet(e);
    page.lines = [];
  }
  reading = null;
  fetchText();
}, 30);

async function layer(i, rush) {
  let data = layers.get(i);
  layers.delete(i);
  if (!data) data = await (await ask('pagina', { p: i, prisa: rush })).json();
  layers.set(i, data);
  if (layers.size > 200) layers.delete(layers.keys().next().value);
  return data;
}

const RIGHT_TO_LEFT = /[\u0590-\u08ff\ufb1d-\ufdff\ufe70-\ufeff]/;
const EM = 100;
const ruler = document.createElement('canvas').getContext('2d');
ruler.font = EM + 'px sans-serif';
if ('fontKerning' in ruler) ruler.fontKerning = 'none';
const widths = new Map();

/// Width of a text in ems of the font of the text layer.
function measure(text) {
  let w = widths.get(text);
  if (w === undefined) {
    if (widths.size > 50000) widths.clear();
    w = ruler.measureText(text).width / EM;
    widths.set(text, w);
  }
  return w;
}

/// Puts the words of a page over their image, each stretched to the width it has there.
function fill(page, data) {
  const U = TEXT_UNIT;
  page.lines = [];
  const all = document.createDocumentFragment();
  for (const [angle, top, height, apart, flat] of data.lineas) {
    const words = [];
    for (let k = 0; k < flat.length; k += 3) words.push({ text: flat[k], u0: flat[k + 1], u1: flat[k + 2] });
    if (!words.length || !(height > 0)) continue;
    const rtl = words.some(w => RIGHT_TO_LEFT.test(w.text));
    const u0 = Math.min(...words.map(w => w.u0)), u1 = Math.max(...words.map(w => w.u1));
    const size = height * 0.8;
    const el = make('div', 'linea', all);
    const line = { page, n: page.lines.length, el, angle, top, bottom: top + height, u0, u1, apart, rtl, parts: [], size };
    const s = el.style;
    s.transform = (angle ? `rotate(${angle}deg) ` : '') + `translate(${u0 * U}px, ${top * U}px)`;
    s.height = s.lineHeight = height * U + 'px';
    s.fontSize = size * U + 'px';
    if (rtl) el.dir = 'rtl';
    const put = (text, from, width) => {
      const span = make('span', text === ' ' ? 'hueco' : '', el);
      span.textContent = text;
      const n = [...text].length, own = measure(text) * size;
      const part = { node: span.firstChild, text, from, width, extra: 0, stretch: 1, blank: text === ' ', rtl: RIGHT_TO_LEFT.test(text) };
      if (rtl) {
        // Joined letters take no spacing between them, and each word has its place already.
        part.stretch = own > 0 ? width / own : 1;
        span.style.transform = `translate(${(from - u0) * U}px, 0) scaleX(${part.stretch})`;
      } else {
        part.extra = (width - own) / n;
        span.style.letterSpacing = part.extra * U + 'px';
      }
      line.parts.push(part);
    };
    words.forEach((w, k) => {
      const next = words[k + 1];
      put(w.text, w.u0, w.u1 - w.u0);
      if (!next) return;
      // Where two words run in opposite directions there is nothing between them to select.
      if (rtl) put(' ', next.u1, Math.max(0, w.u0 - next.u1));
      else put(' ', w.u1, next.u0 - w.u1);
    });
    page.lines.push(line);
  }
  page.text.replaceChildren(all);

  page.links.replaceChildren();
  for (const [x, y, w, h, [to, tx, ty], uri] of data.enlaces) {
    const a = document.createElement('a');
    if (uri && /^(https?:\/\/|mailto:)/i.test(uri)) {
      a.href = uri;
      a.target = '_blank';
      a.rel = 'noopener noreferrer';
      a.title = uri;
    } else if (to !== null) {
      a.href = '#';
      a.title = 'Ir a la página ' + label(to);
      a.onclick = e => {
        e.preventDefault();
        jump(to, tx, ty);
      };
    } else continue;
    a.setAttribute('aria-label', a.title);
    Object.assign(a.style, { left: x + 'px', top: y + 'px', width: w + 'px', height: h + 'px' });
    page.links.append(a);
  }
}

/// The selection in the document, if there is one.
function selection() {
  const s = getSelection();
  return s.rangeCount && !s.isCollapsed && hoja.contains(s.anchorNode) ? s.getRangeAt(0) : null;
}

/// The place in the text closest to a point of the window. Browsers only know about points right
/// over a letter, and jump to the end of the page from anywhere else.
function caretAt(clientX, clientY) {
  const [cx, cy] = local({ clientX, clientY });
  let page = null, miss = Infinity;
  for (const p of pages.values()) {
    if (!p.lines || !p.lines.length) continue;
    const y = view.tops[p.i] - top();
    const d = Math.max(0, y - cy, cy - (view.tops[p.i + 1] - GAP - top()));
    if (d < miss) [page, miss] = [p, d];
  }
  if (!page) return null;
  const r = rect(page.i), b = page.box;
  const x = cx + vista.scrollLeft - r.x, y = cy + top() - r.y;
  const [px, py] = [[x, y], [y, b.h - x], [b.w - x, b.h - y], [b.w - y, x]][view.turn];
  const kx = doc.w[page.i] / b.w, ky = doc.h[page.i] / b.h;
  let line = null, u = 0;
  miss = Infinity;
  for (const l of page.lines) {
    const a = l.angle * Math.PI / 180;
    const lu = px * kx * Math.cos(a) + py * ky * Math.sin(a);
    const lv = py * ky * Math.cos(a) - px * kx * Math.sin(a);
    // Beside a line beats above or below another one.
    const d = Math.max(0, l.u0 - lu, lu - l.u1) + 30 * Math.max(0, l.top - lv, lv - l.bottom);
    if (d < miss) [line, u, miss] = [l, lu, d];
  }
  let k = 0;
  miss = Infinity;
  line.parts.forEach((p, n) => {
    const d = Math.max(0, p.from - u, u - p.from - p.width);
    if (d < miss) [k, miss] = [n, d];
  });
  const part = line.parts[k];
  // Halfway through a letter is where the place moves on to the next one.
  const inside = part.rtl || (part.blank && line.rtl) ? part.from + part.width - u : u - part.from;
  let offset = 0, before = 0;
  for (const c of part.text) {
    const after = measure(part.text.slice(0, offset + c.length)) * line.size * part.stretch + part.extra * [...part.text.slice(0, offset + c.length)].length;
    if (inside < (before + after) / 2) break;
    before = after;
    offset += c.length;
  }
  return { page: page.i, line, k, node: part.node, offset };
}

const order = (a, b) => a.page - b.page || a.line.n - b.line.n || a.k - b.k || a.offset - b.offset;

/// The word or, from three clicks on, the line around a place.
function around(at, clicks) {
  const { line, page } = at;
  if (clicks < 2) return [at, at];
  const last = line.parts.length - 1;
  const [a, b] = clicks > 2 ? [0, last] : [at.k, at.k];
  const place = (k, end) => ({ page, line, k, node: line.parts[k].node, offset: end ? line.parts[k].text.length : 0 });
  return [place(a, false), place(b, true)];
}

let drag = null;
let everything = false; // Ctrl+A: more than what has an element.

function select(from, to) {
  getSelection().setBaseAndExtent(from.node, from.offset, to.node, to.offset);
}

vista.addEventListener('mousedown', e => {
  if (e.button !== 0 || e.ctrlKey || e.metaKey || e.target === vista || e.target.closest('a, button')) return;
  e.preventDefault();
  vista.focus({ preventScroll: true });
  everything = false;
  const at = caretAt(e.clientX, e.clientY);
  if (!at) return getSelection().removeAllRanges();
  const clicks = Math.min(e.detail, 3);
  if (e.shiftKey && drag) drag = { ...drag, on: true };
  else drag = { on: true, clicks, start: around(at, clicks) };
  drag.x = e.clientX;
  drag.y = e.clientY;
  extend();
});

function extend() {
  const at = caretAt(drag.x, drag.y);
  if (!at) return;
  const [a, b] = drag.start;
  if (!a.node.isConnected) return;
  const [c, d] = around(at, drag.clicks);
  if (order(c, a) < 0) select(b, c);
  else select(a, order(d, b) < 0 ? b : d);
}

addEventListener('mousemove', e => {
  if (!drag || !drag.on) return;
  if (!(e.buttons & 1)) {
    drag.on = false;
    return;
  }
  drag.x = e.clientX;
  drag.y = e.clientY;
  extend();
  if (!drag.pulling) pull();
});
addEventListener('mouseup', () => { if (drag) drag.on = false; });

/// Scrolls while the pointer is held beyond the edge.
function pull() {
  drag.pulling = false;
  if (!drag.on) return;
  const r = vista.getBoundingClientRect();
  const past = (v, a, b) => (v < a ? v - a : v > b ? v - b : 0) * 0.25;
  const dx = past(drag.x, r.left, r.left + view.vw), dy = past(drag.y, r.top + 8, r.top + view.vh - 8);
  if (!dx && !dy) return;
  scrollBy(dx, dy);
  extend();
  drag.pulling = true;
  requestAnimationFrame(pull);
}

/// The text of a selection. A promise when it covers pages that are still to be read.
function selected(range) {
  const mine = [...pages.values()].filter(p => range.intersectsNode(p.text)).sort((a, b) => a.i - b.i);
  if (!mine.length) return '';
  const out = [];
  const missing = [];
  for (let i = mine[0].i; i <= mine.at(-1).i; i++) {
    const page = pages.get(i);
    if (page && page.lines) {
      const lines = [];
      for (const l of page.lines) {
        if (!range.intersectsNode(l.el)) continue;
        const part = document.createRange();
        part.selectNodeContents(l.el);
        if (l.el.contains(range.startContainer)) part.setStart(range.startContainer, range.startOffset);
        if (l.el.contains(range.endContainer)) part.setEnd(range.endContainer, range.endOffset);
        lines.push((l.apart && lines.length ? '\n' : '') + part.toString());
      }
      out.push(lines.join('\n'));
    } else {
      const at = out.push('') - 1;
      missing.push(layer(i, 0).then(data => {
        out[at] = data.lineas.map(l => (l[3] ? '\n' : '') + l[4].filter((_, k) => k % 3 === 0).join(' ')).join('\n').trim();
      }));
    }
  }
  const join = () => out.join('\n\n').replace(/^\n+/, '');
  return missing.length ? Promise.all(missing).then(join) : join();
}

document.addEventListener('copy', e => {
  const range = selection();
  if (!range) return;
  const text = everything ? ask('texto').then(a => a.text()) : selected(range);
  e.preventDefault();
  if (typeof text === 'string') return e.clipboardData.setData('text/plain', text);
  text.then(t => navigator.clipboard.writeText(t)).then(
    () => note('Texto copiado'),
    () => note('No se ha podido copiar el texto'),
  );
});

function selectAll() {
  const full = [...pages.values()].filter(p => p.lines && p.lines.length).sort((a, b) => a.i - b.i);
  if (!full.length) return note('Este documento no tiene texto que seleccionar');
  const a = full[0].lines[0], b = full.at(-1).lines.at(-1);
  select({ node: a.parts[0].node, offset: 0 }, { node: b.parts.at(-1).node, offset: b.parts.at(-1).text.length });
  everything = true;
  note('Seleccionado todo el documento');
}

// Search -----------------------------------------------------------------------------------------

const search = { hits: [], byPage: new Map(), now: null, running: false, stop: null, asked: '' };

function searchKey() {
  return JSON.stringify([$('frase').value, pressed('b-mayusculas'), pressed('b-palabras')]);
}

const pressed = id => $(id).getAttribute('aria-pressed') === 'true';

function clearSearch() {
  if (search.stop) search.stop.abort();
  Object.assign(search, { hits: [], byPage: new Map(), now: null, running: false, stop: null, asked: '' });
  for (const p of pages.values()) p.mark();
  showCount();
}

async function runSearch() {
  const key = searchKey();
  if (key === search.asked) return;
  clearSearch();
  const q = $('frase').value;
  if (!q.trim() || !doc.n) return;
  const stop = new AbortController();
  Object.assign(search, { asked: key, running: true, stop });
  showCount();
  // From the page in sight to the end, and then what comes before it.
  const start = Math.max(0, view.page);
  const later = [], earlier = [];
  const params = { q, mayusculas: +pressed('b-mayusculas'), palabras: +pressed('b-palabras') };
  try {
    for (const [from, end, list] of [[start, doc.n, later], [0, start, earlier]]) {
      let next = from;
      while (next !== null && next < end && later.length + earlier.length < MAX_HITS) {
        const got = await (await ask('buscar', { ...params, desde: next }, { signal: stop.signal })).json();
        next = got.sigue;
        const fresh = new Set();
        for (const [page, boxes] of got.hallados) {
          if (page >= end) continue;
          const hit = { page, boxes };
          list.push(hit);
          if (!search.byPage.has(page)) search.byPage.set(page, []);
          search.byPage.get(page).push(hit);
          fresh.add(page);
        }
        search.hits = earlier.concat(later);
        if (!search.now && search.hits.length) showHit(search.hits[0]);
        for (const i of fresh) if (pages.has(i)) pages.get(i).mark();
        showCount();
      }
    }
  } catch (e) {
    if (e.name === 'AbortError') return;
    quiet(e);
  }
  search.running = false;
  showCount();
}

function showCount() {
  const { hits, now, running, asked } = search;
  const many = hits.length >= MAX_HITS ? '+' : '';
  const n = hits.length.toLocaleString('es') + many;
  $('cuenta').textContent = !asked ? '' : hits.length ? `${(hits.indexOf(now) + 1).toLocaleString('es')} de ${n}${running ? '…' : ''}` : running ? 'Buscando…' : 'Sin resultados';
  $('cuenta').classList.toggle('nada', !!asked && !running && !hits.length);
  $('b-hallado-antes').disabled = $('b-hallado-despues').disabled = !hits.length;
}

function showHit(hit) {
  const before = search.now;
  search.now = hit;
  for (const h of [before, hit]) if (h && pages.has(h.page)) pages.get(h.page).mark();
  const [a, u0, v0, u1, v1] = hit.boxes;
  if (a !== undefined) {
    const t = a * Math.PI / 180;
    const spot = (u, v) => turned(hit.page, u * Math.cos(t) - v * Math.sin(t), u * Math.sin(t) + v * Math.cos(t));
    const r = rect(hit.page);
    const [p, q] = [spot(u0, v0), spot(u1, v1)];
    const [x0, x1] = [Math.min(p[0], q[0]) + r.x, Math.max(p[0], q[0]) + r.x];
    const [y0, y1] = [Math.min(p[1], q[1]) + r.y, Math.max(p[1], q[1]) + r.y];
    // Left where it is if it can be seen well, clear of the search bar.
    const y = top();
    if (y0 < y + 60 || y1 > y + view.vh - 30) setTop(y0 - view.vh * 0.35);
    const x = vista.scrollLeft;
    if (x0 < x + 10 || x1 > x + view.vw - 10) vista.scrollLeft = (x0 + x1 - view.vw) / 2;
    refresh();
  }
  showCount();
}

function nextHit(way) {
  runSearch();
  const { hits, now } = search;
  if (hits.length) showHit(hits[(hits.indexOf(now) + way + hits.length) % hits.length]);
}

function openSearch() {
  const text = selection() && !everything ? getSelection().toString().trim() : '';
  $('busca').hidden = false;
  $('b-busca').setAttribute('aria-expanded', 'true');
  if (text && text.length < 80 && !text.includes('\n')) $('frase').value = text;
  $('frase').focus();
  $('frase').select();
  runSearch();
}

function closeSearch() {
  $('busca').hidden = true;
  $('b-busca').setAttribute('aria-expanded', 'false');
  clearSearch();
  vista.focus({ preventScroll: true });
}

$('frase').addEventListener('input', later(runSearch, 180));
$('busca').addEventListener('submit', e => e.preventDefault());
$('busca').addEventListener('keydown', e => {
  if (e.key === 'Escape') closeSearch();
  else if (e.key === 'Enter' && e.target === $('frase')) {
    e.preventDefault();
    if (searchKey() === search.asked) nextHit(e.shiftKey ? -1 : 1);
    else runSearch();
  } else return;
  e.stopPropagation();
});
for (const id of ['b-mayusculas', 'b-palabras']) {
  $(id).onclick = () => {
    $(id).setAttribute('aria-pressed', !pressed(id));
    runSearch();
  };
}
$('b-hallado-antes').onclick = () => nextHit(-1);
$('b-hallado-despues').onclick = () => nextHit(1);
$('b-cierra-busca').onclick = closeSearch;
$('b-busca').onclick = () => $('busca').hidden ? openSearch() : closeSearch();

// Side panel -------------------------------------------------------------------------------------

const thumbs = {
  list: $('miniaturas'),
  strip: $('miniaturas').firstElementChild,
  tops: new Float64Array(1),
  shown: new Map(),
  images: new Map(), // The most recent ones, to come back to them at once.

  get open() { return !$('lateral').hidden && !this.list.hidden && doc.n > 0; },

  size(i) {
    const [w, h] = view.turn & 1 ? [doc.h[i], doc.w[i]] : [doc.w[i], doc.h[i]];
    const k = Math.min(148 / w, 200 / h);
    return [Math.max(2, Math.round(w * k)), Math.max(2, Math.round(h * k))];
  },

  layout() {
    this.tops = new Float64Array(doc.n + 1);
    let y = 6;
    for (let i = 0; i < doc.n; i++) {
      this.tops[i] = y;
      y += this.size(i)[1] + 42;
    }
    this.tops[doc.n] = y;
    this.strip.style.height = y + 'px';
    for (const t of this.shown.values()) t.el.remove();
    this.shown.clear();
    this.mount();
  },

  mount() {
    if (!this.open) return;
    const y = this.list.scrollTop, h = this.list.clientHeight;
    let first = 0, b = doc.n - 1;
    while (first < b) {
      const m = (first + b + 1) >> 1;
      if (this.tops[m] <= y - 400) first = m;
      else b = m - 1;
    }
    let last = first;
    while (last < doc.n - 1 && this.tops[last + 1] < y + h + 400) last++;
    for (const [i, t] of this.shown) {
      if ((i < first || i > last) && t.el !== document.activeElement) {
        t.el.remove();
        this.shown.delete(i);
      }
    }
    for (let i = first; i <= last; i++) {
      if (this.shown.has(i)) continue;
      const el = document.createElement('button');
      el.type = 'button';
      el.className = 'mini';
      el.style.top = this.tops[i] + 'px';
      el.tabIndex = i === view.page ? 0 : -1;
      el.setAttribute('aria-label', 'Página ' + label(i));
      if (i === view.page) el.setAttribute('aria-current', 'true');
      const [w, hh] = this.size(i);
      const frame = make('span', '', el);
      frame.style.width = w + 'px';
      frame.style.height = hh + 'px';
      make('small', '', el).textContent = label(i);
      el.onclick = () => jump(i);
      const t = { i, el, frame, image: null, error: null };
      this.shown.set(i, t);
      const old = this.images.get(i);
      if (old) this.show(t, old);
      const after = [...this.shown.values()].filter(o => o.i > i).sort((a, b) => a.i - b.i)[0];
      this.strip.insertBefore(el, after ? after.el : null);
    }
    planSoon();
  },

  show(t, img) {
    t.image = img;
    t.frame.replaceChildren(img);
    const [w, h] = view.turn & 1 ? [t.frame.style.height, t.frame.style.width] : [t.frame.style.width, t.frame.style.height];
    const across = view.turn & 1 ? parseFloat(w) : 0;
    const down = parseFloat(h);
    Object.assign(img.style, {
      width: w,
      height: h,
      transformOrigin: '0 0',
      transform: ['', `translate(${down}px, 0) rotate(90deg)`, `translate(${w}, ${h}) rotate(180deg)`, `translate(0, ${across}px) rotate(270deg)`][view.turn],
    });
  },

  wants(jobs) {
    if (!this.open) return;
    const middle = this.list.scrollTop + this.list.clientHeight / 2;
    for (const t of this.shown.values()) {
      if (t.image || t.error) continue;
      const side = Math.min(TILE, Math.round(Math.max(...this.size(t.i)) * view.dpr));
      jobs.push({
        key: `mini/${t.i}/${side}`,
        rush: 2,
        far: Math.abs(this.tops[t.i] - middle),
        params: { p: t.i, lado: side, x: 0, y: 0, prisa: 2 },
        crowded: () => false,
        needed: () => !t.image && !t.error,
        done: img => {
          this.images.delete(t.i);
          this.images.set(t.i, img);
          if (this.images.size > 300) this.images.delete(this.images.keys().next().value);
          this.show(t, img);
        },
        fail: why => { t.error = why; },
      });
    }
  },

  /// Marks the page the person is at and brings it into sight.
  current() {
    if (!this.open) return;
    for (const t of this.shown.values()) {
      const it = t.i === view.page;
      t.el.tabIndex = it ? 0 : -1;
      if (it) t.el.setAttribute('aria-current', 'true');
      else t.el.removeAttribute('aria-current');
    }
    const y = this.tops[view.page], end = this.tops[view.page + 1];
    if (y < this.list.scrollTop) this.list.scrollTop = y - 6;
    else if (end > this.list.scrollTop + this.list.clientHeight) this.list.scrollTop = end - this.list.clientHeight + 6;
    this.mount();
  },
};

thumbs.list.addEventListener('scroll', () => thumbs.mount(), { passive: true });
thumbs.list.addEventListener('keydown', e => {
  const to = { ArrowDown: view.page + 1, ArrowUp: view.page - 1, Home: 0, End: doc.n - 1 }[e.key];
  if (to === undefined) return;
  e.preventDefault();
  e.stopPropagation();
  goTo(clamp(to, 0, doc.n - 1));
  thumbs.current();
  const t = thumbs.shown.get(view.page);
  if (t) t.el.focus({ preventScroll: true });
});

let outline = null;

async function loadOutline() {
  if (outline) return;
  const panel = $('indice');
  outline = doc.outline ? await (await ask('indice')).json() : [];
  if (!outline.length) {
    make('div', 'vacio', panel).textContent = 'Este documento no tiene índice.';
    return;
  }
  panel.append(branch(outline));
}

/// The entries of one level; those below are made when they are unfolded.
function branch(items) {
  const list = document.createElement('ul');
  for (const [title, [page, x, y], uri, open, children] of items) {
    const li = make('li', '', list);
    const row = make('div', 'entrada', li);
    const fold = make('button', 'pliega', row);
    fold.type = 'button';
    let below = null;
    const unfold = on => {
      fold.setAttribute('aria-expanded', on);
      if (on && !below) li.append(below = branch(children));
      if (below) below.hidden = !on;
    };
    if (children.length) {
      fold.append(icon('i-baja'));
      fold.setAttribute('aria-label', 'Desplegar ' + title);
      fold.onclick = () => unfold(fold.getAttribute('aria-expanded') !== 'true');
      unfold(open && items.length * children.length < 2000);
    } else fold.style.visibility = 'hidden';
    const go = make('button', 'titulo', row);
    go.type = 'button';
    go.textContent = title || '(sin título)';
    if (page !== null) {
      go.title = 'Página ' + label(page);
      go.onclick = () => jump(page, x, y);
    } else if (uri && /^(https?:\/\/|mailto:)/i.test(uri)) {
      go.title = uri;
      go.onclick = () => window.open(uri, '_blank', 'noopener,noreferrer');
    } else if (children.length) go.onclick = fold.onclick;
    else go.disabled = true;
  }
  return list;
}

function showPanel(tab) {
  for (const name of ['miniaturas', 'indice']) {
    const on = name === tab;
    $(name).hidden = !on;
    $('t-' + name).setAttribute('aria-selected', on);
    $('t-' + name).tabIndex = on ? 0 : -1;
  }
  if (tab === 'indice') loadOutline().catch(e => {
    outline = null;
    quiet(e);
  });
  else {
    thumbs.mount();
    thumbs.current();
  }
}

let panelSeen = false;
function openPanel(open) {
  $('lateral').hidden = !open;
  $('b-panel').setAttribute('aria-expanded', open);
}

function togglePanel() {
  const open = $('lateral').hidden;
  openPanel(open);
  if (!open) return;
  if (panelSeen) thumbs.current();
  else showPanel(doc.outline ? 'indice' : 'miniaturas');
  panelSeen = true;
}

$('b-panel').onclick = togglePanel;
for (const name of ['miniaturas', 'indice']) $('t-' + name).onclick = () => showPanel(name);
document.querySelector('[role="tablist"]').addEventListener('keydown', e => {
  if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
  e.preventDefault();
  e.stopPropagation();
  const other = $('miniaturas').hidden ? 'miniaturas' : 'indice';
  showPanel(other);
  $('t-' + other).focus();
});

// Bar and keyboard -------------------------------------------------------------------------------

$('b-antes').onclick = () => goTo(view.page - 1);
$('b-despues').onclick = () => goTo(view.page + 1);
$('b-menos').onclick = () => step(false);
$('b-mas').onclick = () => step(true);
$('b-ancho').onclick = () => setFit('ancho');
$('b-entera').onclick = () => setFit('pagina');
$('b-gira').onclick = turn;
$('escala').onchange = e => {
  const v = e.target.value;
  if (v === 'ancho' || v === 'pagina') setFit(v);
  else if (v !== 'x') setZoom(+v);
  vista.focus({ preventScroll: true });
};

$('numero').addEventListener('focus', e => e.target.select());
$('numero').addEventListener('blur', () => { if (doc.n) $('numero').value = label(view.page); });
$('numero').addEventListener('keydown', e => {
  e.stopPropagation();
  if (e.key === 'Escape') return vista.focus({ preventScroll: true });
  if (e.key !== 'Enter' || !doc.n) return;
  const text = e.target.value.trim();
  let i = doc.labels ? doc.labels.findIndex(l => l.toLowerCase() === text.toLowerCase()) : -1;
  if (i < 0 && /^\d+$/.test(text)) i = +text - 1;
  if (i >= 0 && i < doc.n) {
    vista.focus({ preventScroll: true });
    jump(i);
  } else {
    note(`No hay ninguna página «${text}»`);
    e.target.select();
  }
});

const dark = matchMedia('(prefers-color-scheme: dark)');
let theme = '';
const setTheme = () => { document.documentElement.dataset.tema = theme || (dark.matches ? 'oscuro' : 'claro'); };
dark.addEventListener('change', setTheme);
$('b-tema').onclick = () => {
  theme = document.documentElement.dataset.tema === 'oscuro' ? 'claro' : 'oscuro';
  setTheme();
};
setTheme();

$('b-datos').onclick = () => {
  const list = $('datos').querySelector('dl');
  list.replaceChildren();
  const add = (name, value) => {
    make('dt', '', list).textContent = name;
    make('dd', '', list).textContent = value;
  };
  add('Archivo', doc.name);
  for (const [name, value] of doc.facts) add(name, value);
  add('Páginas', doc.n.toLocaleString('es'));
  if (doc.n) {
    const i = Math.max(0, view.page);
    const mm = v => Math.round(v * 25.4 / 72).toLocaleString('es');
    add('Tamaño de la página', `${mm(doc.w[i])} × ${mm(doc.h[i])} mm`);
  }
  $('datos').showModal();
};

addEventListener('keydown', e => {
  if (document.querySelector('dialog[open]') || e.altKey) return;
  const ctrl = e.ctrlKey || e.metaKey;
  const typing = e.target.closest && e.target.closest('input, select');
  const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
  const page = view.fit === 'pagina' ? null : Math.max(40, view.vh * 0.9);
  const move = way => page === null ? goTo(view.page + way) : scrollBy(0, way * page);
  const sideways = vista.scrollWidth > vista.clientWidth + 1;
  let act = null;
  if (ctrl) {
    act = {
      f: openSearch, g: () => nextHit(e.shiftKey ? -1 : 1), a: typing ? null : selectAll,
      '+': () => step(true), '=': () => step(true), '-': () => step(false), 0: () => setZoom(1),
      Home: () => goTo(0), End: () => goTo(doc.n - 1),
    }[key];
  } else if (key === 'F3') act = () => $('busca').hidden ? openSearch() : nextHit(e.shiftKey ? -1 : 1);
  else if (key === 'F4') act = togglePanel;
  else if (!typing) {
    // The space bar presses the button that has the focus.
    const button = e.target.closest && e.target.closest('button, a');
    act = {
      '+': () => step(true), '=': () => step(true), '-': () => step(false), 0: () => setZoom(1),
      a: () => setFit('ancho'), p: () => setFit('pagina'), r: turn, g: () => $('numero').focus(), '/': openSearch,
      Home: () => { setTop(0); refresh(); }, End: () => { setTop(view.total); refresh(); },
      PageUp: () => move(-1), PageDown: () => move(1), ' ': button ? null : () => move(e.shiftKey ? -1 : 1),
      ArrowUp: () => scrollBy(0, -60), ArrowDown: () => scrollBy(0, 60),
      ArrowLeft: () => sideways ? scrollBy(-60, 0) : goTo(view.page - 1),
      ArrowRight: () => sideways ? scrollBy(60, 0) : goTo(view.page + 1),
      Escape: () => { if (!$('busca').hidden) closeSearch(); else getSelection().removeAllRanges(); },
    }[key];
    // With a selection these stretch it.
    if (e.shiftKey && key.startsWith('Arrow') && selection()) act = null;
  }
  if (!act || !doc.n) return;
  e.preventDefault();
  act();
});

// Start and end ----------------------------------------------------------------------------------

async function open() {
  let data;
  try {
    data = await (await ask('documento', { pestana: tab })).json();
  } catch (e) {
    if (e.status !== 423) {
      if (e.status) note(e.message, 0);
      return;
    }
    const name = JSON.parse(e.message).nombre;
    $('nombre').textContent = document.title = $('clave-nombre').textContent = name;
    $('clave').showModal();
    return;
  }
  doc.name = data.nombre;
  doc.n = data.paginas.reduce((n, p) => n + p[2], 0);
  doc.w = new Float64Array(doc.n);
  doc.h = new Float64Array(doc.n);
  let i = 0;
  for (const [w, h, count] of data.paginas) {
    doc.w.fill(w, i, i + count);
    doc.h.fill(h, i, i + count);
    i += count;
  }
  doc.labels = data.etiquetas || null;
  doc.outline = data.indice;
  doc.facts = data.datos;
  view.tops = new Float64Array(doc.n + 1);
  $('nombre').textContent = $('nombre').title = document.title = doc.name;
  if (!doc.n) return note('El documento no tiene páginas', 0);
  // Reloading comes back to the same place.
  const old = history.state;
  if (old && old.at && old.at.i < doc.n) {
    if (old.panel) openPanel(true);
    view.page = old.at.i;
    view.turn = old.turn;
    view.fit = old.fit;
    view.zoom = old.zoom;
    refit(old.room);
  } else refit('');
  view.page = -1;
  layout();
  if (old && old.at && old.at.i < doc.n) restore(old.at);
  thumbs.layout();
  refresh();
  if (old && old.panel) {
    showPanel(old.panel);
    panelSeen = true;
  }
  showZoom();
  vista.focus({ preventScroll: true });
}

$('clave').addEventListener('cancel', e => e.preventDefault());
$('clave').querySelector('form').addEventListener('submit', async e => {
  e.preventDefault();
  const button = $('clave-abrir');
  button.disabled = true;
  $('clave-error').textContent = '';
  try {
    await ask('clave', {}, { method: 'POST', body: $('clave-texto').value });
    $('clave').close();
    $('clave-texto').value = '';
    open();
  } catch (e) {
    $('clave-error').textContent = e.message;
    $('clave-texto').select();
  }
  button.disabled = false;
});

vista.addEventListener('scroll', onScroll, { passive: true });
addEventListener('pagehide', () => {
  leaving = true;
  remember.now();
  navigator.sendBeacon('adios?pestana=' + tab);
});
addEventListener('pageshow', e => {
  // Back from the page cache of the browser: tell the server, which may have gone.
  if (!e.persisted) return;
  leaving = false;
  ask('documento', { pestana: tab }).then(holdLine, quiet);
});
open();
holdLine();

})();
