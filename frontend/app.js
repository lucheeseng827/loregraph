/* loregraph — PoC canvas renderer (vanilla JS, no build step, air-gap clean).
 *
 * This is the OSS PoC renderer: a small Canvas2D force simulation over a neighbor-first
 * graph. Per PLAN.md §6 the MVP renderer is vendored Cytoscape.js (Canvas, ~3-5k nodes)
 * and the scale tier is Sigma.js + graphology (WebGL). They sit behind the same
 * renderer-blind JSON contract this file already consumes (/v1/graph, /v1/graph/neighbors,
 * /v1/search, /v1/node/{id}), so swapping the renderer never touches the backend. */
"use strict";

// Keys are the backend's stable NodeKind tags (snake_case), matching /v1/* wire output.
const KIND_COLORS = {
  session: "#7aa2f7", turn: "#9aa5b1", decision: "#f7768e", implementation: "#9ece6a",
  pattern: "#e0af68", debt_signal: "#db4b4b", repo: "#bb9af7", module: "#7dcfff",
  file: "#73daca", symbol: "#2ac3de", manifest: "#cfc9c2", package: "#b4f9f8",
  commit: "#ff9e64", framework: "#c0caf5", tooling: "#a9b1d6", data_source: "#f7c8e0",
  design_doc: "#e6db74", concept: "#89ddff", person: "#ff75a0",
};
const color = (k) => KIND_COLORS[k] || "#8b949e";

// Which agent a piece of memory came from. One colour and one two-letter badge per agent,
// used for the ring on its nodes, its chip, its bars on the timeline and its rows in the
// overview — so "the orange ones" means the same thing everywhere.
const AGENTS = {
  claude_code: { color: "#e8926a", badge: "CC", name: "Claude Code" },
  codex: { color: "#5ad1b3", badge: "CX", name: "Codex" },
  aider: { color: "#e6c15c", badge: "AI", name: "aider" },
  cursor: { color: "#8fb4ff", badge: "CU", name: "Cursor" },
  openrouter: { color: "#c9a2ff", badge: "OR", name: "OpenRouter" },
};
const AGENT_KINDS = new Set(["session", "turn", "decision", "implementation", "pattern", "debt_signal"]);
const agentInfo = (a) => AGENTS[a] || { color: "#aab2bd", badge: (a || "?").slice(0, 2).toUpperCase(), name: a };
// The agent of a node, for the kinds an agent produces. A commit's source is git and a note's
// is whoever wrote it; neither is an agent's work.
function agentOf(n) {
  if (!n || !AGENT_KINDS.has(n.kind)) return null;
  const a = (n.attrs && n.attrs.agent) || (n.provenance && n.provenance.source_tool);
  return a && a !== "git" && a !== "mcp" && a !== "manual" ? a : null;
}
function agentBadge(a) {
  const i = agentInfo(a), el = document.createElement("span");
  el.className = "agent-badge"; el.style.background = i.color; el.textContent = i.badge; el.title = i.name;
  return el;
}
// `models` on a session is "name:turns,name:turns", most turns first.
const parseModels = (s) => (s || "").split(",").filter(Boolean).map((x) => { const i = x.lastIndexOf(":"); return { model: x.slice(0, i), turns: Number(x.slice(i + 1)) || 0 }; });
// "claude_code · claude-fable-5-2" for a turn; for a session, every model it used.
function agentText(n) {
  const a = agentOf(n);
  if (!a) return "";
  const at = n.attrs || {};
  const models = at.model ? [at.model] : parseModels(at.models).map((m) => m.model);
  return agentInfo(a).name + (models.length ? " · " + models.join(", ") : "");
}
// A node the filters have switched off: by kind, or by the agent it came from.
function isHidden(n) {
  if (state.typesOff.has(n.kind)) return true;
  const a = agentOf(n);
  return !!a && state.agentsOff.has(a);
}
const esc = (s) => { const d = document.createElement("div"); d.textContent = s == null ? "" : String(s); return d.innerHTML; };

const cv = document.getElementById("canvas");
const ctx = cv.getContext("2d");
const state = {
  nodes: new Map(), edges: [], pos: new Map(), vel: new Map(),
  cam: { x: 0, y: 0, z: 1 }, hot: null, drag: null, panning: false,
  typesOff: new Set(), agentsOff: new Set(),
  alpha: 1, tick: 0,
  // Node ids in the order they were opened, and where in that list we are — a browser's
  // back/forward, for the side panel. Opening a node from anywhere but these buttons drops
  // whatever was ahead.
  trail: [], at: -1,
  // Timeline replay. `events` is the whole dated history, oldest first; `i` is the event the
  // cursor is on. `born` is when each node arrived on the canvas, for the arrival ring.
  // `all` is everything the server has; `events` is the part inside the chosen period, and
  // is what the slider, the counter and playback run over.
  tl: { on: false, all: [], events: [], i: -1, playing: false, speed: 1, tail: 40, req: 0 },
  born: new Map(),
  // The event card on the canvas: which node it describes, whether it is expanded, and
  // whether the reader dismissed it (so a replay does not keep reopening it).
  card: { id: null, node: null, more: false, files: null, muted: false, req: 0 },
  // Bumped whenever what the canvas is showing is replaced — a search, a reload, the
  // timeline opening or closing. A response that was asked for under an older number
  // belongs to a view that is gone, and is dropped instead of being merged into this one.
  view: 0,
};

// How much of a neighborhood one click pulls onto the canvas. A hub (a repo node touches
// nearly every file and commit) has thousands of neighbors; the panel says how many were left.
const NEIGHBOR_LIMIT = 150;   // a click
const SEARCH_NEIGHBOR_LIMIT = 40; // per search hit — up to 12 of them land at once
// The layout cools to a stop and is reheated by anything that changes it, so a settled graph
// costs nothing per frame.
const ALPHA_MIN = 0.03, ALPHA_DECAY = 0.99;
// Node-pair repulsions computed per frame. All pairs is n², which at a few thousand nodes is
// tens of millions per frame; past the budget each node repels a rotating sample instead.
const PAIR_BUDGET = 400000;
const BIG_KINDS = new Set(["decision", "repo", "session", "commit"]);
const ARRIVAL_MS = 1400;
const reheat = (a = 1) => { state.alpha = Math.max(state.alpha, a); };

function banner(msg) {
  const b = document.getElementById("banner");
  document.getElementById("banner-msg").textContent = msg;
  b.hidden = false;
}
document.getElementById("banner-x").onclick = () => (document.getElementById("banner").hidden = true);

async function api(path) {
  const r = await fetch(path, { headers: { accept: "application/json" } });
  if (!r.ok) throw new Error(path + " → " + r.status);
  return r.json();
}

function resize() {
  const dpr = window.devicePixelRatio || 1;
  const w = Math.round(cv.clientWidth * dpr), h = Math.round(cv.clientHeight * dpr);
  if (cv.width === w && cv.height === h) return; // assigning either clears the canvas
  cv.width = w; cv.height = h;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
}
window.addEventListener("resize", () => { resize(); });
// The stage also changes size without the window doing so — the timeline bar opening, or
// growing a line once its labels are filled in. A canvas whose backing store is stale is
// stretched to fit, and the strip its old size no longer reaches is never cleared: nodes
// passing through it smear. Follow the element, not the window.
if (window.ResizeObserver) new ResizeObserver(() => resize()).observe(cv);

