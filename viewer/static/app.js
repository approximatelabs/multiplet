"use strict";
// The run viewer: hand-written, no framework. The run's summary (/api/map/summary) is
// loaded once, and is the same size for a short run and a long one; pages render from
// it and fetch textures, agents, messages, transcripts, files and search on demand.
// The fleet map lives in fleet.js; this file has the shared pieces and the other pages.

const KINDS = ["shell", "plan", "talk", "think", "read", "wait", "branch", "error", "other"];
const KIND_NAME = { think: "thinking", shell: "shell", plan: "notes & todo", talk: "messaging", read: "reading",
  wait: "waiting", branch: "branching", error: "error", other: "other", result: "result written", write: "wrote to a volume",
  cancelled: "cancelled" };
// One palette everywhere: near-black, ivory linework, mint for files, orange only for messages.
const P = { bg: "#07090a", grid: "#141a19", hair: "#1f2725", line: "#2c3533", faint: "#3a4643", dim: "#6f7d78", muted: "#8b9792",
  ink: "#e8e9d6", mint: "#9fd3bc", signal: "#ff8a1f", alarm: "#ff3b2f" };
// A call the harness cancelled (a stop of the fleet) is not a failure: never alarm red.
const KIND_COLOR = { shell: P.ink, plan: P.mint, talk: P.signal, error: P.alarm, think: P.dim, read: P.faint, wait: P.faint, branch: P.faint, other: P.faint, cancelled: P.muted };

// Where the run's data API is: "api/" beside this page (multiplet view), or a base the
// serving page names, as the control plane's fleet console does for each fleet.
const API = document.querySelector('meta[name="multiplet-api"]')?.content || "api/";
const CONSOLE = document.querySelector('meta[name="multiplet-console"]')?.content || null;
// The fleet's name, when the serving page knows it and the run folder only has the fleet id.
const NAME = document.querySelector('meta[name="multiplet-name"]')?.content || null;

let RUN = null;        // the run summary
let AG = [];           // agents, by index
let BY = {};           // agent id -> index
let pageCleanup = null;  // set by a page that holds listeners or timers
let LIVE = null;         // a live run: the latest poll (states, calls in flight, what changed)

// ---------- helpers ----------
const $ = (sel, root = document) => root.querySelector(sel);
function h(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k === "class") e.className = v;
    else if (k === "style" && typeof v === "object") Object.assign(e.style, v);
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (k === "html") e.innerHTML = v;
    else e.setAttribute(k, v === true ? "" : v);
  }
  for (const kid of kids.flat(Infinity)) if (kid != null && kid !== false) e.append(kid.nodeType ? kid : document.createTextNode(String(kid)));
  return e;
}
const fmt = n => n == null ? "–" : n >= 1e9 ? (n / 1e9).toFixed(1) + "B" : n >= 1e6 ? (n / 1e6).toFixed(n >= 1e7 ? 0 : 1) + "M"
  : n >= 1e4 ? Math.round(n / 1e3) + "k" : n >= 1e3 ? (n / 1e3).toFixed(1) + "k" : String(Math.round(n));
