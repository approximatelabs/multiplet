"use strict";
// Metrics: what the agents published to the fleet outbox as kind metric (multiplet-metrics/v2), found by
// name. The main chart is a progress chart: every attempt a faded hollow diamond, each
// new best a filled diamond on a best-so-far step line, one colour per series (the
// fleet, its agent groups, a label, or another run passed with --compare), and a dashed
// reference line when a declaration gives one. A live run updates in place.

// Series colours in fixed order: the accent first, then mint, then a muted grey; more
// series than that fold into "other" (validated for colour-vision separation on --bg).
const SERIES = ["#ff8a1f", "#9fd3bc", "#8b9792"], OTHER_SERIES = "#3a4643";
const VIEWS = [["progress", "best so far"], ["agents", "per agent"], ["cumulative", "cumulative"]];
const groupOf = id => id ? id.replace(/[-_.]?\d+$/, "") || id : "unattributed";

// The records that set a new best, in time order (pts sorted by time).
function bestsOf(pts, dir) {
  const bests = [];
  for (const p of pts) if (!bests.length || (dir === "lower" ? p[1] < bests[bests.length - 1][1] : p[1] > bests[bests.length - 1][1])) bests.push(p);
  return bests;
}

function metricsPage(main, parts, params) {
  let S = null, series = null, recent = [], selected = params.get("m") || null;
  let view = params.get("view") || "progress", by = params.get("by") || null, showAll = false, alive = true, viewChosen = false;
  // the y axis, linear or log; zoom: the mouse's view of the chart ({key, lo, hi, t0, t1}), null = fitted
  let yAll = params.get("y") === "all", yLog = params.get("log") === "1", zoom = null;
  const strip = h("div"), body = h("div", { class: "grid" });
  main.append(strip, body);
  // values in full with grouped digits (72,097,784), exponents only past 1e15 or under 1e-3
  const fmtV = (v, unit) => v == null ? "–" : (Math.abs(v) >= 1e15 || (Math.abs(v) < 1e-3 && v !== 0) ? v.toExponential(2)
    : Math.abs(v) >= 1e5 ? v.toLocaleString("en-US", { maximumFractionDigits: 0 }) : +v.toPrecision(5)) + (unit ? " " + unit : "");
  const better = m => m.better === "lower" ? "lower is better" : m.better === "higher" ? "higher is better" : "no direction";

  async function load(first) {
    const [s, r] = await Promise.all([api("metrics"), api("metrics/recent?limit=40")]);
    if (!alive) return;
    S = s; recent = r;
    if (!selected || !S.metrics.find(m => m.name === selected)) selected = S.metrics.length ? S.metrics[0].name : null;
    series = selected ? await api("metrics/series?metric=" + encodeURIComponent(selected)) : null;
    if (!alive) return;
    paint(first);
  }

  function header() {
    const agents = new Set();
    const latest = S.metrics.reduce((m, x) => Math.max(m, x.last ?? -1), -1);
    strip.innerHTML = "";
    strip.append(readouts("Metrics", RUN.live ? "fleet · live" : "fleet", [
      ["metrics", comma(S.metrics.length)], ["records", comma(S.records)],
      ["reporting agents", comma(Math.max(0, ...S.metrics.map(m => m.agents)))],
      ["latest", latest >= 0 ? tplus(latest) : "–"],
      ["rejected lines", comma(S.rejected), S.rejected ? "not JSON, or no number" : null],
    ]));
    return agents;
  }

  function paint() {
    header();
    body.innerHTML = "";
    if (!S.metrics.length) {
      body.append(panel("No metrics yet", S.rejected ? `${S.rejected} entries rejected` : "no metric entries in the outbox",
        h("p", { class: "mx-how" }, "Agents publish one entry per measurement:"),
        h("pre", { class: "mx-code" }, `publish(kind="metric", data={"metric": "error_cm", "value": 9.8, "note": "bigger batch"})`),
        h("p", { class: "mx-how" }, "Direction, unit and a reference value: the same entry without a value, e.g. {\"metric\": \"error_cm\", \"better\": \"lower\", \"unit\": \"cm\"}." +
          (RUN.live ? " The page fills in as records arrive." : " This run's agents reported none."))));
      return;
    }
    const m = S.metrics.find(x => x.name === selected);
    // a counter (every record the same value) reads as a running total
    if (!params.get("view") && !viewChosen) view = series.value.length > 1 && series.value.every(v => v === series.value[0]) ? "cumulative" : "progress";
    const list = h("div", { class: "mx-list" }, S.metrics.map(x => h("button", { class: "mx-item" + (x.name === selected ? " on" : ""),
      onclick: () => { selected = x.name; showAll = false; viewChosen = false; by = null; setHash(); load(); } },
      h("span", { class: "mx-name" }, x.name),
      h("span", { class: "mx-best" }, x.best ? fmtV(x.best.value, x.unit) : fmtV(x.latest && x.latest.value, x.unit)),
      h("span", { class: "mx-sub" }, `${x.better ? (x.better === "lower" ? "↓ " : "↑ ") + (x.best ? "best" : "") : "latest"} · ${comma(x.records)} records · ${x.agents} agents`))));
    const chart = h("canvas", { class: "mx-chart" });
    const groups = new Set((series.agent || []).map(groupOf));
    const labelKeys = [...new Set((series.labels || []).flatMap(l => l ? Object.keys(l) : []))];
    if (!by) by = groups.size > 1 ? "group" : "fleet";
    const bys = [["fleet", "fleet"]].concat(groups.size > 1 ? [["group", "agent group"]] : [], labelKeys.map(k => ["label:" + k, k]));
    const seg = (items, cur, set) => h("div", { class: "seg" }, items.map(([k, l]) => h("button", { class: k === cur ? "on" : "", onclick: () => { set(k); setHash(); paint(); } }, l)));
    const tools = h("div", { class: "mx-tools" },
      h("span", { class: "mx-k" }, "view"), seg(VIEWS, view, k => { view = k; viewChosen = true; }),
      bys.length > 1 ? [h("span", { class: "mx-k" }, "series"), seg(bys, by, k => by = k)] : null,
      h("span", { class: "mx-k" }, "y"), seg([["fit", "fit"], ["all", "all values"]], yAll ? "all" : "fit", k => yAll = k === "all"),
      seg([["lin", "linear"], ["log", "log"]], yLog ? "log" : "lin", k => yLog = k === "log"));
    const desc = [better(m) + (m.guessed ? " (guessed from the name)" : ""), m.unit, m.reference != null ? `reference ${fmtV(m.reference)}` : null, m.description]
      .filter(Boolean).join(" · ");
    const chartPanel = h("section", { class: "pn mx-main" },
      h("header", {}, h("span", {}, m.name), h("i", {}, desc)), tools, chart);
    const board = leaderboard(m);
    body.append(h("div", { class: "mx-cols" }, h("div", { class: "mx-side" }, panel("Metrics", `${S.metrics.length} reported`, list)),
      h("div", { class: "mx-body" }, chartPanel, board, recentPanel())));
    requestAnimationFrame(() => draw(chart, m));
  }

  function setHash() {
    const q = new URLSearchParams({ m: selected || "", view, ...(by ? { by } : {}), ...(yAll ? { y: "all" } : {}), ...(yLog ? { log: "1" } : {}) });
    history.replaceState(null, "", "#/metrics?" + q);
  }

  // ---- series: rows grouped by the fleet, an agent group, a label, or another run ----
  function buildSeries() {
    const key = i => by === "group" ? groupOf(series.agent[i]) : by.startsWith("label:") ? ((series.labels[i] || {})[by.slice(6)] ?? "unlabelled") : (RUN.run.name || "this run");
    const map = new Map();
    const add = (name, t, v, agent, note, run) => {
      if (t == null) return;
      if (!map.has(name)) map.set(name, { name, pts: [], agents: new Set(), run });
      const s = map.get(name); s.pts.push([t, v, agent, note]); if (agent) s.agents.add(agent);
    };
    series.t.forEach((t, i) => add(key(i), t, series.value[i], series.agent[i], series.note[i], null));
    for (const c of series.compare || []) c.t.forEach((t, i) => add(c.run, t, c.value[i], c.agent[i], c.note[i], c.run));
    // colour follows the series, not its rank: this run's series by size (agents), then name; other runs after
    let list = [...map.values()].sort((a, b) => (!!a.run - !!b.run) || b.agents.size - a.agents.size || a.name.localeCompare(b.name));
    // fixed colours by order; past three, the rest fold into "other"
    if (list.length > SERIES.length) {
      const other = { name: "other", pts: list.slice(SERIES.length - 1).flatMap(s => s.pts), agents: new Set(list.slice(SERIES.length - 1).flatMap(s => [...s.agents])) };
      list = list.slice(0, SERIES.length - 1).concat([other]);
    }
    list.forEach((s, i) => { s.color = s.name === "other" ? OTHER_SERIES : SERIES[i]; s.pts.sort((a, b) => a[0] - b[0]); });
    return list;
  }

  function draw(c, m) {
    const H = 380, x = canvas(c, H), W = x.w;
    const L = 80, R = 18, T = 18, B = 58, pw = W - L - R, ph = H - T - B;
    const list = buildSeries(), dir = m.better;
    const all = list.flatMap(s => s.pts);
    if (!all.length) return;
    // y range from every value (or the best-so-far line's) and the reference, then the fixed
    // min/max; x from 0 to the run's end (now, live)
    const cum = view === "cumulative";
    // fitted: the bulk of the values, leaving out extreme outliers (3x the
    // interquartile range past the quartiles) so one outlier does not flatten the scale;
    // the chart says how many are off-scale, and zooming or toggling all-values shows them.
    let vals = all.map(p => p[1]), offScale = 0, inBulk = () => true;
    if (!yAll && !cum && vals.length >= 8) {
      const q = vals.slice().sort((a, b) => a - b), at = f => q[Math.floor(f * (q.length - 1))];
      const iqr = at(0.75) - at(0.25), lo3 = at(0.25) - 3 * iqr, hi3 = at(0.75) + 3 * iqr;
      if (iqr > 0) inBulk = v => v >= lo3 && v <= hi3;
      const kept = vals.filter(inBulk);
      offScale = vals.length - kept.length; vals = kept;
    }
    const logY = yLog && !cum && vals.some(v => v > 0);
    const shown = logY ? vals.filter(v => v > 0) : vals;
    let lo = Math.min(...shown), hi = Math.max(...shown);
    if (m.reference != null && (!logY || m.reference > 0) && inBulk(m.reference)) { lo = Math.min(lo, m.reference); hi = Math.max(hi, m.reference); }
    if (cum) { lo = 0; hi = Math.max(...list.map(s => s.pts.reduce((a, p) => a + p[1], 0))); }
    if (logY) { lo = Math.log10(lo); hi = Math.log10(hi); }
    if (hi === lo) { hi += 1; lo -= 1; }
    const pad = (hi - lo) * 0.06; lo -= pad; hi += pad;
    const tEnd = Math.max(RUN.live ? liveNow() : RUN.run.duration, ...all.map(p => p[0]), 60);
    // the mouse's view, while it is of this chart (another metric, view, series or scale: fitted again)
    const key = [m.name, view, by, logY, yAll].join("|");
    if (zoom && zoom.key !== key) zoom = null;
    let t0 = 0, t1 = tEnd;
    if (zoom) ({ lo, hi, t0, t1 } = zoom);
    const X = t => L + (t - t0) / (t1 - t0) * pw;
    const Y = v => T + (1 - ((logY ? Math.log10(Math.max(v, 1e-300)) : v) - lo) / (hi - lo)) * ph;
    const valueAt = py => { const u = lo + (1 - (py - T) / ph) * (hi - lo); return logY ? 10 ** u : u; };
    // axes: sparse ticks, mono labels
    x.font = "10.5px 'IBM Plex Mono', monospace"; x.textBaseline = "middle";
    x.fillStyle = P.line; x.fillRect(L, T + ph, pw, 1); x.fillRect(L, T, 1, ph);
    x.textAlign = "right";
    // tick labels: millions and thousands as 72.1M / 512k, with the decimals the tick spacing needs
    const span = logY ? 10 ** hi - 10 ** lo : hi - lo;
    const tickText = v => {
      const a = Math.abs(v), [d, u] = a >= 1e9 ? [1e9, "B"] : a >= 1e6 ? [1e6, "M"] : a >= 1e4 ? [1e3, "k"] : [1, ""];
      const places = Math.max(0, Math.min(6, Math.ceil(-Math.log10(span / 5 / d)) + 0));
      return u ? (v / d).toFixed(places) + u : +v.toPrecision(6);
    };
    const yTick = v => { x.fillStyle = P.line; x.fillRect(L - 4, Math.round(Y(v)), 4, 1); x.fillStyle = P.dim; x.fillText(tickText(v), L - 8, Y(v)); };
    const logTicks = [];
    if (logY) {  // 1, 2, 5 per decade; only 1s when the range spans many decades
      const steps = hi - lo > 4 ? [1] : [1, 2, 5];
      for (let e = Math.floor(lo); e <= Math.ceil(hi); e++) for (const k of steps) { const v = k * 10 ** e; if (Math.log10(v) >= lo && Math.log10(v) <= hi) logTicks.push(v); }
    }
    if (logTicks.length >= 2) logTicks.forEach(yTick);
    else if (logY) {  // within one decade: evenly spaced values, placed on the log scale
      const a = 10 ** lo, z = 10 ** hi, yStep = nice((z - a) / 5);
      for (let v = Math.ceil(a / yStep) * yStep; v <= z; v += yStep) yTick(v);
    } else {
      const yStep = nice((hi - lo) / 5);
      for (let v = Math.ceil(lo / yStep) * yStep; v <= hi; v += yStep) yTick(v);
    }
    x.textAlign = "center";
    const [unitS, u, word] = tEnd >= 3 * 3600 ? [3600, "h", "hours"] : tEnd >= 180 ? [60, "m", "minutes"] : [1, "s", "seconds"];
    const xStep = nice((t1 - t0) / unitS / 6) * unitS;
    for (let t = Math.max(0, Math.ceil(t0 / xStep) * xStep); t <= t1 + 1e-6; t += xStep) {
      x.fillStyle = P.line; x.fillRect(Math.round(X(t)), T + ph, 1, 4);
      x.fillStyle = P.dim; x.fillText(`${+(t / unitS).toFixed(2)}${u}`, X(t), T + ph + 14);
    }
    x.fillText(`${word} since start`, L + pw / 2, T + ph + 30);
    x.save(); x.translate(14, T + ph / 2); x.rotate(-Math.PI / 2);
    x.fillText(m.name + (m.unit ? ` (${m.unit})` : ""), 0, 0); x.restore();
    x.textAlign = "left";
    // reference: a dashed line and its label
    if (m.reference != null && !cum) {
      const ry = Math.round(Y(m.reference)) + 0.5;
      x.strokeStyle = P.dim; x.lineWidth = 1; x.setLineDash([4, 4]);
      x.beginPath(); x.moveTo(L, ry); x.lineTo(L + pw, ry); x.stroke(); x.setLineDash([]);
    }
    x.save(); x.beginPath(); x.rect(L + 1, T - 6, pw + 6, ph + 6); x.clip();
    const hits = [];
    const diamond = (px, py, r, fill, color) => {
      x.beginPath(); x.moveTo(px, py - r); x.lineTo(px + r, py); x.lineTo(px, py + r); x.lineTo(px - r, py); x.closePath();
      if (fill) { x.fillStyle = color; x.fill(); x.strokeStyle = P.bg; x.lineWidth = 1.5; x.stroke(); }
      else { x.strokeStyle = color; x.lineWidth = 1.2; x.stroke(); }
    };
    const end = RUN.live ? liveNow() : tEnd;
    for (const s of list) {
      if (cum) {  // running total: a step line
        let sum = 0; x.strokeStyle = s.color; x.lineWidth = 1.5; x.beginPath(); x.moveTo(X(0), Y(0));
        for (const p of s.pts) { x.lineTo(X(p[0]), Y(sum)); sum += p[1]; x.lineTo(X(p[0]), Y(sum)); hits.push([X(p[0]), Y(sum), s, p, sum]); }
        x.lineTo(X(end), Y(sum)); x.stroke();
        continue;
      }
      if (view === "agents") {  // one hairline per agent
        const by = new Map();
        for (const p of s.pts) { if (!by.has(p[2])) by.set(p[2], []); by.get(p[2]).push(p); }
        x.globalAlpha = 0.5; x.strokeStyle = s.color; x.lineWidth = 1;
        for (const pts of by.values()) { x.beginPath(); pts.forEach((p, i) => i ? x.lineTo(X(p[0]), Y(p[1])) : x.moveTo(X(p[0]), Y(p[1]))); x.stroke(); }
        x.globalAlpha = 1;
        for (const p of s.pts) { x.fillStyle = s.color; x.fillRect(X(p[0]) - 1.5, Y(p[1]) - 1.5, 3, 3); hits.push([X(p[0]), Y(p[1]), s, p]); }
        continue;
      }
      // progress: attempts faded (more faded the more there are), bests filled on the best-so-far step line
      x.globalAlpha = Math.max(0.07, Math.min(0.42, 0.42 * Math.sqrt(150 / s.pts.length)));
      const r = s.pts.length > 800 ? 3.2 : 4.5;
      for (const p of s.pts) diamond(X(p[0]), Y(p[1]), r, false, s.color);
      x.globalAlpha = 1;
      for (const p of s.pts) hits.push([X(p[0]), Y(p[1]), s, p]);
      if (!dir) continue;
      const bests = bestsOf(s.pts, dir);
      x.strokeStyle = s.color; x.lineWidth = 2; x.beginPath();
      bests.forEach((p, i) => { if (i) x.lineTo(X(p[0]), Y(bests[i - 1][1])); i ? x.lineTo(X(p[0]), Y(p[1])) : x.moveTo(X(p[0]), Y(p[1])); });
      x.lineTo(X(Math.max(end, s.pts[s.pts.length - 1][0])), Y(bests[bests.length - 1][1])); x.stroke();
      for (const p of bests) diamond(X(p[0]), Y(p[1]), 5.5, true, s.color);
      s.best = bests[bests.length - 1];
    }
    x.restore();
    // bottom left: what the fit left out, and the mouse's controls (as on the fleet map)
    x.font = "10.5px 'IBM Plex Mono', monospace"; x.fillStyle = P.faint; x.textAlign = "left";
    x.fillText((offScale && !zoom ? `${offScale} value${offScale > 1 ? "s" : ""} off-scale (y: all values) · ` : "")
      + "scroll zoom · ctrl time · shift value · drag move · double-click reset", L, H - 8);
    if (m.reference != null && !cum) {  // the reference's label, over the data
      const ry = Math.round(Y(m.reference)) + 0.5, label = `${m.reference_label || "reference"} ${+m.reference.toPrecision(6)}`;
      x.font = "10.5px 'IBM Plex Mono', monospace";
      const tw = x.measureText(label).width, ty = ry + (dir === "lower" ? 11 : -10);
      x.fillStyle = P.bg; x.fillRect(L + pw - tw - 10, ty - 7, tw + 8, 14);
      x.fillStyle = P.muted; x.textAlign = "right"; x.fillText(label, L + pw - 4, ty); x.textAlign = "left";
    }
    // legend, top right: a line swatch, the series and how many agents
    x.font = "11.5px 'IBM Plex Mono', monospace";
    const rows = list.map(s => `${s.name} (n=${s.agents.size})`), lw = Math.max(...rows.map(r => r.length)) * 7 + 44;
    x.fillStyle = "rgba(10,13,13,0.88)"; x.fillRect(L + pw - lw - 10, T, lw + 10, rows.length * 18 + 8);
    rows.forEach((r, i) => {
      const ly = T + 10 + i * 18, lx = L + pw - lw;
      x.fillStyle = list[i].color; x.fillRect(lx, ly, 24, 2);
      x.fillStyle = P.ink; x.fillText(r, lx + 32, ly + 1);
    });
    // hover: the nearest record; click: that moment on the fleet map
    const tipFor = hit => {
      const [, , s, p] = hit;
      return `<b>${esc(s.name)}</b> · ${esc(p[2] || "unattributed")}<br>${esc(fmtV(view === "cumulative" ? hit[4] : p[1], m.unit))} · ${tplus(p[0])}${p[3] ? "<br>" + esc(p[3]) : ""}`;
    };
    const near = e => {
      const b = c.getBoundingClientRect(), mx = e.clientX - b.left, my = e.clientY - b.top;
      let best = null, bd = 14 * 14;
      for (const hit of hits) { const d = (hit[0] - mx) ** 2 + (hit[1] - my) ** 2; if (d < bd) { bd = d; best = hit; } }
      return best;
    };
    // off a record, inside the plot: the value and time under the cursor
    const at = e => {
      const b = c.getBoundingClientRect(), mx = e.clientX - b.left, my = e.clientY - b.top;
      if (mx < L || mx > L + pw || my < T || my > T + ph) return null;
      return `${esc(fmtV(valueAt(my), m.unit))} · ${tplus(t0 + (mx - L) / pw * (t1 - t0))}`;
    };
    c.onmousemove = e => {
      const hit = near(e), here = hit ? null : at(e);
      if (hit) showTip(e, tipFor(hit)); else if (here) showTip(e, here); else hideTip();
      c.style.cursor = hit && hit[3][2] && BY[hit[3][2]] != null ? "pointer" : "crosshair";
    };
    c.onmouseleave = hideTip;
    // the mouse: scroll zooms around the pointer (ctrl: time only, shift: value only), drag pans,
    // double-click fits again
    const viewNow = () => zoom || { key, lo, hi, t0, t1 };
    c.onwheel = e => {
      const b = c.getBoundingClientRect(), mx = e.clientX - b.left, my = e.clientY - b.top;
      if (mx < L || mx > L + pw || my < T || my > T + ph) return;
      e.preventDefault(); hideTip();
      const z = { ...viewNow() }, f = Math.exp(Math.sign(e.deltaY) * Math.min(Math.abs(e.deltaY), 100) / 100 * 0.2);
      const fy = 1 - (my - T) / ph, fx = (mx - L) / pw;
      if (!e.ctrlKey) { const u = z.lo + fy * (z.hi - z.lo), r = (z.hi - z.lo) * f; z.lo = u - fy * r; z.hi = z.lo + r; }
      if (!e.shiftKey) { const t = z.t0 + fx * (z.t1 - z.t0), r = (z.t1 - z.t0) * f; z.t0 = t - fx * r; z.t1 = z.t0 + r; }
      zoom = { ...z, key }; draw(c, m);
    };
    c.onmousedown = e => {
      if (e.button) return;
      const sx0 = e.clientX, sy0 = e.clientY, z = viewNow();
      let moved = false;
      const move = ev => {
        const dx = ev.clientX - sx0, dy = ev.clientY - sy0;
        if (!moved && Math.abs(dx) + Math.abs(dy) < 4) return;
        moved = true; hideTip();
        const st = (z.t1 - z.t0) / pw * dx, sv = (z.hi - z.lo) / ph * dy;
        zoom = { key, t0: z.t0 - st, t1: z.t1 - st, lo: z.lo + sv, hi: z.hi + sv }; draw(c, m);
      };
      const up = () => { removeEventListener("mousemove", move); removeEventListener("mouseup", up); if (moved) c.dataset.dragged = "1"; };
      addEventListener("mousemove", move); addEventListener("mouseup", up);
    };
    c.ondblclick = () => { zoom = null; draw(c, m); };
    c.onclick = e => {
      if (c.dataset.dragged) { delete c.dataset.dragged; return; }
      const hit = near(e); if (hit && hit[2].run == null && BY[hit[3][2]] != null) location.hash = `#/fleet?focus=${hit[3][2]}&t=${Math.round(hit[3][0])}&span=600&row=120`; };
  }

  // per agent: its best (or latest, without a direction; or its total, for a running total), how many records, its last note
  function leaderboard(m) {
    const per = new Map(), total = view === "cumulative";
    series.t.forEach((t, i) => {
      const a = series.agent[i] || "unattributed", v = series.value[i];
      if (!per.has(a)) per.set(a, { agent: a, n: 0, best: null, bestT: null, latest: null, latestT: -1e18, note: null });
      const r = per.get(a); r.n++;
      if (total) { r.best = (r.best || 0) + v; r.bestT = t; }
      else if (r.best == null || (m.better === "lower" ? v < r.best : m.better === "higher" ? v > r.best : (t ?? 0) >= r.latestT)) { r.best = v; r.bestT = t; }
      if ((t ?? 0) >= r.latestT) { r.latest = v; r.latestT = t ?? 0; r.note = series.note[i] || r.note; }
    });
    const grouped = new Set([...per.keys()].map(groupOf)).size > 1;
    const rows = [...per.values()].sort((p, q) => !total && m.better === "lower" ? p.best - q.best : q.best - p.best);
    const shown = showAll ? rows : rows.slice(0, 15);
    const t = h("table", { class: "tbl mx-board" }, h("tr", {}, ["", "agent", "group", total ? "total" : m.better ? "best" : "latest", total ? "last" : "at", "records", "latest", "last note", ""].map((l, i) =>
      i === 2 && !grouped ? null : h("th", { class: [3, 5, 6].includes(i) ? "r" : "" }, l))),
      shown.map((r, i) => h("tr", { class: BY[r.agent] != null ? "click" : "", onclick: () => { if (BY[r.agent] != null) location.hash = "#/agent/" + r.agent; } },
        h("td", { class: "dim" }, m.better || total ? String(i + 1) : ""), h("td", { class: "mono" + (i === 0 && (m.better || total) ? " lead" : "") }, r.agent), grouped ? h("td", { class: "dim" }, groupOf(r.agent)) : null,
        h("td", { class: "r" }, fmtV(r.best, m.unit)), h("td", { class: "dim" }, r.bestT != null ? tplus(r.bestT) : "–"), h("td", { class: "r" }, comma(r.n)),
        h("td", { class: "r dim" }, fmtV(r.latest)), h("td", { class: "mx-note", title: r.note || "" }, r.note || ""),
        h("td", {}, BY[r.agent] != null && r.bestT != null ? h("a", { class: "lm-map", href: `#/fleet?focus=${r.agent}&t=${Math.round(r.bestT)}&span=600&row=120`, onclick: e => e.stopPropagation() }, "map") : null))));
    const more = rows.length > shown.length ? h("button", { class: "btn wide", onclick: () => { showAll = true; paint(); } }, `show all ${comma(rows.length)} agents`) : null;
    return panel("Leaderboard", total ? "each agent's total" : m.better ? `each agent's best · ${m.better} is better` : "each agent's latest value · no direction declared", t, more);
  }

  function recentPanel() {
    return panel("Latest records", "across every metric",
      h("table", { class: "tbl mx-recent" }, recent.slice(0, 20).map(([t, agent, metric, value, note]) =>
        h("tr", {}, h("td", { class: "dim" }, t != null ? tplus(t) : "–"), h("td", { class: "mono" }, agent || "–"), h("td", {}, metric),
          h("td", { class: "r" }, fmtV(value)), h("td", { class: "mx-note", title: note || "" }, note || "")))));
  }

  // a live run: reload when new records arrive (at most every 3 s), keeping the page where it is
  let seen = null, timer = null;
  const unsub = RUN.live ? liveSubscribe(p => {
    const n = p.T ? p.T.metrics : null;
    if (n == null || n === seen || timer) return;
    seen = n;
    timer = setTimeout(() => { timer = null; const y = scrollY; load().then(() => scrollTo(0, y)); }, 3000);
  }) : null;
  pageCleanup = () => { alive = false; if (unsub) unsub(); clearTimeout(timer); hideTip(); };
  strip.append(h("div", { class: "loading" }, "loading metrics…"));
  load(true).catch(e => { body.innerHTML = ""; body.append(h("div", { class: "loading" }, "could not load metrics: " + e.message)); });
}

function nice(step) {
  const p = Math.pow(10, Math.floor(Math.log10(step || 1))), f = step / p;
  return (f <= 1 ? 1 : f <= 2 ? 2 : f <= 2.5 ? 2.5 : f <= 5 ? 5 : 10) * p;
}

pages.metrics = metricsPage;