// New nodes start around `near` (the node whose neighborhood they are) when there is one, so
// an expansion opens out from the node you clicked instead of landing on the center.
function seed(id, near) {
  if (state.pos.has(id)) return;
  const a = (Number(BigInt.asUintN(32, BigInt(id || 0))) % 360) * Math.PI / 180;
  const h = id ? Number(BigInt.asUintN(16, BigInt(id))) : 0;
  const o = near || { x: 0, y: 0 };
  const r = near ? 40 + (h % 120) : 80 + (h % 240);
  state.pos.set(id, { x: o.x + Math.cos(a) * r, y: o.y + Math.sin(a) * r });
  state.vel.set(id, { x: 0, y: 0 });
}

function setGraph(g, merge, anchor) {
  // On a full replace, drop layout state too — otherwise pos/vel for gone nodes leak.
  if (!merge) { state.nodes.clear(); state.edges = []; state.pos.clear(); state.vel.clear(); }
  const near = anchor != null ? state.pos.get(anchor) : undefined;
  for (const n of g.nodes || []) { state.nodes.set(n.id, n); seed(n.id, near); }
  const seen = new Set(state.edges.map((e) => e.from + ">" + e.kind + ">" + e.to));
  for (const e of g.edges || []) { const k = e.from + ">" + e.kind + ">" + e.to; if (!seen.has(k)) { state.edges.push(e); seen.add(k); } }
  document.getElementById("stats").textContent = `${state.nodes.size} nodes · ${state.edges.length} edges`;
  renderFilters();
  reheat();
}

function renderFilters() {
  const kinds = [...new Set([...state.nodes.values()].map((n) => n.kind))].sort();
  const wrap = document.getElementById("filters");
  wrap.innerHTML = "";
  for (const k of kinds) {
    const c = document.createElement("span");
    c.className = "chip" + (state.typesOff.has(k) ? "" : " on");
    c.textContent = k;
    c.style.borderColor = state.typesOff.has(k) ? "" : color(k);
    c.onclick = () => { state.typesOff.has(k) ? state.typesOff.delete(k) : state.typesOff.add(k); renderFilters(); reheat(); };
    wrap.appendChild(c);
  }
  // The agents on the canvas: a legend for the rings, and a switch for each.
  const agents = [...new Set([...state.nodes.values()].map(agentOf).filter(Boolean))].sort();
  const aw = document.getElementById("agent-filters");
  aw.innerHTML = ""; aw.hidden = agents.length === 0;
  for (const a of agents) {
    const off = state.agentsOff.has(a), c = document.createElement("button");
    c.type = "button"; c.className = "chip" + (off ? "" : " on");
    c.setAttribute("aria-pressed", String(!off));
    c.title = (off ? "Show " : "Hide ") + agentInfo(a).name + "'s sessions and turns";
    c.append(agentBadge(a), agentInfo(a).name);
    c.style.borderColor = off ? "" : agentInfo(a).color;
    c.onclick = () => { off ? state.agentsOff.delete(a) : state.agentsOff.add(a); renderFilters(); reheat(); };
    aw.appendChild(c);
  }
  if (state.edges.some(isHandoff)) {
    const note = document.createElement("span"); note.className = "chip-note";
    note.textContent = "╌╌ hand-off between agents"; aw.appendChild(note);
  }
}
// A session that continues one run by a different agent: the work changed hands.
function isHandoff(e) {
  if (e.kind !== "continues") return false;
  const a = agentOf(state.nodes.get(e.from)), b = agentOf(state.nodes.get(e.to));
  return !!a && !!b && a !== b;
}

/* --- force simulation (Fruchterman-Reingold-ish, capped) --- */
function step() {
  const ids = [...state.nodes.keys()].filter((id) => !isHidden(state.nodes.get(id)));
  const K = 90;
  const n = ids.length;
  const ps = ids.map((id) => state.pos.get(id));
  // Under the budget this is every pair. Over it, each node repels every `stride`-th node,
  // from an offset that moves with the node and the frame so the sample covers everyone over
  // time; the force is scaled back up by `stride` so the layout spreads the same on average.
  const stride = Math.max(1, Math.ceil((n * n) / PAIR_BUDGET));
  const off = state.tick++;
  for (let i = 0; i < n; i++) {
    const pi = ps[i]; const vi = state.vel.get(ids[i]);
    let fx = -pi.x * 0.002, fy = -pi.y * 0.002; // gravity to center
    for (let j = (i + off) % stride; j < n; j += stride) {
      if (i === j) continue;
      const pj = ps[j];
      let dx = pi.x - pj.x, dy = pi.y - pj.y; let d2 = dx * dx + dy * dy + 0.01;
      const rep = ((K * K) / d2) * stride;
      const d = Math.sqrt(d2); fx += (dx / d) * rep; fy += (dy / d) * rep;
    }
    vi.fx = fx; vi.fy = fy;
  }
  for (const e of state.edges) {
    const a = state.pos.get(e.from), b = state.pos.get(e.to);
    if (!a || !b) continue;
    const va = state.vel.get(e.from), vb = state.vel.get(e.to);
    let dx = b.x - a.x, dy = b.y - a.y; const d = Math.sqrt(dx * dx + dy * dy) + 0.01;
    const spring = (d - K) * 0.02;
    const ux = dx / d, uy = dy / d;
    if (va) { va.fx = (va.fx || 0) + ux * spring; va.fy = (va.fy || 0) + uy * spring; }
    if (vb) { vb.fx = (vb.fx || 0) - ux * spring; vb.fy = (vb.fy || 0) - uy * spring; }
  }
  const heat = Math.min(1, state.alpha * 4); // ease to a stop rather than freezing mid-move
  for (const id of ids) {
    if (state.drag === id) continue;
    const p = state.pos.get(id), v = state.vel.get(id);
    v.x = (v.x + (v.fx || 0)) * 0.82; v.y = (v.y + (v.fy || 0)) * 0.82;
    const cap = 8; v.x = Math.max(-cap, Math.min(cap, v.x)); v.y = Math.max(-cap, Math.min(cap, v.y));
    p.x += v.x * heat; p.y += v.y * heat;
  }
  state.alpha *= ALPHA_DECAY;
}

function toScreen(p) {
  return { x: cv.clientWidth / 2 + (p.x + state.cam.x) * state.cam.z, y: cv.clientHeight / 2 + (p.y + state.cam.y) * state.cam.z };
}
function fromScreen(sx, sy) {
  return { x: (sx - cv.clientWidth / 2) / state.cam.z - state.cam.x, y: (sy - cv.clientHeight / 2) / state.cam.z - state.cam.y };
}