// one formatter: toLocaleString builds one per call, and the map formats numbers every frame
const COMMA = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });
const comma = n => COMMA.format(Math.round(n));
const usd = micro => "$" + (micro / 1e6).toFixed(micro >= 1e8 ? 0 : 2);
const bytes = n => n < 1024 ? n + " B" : n < 1 << 20 ? (n / 1024).toFixed(1) + " KiB" : n < 1 << 30 ? (n / 1048576).toFixed(1) + " MiB" : (n / 1073741824).toFixed(2) + " GiB";
const clock = s => { if (s == null || !Number.isFinite(s)) return "–"; s = Math.max(0, Math.floor(s)); const m = Math.floor(s / 60), x = s % 60; return m >= 60 ? `${Math.floor(m / 60)}:${String(m % 60).padStart(2, "0")}:${String(x).padStart(2, "0")}` : `${m}:${String(x).padStart(2, "0")}`; };
const dur = s => s >= 3600 ? `${Math.floor(s / 3600)} h ${Math.round(s % 3600 / 60)} min` : `${Math.round(s / 60)} min`;
const esc = s => String(s).replace(/[&<>"]/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
// A failed request throws an Error with its HTTP status (0: no answer at all) and the
// seconds the server asked to wait before asking again (Retry-After), if it said.
async function api(path) {
  const r = await fetch(API + path).catch(e => { throw Object.assign(new Error(e.message || "no answer"), { status: 0 }); });
  if (r.status === 401 && CONSOLE) { location.href = CONSOLE; throw new Error("sign in to the console"); }
  if (!r.ok) {
    const body = await r.json().catch(() => ({})), err = body.error;
    const e = new Error((err && (err.message || (typeof err === "string" ? err : ""))) || r.statusText || `HTTP ${r.status}`);
    e.status = r.status;
    e.retryAfter = +(r.headers.get("Retry-After") || body.retry_after || (err && err.details && err.details.retry_after_s) || 0);
    throw e;
  }
  return r.json();
}
function bsearch(arr, t) { let lo = 0, hi = arr.length; while (lo < hi) { const m = (lo + hi) >> 1; if (arr[m] <= t) lo = m + 1; else hi = m; } return lo; }
// width: pass it when drawing many canvases of one width, so each does not force a layout
function canvas(c, height, width) {
  const w = width || c.clientWidth || c.parentElement.clientWidth, r = devicePixelRatio || 1;
  c.style.height = height + "px"; c.width = w * r; c.height = height * r;
  const x = c.getContext("2d"); x.scale(r, r); x.w = w; x.h = height;
  x.font = "10px 'IBM Plex Mono', monospace"; x.textBaseline = "middle";
  return x;
}
const tip = $("#tip");
function showTip(e, html) { tip.innerHTML = html; tip.style.display = "block"; tip.style.left = Math.min(e.clientX + 14, innerWidth - 380) + "px"; tip.style.top = (e.clientY + 14) + "px"; }
function hideTip() { tip.style.display = "none"; }
// what a tool call does, as the map classifies it (multiplet_archive.fleetmap.KINDS)
function toolKind(name) {
  return ({ shell: "shell", wait_process: "wait", wait_file: "wait", wait: "wait", set_notes: "plan", set_todo: "plan", notes: "plan",
    todo: "plan", send_message: "talk", send_channel_message: "talk", create_channel: "talk", join_channel: "talk",
    leave_channel: "talk", list_channels: "talk", read_event: "read", search_history: "read", branch: "branch", return: "branch",
    branch_return: "branch" })[name] || "other";
}
const tplus = t => "T+" + clock(t);

// ---------- shared components ----------
// a strip of readouts, the same as the fleet map's header
function readouts(title, sub, cells, tools) {
  return h("div", { class: "ro" },
    h("div", { class: "ro-title" }, h("span", {}, sub), h("b", {}, title)),
    cells.map(([label, value, note]) => h("div", { class: "ro-cell" }, h("span", {}, label), h("b", {}, value), note ? h("i", {}, note) : null)),
    tools ? h("div", { class: "ro-tools" }, tools) : null);
}
function panel(title, note, ...kids) {
  return h("section", { class: "pn" }, h("header", {}, h("span", {}, title), note ? h("i", {}, note) : null), ...kids);
}
// horizontal hairline bars
function bars(items, color = P.ink, format = comma) {
  const max = Math.max(...items.map(i => i[1]), 1);
  return h("div", { class: "hb" }, items.map(([name, v, href]) => h(href ? "a" : "div", { class: "hb-row", href },
    h("span", { class: "hb-name", title: name }, name), h("span", { class: "hb-track" }, h("i", { style: { width: (100 * v / max) + "%", background: color } })),
    h("span", { class: "hb-v" }, format(v)))));
}
// time axis ticks along the bottom of a chart drawn over [0, D]
function axis(x, D, y, left = 0) {
  const w = x.w - left, step = [60, 120, 300, 600, 900, 1800, 3600, 7200].find(s => w / (D / s) >= 70) || 7200;
  x.fillStyle = P.dim;
  for (let t = 0; t <= D; t += step) { const px = left + t / D * w; x.fillRect(px, y - 4, 1, 4); x.fillText(tplus(t), px + 3, y + 7); }
}

// ---------- data ----------
function prepare(run) {
  RUN = run; AG = run.agents; BY = Object.fromEntries(AG.map((a, i) => [a.id, i]));
  SPARKS = null;
  for (const k of Object.keys(DETAIL)) delete DETAIL[k];
  if (NAME) run.run.name = NAME;
}
// The span a summary's telemetry bins cover: the run, or for a live run a horizon past now.
const teleSpan = () => RUN.telemetry_span || RUN.run.duration || 1;
const texSpan = () => RUN.map.horizon || RUN.run.duration || 1;

// ---------- live ----------
// A live run is polled: /api/live answers when anything changed after the version the
// page has (or after 10 s), with states, calls in flight and which tiles to refetch.
const liveSubs = new Set();
function liveSubscribe(fn) { liveSubs.add(fn); return () => liveSubs.delete(fn); }
// a fleet that is not running keeps its now at its last activity
function liveNow() {
  if (LIVE && Number.isFinite(LIVE.now)) {
    return LIVE.now + (LIVE.frozen ? 0 : Math.max(0, (performance.now() - (LIVE.recv || performance.now())) / 1000));
  }
  return Number.isFinite(RUN?.run?.duration) ? RUN.run.duration : 0;
}
const sleep = ms => new Promise(r => setTimeout(r, ms));
async function livePoll() {
  let since = (RUN.live && RUN.live.version) || 0, failures = 0, lastSummary = performance.now();
  for (;;) {
    const asked = performance.now();
    try {
      const r = await fetch(`${API}live?since=${since}&wait=10`);
      if (!r.ok) throw new Error(`HTTP ${r.status}`);  // a slow or reopening node: try again shortly
      const p = await r.json();
      // A "default" source switches from the live run folder to the saved archive once packing
      // finishes; the archive's /api/live answers {"live":false}. Reload onto the finalized run
      // instead of looping with stale LIVE.now and unfrozen clock drift.
      if (p && p.live === false) { location.reload(); return; }
      p.recv = performance.now();
      if (!Number.isFinite(p.now) && LIVE && Number.isFinite(LIVE.now)) p.now = LIVE.now;
      if (p.n && p.n !== AG.length) { location.reload(); return; }  // the fleet grew: start again
      LIVE = p; since = p.version; failures = 0;
      liveBadge();
      for (const fn of [...liveSubs]) fn(p);
      if (performance.now() - lastSummary > 15000) { lastSummary = performance.now(); refreshSummary(); }
    } catch (e) { failures++; liveBadge(true); await sleep(Math.min(10000, 1000 * failures)); }
    const cadence = LIVE && LIVE.frozen ? 5000 : 1000;
    await sleep(Math.max(0, cadence - (performance.now() - asked)));
  }
}
// the summary (agents, totals, telemetry) again; pages that draw from it repaint, keeping their scroll
async function refreshSummary() {
  const run = await api("map/summary").catch(() => null);
  if (!run || run.agents.length !== AG.length) return;
  prepare(run);
  const page = location.hash.replace(/^#\/?/, "").split(/[/?]/)[0] || "fleet";
  if (page === "report" || page === "agents") { const y = scrollY; route(true); scrollTo(0, y); }
}
function liveBadge(lost) {
  const b = $("#livebadge"); if (!RUN.live) return;
  const p = LIVE || {}, quiet = p.last && p.last.length ? p.now - Math.max(...p.last.map(v => v == null ? -1e9 : v)) : 0;
  b.className = "live-badge on" + (lost ? " lost" : "");
  b.textContent = lost ? "connection lost" : p.catching_up ? `catching up ${Math.round(100 * p.catching_up.done / Math.max(1, p.catching_up.total))}%`
    : p.frozen ? `live · ${p.phase || "stopped"}` : quiet > 300 ? `live · quiet ${dur(quiet)}` : "live";
  b.classList.toggle("frozen", !!p.frozen);
}
// Sparklines come from the coarsest texture: per agent and bin, RUN.map.cell bytes (model
// share << 4 | actions, a bitmask of the kinds of action, and maybe the waiting and tool shares).
let SPARKS = null;
function sparkData() {
  const L = RUN.map.levels[0];
  return SPARKS || (SPARKS = fetch(`${API}map/texture?level=${L}`).then(r => {
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.arrayBuffer();
  }).then(b => ({ L, data: new Uint8Array(b) })).catch(e => { SPARKS = null; throw e; }));
}
const DETAIL = {};
const agentDetail = id => DETAIL[id] || (DETAIL[id] = api("map/agent?id=" + encodeURIComponent(id)).catch(e => { delete DETAIL[id]; throw e; }));

// ---------- router ----------
const pages = { report, agents, agent, messages, outbox, files, search };  // metrics.js adds metrics
const ALIASES = { overview: "report", usage: "report", replay: "fleet" };
function route(keep) {
  if (!RUN) return;  // the summary has not arrived: the loading state stays (a resize or a link click before it)
  if (pageCleanup) { pageCleanup(); pageCleanup = null; }
  hideTip();
  const [path, query] = location.hash.replace(/^#\/?/, "").split("?");
  const parts = path.split("/").filter(Boolean).map(decodeURIComponent);
  const params = new URLSearchParams(query || "");
  const name = ALIASES[parts[0]] || parts[0] || "fleet";
  document.querySelectorAll("#nav a").forEach(a => a.classList.toggle("on", a.dataset.page === (name === "agent" ? "agents" : name)));
  document.body.classList.toggle("fullbleed", name === "fleet");
  const main = $("#main"); main.innerHTML = "";
  (pages[name] || pages.fleet)(main, parts.slice(1), params);
  if (!keep && !params.get("seq") && !params.get("line")) scrollTo(0, 0);
}
addEventListener("hashchange", route);
$("#topsearch").addEventListener("submit", e => { e.preventDefault(); const q = e.target.q.value.trim(); if (q) location.hash = "#/search?q=" + encodeURIComponent(q); });


// ---------- outbox ----------
// What the fleet's agents published for whoever drives it, and the requests (messages)
// they answer: outbox/log.jsonl. Filters live in the hash; a live run polls for more.
function outbox(main, _parts, params) {
  const filters = {};
  for (const k of ["agent", "kind", "reply_to"]) if (params.get(k)) filters[k] = params.get(k);
  const q = extra => new URLSearchParams({ ...filters, ...extra }).toString();
  const go = f => { location.hash = "#/outbox" + (Object.keys(f).length ? "?" + new URLSearchParams(f) : ""); };
  const head = h("div", { class: "ro" }), reqBox = h("div"), list = h("div", { class: "ob-list" });
  const form = h("form", { class: "ob-filter" },
    ["agent", "kind", "reply_to"].map(k => h("input", { name: k, placeholder: k === "reply_to" ? "reply to request" : k, value: filters[k] || "" })),
    h("button", {}, "filter"), Object.keys(filters).length ? h("a", { href: "#/outbox" }, "clear") : null);
  form.onsubmit = e => { e.preventDefault(); const f = {}; for (const k of ["agent", "kind", "reply_to"]) { const v = form[k].value.trim(); if (v) f[k] = v; } go(f); };
  main.append(head, panel("Requests", "messages sent to the fleet; click one for its replies", reqBox), panel("Entries", null, form, list));
  // an entry's files are guest paths in the fleet's writable volumes: each opens in its volume's folder
  const files = e => (e.files || []).map(p => { const f = folderOf(p); return f ? h("a", { class: "mono", href: "#/files/" + f }, p) : h("span", { class: "mono" }, p); });
  const row = e => h("div", { class: "ob-row" + (e.kind === "request" ? " req" : "") },
    h("span", { class: "mono dim" }, "#" + e.seq), h("span", { class: "mono dim" }, e.at.slice(11, 19)),
    e.agent === "operator" ? h("b", {}, "operator") : h("a", { href: "#/agent/" + encodeURIComponent(e.agent) }, e.agent),
    h("span", { class: "ob-kind" }, e.kind),
    e.reply_to ? h("a", { class: "mono dim", href: "#/outbox?reply_to=" + encodeURIComponent(e.reply_to) }, "↩ " + e.reply_to.slice(0, 13)) : h("span"),
    h("div", { class: "ob-body" }, e.text ? h("p", {}, e.text) : null,
      e.data != null ? h("pre", { class: "mono" }, JSON.stringify(e.data, null, 1).slice(0, 2000)) : null, files(e)));
  let after = 0, shown = 0, stopped = false, moreBusy = false;
  async function more() {
    if (stopped || moreBusy) return false;
    moreBusy = true;
    try {
      const page = await api("outbox?" + q({ after, limit: 200 })).catch(e => ({ error: e.message }));
      if (stopped) return false;
      if (page.error) { list.replaceChildren(h("p", { class: "dim mono" }, page.error)); return false; }
      for (const e of page.items) list.append(row(e));
      shown += page.items.length; after = page.next_after;
      head.replaceChildren(...readouts("Outbox", "run", [["entries", comma(page.head)], ["shown", comma(shown)]]).childNodes);
      if (!shown) list.replaceChildren(h("p", { class: "dim mono" }, "nothing published yet"));
      return page.items.length > 0 && after < page.head;
    } finally {
      moreBusy = false;
    }
  }
  async function requests() {
    const page = await api("outbox?kind=request&limit=200").catch(() => ({ items: [] }));
    if (stopped) return;
    const queue = [];
    reqBox.replaceChildren(...(page.items.length ? page.items.reverse().map(r => {
      const line = h("a", { class: "ob-req", href: "#/outbox?reply_to=" + encodeURIComponent(r.request_id) },
        h("span", { class: "mono dim" }, r.at.slice(11, 19)), h("span", {}, (r.text || "").slice(0, 160)), h("span", { class: "mono dim" }, "…"));
      queue.push([r.request_id, line]);
      return line;
    }) : [h("p", { class: "dim mono" }, "no requests yet")]));
    const pump = async () => {
      while (!stopped && queue.length) {
        const [reqId, line] = queue.shift();
        const v = await api("outbox/request?id=" + encodeURIComponent(reqId)).catch(() => null);
        if (stopped || !v) continue;
        line.lastChild.textContent = `${comma(v.answered)} / ${comma(v.targets)} answered · ${comma(v.replies)} replies`;
      }
    };
    await Promise.all(Array.from({ length: Math.min(6, queue.length) }, pump));
    if (stopped) return;
    if (filters.reply_to) {
      const v = await api("outbox/request?id=" + encodeURIComponent(filters.reply_to)).catch(() => null);
      if (stopped) return;
      if (v && v.pending.length) reqBox.append(h("p", { class: "mono dim" }, `not answered (${comma(v.pending.length)}${v.pending_truncated ? "+" : ""}): `,
        v.pending.slice(0, 64).map(id => h("a", { href: "#/agent/" + encodeURIComponent(id) }, id + " "))));
    }
  }
  (async () => { await volumesRecord(); while (!stopped && await more()); await requests(); })();
  if (RUN.live) {
    const timer = setInterval(() => { if (!stopped) more(); }, 2000);
    pageCleanup = () => { stopped = true; clearInterval(timer); };
  } else pageCleanup = () => { stopped = true; };
}
// ---------- report ----------
function report(main) {
  const r = RUN, T = r.T, D = r.run.duration;
  const q = p => p === 0.5 ? r.latency.p50 : r.latency.p95;
  main.append(readouts("Report", "run", [
    ["agents", comma(AG.length)], ["run", clock(D)], ["agent-hours", T.agentHours.toFixed(1)],
    ["model calls", comma(T.calls), `${(T.calls / (D / 60)).toFixed(0)} / min`],
    ["tokens in", fmt(T.input), `${Math.round(100 * T.cached / Math.max(1, T.input))}% cached`], ["tokens out", fmt(T.output)],
    ["cost", usd(T.cost), `${usd(T.cost / Math.max(1e-9, T.agentHours))} / agent-hour`],
    ["call latency", q(0.5).toFixed(1) + " s", `p95 ${q(0.95).toFixed(1)} s`],
    ["context summaries", comma(T.summaries), `${Math.round(100 * T.summaries / Math.max(1, T.calls))}% of calls`],
    ["messages", comma(T.messages)], ["commands", comma(T.commands)], ["volume files", comma(T.writes)],
  ]));
  const wrap = h("div", { class: "grid" }); main.append(wrap);

  const tele = h("canvas", { class: "tele" });
  wrap.append(panel("Telemetry", "click to open the fleet map at that moment", tele));
  requestAnimationFrame(() => telemetry(tele));

  // usage per named model: shown when the fleet ran more than one (a hybrid fleet)
  const models = Object.entries(r.models || {});
  if (models.length > 1) wrap.append(panel("Models", "usage per named model; cost as the provider reported it",
    h("table", { class: "tbl" }, h("tr", {}, ["name", "model", "agents", "calls", "tokens in", "tokens out", "cost"].map((l, i) => h("th", { class: i > 1 ? "r" : "" }, l))),
      models.map(([k, m]) => h("tr", {}, h("td", { class: "mono" }, m.profile || ""), h("td", { class: "mono dim" }, m.model || k),
        h("td", { class: "r" }, comma(m.agents)), h("td", { class: "r" }, comma(m.calls)), h("td", { class: "r" }, fmt(m.input_tokens)),
        h("td", { class: "r" }, fmt(m.output_tokens)), h("td", { class: "r" }, usd(m.cost_microdollars)))))));

  const lead = AG.map((a, i) => [a, i]).sort((x, y) => y[0].calls - x[0].calls);
  // A panel with nothing in it is left out (a run on a model that reports no cost drew fourteen
  // rows of $0.00; one whose agents ran no command drew two empty boxes): row() lays out the rest.
  const row = (...panels) => { const shown = panels.filter(Boolean); if (shown.length) wrap.append(shown.length === 1 ? shown[0] : h("div", { class: shown.length === 3 ? "cols three" : "cols" }, shown)); };
  row(panel("Busiest agents", "by model calls", agentTable(lead.slice(0, 12), true), h("a", { class: "pn-more", href: "#/agents" }, `all ${AG.length} agents →`)),
    T.cost > 0 && panel("Cost by agent", usd(T.cost) + " total", bars(AG.map(a => [a.id, a.cost, "#/agent/" + a.id]).sort((x, y) => y[1] - x[1]).slice(0, 14), P.ink, usd)));

  row(r.commands.length > 0 && panel("Programs run", `${comma(T.commands)} shell commands`, bars(r.commands.slice(0, 14), P.ink)),
    r.tools.length > 0 && panel("Tools called", null, bars(r.tools.slice(0, 14), P.muted)),
    r.hot_files.length > 0 && panel("Where they converged", "source files changed differently on several VMs",
      h("table", { class: "tbl" }, h("tr", {}, h("th", {}, "file"), h("th", { class: "r" }, "versions"), h("th", { class: "r" }, "VMs")),
        r.hot_files.slice(0, 14).map(f => h("tr", {}, h("td", { class: "mono", title: f.path }, f.name), h("td", { class: "r" }, f.versions), h("td", { class: "r" }, f.vms))))));

  // the summary carries the start of each agent's notes; the rest comes on a click
  const withNotes = AG.filter(a => a.notes), list = h("div", { class: "notes" });
  const note = a => {
    const body = h("pre", {}, a.notes[1]);
    const row = h("div", { class: "note" },
      h("div", { class: "note-head" }, h("a", { href: "#/agent/" + a.id }, a.id), h("span", {}, tplus(a.notes[0])),
        h("span", {}, `${a.results} result files`)), body);
    body.onclick = () => {
      row.classList.toggle("open");
      if (a.notes[2] > a.notes[1].length) agentDetail(a.id).then(d => { if (d.agent.notes) body.textContent = d.agent.notes[1]; });
    };
    return row;
  };
  const SHOWN = 200;
  list.append(...withNotes.slice(0, SHOWN).map(note));
  if (withNotes.length > SHOWN) {
    const more = h("button", { class: "btn wide" }, `show ${comma(withNotes.length - SHOWN)} more`);
    more.onclick = () => { more.remove(); list.append(...withNotes.slice(SHOWN).map(note)); };
    list.append(more);
  }
  if (withNotes.length) wrap.append(panel("Final notes", "each agent's last notes to itself · click one to expand", list));
}

function telemetry(c) {
  const T = RUN.telemetry, BINS = RUN.bins;
  const lanes = [["model decoding", T.busy, P.ink, v => v.toFixed(0) + " agents"], ["tokens written", T.out, P.muted, fmt],
    ["messages", T.msgs, P.signal, comma], ["volume writes", T.writes, P.mint, comma]];
  const laneH = 46, left = 140, x = canvas(c, lanes.length * laneH + 24), w = x.w - left, D = RUN.run.duration, S = teleSpan();
  const binX = b => left + b / BINS * S / D * w, shown = Math.min(BINS, Math.ceil(D / S * BINS));
  const draw = cursor => {
    x.clearRect(0, 0, x.w, x.h);
    lanes.forEach(([name, data, color], k) => {
      const y0 = k * laneH, max = data.reduce((m, v) => v > m ? v : m, 1);
      x.fillStyle = P.hair; x.fillRect(left, y0 + laneH - 1, w, 1);
      x.fillStyle = P.dim; x.fillText(name.toUpperCase(), 0, y0 + laneH / 2);
      if (k === 0) { // a line: how many agents were waiting on the model
        x.strokeStyle = color; x.lineWidth = 1.2; x.beginPath();
        data.slice(0, shown).forEach((v, b) => { const px = binX(b + 0.5), py = y0 + laneH - 4 - (laneH - 10) * v / AG.length; b ? x.lineTo(px, py) : x.moveTo(px, py); });
        x.stroke();
      } else {
        x.fillStyle = color;
        data.slice(0, shown).forEach((v, b) => { if (!v) return; const hgt = Math.max(1, (laneH - 10) * v / max); x.fillRect(binX(b) + 0.5, y0 + laneH - 2 - hgt, Math.max(1, w * S / D / BINS - 1), hgt); });
      }
    });
    axis(x, D, lanes.length * laneH + 6, left);
    if (cursor != null) {
      x.fillStyle = "rgba(232,233,214,0.5)"; x.fillRect(cursor, 0, 1, lanes.length * laneH);
      const t = (cursor - left) / w * D, b = Math.max(0, Math.min(BINS - 1, Math.floor(t / S * BINS))), tx = Math.min(cursor + 6, x.w - 96);
      lanes.forEach(([, data, color, f], k) => { x.fillStyle = color; x.fillText(f(data[b]), tx, k * laneH + 10); });
      x.fillStyle = P.ink; x.fillText(tplus(t), tx, lanes.length * laneH + 15);
    }
  };
  draw(null);
  c.onmousemove = e => { const b = c.getBoundingClientRect(), px = e.clientX - b.left; draw(px >= left ? px : null); };
  c.onmouseleave = () => draw(null);
  c.onclick = e => { const b = c.getBoundingClientRect(), t = (e.clientX - b.left - left) / w * D; if (t >= 0) location.hash = `#/fleet?t=${Math.round(t)}&span=600`; };
}

// activity sparkline for one agent: model time as a dim band, actions as ticks,
// messages above in orange, writes to the volumes below in mint
function sparkline(c, i, { L, data }, width) {
  const x = canvas(c, 22, width), w = x.w, C = RUN.map.cell || 2, row = C * L * i;
  // a coarse texture has more bins than a sparkline has pixels: merge them
  const used = Math.min(L, Math.max(1, Math.ceil(RUN.run.duration / texSpan() * L)));  // a live run's bins run past now
  const BINS = Math.min(used, Math.max(40, Math.floor(w / 1.5))), per = used / BINS;
  for (let b = 0; b < BINS; b++) {
    let busy = 0, acts = 0, bits = 0;
    for (let k = Math.floor(b * per); k < Math.floor((b + 1) * per); k++) {
      const v = data[row + C * k]; busy = Math.max(busy, (v >> 4) / 15); acts += v & 15; bits |= data[row + C * k + 1];
    }
    const px = b / BINS * w, bw = Math.max(1, w / BINS);
    x.fillStyle = `rgba(232,233,214,${0.06 + 0.2 * busy})`; x.fillRect(px, 9, bw, 4);
    if (acts) { x.fillStyle = P.ink; const hh = Math.min(10, 2 + 8 * acts / 6); x.fillRect(px, 11 - hh / 2, Math.max(1, bw - 0.5), hh); }
    if (bits & 12) { x.fillStyle = P.signal; x.fillRect(px, 1, 1.5, 4); }   // messages it sent
    if (bits & 48) { x.fillStyle = P.mint; x.fillRect(px, 17, 1.5, 4); }    // files it wrote to a volume
  }
}

function agentTable(rows, compact) {
  const t = h("table", { class: "tbl agents" + (compact ? " compact" : "") });
  const cols = compact
    ? [["agent"], ["activity"], ["calls", 1], ["out", 1], ["sent", 1]]
    : [["agent"], ["vm"], ["model"], ["activity"], ["calls", 1], ["tokens out", 1], ["cost", 1], ["commands", 1], ["sent", 1], ["received", 1], ["summaries", 1], ["results", 1]];
  t.append(h("tr", {}, cols.map(([l, r]) => h("th", { class: r ? "r" : "" }, l))));
  const sparks = [];
  for (const [a, i] of rows) {
    const cv = h("canvas", { class: "spark" }); sparks.push([cv, i]);
    const cells = compact
      ? [h("td", { class: "mono" }, a.id), h("td", { class: "sp" }, cv), h("td", { class: "r" }, comma(a.calls)), h("td", { class: "r" }, fmt(a.output)), h("td", { class: "r" }, a.sent)]
      : [h("td", { class: "mono" }, a.id), h("td", { class: "mono dim" }, a.vm || ""), h("td", { class: "mono dim" }, a.profile || ""), h("td", { class: "sp" }, cv), h("td", { class: "r" }, comma(a.calls)),
        h("td", { class: "r" }, fmt(a.output)), h("td", { class: "r" }, usd(a.cost)), h("td", { class: "r" }, comma(a.commands)), h("td", { class: "r" }, a.sent),
        h("td", { class: "r" }, a.received), h("td", { class: "r" }, a.summaries || a.compactions), h("td", { class: "r" }, a.results)];
    t.append(h("tr", { class: "click", onclick: () => location.hash = "#/agent/" + a.id }, cells));
  }
  sparkData().then(tex => requestAnimationFrame(() => {
    const width = sparks.length && sparks[0][0].clientWidth;
    sparks.forEach(([cv, i]) => { if (cv.isConnected) sparkline(cv, i, tex, width); });
  }));
  return t;
}

// ---------- agents ----------
function agents(main) {
  let key = "calls", dir = -1;
  const T = RUN.T;
  main.append(readouts("Agents", "fleet", [["agents", comma(AG.length)], ["model calls", comma(T.calls)], ["tokens out", fmt(T.output)],
    ["commands", comma(T.commands)], ["messages", comma(T.messages)], ["result files", comma(AG.reduce((s, a) => s + a.results, 0))]]));
  const wrap = h("div", { class: "grid" }); main.append(wrap);
  const holder = h("div");
  const sortKeys = [["calls", "calls"], ["output", "tokens out"], ["cost", "cost"], ["commands", "commands"], ["sent", "sent"], ["received", "received"], ["id", "name"]];
  const sorter = h("div", { class: "seg" }, h("span", {}, "sort"), sortKeys.map(([k, l]) => h("button", { "data-k": k, onclick: () => { dir = key === k ? -dir : (k === "id" ? 1 : -1); key = k; paint(); } }, l)));
  function paint() {
    sorter.querySelectorAll("button").forEach(b => b.classList.toggle("on", b.dataset.k === key));
    const rows = AG.map((a, i) => [a, i]).sort((x, y) => { const p = x[0][key], q = y[0][key]; return (p > q ? 1 : p < q ? -1 : 0) * dir; });
    holder.innerHTML = ""; holder.append(agentTable(rows, false));
  }
  wrap.append(panel("All agents", "activity across the run: model time as a band, actions as ticks, messages above, volume writes below", sorter, holder));
  paint();
}

// ---------- messages ----------
// The log is paged from the server: a long run holds far more messages than a page should.
function messages(main, _parts, params) {
  const M = RUN.messages, channels = Object.keys(RUN.channels);
  main.append(readouts("Messages", "fleet", [["messages", comma(M.count)], ["direct", comma(M.direct)], ["to channels", comma(M.count - M.direct)],
    ["channels", comma(channels.length)], ["first", M.first != null ? tplus(M.first) : "–"], ["last", M.last != null ? tplus(M.last) : "–"]]));
  const wrap = h("div", { class: "grid" }); main.append(wrap);
  // The filter is one of: everything, a channel, an agent (its posts and its direct mail), or one sender → receiver pair.
  let sel = params.get("channel") ? { kind: "channel", id: params.get("channel") } : params.get("agent") ? { kind: "agent", id: params.get("agent") } : null;
  let scope = "all";
  const log = h("div", { class: "log" }), filterInfo = h("span", { class: "dim mono" });
  const chip = h("div", { class: "chip-line" });
  const box = h("input", { class: "filter", placeholder: "filter text…", value: params.get("q") || "" });
  const scopes = h("div", { class: "seg" }, [["all", "all"], ["direct", "direct"], ["channel", "channels"]].map(([k, l]) =>
    h("button", { "data-k": k, onclick: () => { scope = k; paint(); } }, l)));
  // left: a navigator that works for 8 agents or 2,000
  const sent = new Map(), recv = new Map(), chanCount = new Map();
  const nav = h("div", { class: "thr-nav" });
  const tabs = h("div", { class: "seg" });
  const navBody = h("div", { class: "thr-body" });
  const find = h("input", { class: "filter", placeholder: "find an agent…" });
  nav.append(tabs, navBody);
  wrap.append(h("div", { class: "cols msgs" }, panel("Threads", null, nav),
    panel("Conversation", null, chip, h("div", { class: "log-tools" }, scopes, box, filterInfo), log)));
  const pick = s => { sel = s; paint(); renderNav(); };
  function item(kind, id, label, n, sub) {
    const on = sel && sel.kind === kind && sel.id === id;
    return h("button", { class: "thr" + (on ? " on" : ""), onclick: () => pick(on ? null : { kind, id }) },
      h("span", { class: "thr-n" }, label), sub ? h("span", { class: "thr-s" }, sub) : null, h("span", { class: "thr-c" }, comma(n)));
  }
  let tab = "channels", matrixData = null;
  function renderNav() {
    tabs.innerHTML = "";
    for (const [k, l] of [["channels", "channels"], ["agents", "agents"], ["matrix", "who → whom"]])
      tabs.append(h("button", { class: tab === k ? "on" : "", onclick: () => { tab = k; renderNav(); } }, l));
    navBody.innerHTML = "";
    if (tab === "channels") {
      navBody.append(item("all", null, "everything", M.count));
      if (!channels.length) navBody.append(h("p", { class: "dim mono" }, "no channels in this run"));
      for (const c of [...channels].sort((x, y) => (chanCount.get(y) || 0) - (chanCount.get(x) || 0)))
        navBody.append(item("channel", c, c, chanCount.get(c) || 0, `${comma((RUN.channels[c]?.members || []).length)} members`));
    } else if (tab === "agents") {
      const q = find.value.trim().toLowerCase();
      navBody.append(find);
      const list = AG.map(a => a.id).filter(id => !q || id.toLowerCase().includes(q))
        .sort((x, y) => (sent.get(y) || 0) + (recv.get(y) || 0) - (sent.get(x) || 0) - (recv.get(x) || 0));
      const shown = list.slice(0, 400);
      for (const id of shown) navBody.append(item("agent", id, id, (sent.get(id) || 0) + (recv.get(id) || 0), `${comma(sent.get(id) || 0)} sent · ${comma(recv.get(id) || 0)} received`));
      if (list.length > shown.length) navBody.append(h("p", { class: "dim mono" }, `${comma(list.length - shown.length)} more: type to narrow`));
    } else {
      if (!matrixData) { navBody.append(h("div", { class: "loading" }, "loading…")); return; }
      if (AG.length > 256) { navBody.append(h("p", { class: "dim mono" }, `${comma(AG.length)} agents is too many for a readable grid. Use the agents list.`)); return; }
      const mx = h("canvas", { class: "matrix" });
      navBody.append(h("p", { class: "dim mono note-line" }, "rows send · columns receive · click a row for that agent, a cell for that pair"), mx);
      requestAnimationFrame(() => matrix(mx, matrixData, (from, to) => pick(to ? { kind: "pair", id: [from, to] } : { kind: "agent", id: from })));
    }
  }
  find.oninput = () => { const pos = find.selectionStart; renderNav(); find.focus(); find.setSelectionRange(pos, pos); };
  const PAGE = 500;
  let rows = [], total = 0, asked = 0;
  async function paint(more) {
    const q = box.value.trim().toLowerCase(), mine = ++asked;
    scopes.querySelectorAll("button").forEach(b => b.classList.toggle("on", b.dataset.k === scope));
    const query = new URLSearchParams({ offset: more ? rows.length : 0, limit: PAGE, scope });
    if (sel?.kind === "channel") query.set("to", sel.id);
    if (sel?.kind === "agent") query.set("agent", sel.id);
    if (sel?.kind === "pair") { query.set("from", sel.id[0]); query.set("to", sel.id[1]); }
    if (q) query.set("q", q);
    chip.innerHTML = "";
    if (sel && sel.kind !== "all") chip.append(h("span", { class: "chip" },
      sel.kind === "channel" ? `channel ${sel.id}` : sel.kind === "agent" ? `${sel.id}: its posts and the direct messages it received` : `${sel.id[0]} → ${sel.id[1]}`,
      h("button", { onclick: () => pick(null), "aria-label": "clear filter" }, "×")));
    const page = await api("map/messages?" + query);
    if (mine !== asked) return;  // a newer filter is on its way
    if (!more) { rows = []; log.innerHTML = ""; log.scrollTop = 0; }
    rows = rows.concat(page.rows); total = page.total;
    filterInfo.textContent = `${comma(total)} of ${comma(M.count)}`;
    const old = log.querySelector(".more"); if (old) old.remove();
    const frag = document.createDocumentFragment();
    for (const [t, from, to, text, seq] of page.rows) frag.append(h("div", { class: "lm" + (to.startsWith("#") ? " ch" : "") },
      h("div", { class: "lm-meta" }, h("span", {}, tplus(t)), h("span", { class: "kind" }, to.startsWith("#") ? "channel" : "direct"),
        h("a", { href: `#/agent/${from}` + (seq == null ? "" : `?seq=${seq}`) }, from), h("span", { class: "arrow" }, "→"),
        to.startsWith("#") ? h("a", { class: "chan", href: "#/messages?channel=" + encodeURIComponent(to) }, to) : h("a", { class: "to", href: "#/agent/" + to }, to),
        h("a", { class: "lm-map", href: `#/fleet?t=${Math.round(t)}&span=300` }, "map")),
      h("p", {}, text)));
    if (!page.rows.length && !more) frag.append(h("div", { class: "loading" }, "no messages match"));
    if (rows.length < total) frag.append(h("button", { class: "btn wide more", onclick: () => paint(true) }, `show ${comma(Math.min(PAGE, total - rows.length))} more of ${comma(total - rows.length)}`));
    log.append(frag);
  }
  let typing = null;
  box.oninput = () => { clearTimeout(typing); typing = setTimeout(() => paint(), 200); };
  paint(); renderNav();
  api("map/matrix").then(m => {
    matrixData = m;
    const n = AG.length, chans = m.channels || [];
    for (const [a, b, v] of m.cells || []) {
      sent.set(AG[a].id, (sent.get(AG[a].id) || 0) + v);
      if (b < n) recv.set(AG[b].id, (recv.get(AG[b].id) || 0) + v); else chanCount.set(chans[b - n], (chanCount.get(chans[b - n]) || 0) + v);
    }
    renderNav();
  });
}

// who wrote to whom: sparse cells, drawn once into a backing image; hover redraws only the highlight
function matrix(c, data, pick) {
  const n = AG.length, chans = data.channels || [], cols = n + chans.length;
  const counts = new Map();
  let max = 1;
  for (const [a, b, v] of data.cells || []) { counts.set(a * cols + b, v); if (v > max) max = v; }
  const label = 92, top = 64, width = c.parentElement.clientWidth - 36;
  const cell = Math.max(n > 160 ? 1 : 3, Math.min(16, (width - label) / (cols + 1)));
  const x = canvas(c, top + n * cell + 8);
  const gx = b => label + b * cell + (b >= n ? cell : 0);
  const base = document.createElement("canvas"); base.width = c.width; base.height = c.height;
  const g = base.getContext("2d"), r = devicePixelRatio || 1;
  g.scale(r, r); g.font = x.font; g.textBaseline = "middle";
  const every = Math.ceil(9 / cell);
  for (let a = 0; a < n; a++) if (cell >= 9 || a % every === 0) { g.fillStyle = P.dim; g.fillText(AG[a].id, 0, top + a * cell + cell / 2); }
  g.fillStyle = P.hair;
  if (cell >= 3) for (let a = 0; a < n; a++) for (let b = 0; b < cols; b++) { g.fillStyle = a === b ? "#0c1110" : P.hair; g.fillRect(gx(b), top + a * cell, cell - 1, cell - 1); }
  else { g.fillRect(gx(0), top, n * cell, n * cell); if (chans.length) g.fillRect(gx(n), top, chans.length * cell, n * cell); }
  for (const [key, v] of counts) {
    const a = Math.floor(key / cols), b = key % cols;
    g.fillStyle = b >= n ? P.ink : P.signal; g.globalAlpha = 0.25 + 0.75 * Math.sqrt(v / max);
    g.fillRect(gx(b), top + a * cell, Math.max(1, cell - 1), Math.max(1, cell - 1));
  }
  g.globalAlpha = 1;
  g.save(); g.translate(0, top - 6); g.rotate(-Math.PI / 2); g.textAlign = "left"; g.fillStyle = P.dim;
  for (let b = 0; b < cols; b++) if (cell >= 9 || b >= n || b % every === 0) g.fillText(b < n ? AG[b].id.replace(/^agents?-0*(?=\d)/, "") : chans[b - n], 0, gx(b) + cell / 2);
  g.restore();
  const draw = (hr, hc) => {
    x.save(); x.setTransform(1, 0, 0, 1, 0, 0); x.clearRect(0, 0, c.width, c.height); x.drawImage(base, 0, 0); x.restore();
    if (hr == null) return;
    x.fillStyle = P.ink;
    x.fillText(AG[hr].id, 0, top + hr * cell + cell / 2);
    x.strokeStyle = P.ink; x.lineWidth = 1;
    x.strokeRect(label - 0.5, top + hr * cell - 0.5, gx(cols - 1) + cell - label, Math.max(1, cell));
    x.save(); x.translate(0, top - 6); x.rotate(-Math.PI / 2); x.textAlign = "left";
    x.fillText(hc < n ? AG[hc].id.replace(/^agents?-0*(?=\d)/, "") : chans[hc - n], 0, gx(hc) + cell / 2);
    x.restore();
  };
  draw();
  const at = e => {
    const b = c.getBoundingClientRect(), px = e.clientX - b.left, py = e.clientY - b.top - top;
    const row = Math.floor(py / cell);
    let col = Math.floor((px - label) / cell);
    if (col >= n) col = px >= gx(n) ? Math.floor((px - gx(n)) / cell) + n : -1;
    return row >= 0 && row < n && col >= 0 && col < cols ? [row, col] : null;
  };
  const count = (row, col) => counts.get(row * cols + col) || 0;
  c.onmousemove = e => { const hit = at(e); if (!hit) { hideTip(); draw(); return; } const [row, col] = hit; draw(row, col);
    const to = col < n ? AG[col].id : chans[col - n]; showTip(e, `${esc(AG[row].id)} → ${esc(to)}<br>${count(row, col)} messages<br><span class="dim">click: ${count(row, col) ? "this pair" : "all of " + esc(AG[row].id)}</span>`); };
  c.onmouseleave = () => { hideTip(); draw(); };
  c.onclick = e => {
    const hit = at(e);
    if (hit) { if (count(...hit)) pick(AG[hit[0]].id, hit[1] < n ? AG[hit[1]].id : chans[hit[1] - n]); else pick(AG[hit[0]].id, null); return; }
    const b = c.getBoundingClientRect(), row = Math.floor((e.clientY - b.top - top) / cell);
    if (e.clientX - b.left < label && row >= 0 && row < n) pick(AG[row].id, null);  // the row's name
  };
}

// ---------- one agent ----------
async function agent(main, parts, params) {
  const id = parts[0], i = BY[id], a = AG[i];
  if (!a) { main.append(h("div", { class: "loading" }, "no agent " + id)); return; }
  const prev = AG[(i - 1 + AG.length) % AG.length], next = AG[(i + 1) % AG.length];
  main.append(readouts(a.id, "agent" + (a.vm ? " · " + a.vm : "") + (a.profile ? " · model " + a.profile : ""), [
    ["calls", comma(a.calls)], ["tokens in", fmt(a.input)], ["tokens out", fmt(a.output)], ["cost", usd(a.cost)],
    ["thinking", dur(a.model_seconds)], ["commands", comma(a.commands)], ["sent / received", `${a.sent} / ${a.received}`],
    ["summaries", comma(a.summaries || a.compactions)], ["results", comma(a.results)],
  ], [h("a", { class: "btn", href: "#/agent/" + prev.id, title: prev.id }, "←"), h("a", { class: "btn", href: "#/agent/" + next.id, title: next.id }, "→"),
    h("a", { class: "btn", href: `#/fleet?focus=${a.id}&row=260&span=600&t=${Math.round(RUN.run.duration / 2)}` }, "on the map")]));
  const wrap = h("div", { class: "grid" }); main.append(wrap);
  const ctx = h("canvas");
  wrap.append(panel("Context", "tokens read per call; each drop is the context being summarized · ticks show what each call did · click to jump", ctx));
  const transcript = h("div", { class: "transcript" }, h("div", { class: "loading" }, "loading transcript…"));
  const side = h("div", { class: "side" });
  wrap.append(h("div", { class: "body" }, transcript, side));

  const detail = await agentDetail(id), A = detail.agent, C = detail.calls;
  requestAnimationFrame(() => contextChart(ctx, i, C));
  if (A.notes) side.append(panel(`Last notes · ${tplus(A.notes[0])}`, null, h("pre", {}, A.notes[1])));
  if (A.todo) side.append(panel(`Last todo · ${tplus(A.todo[0])}`, null, h("pre", {}, A.todo[1])));
  if (A.results.length) side.append(panel("Results", "volumes/*/results/" + a.id, h("div", { class: "list" },
    A.results.map(r => h("a", { href: "#/files/" + r.path, title: r.path }, h("span", {}, r.name), h("span", { class: "s" }, bytes(r.size)))))));
  if (a.vm) side.append(panel("VM", a.vm, h("a", { class: "pn-more", href: `#/files/vms/${a.vm}/files` }, `${comma(a.vm_files)} files changed (${bytes(a.vm_bytes)}) →`)));
  const peers = Object.entries(A.peers).sort((x, y) => y[1] - x[1]);
  if (peers.length) side.append(panel("Wrote to", null, bars(peers.map(([p, n]) => [p, n, BY[p] != null ? "#/agent/" + p : null]), P.signal)));

  // the transcript in pages of turns around the one asked for
  const t0 = RUN.run.t0, seqs = C.s, last = seqs.length ? seqs[seqs.length - 1] : 0;
  let target = params.get("seq") ? +params.get("seq") : null;
  if (target == null && params.get("t")) { const k = bsearch(C.t, +params.get("t") - 1e-9); target = k < seqs.length ? seqs[k] : null; }
  const PAGE = 60;
  let lo = target != null ? Math.max(seqs[0] || 1, target - 3) : seqs[0] || 1, hi = lo - 1;
  const load = (from, to) => api(`map/transcript?agent=${encodeURIComponent(id)}&seq0=${from}&seq1=${to}`);
  const earlier = h("button", { class: "btn wide" }), later = h("button", { class: "btn wide" });
  const buttons = () => {
    earlier.textContent = `show ${Math.min(PAGE, lo - (seqs[0] || 1))} earlier turns`; earlier.style.display = lo > (seqs[0] || 1) ? "" : "none";
    later.textContent = `show ${Math.min(PAGE, last - hi)} more of ${comma(last - hi)} turns`; later.style.display = hi < last ? "" : "none";
  };
  earlier.onclick = async () => { const from = Math.max(seqs[0] || 1, lo - PAGE), calls = await load(from, lo - 1); lo = from;
    const anchor = earlier.nextSibling; calls.forEach(c => transcript.insertBefore(turn(c, t0, c.seq === target), anchor)); buttons(); };
  later.onclick = async () => { const calls = await load(hi + 1, hi + PAGE); hi += PAGE; calls.forEach(c => transcript.insertBefore(turn(c, t0, c.seq === target), later)); buttons(); };
  const first = await load(lo, lo + PAGE - 1);
  hi = lo + PAGE - 1;
  transcript.innerHTML = "";
  transcript.append(earlier);
  first.forEach(c => transcript.append(turn(c, t0, c.seq === target)));
  transcript.append(later);
  buttons();
  if (target != null) { const el = document.getElementById("c" + target); if (el) el.scrollIntoView({ block: "center" }); }
}

function contextChart(c, i, C) {
  const x = canvas(c, 150), D = RUN.run.duration, w = x.w, kinds = RUN.map.kinds;
  const max = C.i.reduce((m, v) => v > m ? v : m, 1);
  x.fillStyle = P.hair; for (let k = 1; k <= 3; k++) x.fillRect(0, 110 - 95 * k / 3, w, 1);
  x.strokeStyle = P.ink; x.lineWidth = 1.2; x.beginPath();
  C.t.forEach((t, k) => { const px = t / D * w, py = 110 - 95 * C.i[k] / max; k ? x.lineTo(px, py) : x.moveTo(px, py); });
  x.stroke();
  C.t.forEach((t, k) => { x.fillStyle = KIND_COLOR[kinds[C.k[k]]] || P.faint; x.fillRect(t / D * w, 118, 1.5, 8); });
  x.fillStyle = P.dim; x.fillText(fmt(max) + " tokens", 4, 8);
  axis(x, D, 140);
  const near = e => { const b = c.getBoundingClientRect(), t = (e.clientX - b.left) / b.width * D; return C.t.length ? Math.max(0, bsearch(C.t, t) - 1) : null; };
  c.onmousemove = e => { const k = near(e);
    if (k != null) showTip(e, `#${C.s[k]} · ${tplus(C.t[k])}<br>${comma(C.i[k])} in · ${comma(C.o[k])} out · ${KIND_NAME[kinds[C.k[k]]]}`); };
  c.onmouseleave = hideTip;
  c.onclick = e => { const k = near(e);
    if (k != null) { const el = document.getElementById("c" + C.s[k]); if (el) el.scrollIntoView({ block: "center" }); else location.hash = `#/agent/${AG[i].id}?seq=${C.s[k]}`; } };
}

const STATUS_LINE = /^[a-z][a-z0-9-]* \| (?:[^|\n]*\| )?todo open/;
// Parse native token-mode markup (</think>, <｜DSML｜ calls>, <｜end▁of▁sentence｜>)
// into structured reasoning, clean prose, and tool_calls so local SGLang runs render identically
// to chat-completions runs.
function normalizeReply(reply) {
  if (!reply || typeof reply.text !== "string") return reply || {};
  let text = reply.text;
  let reasoning = reply.reasoning || null;
  let tool_calls = reply.tool_calls || [];
  const hasDsml = /<[|\uff5c]DSML[|\uff5c]\s*(?:calls|invoke)/i.test(text);
  const hasThink = text.includes("</think>");
  const hasEos = /<[|\uff5c](?:end[_\u2581]of[_\u2581]sentence|begin[_\u2581]of[_\u2581]sentence|im_end)[|\uff5c]>/i.test(text);
  if (!hasDsml && !hasThink && !hasEos) return reply;

  text = text.replace(/<[|\uff5c](?:end[_\u2581]of[_\u2581]sentence|begin[_\u2581]of[_\u2581]sentence|im_end)[|\uff5c]>/gi, "");

  if (hasThink) {
    const idx = text.indexOf("</think>");
    const before = text.slice(0, idx).replace(/^\s*<think>\s*/i, "").trim();
    if (!reasoning && before) reasoning = before;
    text = text.slice(idx + "</think>".length);
  }

  if (hasDsml) {
    const parsed = [];
    const invokeRe = /<[|\uff5c]DSML[|\uff5c]\s*invoke\s+name="([^"]+)"[^>]*>([\s\S]*?)<\/[|\uff5c]DSML[|\uff5c]\s*invoke>/gi;
    const paramRe = /<[|\uff5c]DSML[|\uff5c]\s*parameter\s+name="([^"]+)"(?:\s+string="([^"]+)")?[^>]*>([\s\S]*?)<\/[|\uff5c]DSML[|\uff5c]\s*parameter>/gi;
    let m;
    while ((m = invokeRe.exec(text)) !== null) {
      const name = m[1], body = m[2], args = {};
      let pm;
      paramRe.lastIndex = 0;
      while ((pm = paramRe.exec(body)) !== null) {
        const k = pm[1], isStr = pm[2], raw = pm[3];
        if (isStr === "false") {
          try { args[k] = JSON.parse(raw); } catch { args[k] = raw; }
        } else {
          args[k] = raw;
        }
      }
      parsed.push({ name, arguments: args });
    }
    text = text
      .replace(/<[|\uff5c]DSML[|\uff5c]\s*calls>[\s\S]*?<\/[|\uff5c]DSML[|\uff5c]\s*calls>/gi, "")
      .replace(/<[|\uff5c]DSML[|\uff5c]\s*invoke[\s\S]*?<\/[|\uff5c]DSML[|\uff5c]\s*invoke>/gi, "")
      .replace(/<\/?[|\uff5c]DSML[|\uff5c][^>]*>/gi, "");
    if (parsed.length && (!tool_calls.length || tool_calls.every(t => t.arguments == null))) {
      tool_calls = parsed;
    }
  }

  return { ...reply, text: text.trim(), reasoning, tool_calls };
}
function turn(c, t0, isTarget) {
  const reply = normalizeReply(c.reply), tools = reply.tool_calls || [];
  const kind = c.status === "cancelled" ? "cancelled" : c.error ? "error" : tools.length ? toolKind(tools[0].name) : "think";
  const el = h("div", { class: "turn" + (isTarget ? " target" : ""), id: "c" + c.seq, style: { "--c": KIND_COLOR[kind] } });
  el.append(h("div", { class: "meta" }, h("a", { href: `#/agent/${c.agent}?seq=${c.seq}` }, `#${c.seq}`), h("span", {}, tplus(c.at - t0)),
    h("span", {}, `${comma((c.tokens || {}).input || 0)} in · ${comma((c.tokens || {}).output || 0)} out`), c.seconds ? h("span", {}, c.seconds.toFixed(1) + " s") : null,
    c.prompt && c.seq > 1 && c.prompt.total > 0 && c.prompt.from <= 2 ? h("span", { class: "flag" }, "context rebuilt from summary") : null));
  const incoming = h("div", { class: "in" });
  for (const m of (c.prompt && c.prompt.messages) || []) {
    if (c.seq > 1 && m.role === "system") continue;
    if (m.role === "assistant") continue; // its own earlier reply, shown in the previous turn
    const content = typeof m.content === "string" ? m.content : JSON.stringify(m.content);
    if (m.role === "tool") { incoming.append(output(content)); continue; }
    if (!content) continue;
    // Peer messages start a line with [message from agents-NNNN].
    for (const part of content.split(/(?=^\[message from [^\]\s]+\])/m)) {
      const peer = part.match(/^\[message from ([^\]\s]+)\]\s*/);
      if (peer) { incoming.append(h("div", { class: "peer" }, h("b", {}, peer[1]), " ", part.slice(peer[0].length).trim())); continue; }
      const text = STATUS_LINE.test(part) ? part.split("\n").filter(l => !/^\[[a-z0-9_-]+\]$/i.test(l.trim())).join("\n") : part;
      if (text.trim()) incoming.append(h("div", { class: "status" }, text.length > 1500 ? text.slice(0, 1500) + " …" : text.trim()));
    }
  }
  if (incoming.childNodes.length) el.append(incoming);
  const out = h("div", { class: "reply" });
  if (reply.reasoning) out.append(h("details", { class: "reason" }, h("summary", {}, "reasoning"), h("div", {}, reply.reasoning)));
  if (reply.text) out.append(h("div", { class: "text", html: inline(reply.text) }));
  const ran = toolRuns(c);
  for (const t of tools) out.append(toolBlock(t, ran));
  if (c.status === "cancelled") out.append(h("div", { class: "tool", style: { "--c": P.muted } }, h("span", { class: "tn" }, "cancelled"), (c.cancelled || {}).reason || ""));
  else if (c.error) out.append(h("div", { class: "tool", style: { "--c": P.alarm } }, h("span", { class: "tn" }, "error"), typeof c.error === "string" ? c.error : JSON.stringify(c.error)));
  el.append(out);
  return el;
}
// Light markdown for model replies: **bold**, `code`, # headings. Everything is escaped first.
function inline(text) {
  return esc(text).replace(/`([^`\n]+)`/g, "<code>$1</code>").replace(/\*\*([^*\n]+)\*\*/g, "<b>$1</b>")
    .replace(/^#{1,4} (.+)$/gm, "<b class=\"hd\">$1</b>");
}
function output(text) {
  const lines = text.split("\n");
  // The harness repeats a pointer to the host notes at the top of every output.
  const first = lines.find(l => l.trim() && !/^Read ~\/WHAT-THIS-HOST-HAS\.md$/.test(l.trim())) || "";
  return h("details", { class: "out" }, h("summary", {}, h("span", {}, "output"), h("span", { class: "dim" }, `${lines.length} lines · ${first.slice(0, 110)}`)), h("pre", {}, text));
}
// A call's tools as its agent's trace has them (record.tools: start, duration, status), in
// order per name: "ran 9.2 s" (· error) for the next one of that name. A tool named only by
// the trace (native SGLang: arguments null) is shown by these facts, never by the reply's markup.
function toolRuns(c) {
  const left = {};
  for (const r of c.tools || []) (left[r.name] = left[r.name] || []).push(r);
  return name => {
    const r = (left[name] || []).shift();
    if (!r) return "";
    const s = r.seconds == null ? "" : r.seconds >= 60 ? (r.seconds / 60).toFixed(1) + " min" : r.seconds.toFixed(1) + " s";
    return [s && "ran " + s, r.status === "error" ? "error" : ""].filter(Boolean).join(" · ");
  };
}
function toolBlock(t, ran) {
  const k = toolKind(t.name), a = t.arguments || {}, facts = ran ? ran(t.name) : "";
  let body;
  if (t.arguments == null) body = facts || "(arguments not decoded)";
  else if (t.name === "shell") body = "$ " + (a.command || JSON.stringify(a));
  else if (t.name === "send_message") body = `→ ${a.to}\n${a.text}`;
  else if (t.name === "send_channel_message") body = `→ #${a.channel}\n${a.text}`;
  else if (t.name === "set_notes" || t.name === "notes") body = a.text ?? a.content ?? JSON.stringify(a);
  else if (t.name === "set_todo" || t.name === "todo") body = a.items ?? a.text ?? JSON.stringify(a);
  else if (t.name === "publish") body = `[${a.kind || "update"}] ${a.text || ""}`.trim();
  else if (t.name === "wait") body = a.seconds != null ? `${a.seconds} s` : JSON.stringify(a);
  else body = typeof a === "string" ? a : JSON.stringify(a, null, 1);
  return h("div", { class: "tool", style: { "--c": KIND_COLOR[k] } }, h("span", { class: "tn" }, t.name),
    facts && t.arguments != null ? h("span", { class: "dim" }, facts + "  ") : null, body);
}

// ---------- files ----------
async function files(main, parts, params) {
  const path = parts.join("/");
  const segs = path ? path.split("/") : [];
  const crumbs = h("span", { class: "crumbs" }, h("a", { href: "#/files" }, RUN.live ? "run folder" : "archive"),
    segs.map((s, k) => [h("i", {}, "/"), h("a", { href: "#/files/" + segs.slice(0, k + 1).map(encodeURIComponent).join("/") }, s)]));
  const find = h("form", { class: "ro-search" }, h("input", { name: "q", placeholder: `search text under ${path || "the archive"}…`, value: params.get("q") || "" }));
  const quick = RUN.live ? [["volumes", "volumes"], ["outbox", "outbox"], ["agents", "harness"], ["telemetry", "telemetry"]]
    : [["volumes", "volumes"], [".multiplet/vms", "VM files"], [".multiplet/derived/calls", "calls"], ["agents", "harness"], [".multiplet/ARCHIVE.md", "ARCHIVE.md"]];
  main.append(readouts("Files", RUN.live ? "run folder · live" : "archive", [], [
    ...quick
      .map(([p, l]) => h("a", { class: "btn", href: "#/files/" + p }, l)), find]));
  const wrap = h("div", { class: "grid" }); main.append(wrap);
  // volumes.json (node project.volumes_record) lists the fleet's volumes: each one's mount
  // in the guests, its source, and its folder (volumes/<name>) if writable. A read-only
  // dataset volume's files are not in the run folder: the dataset version its digest names is.
  if (!path) {
    const record = await volumesRecord();
    if (record) wrap.append(volumesPanel(record));
  }
  const list = h("div", { class: "list tall" }), preview = h("div", { class: "preview" }, h("div", { class: "loading" }, "pick a file"));
  wrap.append(h("div", { class: "crumbline" }, crumbs), h("div", { class: "files" }, list, preview));
  find.onsubmit = e => { e.preventDefault(); const q = find.q.value.trim(); if (q.length >= 3) location.hash = `#/search?q=${encodeURIComponent(q)}&path=${encodeURIComponent(path)}`; };
  let entry = await api("ls?path=" + encodeURIComponent(path)).catch(() => null);
  if (!entry) { preview.innerHTML = ""; preview.append(h("div", { class: "loading" }, "not in this archive: " + path)); return; }
  if (entry.kind !== "dir") {
    // a file: list its folder, preview it
    entry = await api("ls?path=" + encodeURIComponent(segs.slice(0, -1).join("/")));
    showFile(preview, path, params.get("line"));
  }
  const dir = entry.path;
  if (dir) list.append(h("a", { class: "dir", href: "#/files/" + dir.split("/").slice(0, -1).join("/") }, h("span", {}, ".."), h("span", { class: "s" }, "")));
  const INTERNAL = /^(execution-authority|executions|health|history|inputs|keys|launch|lifecycle-intent|network|policy|requests|runtime|telemetry|tokenizers|current)(\.json|\.lock)?$/;
  const ordered = dir ? entry.entries : [...entry.entries.filter(e => !INTERNAL.test(e.name)), ...entry.entries.filter(e => INTERNAL.test(e.name))];
  let dividerShown = false;
  for (const e of ordered) {
    if (!dir && INTERNAL.test(e.name) && !dividerShown) { list.append(h("div", { class: "list-div" }, "control-plane internals")); dividerShown = true; }
    const p = (dir ? dir + "/" : "") + e.name;
    list.append(h("a", { class: (e.kind === "dir" ? "dir" : "") + (p === path ? " on" : "") + (!dir && INTERNAL.test(e.name) ? " internal" : ""), href: "#/files/" + p, title: p },
      h("span", { class: "fname" }, e.name + (e.kind === "symlink" ? " → " + e.target : e.kind === "deleted" ? " (deleted)" : "")),
      h("span", { class: "s" }, e.kind === "dir" ? (e.files == null ? "" : `${comma(e.files)} · ${bytes(e.size)}`) : e.kind === "file" ? bytes(e.size) : e.kind)));
  }
  if (entry.path === path && path) {
    preview.innerHTML = "";
    preview.append(h("div", { class: "bar2" }, h("span", {}, path), h("span", {}, `${comma(entry.entries.length)} entries`)), h("div", { class: "loading" }, "pick a file"));
    const readme = entry.entries.find(e => /^(README|notes|summary|ARCHIVE)\.(md|txt)$/i.test(e.name));
    if (readme) showFile(preview, path + "/" + readme.name);
  } else if (!path && !RUN.live) showFile(preview, ".multiplet/ARCHIVE.md");
}
// The run's volumes.json, read once (null when it has none); MOUNTS: its writable volumes,
// the longest mount first.
let VOLUMES = null, MOUNTS = [];
function volumesRecord() {
  VOLUMES = VOLUMES || fetch(API + "file?path=volumes.json").then(r => r.ok ? r.json() : null)
    .then(v => {
      if (!v || !Array.isArray(v.volumes)) return null;
      MOUNTS = v.volumes.filter(x => x.path && x.mount).map(x => ({ mount: x.mount.replace(/\/+$/, ""), path: x.path }))
        .sort((a, b) => b.mount.length - a.mount.length);
      return v;
    }).catch(() => null);
  return VOLUMES;
}
// The run-folder path of a guest path in a writable volume, or null outside every one.
function folderOf(guest) {
  const p = String(guest).replace(/\/+$/, "");
  const v = MOUNTS.find(v => p === v.mount || p.startsWith(v.mount + "/"));
  return v ? v.path + p.slice(v.mount.length) : null;
}
function volumeSource(source) {
  if (!source) return "empty at start";
  return source.dataset ? `dataset ${source.dataset} · ${String(source.digest || "").slice(0, 12)}`
    + (source.files != null ? ` · ${comma(source.files)} files, ${bytes(source.bytes || 0)}` : "") : "";
}
// Inside the console, a read-only dataset volume opens its version on the console's
// Datasets page (its files are browsed there); outside it, it is not a link.
function datasetHref(source) {
  if (!CONSOLE || !source || !source.dataset) return null;
  const name = String(source.dataset).split("@")[0];
  return CONSOLE + "datasets/" + encodeURIComponent(name) + (source.digest ? "/" + encodeURIComponent(source.digest) : "");
}
function volumesPanel(record) {
  return panel("Volumes", "what every VM mounts, and where each came from", h("div", { class: "list" },
    record.volumes.map(v => h(v.path || datasetHref(v.source) ? "a" : "div", { class: "hit",
      href: v.path ? "#/files/" + v.path : datasetHref(v.source) || undefined, target: v.path ? undefined : datasetHref(v.source) ? "_top" : undefined,
      title: v.path ? v.path : datasetHref(v.source) ? "read-only: open the dataset version in the console"
        : "read-only: served from the dataset, not part of the run folder or its archive" },
      h("span", { class: "mono" }, `${v.mount}  ${v.access === "read" ? "read-only" : "writable"}`),
      h("span", { class: "s" }, volumeSource(v.source) + (v.archive ? "" : " · archived as a reference"))))));
}
async function showFile(preview, path, line) {
  preview.innerHTML = "";
  const r = await fetch(API + "file?path=" + encodeURIComponent(path));
  if (!r.ok) {
    const body = await r.json().catch(() => ({}));
    preview.append(h("div", { class: "loading" }, body.error?.message || body.error || `Could not load file (HTTP ${r.status})`));
    return;
  }
  const kind = r.headers.get("Content-Type") || "", size = +(r.headers.get("X-Size") || 0);
  preview.append(h("div", { class: "bar2" }, h("span", {}, path), h("span", {}, bytes(size), r.headers.get("X-Truncated") === "1" ? " · preview truncated" : "", "  ",
    h("a", { href: API + "file?full=1&path=" + encodeURIComponent(path) }, "download"))));
  if (kind.startsWith("image/")) { preview.append(h("img", { src: API + "file?path=" + encodeURIComponent(path) })); return; }
  if (!kind.startsWith("text/")) { preview.append(h("div", { class: "loading" }, "binary file")); return; }
  const text = await r.text(), pre = h("pre");
  text.split("\n").slice(0, 20000).forEach((l, k) => pre.append(h("span", { class: line && +line === k + 1 ? "hit" : "", id: "L" + (k + 1) }, l || " ")));
  preview.append(pre);
  if (line) { const el = pre.querySelector("#L" + line); if (el) el.scrollIntoView({ block: "center" }); }
}