function draw() {
  if (state.alpha > ALPHA_MIN) step();
  const now = performance.now();
  // Clear the whole backing store, whatever the transform and whatever size the element is
  // being shown at this frame.
  ctx.save(); ctx.setTransform(1, 0, 0, 1, 0, 0); ctx.clearRect(0, 0, cv.width, cv.height); ctx.restore();
  ctx.lineWidth = 1;
  ctx.strokeStyle = "rgba(139,148,158,.28)";
  for (const e of state.edges) {
    const a = state.nodes.get(e.from), b = state.nodes.get(e.to);
    if (!a || !b || isHidden(a) || isHidden(b)) continue;
    const pa = toScreen(state.pos.get(e.from)), pb = toScreen(state.pos.get(e.to));
    // A hand-off — one agent's session continuing another's — is drawn dashed and bright,
    // so the places where the work changed hands stand out from ordinary lineage.
    const handoff = isHandoff(e);
    if (handoff) { ctx.save(); ctx.setLineDash([6, 4]); ctx.lineWidth = 2; ctx.strokeStyle = "rgba(255,209,102,.9)"; }
    ctx.beginPath(); ctx.moveTo(pa.x, pa.y); ctx.lineTo(pb.x, pb.y); ctx.stroke();
    if (handoff) ctx.restore();
  }
  for (const n of state.nodes.values()) {
    if (isHidden(n)) continue;
    const p = toScreen(state.pos.get(n.id));
    // a session is the largest thing on the canvas: it is what the rest hangs off, and it
    // has to be big enough to carry its agent's two letters
    const r = n.kind === "session" ? 11 * Math.max(0.85, state.cam.z) : (BIG_KINDS.has(n.kind) ? 8 : 5) * Math.max(0.6, state.cam.z);
    ctx.beginPath(); ctx.arc(p.x, p.y, r, 0, Math.PI * 2);
    ctx.fillStyle = color(n.kind); ctx.fill();
    // The agent's ring; a session also carries its badge, once it is big enough to read.
    const agent = agentOf(n);
    if (agent) {
      const info = agentInfo(agent);
      ctx.beginPath(); ctx.arc(p.x, p.y, r + 2.5, 0, Math.PI * 2);
      ctx.lineWidth = 2; ctx.strokeStyle = info.color; ctx.stroke(); ctx.lineWidth = 1;
      if (n.kind === "session") {
        ctx.fillStyle = "#0e1116"; ctx.font = `800 ${Math.round(r * 0.95)}px ui-sans-serif, system-ui, sans-serif`;
        ctx.textAlign = "center"; ctx.textBaseline = "middle";
        ctx.fillText(info.badge, p.x, p.y + 0.5);
        ctx.textAlign = "start"; ctx.textBaseline = "alphabetic";
      }
    }
    if (state.hot === n.id) { ctx.lineWidth = 2; ctx.strokeStyle = "#fff"; ctx.stroke(); }
    // A node that just arrived in a replay frame gets a ring that fades, so what changed
    // between two frames is visible without comparing them.
    const born = state.born.get(n.id);
    if (born !== undefined) {
      const age = (now - born) / ARRIVAL_MS;
      if (age >= 1) state.born.delete(n.id);
      else {
        ctx.beginPath(); ctx.arc(p.x, p.y, r + 3 + age * 10, 0, Math.PI * 2);
        ctx.lineWidth = 2; ctx.globalAlpha = 1 - age; ctx.strokeStyle = color(n.kind); ctx.stroke();
        ctx.globalAlpha = 1; ctx.lineWidth = 1;
      }
    }
    if (state.cam.z > 0.85) {
      ctx.fillStyle = "rgba(230,237,243,.85)"; ctx.font = "11px ui-sans-serif, sans-serif";
      ctx.fillText((n.label || "").slice(0, 28), p.x + r + 3, p.y + 3);
    }
  }
  placeCard();
  requestAnimationFrame(draw);
}

function pick(sx, sy) {
  let best = null, bd = 14 * 14;
  for (const n of state.nodes.values()) {
    if (isHidden(n)) continue;
    const p = toScreen(state.pos.get(n.id));
    const d = (p.x - sx) ** 2 + (p.y - sy) ** 2;
    if (d < bd) { bd = d; best = n.id; }
  }
  return best;
}

/* --- interaction --- */
let downPt = null, movedSinceDown = false;
cv.addEventListener("mousedown", (ev) => {
  downPt = { x: ev.offsetX, y: ev.offsetY };
  movedSinceDown = false;
  const id = pick(ev.offsetX, ev.offsetY);
  if (id) { state.drag = id; } else { state.panning = true; }
  state.last = { x: ev.offsetX, y: ev.offsetY };
});
window.addEventListener("mousemove", (ev) => {
  const rect = cv.getBoundingClientRect();
  const ox = ev.clientX - rect.left, oy = ev.clientY - rect.top;
  if (state.last) {
    const dx = ox - state.last.x, dy = oy - state.last.y;
    if (downPt && Math.abs(ox - downPt.x) + Math.abs(oy - downPt.y) > 4) movedSinceDown = true;
    if (state.drag) { const w = fromScreen(ox, oy); state.pos.set(state.drag, { x: w.x, y: w.y }); reheat(0.3); }
    else if (state.panning) { state.cam.x += dx / state.cam.z; state.cam.y += dy / state.cam.z; }
    state.last = { x: ox, y: oy };
  } else {
    // hover (no button held) — highlight the node under the cursor
    state.hot = pick(ox, oy);
  }
});
window.addEventListener("mouseup", () => { state.drag = null; state.panning = false; state.last = null; });
// Single open path: a click that wasn't a drag opens the node (no duplicate /v1 fetches).
cv.addEventListener("click", (ev) => {
  if (movedSinceDown) return;
  const id = pick(ev.offsetX, ev.offsetY);
  if (id) { // reading a node pauses the replay, and asks for its card back if it was dismissed
    if (state.tl.on) { tlStop(); state.card.muted = false; showCard(id); }
    openNode(id);
  }
});
cv.addEventListener("wheel", (ev) => {
  ev.preventDefault();
  // Proportional to how far the wheel moved, so a trackpad's stream of small deltas zooms
  // smoothly instead of jumping 10% per event; a mouse notch (~100) is still about 14%.
  const dy = ev.deltaMode === 1 ? ev.deltaY * 33 : ev.deltaY;
  const f = Math.exp(-Math.max(-240, Math.min(240, dy)) * 0.0013);
  // Zoom about the pointer: the point under the cursor stays under the cursor.
  const w = fromScreen(ev.offsetX, ev.offsetY);
  state.cam.z = Math.max(0.15, Math.min(4, state.cam.z * f));
  state.cam.x = (ev.offsetX - cv.clientWidth / 2) / state.cam.z - w.x;
  state.cam.y = (ev.offsetY - cv.clientHeight / 2) / state.cam.z - w.y;
}, { passive: false });

function syncNav() {
  document.getElementById("nav-back").disabled = state.at <= 0;
  document.getElementById("nav-fwd").disabled = state.at >= state.trail.length - 1;
}
// Step through the trail. The node is re-opened (its neighborhood may have left the canvas
// since — a search or Reload clears it) and the view is centered on it, since where it sits
// may be far from where you are looking.
async function go(delta) {
  const to = state.at + delta;
  if (to < 0 || to >= state.trail.length) return;
  state.at = to; syncNav();
  await openNode(state.trail[to], { record: false, center: true });
}
function centerOn(id) {
  const p = state.pos.get(id);
  if (p) { state.cam.x = -p.x; state.cam.y = -p.y; }
}

async function openNode(id, opts = {}) {
  const { record = true, center = false } = opts;
  const view = state.view;
  try {
    const d = await api(`/v1/node/${encodeURIComponent(id)}`);
    const n = d.node || state.nodes.get(id);
    state.hot = id;
    if (record && state.trail[state.at] !== id) {
      state.trail.length = state.at + 1; // a new step forgets the old "forward"
      state.trail.push(id); state.at = state.trail.length - 1;
      syncNav();
    }
    document.getElementById("panel").hidden = false;
    if (n.kind === "commit" && !state.tl.on) showCard(id, n);
    document.getElementById("panel-title").textContent = n.label || "(node)";
    document.getElementById("panel-kind").textContent = n.kind;
    document.getElementById("panel-kind").style.color = color(n.kind);
    document.getElementById("panel-body").textContent = n.body || n.summary || "(no body)";
    const pv = n.provenance;
    document.getElementById("panel-prov").innerHTML = pv
      ? `<b>source</b> ${esc(pv.source_tool)}<br><b>session</b> ${esc(pv.native_session_id || "—")}<br>` +
        `<b>commit</b> ${esc(pv.commit || "—")}<br><b>extractor</b> ${esc(pv.extractor)} · conf ${esc((pv.confidence || 0).toFixed(2))}`
      : "<i>no provenance (repo-derived or synthetic)</i>";
    // Which agent and which model, spelled out — the ring on the node says it in colour.
    const who = agentOf(n);
    if (who) {
      const at = n.attrs || {}, prov = document.getElementById("panel-prov");
      const line = document.createElement("div");
      const b = document.createElement("b"); b.textContent = "agent ";
      line.append(b, agentBadge(who), agentInfo(who).name);
      prov.prepend(line);
      const models = at.model ? [{ model: at.model, turns: 0 }] : parseModels(at.models);
      if (models.length) {
        const ml = document.createElement("div");
        const mb = document.createElement("b"); mb.textContent = models.length > 1 ? "models " : "model ";
        ml.append(mb, models.map((m) => m.model + (m.turns ? ` (${m.turns.toLocaleString()} turns)` : "")).join(", "));
        line.after(ml);
      } else if (n.kind === "session" || (n.kind === "turn" && at.role !== "user")) {
        const ml = document.createElement("div");
        const mb = document.createElement("b"); mb.textContent = "model ";
        ml.append(mb, "not recorded — the transcript did not name one, or it was indexed before models were read");
        line.after(ml);
      }
    }
    const more = document.getElementById("panel-more");
    let nbs;
    if (state.tl.on) {
      // In a replay the canvas is "as of a moment", and a node's live neighborhood is not:
      // a session's would bring in turns from after the slider. Read the node, list what
      // the frame already connects it to, and add nothing.
      if (center) centerOn(id);
      const ids = new Set();
      for (const e of state.edges) { if (e.from === id) ids.add(e.to); else if (e.to === id) ids.add(e.from); }
      nbs = [...ids].map((i) => state.nodes.get(i)).filter(Boolean);
      more.hidden = false;
      more.textContent = "As of this moment in the replay — close the timeline for the whole neighborhood.";
    } else {
      // expand neighbors on click — this is the anti-hairball "neighbor-first" call
      const sub = await api(`/v1/graph/neighbors?id=${encodeURIComponent(id)}&depth=1&limit=${NEIGHBOR_LIMIT}`);
      if (view !== state.view) return; // the canvas was replaced while this was in flight
      setGraph(sub, true, id);
      if (center) centerOn(id);
      nbs = (sub.nodes || []).filter((x) => x.id !== id);
      // Say when this is a part. `total` is the neighborhood before the server's cap.
      const total = sub.total == null ? nbs.length : sub.total;
      more.hidden = total <= nbs.length;
      more.textContent = `${nbs.length} of ${total.toLocaleString()} neighbors on the canvas — the most recently updated. Search to reach the rest.`;
    }
    const ul = document.getElementById("panel-neighbors"); ul.innerHTML = "";
    for (const nb of nbs.slice(0, 40)) {
      const li = document.createElement("li");
      li.innerHTML = `<span style="color:${color(nb.kind)}">●</span> ${esc(nb.label)}`;
      li.onclick = () => openNode(nb.id);
      ul.appendChild(li);
    }
  } catch (e) { banner("node load failed: " + e.message); }
}
document.getElementById("panel-x").onclick = () => (document.getElementById("panel").hidden = true);
document.getElementById("nav-back").onclick = () => go(-1);
document.getElementById("nav-fwd").onclick = () => go(1);
window.addEventListener("keydown", (e) => {
  if (!e.altKey || e.ctrlKey || e.metaKey) return;
  if (e.key === "ArrowLeft") { e.preventDefault(); go(-1); }
  else if (e.key === "ArrowRight") { e.preventDefault(); go(1); }
});

/* --- overview: what is in the whole graph, by kind --- */
// One row of an overview list. A real button when it does something, so it can be reached
// and pressed from the keyboard; plain text when there is nothing to open.
function ovRow(label, right, title, onOpen) {
  const li = document.createElement("li");
  const row = document.createElement(onOpen ? "button" : "div");
  row.className = "ov-row";
  if (onOpen) { row.type = "button"; row.onclick = onOpen; }
  row.title = title;
  const a = document.createElement("span"); a.className = "ov-label"; a.textContent = label;
  const b = document.createElement("span"); b.className = "ov-deg"; b.textContent = right;
  row.append(a, b); li.appendChild(row);
  return li;
}
// "Agents": who the memory came from — sessions and turns per agent, the models each ran,
// and (for a period) the commits made while its sessions were open.
function agentBlock(container, agents, headTag) {
  if (!agents.length) return;
  const h = document.createElement(headTag);
  if (headTag === "div") h.className = "ov-head";
  h.textContent = "Agents";
  container.appendChild(h);
  const ul = document.createElement("ul"); ul.className = "ov-top";
  const plural = (n, w) => `${n.toLocaleString()} ${w}${n === 1 ? "" : "s"}`;
  for (const a of agents) {
    const row = ovRow(agentInfo(a.agent).name, `${plural(a.sessions, "session")} · ${plural(a.turns, "turn")}`, a.agent, null);
    row.firstChild.firstChild.prepend(agentBadge(a.agent));
    ul.appendChild(row);
    const sub = (label, right, title) => { const li = ovRow(label, right, title, null); li.className = "ov-sub"; ul.appendChild(li); };
    for (const m of a.models) sub(m.model, plural(m.turns, "turn"), `${m.model} wrote ${plural(m.turns, "turn")}`);
    if (!a.models.length && a.turns) sub("model not recorded", "", "The transcript did not name a model, or it was indexed before models were read. Run lore index --full to read them.");
    if (a.commits_during != null) {
      sub("commits during its sessions", a.commits_during.toLocaleString(),
        "Commits made while one of this agent's sessions was open. During, not by: git records an author, not an agent.");
    }
  }
  container.appendChild(ul);
}