// ---------- search ----------
async function search(main, _parts, params) {
  const q = params.get("q") || "", path = params.get("path") || "";
  const box = h("form", { class: "ro-search wide" }, h("input", { name: "q", value: q, placeholder: "search every model call and every text file…", autofocus: true }));
  box.onsubmit = e => { e.preventDefault(); location.hash = `#/search?q=${encodeURIComponent(box.q.value.trim())}${path ? "&path=" + encodeURIComponent(path) : ""}`; };
  main.append(readouts("Search", path ? "files under " + path : "calls and files", [], [box]));
  const wrap = h("div", { class: "grid" }); main.append(wrap);
  if (q.length < 3) { wrap.append(h("p", { class: "dim mono" }, "type at least three characters: searches what agents read and wrote in every model call, and the text of every file")); return; }
  const res = h("div", { class: "cols" }, h("div", { class: "loading" }, "searching…")); wrap.append(res);
  const r = await api(`search?q=${encodeURIComponent(q)}&path=${encodeURIComponent(path)}`);
  const mark = s => esc(s).replace(new RegExp(esc(q).replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "gi"), m => `<mark>${m}</mark>`);
  res.innerHTML = "";
  res.append(
    panel("Model calls", `${r.calls.length}${r.calls.length >= 300 ? "+" : ""}`,
      r.calls.map(c => h("a", { class: "hit", href: `#/agent/${c.agent}?seq=${c.seq}` }, h("span", {}, `${c.agent} · #${c.seq} · ${tplus(c.at - RUN.run.t0)}`),
        h("div", { html: mark(c.snippet) })))),
    panel("Files", `${r.files.length}${r.files.length >= 300 ? "+" : ""} lines`,
      r.files.map(f => h("a", { class: "hit", href: `#/files/${f.path}?line=${f.line}` }, h("span", {}, `${f.path}:${f.line}`),
        h("div", { html: mark(f.text) })))));
}