async function loadOverview() {
  const d = await api("/v1/summary?top=5");
  document.getElementById("overview-total").textContent =
    `${d.nodes.toLocaleString()} nodes · ${d.edges.toLocaleString()} edges in the graph`;
  const wrap = document.getElementById("overview-kinds"); wrap.innerHTML = "";
  if (d.agents && d.agents.length) {
    const sec = document.createElement("section"); sec.className = "ov-kind";
    agentBlock(sec, d.agents, "div");
    wrap.appendChild(sec);
  }
  const max = Math.max(1, ...d.kinds.map((k) => k.count));
  for (const k of d.kinds) {
    const sec = document.createElement("section"); sec.className = "ov-kind";
    sec.innerHTML =
      `<div class="ov-head"><span><span style="color:${color(k.kind)}">●</span> ${esc(k.kind)}</span><b>${k.count.toLocaleString()}</b></div>` +
      `<div class="ov-bar"><span style="width:${(k.count / max) * 100}%;background:${color(k.kind)}"></span></div>`;
    const ul = document.createElement("ul"); ul.className = "ov-top";
    for (const n of k.top) {
      ul.appendChild(ovRow(n.label, n.degree.toLocaleString(), `${n.label} — ${n.degree.toLocaleString()} link(s)`,
        () => openNode(n.id, { center: true })));
    }
    sec.appendChild(ul); wrap.appendChild(sec);
  }
}
function setOverview(open) {
  document.getElementById("overview").hidden = !open;
  document.getElementById("overview-btn").setAttribute("aria-expanded", String(open));
  if (open) { loadOverview().catch((e) => banner("overview failed: " + e.message)); loadMoment(); }
}
document.getElementById("overview-btn").onclick = () => setOverview(document.getElementById("overview").hidden);
document.getElementById("overview-x").onclick = () => setOverview(false);

async function doSearch() {
  const q = document.getElementById("q").value.trim();
  if (!q) return;
  closeTimeline();
  try {
    const d = await api(`/v1/search?q=${encodeURIComponent(q)}&k=12`);
    if (d.degraded) banner("no vector index loaded — showing lexical matches (build with --features localmodel for semantic recall)");
    if (!d.results || !d.results.length) { banner("nothing recalled for: " + q); return; }
    // pull each hit's neighborhood so the canvas focuses the recalled subgraph
    state.nodes.clear(); state.edges = []; state.pos.clear(); state.vel.clear();
    // allSettled (not all): one failed neighbor fetch must not drop the whole batch —
    // the graph was already cleared above, so render whatever neighborhoods succeed.
    const settled = await Promise.allSettled(
      d.results.map((hit) => api(`/v1/graph/neighbors?id=${encodeURIComponent(hit.id)}&depth=1&limit=${SEARCH_NEIGHBOR_LIMIT}`))
    );
    for (const r of settled) if (r.status === "fulfilled") setGraph(r.value, true);
    await openNode(d.results[0].id);
  } catch (e) { banner("search failed: " + e.message); }
}
document.getElementById("q-btn").onclick = doSearch;
document.getElementById("q").addEventListener("keydown", (e) => { if (e.key === "Enter") doSearch(); });
document.getElementById("reload").onclick = () => {
  closeTimeline();
  boot();
  if (!document.getElementById("overview").hidden) loadOverview().catch(() => {});
};

/* --- timeline replay: the graph as of a moment, and that moment moving --- */
const tlEl = (id) => document.getElementById(id);
const fmtDate = (t) => new Date(t).toLocaleString(undefined, { year: "numeric", month: "short", day: "2-digit", hour: "2-digit", minute: "2-digit" });
const fmtDay = (t) => new Date(t).toLocaleDateString(undefined, { year: "numeric", month: "short", day: "2-digit" });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Replace the canvas with one frame, keeping the position of everything that is in both, so
// the picture moves instead of being redrawn. Arrivals open out from something they connect
// to that is already placed.
function applyFrame(g) {
  const keep = new Set((g.nodes || []).map((n) => n.id));
  for (const id of [...state.nodes.keys()]) {
    if (!keep.has(id)) { state.nodes.delete(id); state.pos.delete(id); state.vel.delete(id); state.born.delete(id); }
  }
  state.edges = g.edges || [];
  const partner = new Map();
  for (const e of state.edges) {
    if (!partner.has(e.from)) partner.set(e.from, e.to);
    if (!partner.has(e.to)) partner.set(e.to, e.from);
  }
  const t = performance.now();
  for (const n of g.nodes || []) {
    const fresh = !state.pos.has(n.id);
    state.nodes.set(n.id, n);
    if (fresh) { seed(n.id, state.pos.get(partner.get(n.id))); state.born.set(n.id, t); }
  }
  document.getElementById("stats").textContent = `${state.nodes.size} nodes · ${state.edges.length} edges`;
  renderFilters();
  reheat();
}

// Events per slice of the time axis, drawn over the slider: the history is bursty, and this
// is what tells you where dragging will find something.
function drawDensity() {
  const c = tlEl("tl-density"), ev = state.tl.events;
  const dpr = window.devicePixelRatio || 1, w = c.clientWidth, h = c.clientHeight;
  if (!w || !ev.length) return;
  c.width = w * dpr; c.height = h * dpr;
  const g = c.getContext("2d"); g.setTransform(dpr, 0, 0, dpr, 0, 0); g.clearRect(0, 0, w, h);
  const t0 = ev[0].t, span = Math.max(1, ev[ev.length - 1].t - t0);
  // Each bar is stacked by who: one segment per agent in that agent's colour, and commits —
  // which are nobody's turn — in grey underneath. Bars the cursor has passed are solid.
  const n = Math.max(20, Math.floor(w / 5)), bins = Array.from({ length: n }, () => new Map());
  const keys = new Set();
  for (const e of ev) {
    const k = e.agent || "", b = bins[Math.min(n - 1, Math.floor(((e.t - t0) / span) * n))];
    b.set(k, (b.get(k) || 0) + 1); keys.add(k);
  }
  const order = [...keys].sort(); // "" (no agent) first, so it sits at the bottom
  const total = (b) => { let s = 0; for (const v of b.values()) s += v; return s; };
  const max = Math.max(1, ...bins.map(total)), bw = w / n;
  const cur = state.tl.i >= 0 ? Math.min(n - 1, Math.floor(((ev[state.tl.i].t - t0) / span) * n)) : -1;
  for (let i = 0; i < n; i++) {
    const sum = total(bins[i]);
    if (!sum) continue;
    const bh = Math.max(2, (sum / max) * (h - 2));
    g.globalAlpha = i <= cur ? 1 : 0.35;
    let y = h;
    for (const k of order) {
      const c = bins[i].get(k);
      if (!c) continue;
      const seg = (c / sum) * bh;
      g.fillStyle = k ? agentInfo(k).color : "#6b7684";
      g.fillRect(i * bw + 0.5, y - seg, Math.max(1, bw - 1), seg);
      y -= seg;
    }
  }
  g.globalAlpha = 1;
}