// ---------- start ----------
if (CONSOLE) {  // inside the fleet console: the brand goes back to the fleet index
  const brand = $(".brand"); brand.href = CONSOLE; brand.title = "all fleets";
  brand.lastChild.textContent = "fleets";
  const where = document.querySelector('meta[name="multiplet-where"]')?.content;
  if (where) $("#runname").before(h("span", { class: "runwhere" }, where));
}
// The summary is fetched at once, but pages render only after fleet.js and metrics.js
// have registered theirs: a fast answer (a warm cache, a nearby server) used to beat
// fleet.js and fail with "pages.fleet is not a function".
const scriptsLoaded = new Promise(resolve => document.readyState === "loading" ? addEventListener("DOMContentLoaded", resolve, { once: true }) : resolve());
// A node opening a large live run answers 503 (retry shortly); a node or link too slow
// to answer gives 502/504. The page says what it is waiting for and asks again, backing off.
const RETRYABLE = status => status === 0 || status === 429 || status === 502 || status === 503 || status === 504;
let loadTries = 0;
// The fleet map's first frame needs the summary and the whole fleet's activity texture;
// asked for one after the other they cost a round trip more (through the console, the
// slowest part of opening a run). Prefetch both the coarse level (4× smaller, paints
// first almost immediately) and the middle level beside the summary so the visual comes
// in right away and sharpens seamlessly.
const PREFETCH_LEVELS = [256, 1024];
let TEX_PREFETCH = null, LINES_PREFETCH = null;
function loadRun() {
  const main = $("#main"), started = performance.now();
  const page = location.hash.replace(/^#\/?/, "").split(/[/?]/)[0];
  if (!TEX_PREFETCH && (!page || page === "fleet" || page === "replay")) {
    TEX_PREFETCH = PREFETCH_LEVELS.map(level => ({
      level,
      body: fetch(`${API}map/texture?level=${level}`).then(r => r.ok ? r.arrayBuffer() : null).catch(() => null),
    }));
  }
  // and the message lines, for the same reason (fleet.js takes the answer, whatever it is)
  if (!LINES_PREFETCH && (!page || page === "fleet" || page === "replay")) LINES_PREFETCH = fetch(`${API}map/lines?since=0`);
  const ticker = setInterval(() => {  // a slow first answer: say how long it has been
    const s = Math.round((performance.now() - started) / 1000);
    if (s >= 3 && !RUN) main.innerHTML = `<div class="loading">Loading run… ${s} s<br>a live fleet with many agents takes a while to open</div>`;
  }, 1000);
  Promise.all([api("map/summary"), scriptsLoaded]).then(([run]) => { clearInterval(ticker); start(run); }, e => {
    clearInterval(ticker);
    loadTries++;
    const retry = RETRYABLE(e.status), wait = Math.min(30, Math.max(e.retryAfter || 0, 2 * loadTries));
    const what = e.status === 503 ? "The node is still opening this run" : e.status === 502 || e.status === 504 ? "The node took too long to answer"
      : e.status === 0 ? "No answer from the server" : "Could not load the run";
    let timer = retry ? setTimeout(loadRun, wait * 1000) : null;
    const again = h("button", { class: "btn", onclick: () => { clearTimeout(timer); timer = null; loadRun(); } }, "retry now");
    main.innerHTML = "";
    main.append(h("div", { class: "loading" }, h("div", {}, `${what}: ${e.message}`),
      retry ? h("div", {}, `retrying in ${wait} s (attempt ${loadTries + 1})`) : null, h("div", { style: { marginTop: "14px" } }, again)));
  });
}
function start(run) {
  prepare(run);
  $("#runname").textContent = run.run.name || run.run.id;
  document.title = (run.live ? "live · " : "") + (run.run.name || run.run.id) + " · Multiplet";
  if (run.live) {
    LIVE = { now: run.run.duration, recv: performance.now(), states: run.live.states || "", counts: {}, inflight: [], last: [], T: null,
      catching_up: run.live.catching_up || null,
      phase: run.run.phase, frozen: run.run.phase === "stopped" };
    liveBadge(); livePoll();
  }
  route();
}
loadRun();
let resizeTimer = null;
addEventListener("resize", () => { if (!RUN || document.body.classList.contains("fullbleed")) return; clearTimeout(resizeTimer); resizeTimer = setTimeout(route, 250); });