async function tlGoto(i) {
  const tl = state.tl, ev = tl.events;
  if (!ev.length) return;
  i = Math.max(0, Math.min(ev.length - 1, i));
  // events that share a timestamp arrive together — a frame is "as of a moment"
  while (i + 1 < ev.length && ev[i + 1].t === ev[i].t) i++;
  tl.i = i;
  const e = ev[i];
  tlEl("tl-range").value = String(e.t);
  tlEl("tl-date").textContent = fmtDate(e.t);
  const by = e.agent ? ` · ${esc(agentInfo(e.agent).name)}${e.model ? " · " + esc(e.model) : ""}` : "";
  tlEl("tl-what").innerHTML = `<span style="color:${color(e.kind)}">●</span> ${esc(e.kind)}${by} · ${esc(e.label)}`;
  tlEl("tl-count").textContent = `${(i + 1).toLocaleString()} / ${ev.length.toLocaleString()}`;
  drawDensity();
  const fanout = tl.tail <= 40 ? 10 : tl.tail <= 100 ? 6 : 3;
  const req = ++tl.req;
  try {
    const g = await api(`/v1/history/frame?since=${ev[0].t}&until=${e.t}&tail=${tl.tail}&fanout=${fanout}`);
    if (req !== tl.req || !tl.on) return; // a later move overtook this one
    applyFrame(g);
    state.hot = e.id;
    showCard(e.id);
    loadMoment();
  } catch (err) { tlStop(); banner("timeline frame failed: " + err.message); }
}
// Largest index whose event is at or before `t`.
function tlIndexAt(t) {
  const ev = state.tl.events; let lo = 0, hi = ev.length - 1, ans = 0;
  while (lo <= hi) { const m = (lo + hi) >> 1; if (ev[m].t <= t) { ans = m; lo = m + 1; } else hi = m - 1; }
  return ans;
}
function tlStop() {
  state.tl.playing = false;
  tlEl("tl-play").textContent = "▶"; tlEl("tl-play").setAttribute("aria-label", "Play");
}
// Playback steps event to event rather than through clock time: the history is weeks long
// with nothing in most hours, and real-time-scaled playback is mostly a still picture.
async function tlPlay() {
  const tl = state.tl;
  if (tl.playing) return;
  if (tl.i >= tl.events.length - 1) await tlGoto(0);
  tl.playing = true;
  // This run's own token: pause then play inside one 700 ms wait leaves the old loop asleep
  // with `playing` true again when it wakes, and two loops would step the cursor together.
  const run = (tl.run = {});
  tlEl("tl-play").textContent = "❚❚"; tlEl("tl-play").setAttribute("aria-label", "Pause");
  while (tl.playing && tl.on) {
    await sleep(700 / tl.speed);
    if (!tl.playing || !tl.on || tl.run !== run) break;
    if (tl.i >= tl.events.length - 1) { tlStop(); break; }
    await tlGoto(tl.i + 1);
  }
}
// `datetime-local` speaks local wall time to the minute, with no zone.
function toLocalInput(t) {
  const d = new Date(t), p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`;
}
// Replay only the events between two moments. The slider, the counter and playback then run
// over that period, and a frame's trailing window stops at its start.
async function tlSetPeriod(from, to) {
  const tl = state.tl, all = tl.all;
  if (!all.length) return;
  const first = all[0].t, last = all[all.length - 1].t;
  from = Math.max(first, Math.min(from, last)); to = Math.max(first, Math.min(to, last));
  if (from > to) [from, to] = [to, from];
  tlStop();
  tl.events = all.filter((e) => e.t >= from && e.t <= to);
  tlEl("tl-since").value = toLocalInput(from); tlEl("tl-until").value = toLocalInput(to);
  const note = tl.events.length === all.length
    ? `${all.length.toLocaleString()} events`
    : `${tl.events.length.toLocaleString()} of ${all.length.toLocaleString()} events in this period`;
  tlEl("tl-period-note").textContent = tl.cut ? `${note} · ${tl.cut}` : note;
  tlEl("tl-from").textContent = fmtDate(from); tlEl("tl-to").textContent = fmtDate(to);
  if (!tl.events.length) {
    // Nothing happened in it. Say so and empty the canvas rather than leave the last frame up.
    tl.i = -1; tl.req++;
    applyFrame({ nodes: [], edges: [] });
    tlEl("tl-date").textContent = "—"; tlEl("tl-what").textContent = "nothing happened in this period";
    tlEl("tl-count").textContent = "0 / 0";
    hideCard(); loadMoment();
    const c = tlEl("tl-density"); c.getContext("2d").clearRect(0, 0, c.width, c.height);
    return;
  }
  const r = tlEl("tl-range");
  r.min = String(tl.events[0].t); r.max = String(tl.events[tl.events.length - 1].t);
  await tlGoto(0);
}
// Presets count back from the newest event, not from today: "the last 7 days" of a graph
// indexed a month ago should be its last 7 days, not an empty week.
tlEl("tl-preset").onchange = (e) => {
  const all = state.tl.all; if (!all.length) return;
  const last = all[all.length - 1].t, v = e.target.value;
  if (v === "all") tlSetPeriod(all[0].t, last);
  else if (v !== "custom") tlSetPeriod(last - Number(v) * 86400000, last);
};
function tlCustomPeriod() {
  const a = new Date(tlEl("tl-since").value).getTime(), b = new Date(tlEl("tl-until").value).getTime();
  if (Number.isNaN(a) || Number.isNaN(b)) return; // half-typed
  tlEl("tl-preset").value = "custom";
  tlSetPeriod(a, b + 59999); // "to 14:05" includes the whole of that minute
}
tlEl("tl-since").onchange = tlCustomPeriod;
tlEl("tl-until").onchange = tlCustomPeriod;

async function openTimeline() {
  const tl = state.tl;
  const view = ++state.view;
  try {
    const d = await api("/v1/history");
    if (view !== state.view) return; // a search or reload happened while the history loaded
    if (!d.events.length) { banner("no dated history in this graph yet — index some sessions or a repo with commits."); return; }
    tl.all = d.events; tl.on = true; tl.i = -1;
    tl.cut = d.total > d.events.length ? `latest ${d.events.length.toLocaleString()} of ${d.total.toLocaleString()} events loaded` : "";
    const first = d.events[0].t, last = d.events[d.events.length - 1].t;
    for (const id of ["tl-since", "tl-until"]) { tlEl(id).min = toLocalInput(first); tlEl(id).max = toLocalInput(last); }
    tlEl("tl-preset").value = "all";
    tlEl("timeline").hidden = false;
    tlEl("timeline-btn").setAttribute("aria-expanded", "true");
    document.getElementById("panel").hidden = true;
    resize(); // the bar took height from the stage
    state.nodes.clear(); state.edges = []; state.pos.clear(); state.vel.clear(); state.born.clear();
    state.cam.x = 0; state.cam.y = 0;
    state.card.muted = false;
    setOverview(true); // the replay's running totals live there
    await tlSetPeriod(first, last);
  } catch (e) { banner("could not load the timeline: " + e.message); }
}
// Leave replay without deciding what the canvas shows next — the caller does (search, reload).
function closeTimeline() {
  state.view++; // also cancels a timeline that is still opening, which `on` does not know about
  if (!state.tl.on) return false;
  tlStop(); state.tl.on = false; state.tl.req++;
  tlEl("timeline").hidden = true;
  tlEl("timeline-btn").setAttribute("aria-expanded", "false");
  state.born.clear();
  hideCard(); document.getElementById("overview-moment").hidden = true;
  resize();
  return true;
}
tlEl("timeline-btn").onclick = () => { if (closeTimeline()) boot(); else openTimeline(); };
tlEl("tl-x").onclick = () => { if (closeTimeline()) boot(); };
tlEl("tl-play").onclick = () => (state.tl.playing ? tlStop() : tlPlay());
tlEl("tl-prev").onclick = () => { tlStop(); const ev = state.tl.events; let i = state.tl.i; const t = ev[i] && ev[i].t; while (i > 0 && ev[i].t === t) i--; tlGoto(i); };
tlEl("tl-next").onclick = () => { tlStop(); tlGoto(state.tl.i + 1); };
tlEl("tl-range").addEventListener("input", (e) => { tlStop(); tlGoto(tlIndexAt(Number(e.target.value))); });
tlEl("tl-speed").onchange = (e) => { state.tl.speed = Number(e.target.value) || 1; };
tlEl("tl-tail").onchange = (e) => { state.tl.tail = Number(e.target.value) || 40; if (state.tl.on) tlGoto(state.tl.i); };
window.addEventListener("resize", () => { if (state.tl.on) drawDensity(); });

/* --- the timeline's running context, at the top of the overview --- */
// Everything from the start of the period to the cursor: how much changed, where, and who.
// A frame shows the tail of the history; this counts all of it so far.
let momentReq = 0;
async function loadMoment() {
  const box = document.getElementById("overview-moment"), tl = state.tl;
  if (!tl.on) { box.hidden = true; return; }
  if (document.getElementById("overview").hidden) return; // nobody is looking; skip the request
  const ev = tl.events;
  if (!ev.length || tl.i < 0) {
    box.hidden = false; box.innerHTML = `<h3>Timeline · so far</h3><div class="ov-note">Nothing happened in this period.</div>`;
    return;
  }
  const req = ++momentReq;
  let d;
  try { d = await api(`/v1/history/context?since=${ev[0].t}&until=${ev[tl.i].t}&top=6`); }
  catch { return; } // commentary, not the replay: a failed request leaves the last one up
  if (req !== momentReq || !tl.on) return;
  const n = (k) => (d.events[k] || 0).toLocaleString();
  const stat = (v, label) => `<div class="ov-stat"><b>${v}</b><span>${label}</span></div>`;
  const sized = d.sized_commits > 0;
  let html = `<h3>Timeline · so far</h3><div class="ov-span">${esc(fmtDate(ev[0].t))} → ${esc(fmtDate(ev[tl.i].t))}</div>` +
    `<div class="ov-stats">${stat(d.commits.toLocaleString(), "commits")}${stat(d.files_touched.toLocaleString(), "files touched")}` +
    stat(sized ? `<span class="ins">+${d.insertions.toLocaleString()}</span> <span class="del">−${d.deletions.toLocaleString()}</span>` : "—", "lines") +
    `${stat(n("session"), "sessions")}${stat(n("turn"), "turns")}${stat(n("decision"), "decisions")}</div>`;
  if (d.commits && !sized) html += `<div class="ov-note">Line counts are not in this graph yet — run <code>lore index</code> again to record them.</div>`;
  else if (sized && d.sized_commits < d.commits) html += `<div class="ov-note">Lines counted for ${d.sized_commits.toLocaleString()} of ${d.commits.toLocaleString()} commits.</div>`;
  box.innerHTML = html;
  const list = (title, rows, right) => {
    if (!rows.length) return;
    const h = document.createElement("h4"); h.textContent = title; box.appendChild(h);
    const ul = document.createElement("ul"); ul.className = "ov-top";
    for (const r of rows) {
      ul.appendChild(ovRow(r.label, right(r), r.path || r.label,
        r.id ? () => { tlStop(); openNode(r.id, { center: true }); } : null));
    }
    box.appendChild(ul);
  };
  list("Most changed files", d.top_files, (r) => `${r.commits.toLocaleString()} commit${r.commits === 1 ? "" : "s"}`);
  list("Who", d.authors, (r) => `${r.commits.toLocaleString()} commit${r.commits === 1 ? "" : "s"}`);
  list("Decisions", d.decisions, () => "");
  agentBlock(box, d.agents || [], "h4");
  box.hidden = false;
}

/* --- the event card: a commit's message and size, beside its node --- */
// Two levels on purpose. Collapsed is what you can take in while the replay is moving — who,
// when, the subject, how big. "More" adds the rest of the message and the paths; the whole
// diff is not here at all.
const CARD_FILES = 12;
// A commit body is hard-wrapped at 72 columns for a terminal; in a narrower card every line
// wraps again and breaks in two places. Join the lines of a plain paragraph and let the card
// wrap it once. Anything that looks laid out on purpose — a list, an indented block, a
// trailer — keeps its lines.
function reflow(msg) {
  return msg.split(/\n\s*\n/).map((para) => {
    const lines = para.split("\n");
    const laidOut = lines.some((l) => /^(\s{2,}|[-*+] |\d+[.)] |[A-Za-z-]+: \S)/.test(l));
    return laidOut ? para : lines.map((l) => l.trim()).join(" ");
  }).join("\n\n");
}
// `req++`: a node fetch still in flight for this card must not bring it back once dismissed.
function hideCard() { state.card.id = null; state.card.req++; document.getElementById("card").hidden = true; }
async function showCard(id, known) {
  const c = state.card;
  if (c.muted) return;
  const req = ++c.req;
  let n = known;
  if (!n) { try { n = (await api(`/v1/node/${encodeURIComponent(id)}`)).node; } catch { return; } }
  if (req !== c.req || !n) return;
  c.id = id; c.node = n;
  // The commit's own path list when the index recorded one: it includes files the commit
  // deleted and files the index never read, which no edge can reach.
  const stored = n.attrs && n.attrs.changed_paths;
  c.files = stored ? stored.split("\n").filter(Boolean) : null;
  renderCard();
  if (c.more && !c.files) loadCardFiles();
}
function renderCard() {
  const c = state.card, n = c.node, el = document.getElementById("card");
  if (!n) return;
  const a = n.attrs || {}, when = fmtDate(n.first_seen_ms);
  const dot = `<span style="color:${color(n.kind)}">●</span>`;
  const text = n.body || n.summary || n.label || "";
  let html;
  if (n.kind === "commit") {
    const files = a.files_changed != null ? Number(a.files_changed) : null;
    const sized = a.insertions != null && a.deletions != null;
    const size = [
      files != null ? `<b>${files.toLocaleString()}</b> file${files === 1 ? "" : "s"}` : "",
      sized ? `<span class="ins">+${Number(a.insertions).toLocaleString()}</span> <span class="del">−${Number(a.deletions).toLocaleString()}</span>` : "",
    ].filter(Boolean).join(" · ") || "size not recorded — run <code>lore index</code> again";
    html = `<div class="card-head">${dot} <b>${esc(n.label)}</b> · ${esc(a.author || "unknown author")} · ${esc(when)}</div>` +
      `<div class="card-subject">${esc(text)}</div><div class="card-size">${size}</div>`;
    if (c.more) {
      // the message minus its subject line, which is already shown
      const rest = (a.message || "").split("\n").slice(1).join("\n").trim();
      html += `<div class="card-extra">${rest ? `<pre class="card-msg">${esc(reflow(rest))}</pre>` : ""}<ul class="card-files" id="card-files"><li>loading files…</li></ul></div>`;
    }
  } else {
    const who = agentText(n);
    html = `<div class="card-head">${dot} ${esc(n.kind)}${who ? " · " + esc(who) : ""} · ${esc(when)}</div><div class="card-subject">${esc(c.more ? text : (n.summary || text))}</div>`;
  }
  document.getElementById("card-body").innerHTML = html;
  el.classList.toggle("more", c.more);
  const more = document.getElementById("card-more");
  more.textContent = c.more ? "Less" : "More"; more.setAttribute("aria-expanded", String(c.more));
  // nothing more to show for a short non-commit
  more.hidden = n.kind !== "commit" && !(n.body && n.body !== (n.summary || n.body));
  if (c.more && c.files) fillCardFiles();
  el.hidden = false;
}
async function loadCardFiles() {
  const c = state.card, id = c.id;
  if (!c.node || c.node.kind !== "commit") return;
  try {
    const sub = await api(`/v1/graph/neighbors?id=${encodeURIComponent(id)}&depth=1&limit=2000`);
    if (c.id !== id) return;
    c.files = (sub.nodes || []).filter((x) => x.kind === "file").map((x) => (x.attrs && x.attrs.path) || x.label).sort();
    fillCardFiles();
  } catch { /* the card is still right without the list */ }
}
function fillCardFiles() {
  const ul = document.getElementById("card-files"), c = state.card;
  if (!ul || !c.files) return;
  const total = Number((c.node.attrs || {}).files_changed);
  const shown = c.files.slice(0, CARD_FILES);
  // Built as nodes, never as markup: a path is whatever a repository says it is, and one
  // with a quote in it would otherwise close the attribute it was written into.
  const row = (text, title, plain) => {
    const li = document.createElement("li");
    if (title) li.title = title;
    if (plain) li.className = "card-note";
    li.textContent = text;
    return li;
  };
  // rtl + ellipsis keeps the end of a long path — the file name — and trims the start; the
  // left-to-right mark keeps a leading "." or "/" from being moved to the other end
  ul.replaceChildren(...shown.map((p) => row("\u200e" + p, p, false)));
  const rest = (Number.isFinite(total) ? Math.max(total, c.files.length) : c.files.length) - shown.length;
  if (rest > 0) ul.appendChild(row(`… and ${rest.toLocaleString()} more`, "", true));
  if (!shown.length) {
    ul.replaceChildren(row("no indexed files" + (Number.isFinite(total) && total ? ` (${total.toLocaleString()} changed outside the index)` : ""), "", true));
  }
}
// Keep the card beside its node as the layout and the camera move, flipping to the other
// side rather than leaving the stage.
function placeCard() {
  const c = state.card, el = document.getElementById("card");
  if (!c.id || el.hidden) return;
  const pos = state.pos.get(c.id);
  if (!pos) { el.style.visibility = "hidden"; return; } // its node left the canvas
  el.style.visibility = "";
  const p = toScreen(pos), w = el.offsetWidth, h = el.offsetHeight, W = cv.clientWidth, H = cv.clientHeight;
  let x = p.x + 16, y = p.y + 16;
  if (x + w > W - 8) x = p.x - 16 - w;
  if (y + h > H - 8) y = p.y - 16 - h;
  x = Math.max(8, Math.min(W - w - 8, x)); y = Math.max(8, Math.min(H - h - 8, y));
  el.style.transform = `translate(${Math.round(x)}px, ${Math.round(y)}px)`;
}
document.getElementById("card-x").onclick = () => { state.card.muted = state.tl.on; hideCard(); };
document.getElementById("card-more").onclick = () => {
  state.card.more = !state.card.more;
  renderCard();
  if (state.card.more && !state.card.files) loadCardFiles();
};

/* --- resizable side panels --- */
// `side` is the stage edge the panel is attached to; dragging the handle away from that edge
// widens it. The width is a CSS variable on the stage, remembered per browser.
function makeResizable(handleId, cssVar, side, dflt) {
  const handle = document.getElementById(handleId), stage = handle.parentElement, key = "lore." + cssVar;
  const clamp = (w) => Math.round(Math.max(220, Math.min(stage.clientWidth * 0.7, w)));
  const set = (w, save) => {
    w = clamp(w); stage.style.setProperty(cssVar, w + "px");
    handle.setAttribute("aria-valuenow", String(w));
    if (save) { try { localStorage.setItem(key, String(w)); } catch { /* private mode: not remembered */ } }
    return w;
  };
  let cur = dflt;
  try { const saved = Number(localStorage.getItem(key)); if (saved > 0) cur = saved; } catch { /* as above */ }
  cur = set(cur, false);
  const widthAt = (clientX) => { const r = stage.getBoundingClientRect(); return side === "right" ? r.right - clientX : clientX - r.left; };
  handle.addEventListener("pointerdown", (e) => {
    e.preventDefault(); handle.setPointerCapture(e.pointerId);
    handle.classList.add("dragging"); document.body.classList.add("resizing");
  });
  handle.addEventListener("pointermove", (e) => { if (handle.hasPointerCapture(e.pointerId)) cur = set(widthAt(e.clientX), false); });
  const end = (e) => {
    if (!handle.classList.contains("dragging")) return;
    handle.classList.remove("dragging"); document.body.classList.remove("resizing");
    try { handle.releasePointerCapture(e.pointerId); } catch { /* already released */ }
    cur = set(cur, true);
  };
  handle.addEventListener("pointerup", end); handle.addEventListener("pointercancel", end);
  handle.addEventListener("dblclick", () => { cur = set(dflt, true); });
  handle.addEventListener("keydown", (e) => {
    // an arrow moves the handle the way it points, whichever side the panel is on
    const dir = e.key === "ArrowLeft" ? -1 : e.key === "ArrowRight" ? 1 : 0;
    if (!dir) return;
    e.preventDefault(); cur = set(cur + (side === "right" ? -dir : dir) * 24, true);
  });
  window.addEventListener("resize", () => { cur = set(cur, false); }); // a narrower window narrows the cap
}
makeResizable("panel-resizer", "--panel-w", "right", 360);
makeResizable("overview-resizer", "--overview-w", "left", 300);

// Which build this is, beside the name. Asked once; a server too old to say leaves it blank.
api("/v1/version").then((v) => {
  const el = document.getElementById("brand-version");
  el.textContent = "v" + v.version;
  el.title = `${v.name} ${v.version}` + (v.features.length ? ` · built with ${v.features.join(", ")}` : " · default build");
}).catch(() => {});

async function boot() {
  state.view++;
  resize();
  try { const g = await api("/v1/graph?limit=400"); setGraph(g, false); }
  catch (e) { banner("could not load graph: " + e.message + " — run `lore index` first, then `lore serve`."); }
}
boot();
draw();
