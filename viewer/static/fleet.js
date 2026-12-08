"use strict";
// The fleet map: time runs left to right, every agent is a line. A line is drawn
// heavy while its agent waits on the model; actions are ticks; a message is a
// transfer between two lines; results are stations. Zooming the rows resolves the
// whole-fleet texture into lines, then labels, then the agents' own text.
// The run arrives like a map: an activity texture per zoom level for the whole fleet,
// then tiles of calls and events (a block of agents × a stretch of time) for what is
// on screen, and labels and transcripts only once they can be read.

const TICK = { post: P.signal, result: P.mint, write: P.mint, shell: "rgba(232,233,214,0.85)", plan: P.mint, talk: P.signal, error: P.alarm, think: P.dim, read: P.faint, wait: P.faint, branch: P.faint, other: P.faint, metric: P.ink, cancelled: P.muted };
// The four states of an agent's time: model decoding (the server working
// on its call: prefill and generation), queued for model (the node's admission, then the model
// server's own queue: never to read as the model working), a tool running (the agent's own
// waits included), and overhead, everything else, drawn as nothing. Model time is the row's
// white line: decoding a heavy white bar, queued a thin dim one (both toned by row height:
// drawRows); tools a muted mint beside it; markers ride on top.
const ST = { tool: "rgb(88,160,134)" };
// Actions that are a tool call (the gap after a call is coloured by its first)
const GAP = new Set(["shell", "plan", "talk", "post", "read", "wait", "branch", "other"]);
const LABELLED = new Set(["shell", "talk", "post", "plan", "result", "write", "error", "metric", "cancelled"]);
// a live run: agents' states (t thinking, w working, a waiting, i idle, o off), as the gutter shows them
const STATE_FILL = { t: P.ink, w: ST.tool, a: P.dim, i: P.hair, o: null };
const RECENT = 15;  // seconds an action stays highlighted at the now edge
const GUTTER = 148, MINI = 38, RULER = 26, TOP = MINI + RULER;
// Blank band above the first row and below the last (view.y runs from -PAD) so the first agent's
// name and labels are not clipped by the ruler and the last row clears the legend.
const PAD = 8;
// Calls and events drawn one by one per frame; past this the texture stands in.
const BUDGET = 60000;
// Zooming in, the tiles are asked for once the view is within this factor of the budget.
const PREFETCH = 1.5;
const KEEP_TILES = 600, LABEL_TILES = 200, TEXT_CHUNKS = 4, BAND = 64;
// An agent's own text is drawn under its line once a row holds two lines of it (62 px); the
// lines grow with the row.
const TEXT_ROW = 62;  // labels from ~1 px = 160 ms at 70 px rows
// Message lines stroked one by one up to this many on screen; past it, a density image.
const LINE_STROKES = 4000, REDENSITY = 90;

function fleet(main, _parts, params) {
  const F = fleetData();
  const root = h("div", { class: "fl" });
  const head = h("div", { class: "fl-head" });
  const stage = h("div", { class: "fl-stage" });
  const cv = h("canvas", { class: "fl-canvas" });
  const tipBox = h("div", { class: "fl-tip" });
  const panel = h("aside", { class: "fl-panel" });
  const foot = h("div", { class: "fl-foot" },
    ["scroll  zoom", "ctrl+scroll  time axis", "shift+scroll  agent axis", "drag  pan", "double-click  focus", "space  play"]
      .map(t => { const [k, v] = t.split("  "); return h("span", {}, h("b", {}, k), " ", v); }));
  const legend = h("div", { class: "fl-legend" },
    h("span", {}, h("i", { class: "lg-direct" }), "direct message"), h("span", {}, h("i", { class: "lg-post" }), "channel post"),
    h("span", {}, h("i", { class: "lg-result" }), "result"), h("span", {}, h("i", { class: "lg-write" }), "volume write"),
    // Legacy 2-byte cell maps record model calls as a single combined state.
    ...(RUN.map.cell ? [h("span", {}, h("i", { class: "lg-decode" }), "model decoding"), h("span", {}, h("i", { class: "lg-queue" }), "queued for model")]
      : [h("span", {}, h("i", { class: "lg-model" }), "model call")]),
    h("span", {}, h("i", { class: "lg-tool" }), "tool"), h("span", {}, h("i", { class: "lg-idle" }), "waiting (wait tool)"),
    h("span", {}, h("i", { class: "lg-gap" }), "overhead"));
  if (F.live) legend.append(h("span", { class: "lg-states" }, h("i", { class: "st-t" }), "thinking", h("i", { class: "st-w" }), "working",
    h("i", { class: "st-a" }), "waiting", h("i", { class: "st-i" }), "idle"));
  legend.append(h("span", {}, h("i", { class: "lg-metric" }), "metric"));
  foot.prepend(legend);
  stage.append(cv, tipBox, panel);
  root.append(head, stage, foot);
  main.append(root);

  // ---------- header readouts ----------
  const R = RUN.run;
  const read = {};
  const cell = (label, id, wide) => h("div", { class: "fl-cell" + (wide ? " wide" : "") }, h("span", {}, label), read[id] = h("b", {}, "–"));
  const order = h("button", { class: "fl-btn" }, "order · id");
  const play = h("button", { class: "fl-btn" }, "▶ play");
  // Playback speed: run seconds per real second. Click for faster, shift-click (or [ ]) to step.
  const SPEEDS = [5, 15, 45, 135, 405, 1215];
  const speed = h("button", { class: "fl-btn", title: "playback speed: click faster, shift-click slower ([ and ])" }, "45×");
  const fit = h("button", { class: "fl-btn", title: "fit the whole run (0)" }, "fit");
  const zoomOut = h("button", { class: "fl-btn sq", title: "zoom out (−)" }, "−");
  const zoomIn = h("button", { class: "fl-btn sq", title: "zoom in (+)" }, "+");
  const toNow = h("button", { class: "fl-btn now", title: "follow the now edge (n)" }, "⇥ now");
  const back = h("button", { class: "fl-back" }, h("i"), "back to now");
  head.append(
    h("div", { class: "fl-title" }, h("span", {}, F.live ? "fleet · live" : "fleet"), h("b", {}, R.name || R.id)),
    cell("agents", "agents"), cell(F.live ? "now" : "run", "run"), cell("calls", "calls"), cell("messages", "msgs"),
    cell("cursor", "t"), F.live ? cell("think · work · wait · idle", "active") : cell("thinking", "active"), cell("scale", "scale", !F.live),
    h("div", { class: "fl-tools" }, order, play, F.live ? null : speed, zoomOut, zoomIn, fit, F.live ? toNow : null));
  if (F.live) stage.append(back);
  // a live run the server is still reading for the first time: say so, and how far it has got
  const catching = h("div", { class: "fl-catch" }, h("b", {}, "reading the run"), h("span"), h("i"));
  stage.append(catching);
  function catchUp(c) {
    catching.classList.toggle("show", !!c);
    if (!c) return;
    const done = c.done || 0, total = Math.max(done, c.total || 0);
    catching.querySelector("b").textContent = c.stage === "journals"
      ? `reading the run: ${comma(done)} / ${comma(total)} agents` : `reading the run: ${comma(done)} / ${comma(total)} model calls`;
    catching.querySelector("span").textContent = c.stage === "journals"
      ? "every call is in; now the messages each agent received"
      : `${comma(F.n)} agents · the map fills in from the left as the calls are read`;
    catching.querySelector("i").style.setProperty("--done", (total ? 100 * done / total : 0).toFixed(1) + "%");
  }
  if (F.live) catchUp(LIVE && LIVE.catching_up);
  read.scale.parentElement.classList.add("shrink");  // the readouts that give way when the header is full
  read.t.parentElement.classList.add("optional");
  read.agents.textContent = comma(F.n);
  read.run.textContent = clock(F.D);
  read.calls.textContent = comma(RUN.T.calls);
  read.msgs.textContent = comma(RUN.messages.count);

  // ---------- view state ----------
  const view = { t: 0, pxs: 1, y: 0, rowH: 8, cursor: null, row: -1, playing: false, play: 0, sel: null, speed: 2, followAt: 0.3,
    followNow: F.live, fitLive: F.live };
  let W = 0, H = 0, dpr = 1, x2d = null, dirty = true, rowsMode = false;
  const redraw = () => { dirty = true; };
  F.redraw = redraw;
  const rowsH = () => H - TOP;
  const xOf = t => GUTTER + (t - view.t) * view.pxs;
  const tOf = x => view.t + (x - GUTTER) / view.pxs;
  const yOf = r => TOP + r * view.rowH - view.y;
  const midOf = () => view.rowH >= TEXT_ROW ? 13 : view.rowH / 2;
  // a live run's right edge is the now edge, with room after it
  const NOW_AT = 0.9;
  function clamp() {
    if (!(W > GUTTER)) return;
    if (!Number.isFinite(F.D) || F.D <= 0) F.D = 1;
    // Allow zooming out well beyond the full run width (up to 4× run span) while keeping the run in view.
    const minPxs = (W - GUTTER) / (F.D * 4);
    view.pxs = Math.max(minPxs, Math.min(600, view.pxs));
    const span = (W - GUTTER) / view.pxs;
    if (F.live) {
      const maxT = F.D + span * (1 - NOW_AT) - span;
      const minT = Math.min(-F.D * 0.02, F.D - span);
      view.t = Math.max(minT, Math.min(Math.max(minT, maxT), view.t));
    } else if (span > F.D) {
      // Zoomed out past full run width: keep the entire run [0, F.D] inside the viewport.
      view.t = Math.max(F.D - span, Math.min(0, view.t));
    } else {
      view.t = Math.max(-F.D * 0.02, Math.min(F.D * 1.02 - span, view.t));
    }
    view.rowH = Math.max(0.25, Math.min(900, view.rowH));
    const total = F.n * view.rowH;
    view.y = Math.max(-PAD, Math.min(Math.max(-PAD, total - rowsH() + PAD), view.y));
  }
  // Rows that fill the stage between the two bands.
  function fitRowH() { return Math.max(0.25, (rowsH() - 2 * PAD) / F.n); }
  function fitAll() {
    view.pxs = F.live ? (W - GUTTER) * NOW_AT / F.D : (W - GUTTER - 16) / F.D; view.t = 0;
    view.rowH = fitRowH(); view.y = -PAD; clamp(); dirty = true;
  }
  function resize() {
    const b = stage.getBoundingClientRect(); dpr = devicePixelRatio || 1;
    W = Math.floor(b.width); H = Math.floor(b.height);
    cv.width = W * dpr; cv.height = H * dpr; cv.style.width = W + "px"; cv.style.height = H + "px";
    x2d = cv.getContext("2d"); x2d.setTransform(dpr, 0, 0, dpr, 0, 0); dirty = true;
  }
  let anim = null;
  function animateTo(target) {
    const from = { t: view.t, pxs: view.pxs, y: view.y, rowH: view.rowH }, start = performance.now();
    anim = now => {
      const k = Math.min(1, (now - start) / 420), e = 1 - Math.pow(1 - k, 3);
      for (const key in target) view[key] = key === "pxs" || key === "rowH"
        ? Math.exp(Math.log(from[key]) + (Math.log(target[key]) - Math.log(from[key])) * e)
        : from[key] + (target[key] - from[key]) * e;
      clamp(); dirty = true;
      if (k >= 1) anim = null;
    };
  }
  function focusAgent(row, t) {
    const rowH = Math.max(view.rowH, Math.min(420, rowsH() * 0.62));
    const pxs = Math.max(view.pxs, (W - GUTTER) / 600);
    animateTo({ rowH, pxs, y: row * rowH - (rowsH() - rowH) / 2, t: t - (W - GUTTER) / pxs / 2 });
  }

  // ---------- drawing ----------
  function draw(now) {
    const x = x2d; if (!x) return;
    x.fillStyle = P.bg; x.fillRect(0, 0, W, H);
    const tA = tOf(GUTTER), tB = tOf(W), rH = view.rowH;
    const r0 = Math.max(0, Math.floor(view.y / rH)), r1 = Math.min(F.n - 1, Math.ceil((view.y + rowsH()) / rH));
    x.save(); x.beginPath(); x.rect(GUTTER, TOP, W - GUTTER, rowsH()); x.clip();
    gridLines(x, tA, tB);
    // Lines one by one whenever each agent has a pixel row and that many fit the budget; the
    // texture otherwise (keeps 1-2 px rows crisp instead of stretching the texture into streaks).
    const span = Math.max(0, Math.min(F.D, tB) - Math.max(0, tA));
    rowsMode = rH >= 1 && (r1 - r0 + 1) * span * F.density <= BUDGET;
    if (F.live) { x.fillStyle = "#0b0f0f"; x.fillRect(Math.max(GUTTER, xOf(F.D)), TOP, W, rowsH()); }
    if (!rowsMode) {
      drawTexture(x, tA, tB, r0, r1);
      if (F.linesComplete()) drawMessages(x, tA, tB);
      // nearly close enough for lines: ask for the tiles now, so they are here when the view gets there
      if (rH >= 1 && (r1 - r0 + 1) * span * F.density <= PREFETCH * BUDGET) F.needTiles(r0, r1, F.chunkOf(tA - F.maxCall), F.chunkOf(tB), false, redraw);
    }
    else {
      const c0 = F.chunkOf(tA - F.maxCall), c1 = F.chunkOf(tB);
      const labels = rH >= 34 && F.blocksOf(r0, r1).size * (c1 - c0 + 1) <= LABEL_TILES;
      if (!F.needTiles(r0, r1, c0, c1, labels, redraw)) drawTexture(x, tA, tB, r0, r1);  // until the tiles arrive
      if (rH >= TEXT_ROW) { drawMessages(x, tA, tB); drawRows(x, tA, tB, r0, r1, c0, c1, labels); }
      else { drawRows(x, tA, tB, r0, r1, c0, c1, labels); drawMessages(x, tA, tB); }
    }
    read.scale.textContent = `${scaleText(1 / view.pxs)} / px · ${view.rowH >= 1 ? view.rowH.toFixed(0) + " px rows" : (1 / view.rowH).toFixed(1) + " agents / px"}`;
    if (F.live) drawNow(x, r0, r1, now);
    if (view.cursor != null) { x.fillStyle = "rgba(232,233,214,0.35)"; x.fillRect(view.cursor, TOP, 1, rowsH()); }
    if (view.playing || view.play > 0) drawPlayhead(x, now);
    x.restore();
    drawGutter(x, r0, r1, now);
    drawMini(x);
    drawRuler(x, tA, tB);
  }

  function gridLines(x, tA, tB) {
    const step = niceStep(110 / view.pxs);
    x.fillStyle = P.grid;
    for (let t = Math.max(0, Math.ceil(tA / step) * step); t <= tB; t += step) x.fillRect(Math.round(xOf(t)), TOP, 1, rowsH());
  }

  // the whole fleet as an image: one pixel row per agent, one column per time bin;
  // coarser levels show through until a finer one arrives
  function drawTexture(x, tA, tB, r0, r1) {
    const span = Math.max(1, Math.min(F.D, tB) - Math.max(0, tA)), level = F.levelFor(span, W - GUTTER);
    F.needTexture(level, r0, r1, redraw);
    // Smooth, monotonic transition as rows grow from 1 px to 6+ px: keep bar opacity
    // steady (avoid dimming at 3 px and snapping back up at 4 px) while gaps open gently
    // between rows so zooming between texture and row rendering never pops.
    const rH = view.rowH, mid = midOf(), TD = F.TD;
    const gapT = Math.max(0, Math.min(1, (rH - 2) / 4));
    const cover = 1 - 0.5 * gapT;
    const hh = rH >= 6 ? Math.min(rH * 0.42, 8) : rH * cover;
    x.globalAlpha = 1;
    x.imageSmoothingEnabled = true;
    for (const L of F.levels) {
      if (L > level) break;
      const tex = F.texture(L); if (!tex) continue;
      const sx = Math.max(0, tA / TD * L), ex = Math.min(L, Math.min(tB, F.D) / TD * L);
      if (ex <= sx) continue;
      const dx = xOf(sx / L * TD), dw = (ex - sx) / L * TD * view.pxs;
      // stretched past its resolution (a cell wider than 2 px): crisp cells, not smeared ones
      x.imageSmoothingEnabled = dw / (ex - sx) <= 2;
      if (rH <= 2) x.drawImage(tex, sx, view.y / rH, ex - sx, rowsH() / rH, dx, TOP, dw, rowsH());
      else for (let r = r0; r <= r1; r++) x.drawImage(tex, sx, r, ex - sx, 1, dx, yOf(r) + mid - hh / 2, dw, hh);
    }
    x.globalAlpha = 1;
  }

  function drawRows(x, tA, tB, r0, r1, c0, c1, labels) {
    const rH = view.rowH, mid = rH / 2;
    const heavy = Math.max(1, Math.min(4, rH * 0.36));
    const text = rH >= TEXT_ROW && c1 - c0 < TEXT_CHUNKS;
    if (text) F.beginTranscriptPass();
    x.font = "11px 'IBM Plex Mono', monospace"; x.textBaseline = "middle";
    const tickH = Math.max(2, Math.min(10, rH * 0.7)), recent = recentSpan();
    // Smoothly ramp row luminance, tool tone, and center guide hairlines from the texture's
    // muted values at compact rows (<= 6 px) up to full detail as rows open up, avoiding any
    // hard visual jump when switching from texture to per-row drawing.
    const rowFade = Math.max(0, Math.min(1, (rH - 5) / 13));
    const hairAlpha = rH > 7 ? Math.min(1, (rH - 7) / 11) * 0.09 : 0;
    const hairC = hairAlpha > 0 ? `rgba(232,233,214,${hairAlpha.toFixed(3)})` : null;
    const thin = Math.max(1, Math.round(heavy * 0.4)), toolH = rH >= 12 ? Math.max(1, heavy * 0.75) : heavy;
    const lum = 0.38 + 0.62 * rowFade;
    const decodeC = `rgba(232,233,214,${lum.toFixed(2)})`, waitC = `rgba(232,233,214,${(0.14 + 0.24 * lum).toFixed(2)})`,
      modelC = `rgba(232,233,214,${(0.7 * lum).toFixed(2)})`,
      toolC = rowFade >= 0.99 ? ST.tool : `rgba(88,160,134,${(0.58 + 0.42 * rowFade).toFixed(2)})`;
    for (let r = r0; r <= r1; r++) {
      const a = F.order[r], y = yOf(r), cy = y + (rH >= TEXT_ROW ? 13 : mid);
      if (r === view.row) { x.fillStyle = "rgba(232,233,214,0.035)"; x.fillRect(GUTTER, y, W - GUTTER, rH); }
      if (hairC) { x.fillStyle = hairC; x.fillRect(GUTTER, Math.round(cy), W - GUTTER, 1); }
      const span = (kind, t0, t1) => {
        const g0 = Math.max(GUTTER - 2, xOf(t0)), g1 = Math.min(W + 2, xOf(t1));
        if (g1 < GUTTER || g0 > W) return;
        if (kind === "wait") {
          // The agent chose to wait (for a message, a file, a process): idle, not working.
          // A thin faint dotted line, never the tool colour (a fleet idling in wait read as busy).
          x.fillStyle = waitC;
          for (let gx = g0; gx < g1; gx += 4) x.fillRect(gx, cy - thin / 2, Math.min(1.5, g1 - gx), thin);
          return;
        }
        x.fillStyle = toolC;
        x.fillRect(g0, cy - toolH / 2, Math.max(1, g1 - g0), toolH);
      };
      for (let c = c0; c <= c1; c++) {
        const d = F.slice(a, c); if (!d) continue;
        const cs = d.cs, ce = d.ce, et = d.et, ek = d.ek, es = d.es, ed = d.ed, cq = d.q;
        for (let i = Math.max(0, bsearch(ce, tA) - 1); i < cs.length && cs[i] <= tB; i++) {
          const x0 = Math.max(GUTTER - 2, xOf(cs[i])), x1 = Math.min(W + 2, xOf(ce[i])), q = cq ? cq[i] : -1;
          if (q < 0) { x.fillStyle = modelC; x.fillRect(x0, cy - heavy / 2, Math.max(1, x1 - x0), heavy); }
          else {
            const xq = Math.min(x1, xOf(cs[i] + q));
            if (xq > x0) { x.fillStyle = waitC; x.fillRect(x0, cy - thin / 2, xq - x0, thin); }
            if (x1 > xq || q <= 0) { x.fillStyle = decodeC; x.fillRect(xq, cy - heavy / 2, Math.max(1, x1 - xq), heavy); }
          }
          const next = i + 1 < cs.length ? cs[i + 1] : F.nextCall(a, c);
          for (let j = bsearch(et, cs[i]), first = true; j < et.length && (next == null || et[j] < next); j++) {
            const k = F.kinds[ek[j]];
            if (es[j] !== d.s[i] || !GAP.has(k)) continue;
            if (ed && ed[j] >= 0) span(k, Math.max(et[j], ce[i]), next == null ? et[j] + ed[j] : Math.min(next, et[j] + ed[j]));
            else if (first && next != null && next > ce[i]) { span(k, ce[i], next); break; }
            first = false;
          }
        }
      }
      // actions; a label is placed once the next action shows how much room it has
      let lastLabelEnd = -1, prev = null, lastText = null;
      const place = nextX => {
        if (!prev) return;
        const [ex, k, d, j] = prev; prev = null;
        if (!LABELLED.has(k) || !d.labels) return;
        // An action that began left of the view keeps its label at the edge while it has room
        // (labels were cut mid-word there).
        if (ex < GUTTER - 160) return;  // long gone: its words at the edge would read as now
        const lx = Math.max(ex + 5, GUTTER + 6);
        if (lx <= lastLabelEnd + 6) return;
        const room = Math.min(nextX, W) - lx - 3;
        if (room <= 46) return;
        const label = labelText(k, d.labels[j]), chars = Math.floor(room / 6.6);
        // The same thing again (a fleet refused by its model server wrote one error on every
        // line, over and over): its mark is drawn, its words are not repeated.
        const same = label === lastText; lastText = label;
        if (same) return;
        x.fillStyle = k === "talk" || k === "post" ? P.signal : k === "error" ? P.alarm : k === "result" || k === "write" ? P.mint : "rgba(232,233,214,0.62)";
        x.fillText(label.length > chars ? label.slice(0, chars - 1) + "…" : label, lx, cy - Math.min(9, rH * 0.32) - (rH >= 26 ? 2 : 0));
        lastLabelEnd = lx + Math.min(label.length, chars) * 6.6;
      };
      for (let c = Math.max(c0, F.chunkOf(tA - 2 / view.pxs)); c <= c1; c++) {
        const d = F.slice(a, c); if (!d) continue;
        const et = d.et, ek = d.ek;
        for (let j = Math.max(0, bsearch(et, tA - 2 / view.pxs) - 1); j < et.length && et[j] <= tB; j++) {
          const ex = xOf(et[j]), k = F.kinds[ek[j]];
          // a tool whose run is drawn (its duration, from the trace) needs no start tick: its span starts there
          if (d.ed && d.ed[j] >= 0 && GAP.has(k) && k !== "talk" && k !== "post" && k !== "plan") { if (labels && rH < TEXT_ROW) { place(ex); prev = [ex, k, d, j]; } continue; }
          x.fillStyle = TICK[k] || P.faint;
          // rows too short for shapes: a centered bar that matches the row track height
          if (rH < 8) {
            if (k !== "think") {
              const mh = Math.max(1, Math.min(rH * 0.65, heavy + 1));
              x.fillRect(Math.round(ex), cy - mh / 2, rH < 3 ? 1 : 1.5, mh);
            }
            continue;
          }
          if (k === "post") { // to a channel: an open ring with a bar across the line
            const rr = Math.min(4.5, Math.max(2, rH * 0.3));
            x.strokeStyle = P.signal; x.lineWidth = 1.3; x.beginPath(); x.arc(ex, cy, rr, 0, 7); x.stroke();
            x.fillRect(ex - 0.6, cy - Math.min(rH * 0.45, 11), 1.2, Math.min(rH * 0.9, 22));
          } else if (k === "talk") {
            if (rH >= 8) { x.beginPath(); x.arc(ex, cy, Math.min(4, rH * 0.28), 0, 7); x.fill(); x.fillStyle = P.bg; x.beginPath(); x.arc(ex, cy, Math.min(1.6, rH * 0.1), 0, 7); x.fill(); }
            else x.fillRect(ex - 0.5, cy - tickH / 2, 1.5, tickH);
          } else if (k === "write") { x.strokeStyle = P.mint; x.lineWidth = 1.2; x.beginPath(); x.moveTo(ex, cy - 4); x.lineTo(ex + 4, cy); x.lineTo(ex, cy + 4); x.lineTo(ex - 4, cy); x.closePath(); x.stroke(); }
          else if (k === "result") { x.beginPath(); x.moveTo(ex, cy - 4.5); x.lineTo(ex + 4.5, cy); x.lineTo(ex, cy + 4.5); x.lineTo(ex - 4.5, cy); x.fill(); }
          else if (k === "plan") x.fillRect(ex - 1.5, cy - 1.5, 3, 3);
          else if (k === "metric") { x.strokeStyle = P.ink; x.lineWidth = 1.2; x.beginPath(); x.moveTo(ex, cy - 6.5); x.lineTo(ex + 4, cy - 1.5); x.lineTo(ex - 4, cy - 1.5); x.closePath(); x.stroke(); x.fillRect(ex - 0.5, cy - 1.5, 1, 3); }
          else x.fillRect(Math.round(ex), cy - tickH / 2, 1, tickH);
          if (F.live && F.D - et[j] < recent && k !== "think") {  // just happened: a ring that fades
            const age = Math.max(0, F.D - et[j]) / recent;
            x.strokeStyle = k === "talk" || k === "post" ? `rgba(255,138,31,${0.9 * (1 - age)})` : `rgba(232,233,214,${0.8 * (1 - age)})`;
            x.lineWidth = 1; x.beginPath(); x.arc(ex, cy, 4 + 6 * age, 0, 7); x.stroke();
          }
          if (labels && rH < TEXT_ROW) { place(ex); prev = [ex, k, d, j]; }
        }
      }
      place(W);
      if (text) drawTranscript(x, a, y, rH, tA, tB, c0, c1);
    }
  }

  // deep zoom: the agent's own words, laid out at the time it wrote them
  function drawTranscript(x, a, y, rH, tA, tB, c0, c1) {
    const cw = Math.max(6.6, x.measureText("M").width), lh = 14, top = y + 26, maxLines = Math.floor((rH - 34) / lh);
    if (maxLines < 1) return;
    for (let c = c0; c <= c1; c++) {
      const d = F.slice(a, c); if (!d || !d.cs.length) continue;
      const calls = F.transcript(a, c, redraw);
      if (!calls || typeof calls === "string") {
        if (d.cs.length) {
          x.fillStyle = P.dim;
          x.fillText(typeof calls === "string" ? calls : "loading transcript…", Math.max(GUTTER, xOf(d.cs[0])) + 12, y + 34);
        }
        continue;
      }
      const st = d.cs;
      for (let i = Math.max(0, bsearch(st, tA) - 1); i < st.length && st[i] <= tB; i++) {
        const body = calls.get(d.s[i]); if (!body) continue;
        const next = i + 1 < st.length ? st[i + 1] : F.nextCall(a, c);
        // The box is the time the call used: from its start to the end of its reply and of
        // the tools it ran (matching drawRows' green tool span, including the fallback to `next`
        // when tool durations are absent in the tile, while excluding `wait` so idle waits do not
        // stretch a box across minutes). A turn too short to read at this zoom borrows idle time
        // after it, up to the next call, for 32 columns of text; its top rule ends where work ended.
        let used = d.ce[i];
        let sawTool = false;
        let toolSec = 0;
        for (let j = Math.max(0, bsearch(d.et, st[i]) - 1); j < d.et.length && (next == null || d.et[j] < next); j++) {
          if (d.et[j] < st[i] || d.es[j] !== d.s[i]) continue;
          const k = F.kinds[d.ek[j]];
          if (d.ed && d.ed[j] >= 0) {
            if (k !== "wait") { used = Math.max(used, d.et[j] + d.ed[j]); toolSec += d.ed[j]; }
            sawTool = true;
          } else if (!sawTool && GAP.has(k) && k !== "wait" && next != null && next > d.ce[i]) {
            used = Math.max(used, next);
            sawTool = true;
          }
        }
        if (next != null) used = Math.min(used, next);
        const room = next != null ? next : Math.max(st[i] + 60, d.ce[i] + 30);
        const end = Math.min(room, Math.max(used, st[i] + (32 * cw + 14) / view.pxs));
        // Compute box width directly from (end - st[i]) * view.pxs (independent of view.t!) with
        // +1e-6 epsilon before Math.floor so panning never flips `cols` across an IEEE-754 integer
        // boundary. While fitLive is growing every frame, quantize cols to 4-char steps so text
        // never jitters. Canvas clip() handles left/right viewport edges cleanly.
        const boxLeft = xOf(st[i]), boxW = (end - st[i]) * view.pxs, boxRight = boxLeft + boxW;
        const left = Math.max(boxLeft, GUTTER);
        const x0 = boxLeft + 4, x1 = boxRight - 10;
        let cols = Math.floor((boxW - 14) / cw + 1e-6);
        if (F.live && view.fitLive && cols >= 8) cols = cols - (cols % 4);
        if (boxRight < GUTTER || boxLeft > W) continue;
        x.fillStyle = P.bg; x.fillRect(left, top - 6, Math.max(2, x1 - left + 6), maxLines * lh + 8);
        x.fillStyle = P.faint;
        if (boxLeft >= GUTTER) x.fillRect(boxLeft, top - 4, 1, maxLines * lh + 4);
        x.fillRect(left, top - 5, Math.max(1, xOf(used) - left), 1);
        x.fillRect(xOf(used), top - 5, 1, 6);
        if (cols < 8) continue;  // too narrow for readable text (avoids 1-char vertical strips)
        const clipW = boxRight - 4 - left;
        if (clipW <= 0) continue;
        x.save();
        x.beginPath(); x.rect(left, top - 6, clipW, maxLines * lh + 10); x.clip();
        let line = 0, first = true;
        for (const [color, text] of body) {
          // with room for only a few lines, the words come before the call's counts
          if (first && maxLines < 4 && body.length > 1) { first = false; continue; }
          if (first) {
            first = false;
            // Keep the `#seq · in · out · time` header on one non-wrapping line so the trailing
            // unit ("s") never flips onto a second line as the live axis grows.
            const hdr = toolSec > 0 ? `${text}  · tool ${secs(toolSec)}` : text;
            const single = hdr.length > cols ? (cols > 1 ? hdr.slice(0, cols - 1) + "…" : hdr.slice(0, cols)) : hdr;
            x.fillStyle = color; x.fillText(single, x0, top + line * lh + 4);
            line++;
            if (line >= maxLines) break;
            continue;
          }
          for (const wrapped of wrap(text, cols)) {
            if (line >= maxLines) break;
            x.fillStyle = color; x.fillText(wrapped, x0, top + line * lh + 4);
            line++;
          }
          if (line >= maxLines) break;
        }
        x.restore();
      }
    }
  }

  // Direct messages: a vertical transfer line from sender to receiver at the time sent.
  // Few on screen: stroked (one path), with interchange dots once rows are apart. Many
  // (zoomed out): binned per pixel, each pixel as bright as the number of lines crossing
  // it, so a busy stretch reads denser than a quiet one.
  let onScreen = new Int32Array(1 << 14);  // the lines on screen this frame, by index
  function drawMessages(x, tA, tB) {
    const Ld = F.lineData(); if (!Ld.n) return;
    const i0 = bsearch(Ld.t, tA - 1), i1 = bsearch(Ld.t, tB + 1);
    if (i1 <= i0) return;
    const rH = view.rowH, mid = midOf() - view.y, rowOf = F.rowOf, as = Ld.a, bs = Ld.b, h = rowsH();
    let k = 0;
    if (onScreen.length < i1 - i0) onScreen = new Int32Array(1 << Math.ceil(Math.log2(i1 - i0)));
    for (let i = i0; i < i1; i++) {  // in the time window and crossing the rows on screen
      const ya = rowOf[as[i]] * rH + mid, yb = rowOf[bs[i]] * rH + mid;
      if ((ya < 0 && yb < 0) || (ya > h && yb > h)) continue;
      onScreen[k++] = i;
    }
    if (k > LINE_STROKES) { drawLineDensity(x, Ld, k); return; }
    const ts = Ld.t, dots = rH >= 16 && view.pxs >= 2, ends = dots ? [] : null;  // lines first; the interchange dots only up close (rows >= 16 px, 1 px <= 0.5 s)
    // Tone down stroke opacity when thousands of message lines are on screen so crossing
    // LINE_STROKES from the density image never flashes abruptly brighter.
    const crowd = Math.max(0, Math.min(1, (k - 400) / (LINE_STROKES - 400)));
    const lineAlpha = 0.75 - 0.42 * crowd;
    x.strokeStyle = `rgba(255,138,31,${lineAlpha.toFixed(2)})`; x.lineWidth = rH >= 8 ? 1.5 : 1;
    x.beginPath();
    for (let j = 0; j < k; j++) {
      const i = onScreen[j], ya = TOP + rowOf[as[i]] * rH + mid, yb = TOP + rowOf[bs[i]] * rH + mid;
      const mx = Math.round(xOf(ts[i])) + 0.5;
      x.moveTo(mx, ya); x.lineTo(mx, yb);
      if (dots) ends.push(mx, ya, mx, yb);
    }
    x.stroke();
    if (dots && ends.length) {  // interchanges
      x.beginPath();
      for (let e = 0; e < ends.length; e += 2) { x.moveTo(ends[e] + 3, ends[e + 1]); x.arc(ends[e], ends[e + 1], 3, 0, 7); }
      x.fillStyle = P.ink; x.fill(); x.strokeStyle = P.bg; x.lineWidth = 1.2; x.stroke();
    }
  }

  // The density image: per pixel column, a difference array down the column for each
  // line on screen (+1 at its top, -1 past its bottom), summed down; each pixel as bright
  // as the number of lines crossing it. Kept transposed (a screen column is a row of the
  // image and of the sums, so each is contiguous; columns no line reaches are skipped),
  // drawn with the axes swapped. While the view moves it is computed at most every
  // REDENSITY ms and drawn stretched to the view in between (a line stays at its time
  // and rows), and once more when the view comes to rest.
  const dens = { w: 0, h: 0, acc: null, used: null, canvas: null, g: null, img: null, px: null, key: "", base: "", at: 0, v: null, timer: null };
  const LUT = new Uint32Array(1024), HIST = new Uint32Array(1024);
  function drawLineDensity(x, Ld, count) {
    const w = Math.max(1, Math.floor(W - GUTTER)), h = Math.max(1, Math.floor(rowsH())), s = h + 1;
    const base = [w, h, F.orderKey, Ld.version].join(","), key = [base, view.t, view.pxs, view.y, view.rowH, count].join(",");
    const now = performance.now();
    if (dens.key !== key && dens.base === base && now - dens.at < REDENSITY) {
      clearTimeout(dens.timer); dens.timer = setTimeout(redraw, REDENSITY);  // computed again once the view rests
    } else if (dens.key !== key) {
      if (dens.w !== w || dens.h !== h) {
        dens.w = w; dens.h = h; dens.acc = new Int32Array(w * s); dens.used = new Uint8Array(w);
        dens.canvas = document.createElement("canvas"); dens.canvas.width = h; dens.canvas.height = w;
        dens.g = dens.canvas.getContext("2d"); dens.img = dens.g.createImageData(h, w); dens.px = new Uint32Array(dens.img.data.buffer);
      }
      const acc = dens.acc, used = dens.used, px = dens.px, rowOf = F.rowOf, ts = Ld.t, as = Ld.a, bs = Ld.b;
      const mid = midOf() - view.y, rH = view.rowH, pxs = view.pxs, t0 = view.t;
      for (let j = 0; j < count; j++) {
        const i = onScreen[j], col = Math.floor((ts[i] - t0) * pxs);
        if (col < 0 || col >= w) continue;
        let ya = Math.floor(rowOf[as[i]] * rH + mid), yb = Math.floor(rowOf[bs[i]] * rH + mid);
        if (ya > yb) { const t = ya; ya = yb; yb = t; }
        if (ya < 0) ya = 0;
        if (yb > h - 1) yb = h - 1;
        if (ya > yb) continue;
        acc[col * s + ya]++; acc[col * s + yb + 1]--; used[col] = 1;
      }
      // sum down the columns; the counts most lit pixels reach set the scale (the 98th
      // percentile, so one hot spot does not dim the rest)
      HIST.fill(0);
      let lit = 0;
      for (let c = 0; c < w; c++) {
        if (!used[c]) continue;
        let v = 0;
        for (let o = c * s, end = o + h; o < end; o++) { v += acc[o]; acc[o] = v; if (v > 0) { HIST[v < 1023 ? v : 1023]++; lit++; } }
      }
      let ref = 1;
      for (let v = 1, seen = 0; v < 1024; v++) { seen += HIST[v]; if (seen >= lit * 0.98) { ref = v; break; } }
      // as bright as its share of that count: a few lines where few cross read plainly; where
      // thousands do, the busiest stand out and the activity beneath still shows
      for (let v = 1; v < 1024; v++) {
        const a = 0.14 + 0.62 * Math.sqrt(Math.min(1, v / ref));
        LUT[v] = (Math.round(a * 255) << 24 | 31 << 16 | 138 << 8 | 255) >>> 0;  // RGBA bytes, little-endian: orange
      }
      px.fill(0);
      for (let c = 0; c < w; c++) {
        if (!used[c]) continue;
        used[c] = 0;
        const o0 = c * s, p0 = c * h;
        for (let y = 0; y < h; y++) { const v = acc[o0 + y]; if (v > 0) px[p0 + y] = LUT[v < 1023 ? v : 1023]; acc[o0 + y] = 0; }
        acc[o0 + h] = 0;
      }
      dens.g.putImageData(dens.img, 0, 0);
      dens.key = key; dens.base = base; dens.at = now; dens.v = { t: view.t, pxs: view.pxs, y: view.y, rH: view.rowH, mid: midOf() };
    }
    // the image's rows are screen columns: column c is time v.t + c / v.pxs, pixel u of it
    // row (u - v.mid + v.y) / v.rH; placed where those are in the view now
    const v = dens.v, sx = view.pxs / v.pxs, sy = view.rowH / v.rH;
    const ex = GUTTER + (v.t - view.t) * view.pxs, ey = TOP + (v.y - v.mid) * sy + midOf() - view.y;
    x.save();
    x.imageSmoothingEnabled = false;
    x.setTransform(0, sy * dpr, sx * dpr, 0, ex * dpr, ey * dpr);
    x.drawImage(dens.canvas, 0, 0);
    x.restore();
  }

  let flashes = [];
  function drawPlayhead(x, now) {
    const px = xOf(view.play);
    x.fillStyle = P.signal; x.fillRect(Math.round(px), TOP, 1, rowsH());
    flashes = flashes.filter(f => now - f[2] < 700);
    for (const [a, t, at] of flashes) {
      const r = F.rowOf[a], y = yOf(r) + midOf();
      if (y < TOP || y > H) continue;
      const k = (now - at) / 700;
      x.strokeStyle = `rgba(255,138,31,${0.9 * (1 - k)})`; x.lineWidth = 1;
      x.beginPath(); x.arc(xOf(t), y, 3 + 9 * k, 0, 7); x.stroke();
    }
  }

  function drawGutter(x, r0, r1, now) {
    x.fillStyle = P.bg; x.fillRect(0, TOP, GUTTER, rowsH());
    x.fillStyle = P.hair; x.fillRect(GUTTER - 1, TOP, 1, rowsH());
    const rH = view.rowH, every = Math.max(1, Math.ceil(13 / rH));
    const S = F.live ? F.states() : null, last = F.live ? F.last() : null;
    x.font = "10.5px 'IBM Plex Mono', monospace"; x.textBaseline = "middle";
    if (S && rH < 9) {  // too thin for a glyph: a strip of states beside the lines
      x.save(); x.beginPath(); x.rect(0, TOP, GUTTER, rowsH()); x.clip();
      for (let r = r0; r <= r1; r++) {
        const c = STATE_FILL[S[F.order[r]]]; if (!c) continue;
        x.fillStyle = c; x.fillRect(GUTTER - 6, yOf(r), 4, Math.max(rH, 1));
      }
      x.restore();
    }
    const pulse = 0.55 + 0.45 * Math.sin(now / 260);
    for (let r = Math.ceil(r0 / every) * every; r <= r1; r += every) {
      const a = F.order[r], y = yOf(r) + midOf();
      if (y < TOP + 6 || y > H - 4) continue;
      const fresh = last && last[a] != null && F.D - last[a] < RECENT;  // the label stays lit for 15 s
      x.fillStyle = r === view.row || fresh ? P.ink : P.dim;
      x.fillText(F.ids[a], 14, y);
      if (S && rH >= 9) {
        const st = S[a], gx = GUTTER - 14, gy = Math.round(y) - 3;
        if (st === "t") { x.globalAlpha = pulse; x.fillStyle = P.ink; x.fillRect(gx, gy, 6, 6); x.globalAlpha = 1; }
        else if (st === "w") { x.fillStyle = ST.tool; x.fillRect(gx, gy, 6, 6); }
        else if (st === "a") { x.strokeStyle = P.ink; x.lineWidth = 1; x.strokeRect(gx + 0.5, gy + 0.5, 5, 5); }
        else if (st === "i") { x.fillStyle = P.faint; x.fillRect(gx, gy + 3, 6, 1); }
      } else if (every > 1 && !S) { x.fillStyle = P.faint; x.fillRect(GUTTER - 7, Math.round(y), 5, 1); }
    }
  }

  // the now edge: calls still waiting on the model run up to it, and lines that just acted glow at it
  // "just now": 15 s, or less when the screen spans little time (a ring must stay rare)
  function recentSpan() { return Math.min(RECENT, 0.03 * (W - GUTTER) / view.pxs); }
  function drawNow(x, r0, r1, now) {
    const nx = Math.round(xOf(F.D)) + 0.5;
    if (nx < GUTTER || nx > W + 2) return;
    const rH = view.rowH, mid = midOf(), last = F.last(), pulse = 0.5 + 0.35 * Math.sin(now / 260);
    if (rowsMode) {
      const heavy = Math.max(1, Math.min(4, rH * 0.32));
      x.fillStyle = `rgba(232,233,214,${0.25 + 0.35 * pulse})`;
      for (const [a, start] of F.inflight()) {
        const r = F.rowOf[a]; if (r < r0 || r > r1) continue;
        const x0 = xOf(start), cy = yOf(r) + (rH >= TEXT_ROW ? 13 : mid);
        x.fillRect(x0, cy - heavy / 2, Math.max(1, nx - x0), heavy);
      }
    } else if (rH >= 0.5) {
      for (let r = r0; r <= r1; r++) {
        const a = F.order[r], age = last[a] == null ? 1e9 : F.D - last[a];
        if (age > recentSpan()) continue;
        x.fillStyle = `rgba(232,233,214,${0.9 * (1 - age / recentSpan())})`;
        x.fillRect(nx - 4, yOf(r), 4, Math.max(1, rH * 0.8));
      }
    }
    x.fillStyle = "rgba(232,233,214,0.55)"; x.fillRect(nx, TOP, 1, rowsH());
  }

  function drawMini(x) {
    x.fillStyle = P.bg; x.fillRect(0, 0, W, MINI);
    const w = W - GUTTER, d = F.activity(), max = F.activityMax(), k = teleSpan() / F.D;
    x.fillStyle = "rgba(232,233,214,0.16)";
    x.beginPath(); x.moveTo(GUTTER, MINI - 6);
    let endX = GUTTER;
    for (let i = 0; i < d.length; i++) {
      const px = GUTTER + (i + 0.5) / d.length * k * w;
      if (px > W) break;
      x.lineTo(px, MINI - 6 - (MINI - 12) * d[i] / max); endX = px;
    }
    x.lineTo(endX, MINI - 6); x.fill();
    x.fillStyle = P.signal;
    const m = F.msgBins();
    for (let i = 0; i < m.length; i++) if (m[i] && i / m.length * k <= 1) x.fillRect(GUTTER + i / m.length * k * w, MINI - 4, Math.max(1, k * w / m.length), 3);
    const a = GUTTER + Math.max(0, view.t) / F.D * w, b = GUTTER + Math.min(F.D, tOf(W)) / F.D * w;
    x.strokeStyle = P.ink; x.lineWidth = 1;
    bracket(x, a, 4, Math.max(4, b - a), MINI - 8);
    x.font = "10px 'IBM Plex Mono', monospace"; x.fillStyle = P.dim; x.textBaseline = "middle";
    x.fillText("ACTIVITY", 14, MINI / 2);
    x.fillStyle = P.hair; x.fillRect(0, MINI - 1, W, 1);
  }

  function drawRuler(x, tA, tB) {
    x.fillStyle = P.bg; x.fillRect(0, MINI, W, RULER);
    x.fillStyle = P.hair; x.fillRect(0, TOP - 1, W, 1);
    const major = niceStep(110 / view.pxs), minor = major / 5;
    x.font = "10px 'IBM Plex Mono', monospace"; x.textBaseline = "middle";
    for (let t = Math.max(0, Math.ceil(tA / minor) * minor); t <= tB; t += minor) {
      const px = Math.round(xOf(t)), isMajor = Math.abs(t / major - Math.round(t / major)) < 1e-6;
      x.fillStyle = isMajor ? P.dim : P.faint;
      x.fillRect(px, TOP - (isMajor ? 9 : 5), 1, isMajor ? 9 : 5);
      if (isMajor && px > GUTTER + 4) { x.fillStyle = P.dim; x.fillText("T+" + stamp(t, major), px + 4, MINI + 9); }
    }
    x.fillStyle = P.dim; x.fillText(`${comma(F.n)} AGENTS`, 14, MINI + RULER / 2);
    if (F.live) {
      const nx = Math.round(xOf(F.D));
      if (nx >= GUTTER && nx <= W) {
        const label = "NOW T+" + stamp(F.D, 1), lw = label.length * 6.3 + 10;
        const bx = Math.min(nx - 1, W - lw);
        x.fillStyle = P.ink; x.fillRect(bx, MINI + 2, lw, RULER - 6);
        x.fillStyle = P.bg; x.fillText(label, bx + 4, MINI + RULER / 2);
      }
    }
    if (view.cursor != null) {
      const t = tOf(view.cursor), label = "T+" + stamp(t, 1);
      x.fillStyle = P.ink; x.fillRect(view.cursor - 1, MINI + 2, label.length * 6.3 + 10, RULER - 6);
      x.fillStyle = P.bg; x.fillText(label, view.cursor + 4, MINI + RULER / 2);
    }
  }

  // ---------- interaction ----------
  let drag = null;
  // ---------- canvas controls ----------
  // Scroll and pinch zoom around the pointer. Row spacing grows before the time
  // scale so individual rows, labels and transcripts appear in order. Hold Ctrl
  // to scale time or Shift to change row spacing. Drag to pan.
  const ROWS_FIRST = 22;
  // mode: "both" (default), "time" (ctrl) or "agents" (shift)
  function zoomAt(mx, my, f, mode = "both") {
    if (view.follow) mx = xOf(view.play);
    else if (view.followNow) mx = xOf(F.D);
    if (f > 1 && mode !== "agents") view.fitLive = false;
    const t = tOf(mx), rowAt = (my - TOP + view.y) / view.rowH;
    let fr = mode === "time" ? 1 : f, ft = 1;
    if (mode === "time") ft = f;
    else if (mode === "agents") ft = 1;
    else if (f > 1) ft = view.rowH >= ROWS_FIRST ? Math.pow(f, 1.25) : 1;
    else ft = view.rowH <= ROWS_FIRST && view.rowH > fitRowH() * 1.02 && view.pxs <= fitPxs() * 1.001 ? 1 : Math.pow(f, 1.25);
    view.pxs *= ft; view.rowH *= fr; clamp();
    view.t = t - (mx - GUTTER) / view.pxs; view.y = rowAt * view.rowH - (my - TOP); clamp(); dirty = true;
  }
  const fitPxs = () => (W - GUTTER - 16) / F.D;
  // a mouse wheel moves in coarse notches; a trackpad in fine, two-axis deltas
  const isWheel = e => e.deltaMode !== 0 || (Math.abs(e.deltaY || e.deltaX) >= 40 && Number.isInteger(e.deltaY || e.deltaX));
  let pending = null;  // eased wheel zoom: [log factor left, mx, my, mode]
  // A pinch arrives as a wheel event with ctrlKey set but no ctrl key down.
  let ctrlDown = false;
  const onCtrl = e => { ctrlDown = e.ctrlKey || e.metaKey; };
  addEventListener("keydown", onCtrl); addEventListener("keyup", onCtrl);
  cv.addEventListener("wheel", e => {
    e.preventDefault();
    const b = cv.getBoundingClientRect(), mx = e.clientX - b.left, my = e.clientY - b.top;
    velocity = null;
    const pinch = e.ctrlKey && !ctrlDown;
    const mode = pinch ? "both" : (e.ctrlKey || e.metaKey) ? "time" : e.shiftKey ? "agents" : "both";
    const amount = e.deltaY || e.deltaX;  // shift+wheel arrives as deltaX in some browsers
    if (isWheel(e) && !pinch) {
      const step = -Math.sign(amount) * 0.22 * Math.min(3, Math.abs(amount) / 100 || 1);
      pending = [(pending ? pending[0] : 0) + step, mx, my, mode];
    } else zoomAt(mx, my, Math.exp(-amount * (pinch ? 0.012 : 0.004)), mode);
    hover(mx, my);
  }, { passive: false });
  let velocity = null, lastMove = null;
  cv.addEventListener("mousedown", e => {
    const b = cv.getBoundingClientRect(), mx = e.clientX - b.left, my = e.clientY - b.top;
    velocity = null;
    if (my < MINI) { drag = { mini: true }; miniJump(mx); return; }
    drag = { x: e.clientX, y: e.clientY, t: view.t, vy: view.y, moved: false };
    lastMove = [e.clientX, e.clientY, performance.now(), 0, 0];
    cv.style.cursor = "grabbing";
  });
  const onMove = e => {
    const b = cv.getBoundingClientRect(), mx = e.clientX - b.left, my = e.clientY - b.top;
    if (drag && drag.mini) { miniJump(mx); return; }
    if (drag) {
      if (Math.abs(e.clientX - drag.x) + Math.abs(e.clientY - drag.y) > 3) drag.moved = true;
      if (Math.abs(e.clientX - drag.x) > 8) {
        // While playing, a drag only repositions where the playhead sits; following resumes on release.
        if (view.follow) drag.following = true;
        view.follow = false; if (e.clientX > drag.x) leaveNow();
      }
      view.t = drag.t - (e.clientX - drag.x) / view.pxs; view.y = drag.vy - (e.clientY - drag.y); clamp(); dirty = true;
      const now = performance.now(), dt = Math.max(1, now - lastMove[2]);
      lastMove = [e.clientX, e.clientY, now, (e.clientX - lastMove[0]) / dt, (e.clientY - lastMove[1]) / dt];
    }
    if (e.target === cv) hover(mx, my);
  };
  const onUp = e => {
    if (drag && !drag.mini && !drag.moved && e.target === cv) { const b = cv.getBoundingClientRect(); select(e.clientX - b.left, e.clientY - b.top); }
    if (drag && drag.moved && lastMove && performance.now() - lastMove[2] < 80) velocity = [lastMove[3] * 16, lastMove[4] * 16];
    if (drag && drag.following && view.playing) {
      view.followAt = Math.min(0.95, Math.max(0.05, (xOf(view.play) - GUTTER) / (W - GUTTER)));
      view.follow = true; velocity = [0, velocity ? velocity[1] : 0];
    }
    // dragged back up to the now edge: follow it again
    if (drag && drag.moved && F.live && !view.followNow && tOf(W) >= F.D + 0.02 * (W - GUTTER) / view.pxs) resumeNow(false);
    drag = null; cv.style.cursor = "";
  };
  addEventListener("mousemove", onMove); addEventListener("mouseup", onUp);
  cv.addEventListener("mouseleave", () => { view.cursor = null; view.row = -1; tipBox.style.display = "none"; lastHover = null; dirty = true; });
  cv.addEventListener("dblclick", e => {
    const b = cv.getBoundingClientRect(), mx = e.clientX - b.left, my = e.clientY - b.top;
    const r = Math.floor((my - TOP + view.y) / view.rowH);
    if (r >= 0 && r < F.n) focusAgent(r, tOf(mx));
  });
  function miniJump(mx) {
    view.follow = false; leaveNow();
    const span = (W - GUTTER) / view.pxs, t = (mx - GUTTER) / (W - GUTTER) * F.D;
    view.t = t - span / 2; clamp(); dirty = true;
  }
  // per frame: eased wheel zoom, and drag inertia
  function motion() {
    if (pending) {
      const part = pending[0] * 0.3;
      zoomAt(pending[1], pending[2], Math.exp(part), pending[3]);
      pending[0] -= part; if (Math.abs(pending[0]) < 0.002) pending = null;
    }
    if (velocity) {
      view.t -= velocity[0] / view.pxs; view.y -= velocity[1]; clamp(); dirty = true;
      velocity = [velocity[0] * 0.9, velocity[1] * 0.9];
      if (Math.abs(velocity[0]) + Math.abs(velocity[1]) < 0.3) velocity = null;
    }
  }
  const zoomCenter = f => zoomAt(GUTTER + (W - GUTTER) / 2, TOP + rowsH() / 2, f);
  const zoomStep = part => { pending = [part, GUTTER + (W - GUTTER) / 2, TOP + rowsH() / 2, "both"]; };
  zoomOut.onclick = () => zoomStep(-0.7); zoomIn.onclick = () => zoomStep(0.7);
  fit.onclick = () => { animateTo(fitTarget()); if (F.live) { view.fitLive = true; view.followNow = true; liveButtons(); } };
  function fitTarget() { return { pxs: F.live ? (W - GUTTER) * NOW_AT / F.D : (W - GUTTER - 16) / F.D, t: 0, rowH: fitRowH(), y: -PAD }; }
  // follow-now: the view keeps the now edge in place as the run grows; looking back turns it off
  function leaveNow() { if (!F.live || !view.followNow) return; view.followNow = false; view.fitLive = false; liveButtons(); }
  function resumeNow(animate = true) {
    const span = (W - GUTTER) / view.pxs;
    if (animate) animateTo({ t: F.D - span * NOW_AT });
    view.followNow = true; liveButtons();
  }
  function liveButtons() {
    toNow.classList.toggle("on", !!view.followNow);
    toNow.textContent = view.followNow ? "● now" : "⇥ now";
    back.classList.toggle("show", F.live && !view.followNow);
  }
  toNow.onclick = () => view.followNow ? leaveNow() : resumeNow();
  back.onclick = () => resumeNow();
  liveButtons();
  order.onclick = () => {
    view.orderKey = view.orderKey === "talk" ? "id" : "talk";
    F.setOrder(view.orderKey); order.textContent = "order · " + (view.orderKey === "talk" ? "conversation" : "id"); dirty = true;
  };
  let lastReal = 0;
  play.onclick = () => {
    view.playing = !view.playing; play.textContent = view.playing ? "❚❚ pause" : "▶ play";
    if (view.playing && (view.play <= 0 || view.play >= F.D)) view.play = Math.max(0, view.t);
    view.follow = view.playing;
    lastReal = performance.now();
  };
  function setSpeed(i) {
    view.speed = Math.max(0, Math.min(SPEEDS.length - 1, i));
    speed.textContent = SPEEDS[view.speed] + "×";
  }
  speed.onclick = e => setSpeed(e.shiftKey ? view.speed - 1 : (view.speed + 1) % SPEEDS.length);
  const onKey = e => {
    if (e.target.tagName === "INPUT") return;
    if (e.code === "Space") { e.preventDefault(); play.click(); }
    if (e.key === "]" && !F.live) setSpeed(view.speed + 1);
    if (e.key === "[" && !F.live) setSpeed(view.speed - 1);
    if (e.key === "f" || e.key === "0") fit.click();
    if ((e.key === "n" || e.key === "End") && F.live) resumeNow();
    if (e.key === "+" || e.key === "=") zoomCenter(1.5);
    if (e.key === "-" || e.key === "_") zoomCenter(1 / 1.5);
    if (e.key === "Escape") closePanel();
  };
  addEventListener("keydown", onKey);

  // what is under the pointer: the nearest action within 7 px, else the call it is in
  function hit(mx, my) {
    if (my < TOP || mx < GUTTER) return null;
    const r = Math.floor((my - TOP + view.y) / view.rowH);
    if (r < 0 || r >= F.n) return null;
    const a = F.order[r], t = tOf(mx);
    let ev = null, call = null, tool = null, bd = 7;
    if (rowsMode) {
      const ct = F.chunkOf(t);
      for (let c = Math.max(0, ct - 1); c <= Math.min(F.chunks - 1, ct + 1); c++) {
        const d = F.slice(a, c); if (!d) continue;
        const et = d.et, k0 = bsearch(et, t);
        for (let j = Math.max(0, k0 - 3); j < Math.min(et.length, k0 + 3); j++) {
          const dd = Math.abs(xOf(et[j]) - mx); if (dd < bd) { bd = dd; ev = { d, j, c }; }
        }
      }
      for (let c = F.chunkOf(t - F.maxCall); c <= ct; c++) {
        const d = F.slice(a, c); if (!d) continue;
        const i = bsearch(d.cs, t) - 1;
        if (i >= 0 && t <= d.ce[i]) call = { d, i, c };
      }
      // a tool running at t (its span, from the trace): the latest started
      if (!call) for (let c = Math.max(0, ct - 1); c <= ct && !tool; c++) {
        const d = F.slice(a, c); if (!d || !d.ed) continue;
        for (let j = bsearch(d.et, t) - 1; j >= 0 && j >= bsearch(d.et, t) - 40; j--)
          if (d.ed[j] >= 0 && GAP.has(F.kinds[d.ek[j]]) && t <= d.et[j] + d.ed[j]) { tool = { d, j, c }; break; }
      }
    }
    return { r, a, t, ev, call, tool };
  }
  const evKind = ev => F.kinds[ev.d.ek[ev.j]];
  const kindText = k => k === "result" ? "result written" : k === "write" ? "wrote to a volume" : k === "post" ? "posted to a channel" : k === "talk" ? "direct message" : KIND_NAME[k] || k;
  let lastHover = null;
  function hover(mx, my) {
    lastHover = [mx, my];
    view.cursor = mx >= GUTTER ? mx : null;
    const hh = hit(mx, my);
    view.row = hh ? hh.r : -1; dirty = true;
    if (view.cursor != null) {
      const t = tOf(mx);
      read.t.textContent = "T+" + stamp(t, 1);
      if (!F.live) read.active.textContent = `${comma(F.activeAt(t))} / ${comma(F.n)}`;
    }
    let html = null;
    if (hh && hh.ev) {
      const { d, j, c } = hh.ev, k = evKind(hh.ev);
      const label = d.labels ? esc(labelText(k, d.labels[j])) : F.needLabels(hh.a, c, () => { if (lastHover) hover(...lastHover); }) || "…";
      const ran = d.ed && d.ed[j] >= 0 && GAP.has(k) ? (k === "wait" ? ` · waited ${secs(d.ed[j])}` : ` · tool ran ${secs(d.ed[j])}`) : "";
      html = `<i>${esc(F.ids[hh.a])} · T+${stamp(d.et[j], 1)} · ${esc(kindText(k))}${ran}</i>${label}`;
    } else if (hh && F.live && F.inflightOf(hh.a) != null && hh.t >= F.inflightOf(hh.a)) {
      const since = F.inflightOf(hh.a);
      html = `<i>${esc(F.ids[hh.a])} · model call in flight</i>since T+${stamp(since, 1)} · ${(F.D - since).toFixed(0)} s so far`;
    } else if (hh && hh.call) {
      const { d, i } = hh.call, total = d.ce[i] - d.cs[i], q = d.q ? d.q[i] : -1;
      const split = q >= 0 ? `queued ${secs(q)} · decoded ${secs(Math.max(0, total - q))}` : `${secs(total)} (queued and decoding)`;
      html = `<i>${esc(F.ids[hh.a])} · model call #${d.s[i]} · ${split}</i>T+${stamp(d.cs[i], 1)} · ${comma(d.i[i])} in · ${comma(d.o[i])} out`;
    } else if (hh && hh.tool) {
      const { d, j, c } = hh.tool;
      const label = d.labels ? esc(d.labels[j]) : F.needLabels(hh.a, c, () => { if (lastHover) hover(...lastHover); }) || "…";
      html = F.kinds[d.ek[j]] === "wait"
        ? `<i>${esc(F.ids[hh.a])} · waiting · ${secs(d.ed[j])}</i>T+${stamp(d.et[j], 1)} · ${label}`
        : `<i>${esc(F.ids[hh.a])} · tool · ran ${secs(d.ed[j])}</i>T+${stamp(d.et[j], 1)} · ${label}`;
    } else if (hh && !rowsMode) {
      const s = F.cellAt(hh.a, hh.t);
      if (s) html = `<i>${esc(F.ids[hh.a])} · T+${stamp(hh.t, 1)}</i>${s}`;
    }
    if (!html) { tipBox.style.display = "none"; return; }
    tipBox.innerHTML = html; tipBox.style.display = "block";
    tipBox.style.left = Math.min(mx + 16, W - 380) + "px"; tipBox.style.top = Math.min(my + 16, H - 90) + "px";
  }
  async function select(mx, my) {
    const hh = hit(mx, my);
    if (!hh) return closePanel();
    const A = AG[hh.a], id = A.id;
    let seq = null;
    const notes = h("pre", {}, A.notes ? A.notes[1] : "");
    const kids = [h("div", { class: "fl-ph" }, h("span", {}, "agent"), h("b", {}, id))];
    kids.push(h("div", { class: "fl-kv" },
      ...[["vm", A.vm], ["calls", comma(A.calls)], ["tokens out", fmt(A.output)], ["commands", comma(A.commands)], ["sent / received", `${A.sent} / ${A.received}`], ["summarized", A.compactions + "×"]]
        .map(([k, v]) => h("div", {}, h("span", {}, k), h("b", {}, v)))));
    if (hh.ev) {
      const { d, j, c } = hh.ev, kind = evKind(hh.ev);
      if (d.s[j] >= 0) seq = d.s[j];
      const pre = h("pre", {}, d.labels ? d.labels[j] : "…");
      if (!d.labels) F.needLabels(hh.a, c, () => { pre.textContent = d.labels ? d.labels[j] : ""; });
      kids.push(h("div", { class: "fl-sec" }, h("span", {}, `T+${stamp(d.et[j], 1)} · ${kind === "result" ? "result written" : kind === "write" ? "wrote to a volume" : KIND_NAME[kind] || kind}`), pre));
      if (kind === "result" || kind === "write") {
        const link = h("a", { href: "#/files" }, "open file →");
        const setHref = () => { if (d.labels) link.href = `#/files/${d.labels[j].slice(2).replace(/^\//, "")}`; };
        setHref(); if (!d.labels) F.needLabels(hh.a, c, setHref);
        kids.push(h("div", { class: "fl-links" }, link));
      }
    } else if (hh.call) seq = hh.call.d.s[hh.call.i];
    if (A.notes) {
      kids.push(h("div", { class: "fl-sec" }, h("span", {}, `last notes · T+${stamp(A.notes[0], 1)}`), notes));
      if (A.notes[2] > A.notes[1].length) F.detail(id).then(D => { if (D.agent.notes) notes.textContent = D.agent.notes[1]; });
    }
    kids.push(h("div", { class: "fl-links" },
      h("a", { href: `#/agent/${id}${seq ? "?seq=" + seq : ""}` }, "open transcript →"),
      h("button", { onclick: () => focusAgent(hh.r, hh.t) }, "focus line")));
    panel.innerHTML = ""; panel.append(...kids); panel.classList.add("open");
  }
  function closePanel() { panel.classList.remove("open"); }

  // ---------- loop ----------
  let alive = true;
  let lastSecond = -1, lastLiveDraw = 0;
  function frame(now) {
    if (!alive) return;
    if (F.live) {
      const nextD = liveNow();
      if (Number.isFinite(nextD) && nextD > 0) F.D = Math.max(1, nextD);
      if (view.fitLive && !anim) view.pxs = (W - GUTTER) * NOW_AT / F.D;
      if (view.followNow && !anim && !drag) view.t = F.D - (W - GUTTER) / view.pxs * NOW_AT;
      clamp();
      const sec = Math.floor(F.D);
      if (sec !== lastSecond) {
        lastSecond = sec;
        read.run.textContent = clock(F.D);
        const c = (LIVE && LIVE.counts) || {};
        read.active.textContent = `${c.thinking || 0} · ${c.working || 0} · ${c.waiting || 0} · ${(c.idle || 0) + (c.off || 0)}`;
        read.calls.textContent = comma(LIVE && LIVE.T ? LIVE.T.calls : RUN.T.calls);
        read.msgs.textContent = comma(LIVE && LIVE.T ? LIVE.T.messages : RUN.messages.count);
      }
      if (!(LIVE && LIVE.frozen) && now - lastLiveDraw > 50) { dirty = true; lastLiveDraw = now; }
    }
    if (anim) anim(now);
    motion();
    if (view.playing) {
      const dt = (now - lastReal) / 1000; lastReal = now;
      const prev = view.play; view.play = Math.min(F.D, view.play + dt * SPEEDS[view.speed]);
      // flashes on the rows on screen, from the tiles they have
      const r0 = Math.max(0, Math.floor(view.y / view.rowH)), r1 = Math.min(F.n - 1, Math.ceil((view.y + rowsH()) / view.rowH));
      if (rowsMode) for (let r = r0; r <= r1; r++) {
        const a = F.order[r];
        for (let c = F.chunkOf(prev); c <= F.chunkOf(view.play); c++) {
          const d = F.slice(a, c); if (!d) continue;
          for (let j = bsearch(d.et, prev); j < d.et.length && d.et[j] <= view.play; j++) {
            const k = F.kinds[d.ek[j]];
            if (k === "talk" || k === "post" || k === "shell") flashes.push([a, d.et[j], now]);
          }
        }
      }
      // follow: hold the playhead at 30% of the width, unless the user moved away
      if (view.follow) { view.t = view.play - (W - GUTTER) * view.followAt / view.pxs; clamp(); }
      if (view.play >= F.D) { view.playing = false; play.textContent = "▶ play"; }
      read.t.textContent = "T+" + stamp(view.play, 1);
      if (!F.live) read.active.textContent = `${comma(F.activeAt(view.play))} / ${comma(F.n)}`;
      dirty = true;
    }
    if (dirty || flashes.length) { dirty = false; draw(now); }
    requestAnimationFrame(frame);
  }
  // a view can be linked: ?focus=AGENT&t=SECONDS&span=SECONDS&row=PX
  function fromLink() {
    const span = +params.get("span") || 0, t = params.get("t"), row = +params.get("row") || 0, focus = params.get("focus");
    if (span) view.pxs = (W - GUTTER) / span;
    if (t != null) view.t = +t - (W - GUTTER) / view.pxs / 2;
    if (row) view.rowH = row;
    if (focus && BY[focus] != null) view.y = F.rowOf[BY[focus]] * view.rowH - (rowsH() - view.rowH) / 2;
    clamp();
  }
  const ro = new ResizeObserver(() => { const first = !W; resize(); if (first) { fitAll(); fromLink(); } clamp(); dirty = true; });
  ro.observe(stage);
  // a poll: what changed, and the readouts again (a stopped run's now stands still, so the clock does not refresh them)
  const unsub = F.live ? liveSubscribe(p => { F.update(p); catchUp(p.catching_up); lastSecond = -1; dirty = true; }) : null;
  pageCleanup = () => {
    removeEventListener("keydown", onCtrl); removeEventListener("keyup", onCtrl);
    alive = false; ro.disconnect();
    removeEventListener("mousemove", onMove); removeEventListener("mouseup", onUp); removeEventListener("keydown", onKey);
    if (dens.timer) { clearTimeout(dens.timer); dens.timer = null; }
    if (F.dispose) F.dispose();
    if (unsub) unsub();
  };
  view.orderKey = "id";
  requestAnimationFrame(frame);
  hover(-1, -1);
}

// What a label says on a line. Some arrive as JSON, often cut short: an error as the provider's
// object (its message and status are the words), a cancellation as a quoted string, a command
// as its call's arguments. The words are shown; the punctuation is not.
function labelText(kind, label) {
  if (!label) return label;
  const field = name => { const m = new RegExp(`"${name}"\\s*:\\s*"((?:[^"\\\\]|\\\\.)*)`).exec(label); return m ? unescapeJson(m[1]) : null; };
  if (label[0] === "{") {
    if (kind === "error") { const message = field("message"), status = /"status"\s*:\s*(\d+)/.exec(label); if (message) return message + (status ? ` (${status[1]})` : ""); }
    const command = field("command"); if (command) return command;
  }
  if (label[0] === '"' && (kind === "error" || kind === "cancelled")) return unescapeJson(label.slice(1).replace(/"$/, ""));
  return label;
}
function unescapeJson(text) { return text.replace(/\\n/g, " ").replace(/\\t/g, " ").replace(/\\(.)/g, "$1"); }

function bracket(x, px, py, w, hgt) {
  const c = Math.min(6, w / 3);
  x.beginPath();
  x.moveTo(px + c, py); x.lineTo(px, py); x.lineTo(px, py + hgt); x.lineTo(px + c, py + hgt);
  x.moveTo(px + w - c, py); x.lineTo(px + w, py); x.lineTo(px + w, py + hgt); x.lineTo(px + w - c, py + hgt);
  x.stroke();
  x.fillStyle = "rgba(232,233,214,0.05)"; x.fillRect(px, py, w, hgt);
}
// wrap text to cols characters, breaking at spaces where it can
function wrap(body, cols) {
  const out = [];
  for (const raw of body.split("\n")) {
    let rest = raw;
    if (!rest) { out.push(""); continue; }
    while (rest.length > cols) {
      let cut = rest.lastIndexOf(" ", cols);
      if (cut < cols * 0.6) cut = cols;
      out.push(rest.slice(0, cut)); rest = rest.slice(cut).replace(/^ /, "");
    }
    out.push(rest);
    if (out.length > 400) break;
  }
  return out;
}
function niceStep(s) {
  const steps = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200];
  return steps.find(v => v >= s) || 7200;
}
function stamp(t, step) {
  if (!Number.isFinite(t)) return "–";
  const s = Math.max(0, t), m = Math.floor(s / 60), sec = s - m * 60;
  return step < 1 ? `${m}:${sec.toFixed(1).padStart(4, "0")}` : `${m}:${String(Math.floor(sec)).padStart(2, "0")}`;
}
function secs(s) { return s >= 100 ? Math.round(s) + " s" : s >= 1 ? s.toFixed(1) + " s" : Math.round(s * 1000) + " ms"; }
function scaleText(s) { return s >= 60 ? (s / 60).toFixed(1) + " min" : s >= 1 ? s.toFixed(1) + " s" : Math.round(s * 1000) + " ms"; }

// ---------- data: the summary, then textures, tiles and transcripts as the view needs them ----------
// A texture cell's colour (RGBA bytes, little-endian). A cell is the agent's time in one bin,
// in the four states (spec/DATASETS.md "Fleet map": model share << 4 | actions, kinds, waiting share << 4 | tool
// share): each state's tone weighted by its share, overhead the background. Model time is
// white, dimmer than the zoomed-in bars so a fleet that is mostly decoding is a soft field,
// not a sheet: decoding a light ink, waiting a low one; tools muted mint. An error or a
// message paints the cell outright; a write to a volume or result tints it. Legacy maps with
// two-byte cells combine model decoding and waiting into one state.
const TONE = { bg: [7, 9, 10], decode: [88, 89, 81], wait: [32, 36, 36], tool: [46, 100, 82], model: [78, 79, 72] };
const rgba = (r, g, b) => (255 << 24 | Math.round(b) << 16 | Math.round(g) << 8 | Math.round(r)) >>> 0;
const mix = parts => {  // [[tone, share], ...] over the background
  let left = 1; const c = [0, 0, 0];
  for (const [tone, f] of parts) { const k = Math.max(0, Math.min(left, f)); left -= k; for (let i = 0; i < 3; i++) c[i] += tone[i] * k; }
  return c.map((v, i) => v + TONE.bg[i] * left);
};
const MARK = { error: rgba(255, 59, 47), message: rgba(255, 138, 31), command: rgba(162, 165, 152), write: rgba(159, 211, 188) };
// A write tints its cell instead of painting it outright so dense writes do not flood the
// texture when zoomed out from one-line-per-agent rows (where writes are small markers).
const WRITE_TINT = 0.3;
const tinted = (c, mark, k) => {
  const ch = sh => Math.round((c >>> sh & 255) * (1 - k) + (mark >>> sh & 255) * k);
  return (255 << 24 | ch(16) << 16 | ch(8) << 8 | ch(0)) >>> 0;
};
// two-byte cells: (model level << 4 | actions) << 8 | kinds
const TEXEL = new Uint32Array(65536);
for (let v = 0; v < 256; v++) for (let bits = 0; bits < 256; bits++)
  TEXEL[v << 8 | bits] = bits & 64 ? MARK.error : bits & 12 ? MARK.message : bits & 1 ? MARK.command
    : bits & 48 ? tinted(rgba(...mix([[TONE.model, (v >> 4) / 15]])), MARK.write, WRITE_TINT)
    : rgba(...mix([[TONE.model, (v >> 4) / 15]]));
// three-byte cells, before the marks: model level << 8 | waiting << 4 | tool
const STATE_TEXEL = new Uint32Array(4096);
for (let m = 0; m < 16; m++) for (let w = 0; w < 16; w++) for (let tl = 0; tl < 16; tl++) {
  const wait = Math.min(w, m) / 15;
  STATE_TEXEL[m << 8 | w << 4 | tl] = rgba(...mix([[TONE.decode, m / 15 - wait], [TONE.wait, wait], [TONE.tool, tl / 15]]));
}
// a three-byte cell's colour: the marks as in two-byte cells, except that a command start is
// drawn only where the cell has no tool time (its tool, from the trace, shows it running)
function texel3(v, bits, st) {
  if (bits & 64) return MARK.error;
  if (bits & 12) return MARK.message;
  if (bits & 1 && !(st & 15)) return MARK.command;
  if (bits & 48) return tinted(STATE_TEXEL[(v >> 4) << 8 | st], MARK.write, WRITE_TINT);
  return STATE_TEXEL[(v >> 4) << 8 | st];
}

function fleetData() {
  const M = RUN.map, n = AG.length, D = RUN.run.duration || 1;
  const C = M.cell || 2;  // bytes per texture cell: 3 when waiting and tool shares are included
  const F = { n, D, ids: AG.map(a => a.id), kinds: M.kinds, levels: M.levels, chunks: M.chunks, maxCall: M.max_call, live: !!RUN.live };
  // A finished run's textures span the run; a live run's span a horizon past now that doubles as the run grows.
  F.TD = M.horizon || D;
  F.density = (RUN.T.calls + RUN.T.events) / Math.max(1, n * D);  // calls and events per agent-second
  F.chunkOf = t => Math.max(0, Math.min(F.chunks - 1, Math.floor(t / M.chunk)));
  // the summary's telemetry bins (a live page refreshes RUN now and then)
  F.activity = () => RUN.telemetry.events;
  F.activityMax = () => Math.max(1, ...RUN.telemetry.events);
  F.msgBins = () => RUN.telemetry.msgs;
  // agents waiting on the model at t, from the summary's bins
  F.activeAt = t => Math.round(RUN.telemetry.busy[Math.max(0, Math.min(RUN.bins - 1, Math.floor(t / teleSpan() * RUN.bins)))] || 0);
  // live: states, calls in flight and last activity per agent, from the latest poll
  F.states = () => (LIVE && LIVE.states) || "";
  F.last = () => (LIVE && LIVE.last) || [];
  F.inflight = () => (LIVE && LIVE.inflight) || [];
  F.inflightOf = a => { for (const [b, s] of F.inflight()) if (b === a) return s; return null; };
  // display order: by id, or by conversation (agents who message each other sit together)
  F.setOrder = key => {
    F.order = key === "talk" ? RUN.talk_order : [...Array(n).keys()];
    F.rowOf = new Int32Array(n); F.order.forEach((a, r) => F.rowOf[a] = r);
    F.orderKey = key;
  };
  F.setOrder("id");
  F.blocksOf = (r0, r1) => { const s = new Set(); for (let r = r0; r <= r1; r++) s.add(Math.floor(F.order[r] / M.block)); return s; };

  // ---- textures: bands of agents per level, painted into one canvas per level and order ----
  let disposed = false;
  const bands = {}, banding = new Set(), canvases = {};
  F.levelFor = (span, px) => M.levels.find(L => L * span / F.TD >= 0.75 * px) || M.levels[M.levels.length - 1];
  // agents a0..a1 (bins b0..b1) of the bands here into a level's canvas: the pixels of
  // its whole image (one row per agent, in display order), then one put of the rows touched
  function paintRows(L, c, a0, a1, b0 = 0, b1 = L) {
    const px = c.px;
    let lo = n, hi = -1;
    for (let a = a0; a < a1; a++) {
      const data = bands[L][Math.floor(a / BAND)]; if (!data) continue;
      const off = C * L * (a % BAND), r = F.rowOf[a], row = r * L;
      if (C === 3) for (let b = b0, o = off + 3 * b0; b < b1; b++, o += 3) px[row + b] = texel3(data[o], data[o + 1], data[o + 2]);
      else for (let b = b0; b < b1; b++) px[row + b] = TEXEL[data[off + 2 * b] << 8 | data[off + 2 * b + 1]];
      if (r < lo) lo = r;
      if (r > hi) hi = r;
    }
    if (hi >= lo) c.g.putImageData(c.img, 0, 0, b0, lo, b1 - b0, hi - lo + 1);
  }
  F.texture = L => {
    if (!bands[L]) return null;
    const key = L + ":" + F.orderKey;
    if (!canvases[key]) {
      const c = document.createElement("canvas"); c.width = L; c.height = n;
      const g = c.getContext("2d"), img = g.createImageData(L, n);
      canvases[key] = { canvas: c, g, img, px: new Uint32Array(img.data.buffer) };
      paintRows(L, canvases[key], 0, n);
    }
    return canvases[key].canvas;
  };
  F.needTexture = (L, r0, r1, ready) => {
    const want = new Set();
    for (let r = r0; r <= r1; r++) { const band = Math.floor(F.order[r] / BAND); if (!(bands[L] && bands[L][band]) && !banding.has(L + ":" + band)) want.add(band); }
    // contiguous bands go in one request
    const list = [...want].sort((p, q) => p - q);
    for (let i = 0; i < list.length;) {
      let j = i; while (j + 1 < list.length && list[j + 1] === list[j] + 1) j++;
      const b0 = list[i], b1 = list[j];
      for (let b = b0; b <= b1; b++) banding.add(L + ":" + b);
      const horizon = F.TD;
      fetch(`${API}map/texture?level=${L}&a0=${b0 * BAND}&a1=${Math.min(n, (b1 + 1) * BAND)}`).then(r => {
        if (!r.ok) throw Object.assign(new Error(`HTTP ${r.status}`), { status: r.status, retryAfter: +(r.headers.get("Retry-After") || 0) });
        return r.arrayBuffer();
      }).then(buf => {
        if (disposed) return;
        if (horizon !== F.TD) { for (let b = b0; b <= b1; b++) banding.delete(L + ":" + b); ready(); return; }
        const all = new Uint8Array(buf);
        bands[L] = bands[L] || {};
        for (let b = b0; b <= b1; b++) {
          bands[L][b] = all.subarray((b - b0) * BAND * C * L, Math.min(all.length, (b - b0 + 1) * BAND * C * L));
          banding.delete(L + ":" + b);
          for (const key in canvases) if (key.startsWith(L + ":")) paintRows(L, canvases[key], b * BAND, Math.min(n, (b + 1) * BAND));
        }
        ready();
      }).catch(e => {
        if (disposed) return;
        const delay = e && (e.status === 503 || e.status === 429) ? Math.max(1500, (e.retryAfter || 3) * 1000) : 1500;
        setTimeout(() => { if (disposed) return; for (let b = b0; b <= b1; b++) banding.delete(L + ":" + b); ready(); }, delay);
      });
      i = j + 1;
    }
  };
  // the textures asked for beside the summary (app.js), taken once: every band of each level
  if (TEX_PREFETCH) {
    const list = Array.isArray(TEX_PREFETCH) ? TEX_PREFETCH : [TEX_PREFETCH];
    TEX_PREFETCH = null;
    const horizon = F.TD, bandsN = Math.ceil(n / BAND);
    for (const item of list) {
      if (!item || !M.levels.includes(item.level)) continue;
      const L = item.level;
      for (let b = 0; b < bandsN; b++) banding.add(L + ":" + b);
      item.body.then(buf => {
        for (let b = 0; b < bandsN; b++) banding.delete(L + ":" + b);
        if (!buf || buf.byteLength !== C * L * n || horizon !== F.TD) { F.redraw(); return; }  // asked for again as the view needs it
        const all = new Uint8Array(buf);
        bands[L] = bands[L] || {};
        for (let b = 0; b < bandsN; b++) if (!bands[L][b]) bands[L][b] = all.subarray(b * BAND * C * L, Math.min(all.length, (b + 1) * BAND * C * L));
        for (const key in canvases) if (key.startsWith(L + ":")) delete canvases[key];  // painted again from all bands
        F.redraw();
      });
    }
  }
  // what the finest loaded texture says about agent a around t
  F.cellAt = (a, t) => {
    for (let k = M.levels.length - 1; k >= 0; k--) {
      const L = M.levels[k], data = bands[L] && bands[L][Math.floor(a / BAND)];
      if (!data) continue;
      const b = Math.max(0, Math.min(L - 1, Math.floor(t / F.TD * L))), o = C * L * (a % BAND) + C * b, v = data[o], bits = data[o + 1];
      const kinds = [[1, "shell"], [2, "notes & todo"], [4, "direct message"], [8, "channel post"], [16 | 32, "volume write"], [64, "error"]].filter(([m]) => bits & m).map(([, s]) => s);
      const pct = f => Math.round(100 * f / 15) + "%", model = v >> 4, st = C === 3 ? data[o + 2] : null;
      const shares = st == null ? `model call ${pct(model)}`
        : `model decoding ${pct(Math.max(0, model - (st >> 4)))} · queued for model ${pct(Math.min(model, st >> 4))} · tool ${pct(st & 15)}`;
      return `${shares} · ${(v & 15) >= 15 ? "15+" : v & 15} actions${kinds.length ? " · " + kinds.join(", ") : ""}`;
    }
    return null;
  };

  // a live run's newest texture columns, refetched for the bands already here
  let texFrom = null, texTimer = null;
  function refreshTexture(from, ready) {
    texFrom = texFrom == null ? from : Math.min(texFrom, from);
    if (texTimer) return;
    texTimer = setTimeout(() => {
      texTimer = null;
      const t = texFrom; texFrom = null;
      for (const key of Object.keys(bands)) {
        const L = +key, b0 = Math.max(0, Math.floor(t / F.TD * L)), b1 = Math.min(L, Math.ceil(F.D / F.TD * L) + 2);
        if (b1 <= b0) continue;
        const list = Object.keys(bands[L]).map(Number).sort((p, q) => p - q);
        for (let i = 0; i < list.length;) {
          let j = i; while (j + 1 < list.length && list[j + 1] === list[j] + 1) j++;
          const g0 = list[i], g1 = list[j], a0 = g0 * BAND, a1 = Math.min(n, (g1 + 1) * BAND), horizon = F.TD;
          fetch(`${API}map/texture?level=${L}&a0=${a0}&a1=${a1}&b0=${b0}&b1=${b1}`).then(r => {
            if (!r.ok) throw new Error(`HTTP ${r.status}`);
            return r.arrayBuffer();
          }).then(buf => {
            if (disposed || horizon !== F.TD || !bands[L]) return;  // the horizon doubled meanwhile: all of it is coming again
            const cols = new Uint8Array(buf), w = C * (b1 - b0);
            for (let a = a0; a < a1; a++) {
              const band = bands[L][Math.floor(a / BAND)]; if (!band) continue;
              band.set(cols.subarray((a - a0) * w, (a - a0 + 1) * w), C * L * (a % BAND) + C * b0);
            }
            for (const ck in canvases) if (ck.startsWith(L + ":")) paintRows(L, canvases[ck], a0, a1, b0, b1);
            ready();
          }).catch(() => {});
          i = j + 1;
        }
      }
    }, 1500);
  }

  // ---- tiles: M.block agents × M.chunk seconds, cached and evicted oldest first ----
  const tiles = new Map(), loading = new Map(), waiting = new Map(), stale = new Set();
  let flushTimer = null, evicted = false;
  const tkey = (b, c) => b * 100000 + c;
  F.slice = (a, c) => { const t = tiles.get(tkey(Math.floor(a / M.block), c)); return t ? t.agents[a % M.block] : undefined; };
  F.complete = () => !evicted && tiles.size === M.blocks * F.chunks;
  F.needTiles = (r0, r1, c0, c1, labels, ready) => {
    let all = true;
    for (const b of F.blocksOf(r0, r1)) for (let c = c0; c <= c1; c++) {
      const k = tkey(b, c), t = tiles.get(k);
      if (t && (!labels || t.labels) && !stale.has(k)) { tiles.delete(k); tiles.set(k, t); continue; }  // most recently used last
      if (!t) all = false;
      if ((loading.get(k) || 0) < (labels ? 2 : 1) || (stale.has(k) && !loading.has(k))) waiting.set(k, Math.max(waiting.get(k) || 0, labels || (t && t.labels) ? 2 : 1));
    }
    if (waiting.size && !flushTimer) flushTimer = setTimeout(() => { flushTimer = null; flush(ready); }, 40);
    return all;
  };
  function flush(ready) {
    // one request per run of chunks shared by a set of blocks, at most 200 tiles each
    const runs = new Map();
    const byBlock = new Map();
    for (const [k, want] of waiting) { const b = Math.floor(k / 100000), c = k % 100000; if (!byBlock.has(b)) byBlock.set(b, []); byBlock.get(b).push([c, want]); loading.set(k, want); }
    waiting.clear();
    for (const [b, list] of byBlock) {
      list.sort((p, q) => p[0] - q[0]);
      for (let i = 0; i < list.length;) {
        let j = i; while (j + 1 < list.length && list[j + 1][0] === list[j][0] + 1 && list[j + 1][1] === list[i][1]) j++;
        const key = `${list[i][0]}:${list[j][0]}:${list[i][1]}`;
        if (!runs.has(key)) runs.set(key, []); runs.get(key).push(b);
        i = j + 1;
      }
    }
    for (const [key, blocks] of runs) {
      const [c0, c1, want] = key.split(":").map(Number), per = Math.max(1, Math.floor(200 / (c1 - c0 + 1)));
      for (let i = 0; i < blocks.length; i += per) {
        const part = blocks.slice(i, i + per);
        fetch(`${API}map/tiles?blocks=${part.join(",")}&c0=${c0}&c1=${c1}${want === 2 ? "&labels=1" : ""}`).then(r => {
          if (!r.ok) throw Object.assign(new Error(`HTTP ${r.status}`), { status: r.status, retryAfter: +(r.headers.get("Retry-After") || 0) });
          return r.json();
        }).then(body => {
          for (const t of body.tiles) store(t);
          ready();
        }).catch(e => {
          const delay = e && (e.status === 503 || e.status === 429) ? Math.max(1500, (e.retryAfter || 3) * 1000) : 1000;
          setTimeout(() => { for (const b of part) for (let c = c0; c <= c1; c++) loading.delete(tkey(b, c)); ready(); }, delay);
        });
      }
    }
  }
  function store(t) {
    const k = tkey(t.b, t.c);
    loading.delete(k); stale.delete(k);
    const agents = [];
    for (let m = 0; m < M.block; m++) {
      const g = t.agents[m];
      if (!g) { agents.push(EMPTY); continue; }
      const cs = Float64Array.from(g.calls.t), ce = new Float64Array(cs.length);
      for (let i = 0; i < cs.length; i++) ce[i] = cs[i] + g.calls.d[i];
      agents.push({ cs, ce, s: Int32Array.from(g.calls.s), k: Uint8Array.from(g.calls.k), i: Float64Array.from(g.calls.i), o: Float64Array.from(g.calls.o),
        q: g.calls.q ? Float64Array.from(g.calls.q) : null,  // seconds waiting, -1 unknown
        et: Float64Array.from(g.events.t), ek: Uint8Array.from(g.events.k), es: Int32Array.from(g.events.s),
        ed: g.events.d ? Float64Array.from(g.events.d) : null, labels: t.labels ? t.labels[m] : null });
    }
    tiles.delete(k);
    tiles.set(k, { agents, labels: !!t.labels });
    F.tileLines(t.messages);
    while (tiles.size > KEEP_TILES) { tiles.delete(tiles.keys().next().value); evicted = true; }
  }
  const EMPTY = { cs: new Float64Array(0), ce: new Float64Array(0), s: new Int32Array(0), k: new Uint8Array(0), i: new Float64Array(0), o: new Float64Array(0), q: null,
    et: new Float64Array(0), ek: new Uint8Array(0), es: new Int32Array(0), ed: null, labels: [] };
  // labels for one tile, for a tooltip or the selection panel
  F.needLabels = (a, c, ready) => {
    const b = Math.floor(a / M.block), k = tkey(b, c);
    if ((loading.get(k) || 0) >= 2) return null;
    loading.set(k, 2);
    fetch(`${API}map/tiles?blocks=${b}&c0=${c}&c1=${c}&labels=1`).then(r => {
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      return r.json();
    }).then(body => {
      const t = body.tiles[0], old = tiles.get(k);
      if (old) { loading.delete(k); old.labels = true; old.agents.forEach((g, m) => { if (g !== EMPTY) g.labels = t.labels[m] || []; }); }
      else store(t);
      ready();
    }).catch(() => { setTimeout(() => { loading.delete(k); ready(); }, 2000); });
    return null;
  };
  // the start of an agent's first call after chunk c, if that tile is here
  F.nextCall = (a, c) => { for (let k = c + 1; k < F.chunks; k++) { const d = F.slice(a, k); if (!d) return null; if (d.cs.length) return d.cs[0]; } return null; };

  // ---- direct messages as transfer lines: the whole run's in one payload (/api/map/lines),
  // drawn at every zoom; a live run asks for the ones after those it has. A server
  // without it (an older node): the lines the tiles on hand carry, as before. ----
  // LN: the lines in time order, columnar (t seconds, a sender, b receiver, n of them).
  const LN = { t: new Float32Array(0), a: new Uint32Array(0), b: new Uint32Array(0), n: 0, version: 0 };
  let linesNext = 0, linesLoading = false, linesServed = null, linesFailed = 0;  // linesServed null: not here yet; false: no endpoint
  const fromTiles = [], seen = new Set();
  function addLines(t, a, b) {  // merge a batch (any order) into LN, keeping time order
    const k = t.length; if (!k) return;
    let sorted = true;
    for (let i = 1; i < k && sorted; i++) sorted = t[i - 1] <= t[i];
    const idx = Array.from({ length: k }, (_, i) => i);
    if (!sorted) idx.sort((p, q) => t[p] - t[q]);
    if (!LN.n) { LN.t = Float32Array.from(idx, i => t[i]); LN.a = Uint32Array.from(idx, i => a[i]); LN.b = Uint32Array.from(idx, i => b[i]); LN.n = k; LN.version++; return; }
    const n = LN.n + k, nt = new Float32Array(n), na = new Uint32Array(n), nb = new Uint32Array(n);
    let i = 0, j = 0, o = 0;
    while (i < LN.n || j < k) {
      if (j >= k || (i < LN.n && LN.t[i] <= t[idx[j]])) { nt[o] = LN.t[i]; na[o] = LN.a[i]; nb[o] = LN.b[i]; i++; }
      else { const s = idx[j++]; nt[o] = t[s]; na[o] = a[s]; nb[o] = b[s]; }
      o++;
    }
    LN.t = nt; LN.a = na; LN.b = nb; LN.n = n; LN.version++;
  }
  F.loadLines = ready => {
    if (linesLoading || linesServed === false) return;
    linesLoading = true;
    const asked = linesNext === 0 && LINES_PREFETCH ? LINES_PREFETCH : fetch(`${API}map/lines?since=${linesNext}`);
    LINES_PREFETCH = null;
    asked.then(r => {
      if (r.status === 404) { linesServed = false; return null; }
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      return r.arrayBuffer();
    }).then(buf => {
      linesLoading = false;
      if (!buf) { ready(); return; }
      const dv = new DataView(buf);
      if (buf.byteLength < 16 || dv.getUint32(0, true) !== 0x314c504d) { linesServed = false; ready(); return; }  // "MPL1"
      const count = dv.getUint32(4, true), next = dv.getUint32(8, true), width = dv.getUint16(12, true);
      // times: hundredths of a second, each from the one before, in time order
      const A = width === 2 ? Uint16Array : Uint32Array, d = new Int32Array(buf, 16, count), t = new Float32Array(count);
      for (let i = 0, cs = 0; i < count; i++) { cs += d[i]; t[i] = cs / 100; }
      addLines(t, new A(buf, 16 + 4 * count, count), new A(buf, 16 + (4 + width) * count, count));
      linesServed = true; linesNext = next;
      ready();
    }).catch(() => { linesLoading = false; if (++linesFailed <= 5) setTimeout(() => F.loadLines(ready), 2000 * linesFailed); });  // a run still opening, a slow node
  };
  F.lineData = () => {
    if (linesServed === false && fromTiles.length) {
      const t = fromTiles.map(m => m[0]), a = fromTiles.map(m => m[1]), b = fromTiles.map(m => m[2]);
      fromTiles.length = 0; addLines(t, a, b);
    }
    return LN;
  };
  // the tiles' lines count only where the payload is not served
  F.tileLines = messages => {
    if (linesServed === true) return;
    for (const [id, time, from, to] of messages) if (!seen.has(id)) { seen.add(id); fromTiles.push([time, from, to]); }
  };
  // zoomed out, the tiles' lines are all of them only once every tile is here
  F.linesComplete = () => linesServed === true || F.complete();
  F.redraw = () => {};
  F.loadLines(() => F.redraw());

  // ---- transcripts for deep zoom: per agent and chunk, coloured blocks of text per call ----
  // Debounce and bound concurrent fetches so wheel-zooming past dozens of rows does not
  // fire a thundering herd for agents that already scrolled off screen.
  const TEXT_CONCURRENCY = 6;
  const texts = new Map(), textsStale = new Set(), textsRetry = new Map(), textsLoading = new Set();
  const textsQueued = new Map();
  let textsPass = 0, textsTimer = null, textsReady = () => F.redraw();
  F.beginTranscriptPass = () => { textsPass += 1; };
  function pumpTranscripts() {
    while (textsLoading.size < TEXT_CONCURRENCY && textsQueued.size) {
      let pickKey = null, pickVal = null;
      for (const [k, v] of textsQueued) {
        if (v.pass !== textsPass) { textsQueued.delete(k); continue; }
        pickKey = k; pickVal = v; break;
      }
      if (!pickKey) break;
      textsQueued.delete(pickKey);
      const { a, c } = pickVal;
      textsLoading.add(pickKey); textsStale.delete(pickKey);
      const t0 = c ? c * M.chunk : -1e9, t1 = c < F.chunks - 1 ? (c + 1) * M.chunk : 1e12;
      api(`map/transcript?agent=${encodeURIComponent(F.ids[a])}&t0=${t0}&t1=${t1}&brief=1`).then(calls => {
        const out = new Map();
        calls.forEach((call, i) => { if (call.at - RUN.run.t0 < t1) out.set(call.seq, blocks(call, calls[i + 1])); });
        texts.set(pickKey, out); textsLoading.delete(pickKey); textsRetry.delete(pickKey);
        while (texts.size > 64) texts.delete(texts.keys().next().value);
        textsReady();
        pumpTranscripts();
      }).catch(e => {
        textsLoading.delete(pickKey);
        const retryable = e && (e.status === 0 || e.status === 429 || e.status === 502 || e.status === 503 || e.status === 504);
        if (retryable) {
          const tries = (textsRetry.get(pickKey) || 0) + 1;
          textsRetry.set(pickKey, tries);
          const waitMs = Math.min(15000, Math.max(2000, (e.retryAfter || 3) * 1000));
          texts.set(pickKey, e.status === 503 ? "loading run index from archive…" : "retrying transcript…");
          textsReady();
          setTimeout(() => {
            if (typeof texts.get(pickKey) === "string") texts.delete(pickKey);
            textsReady();
          }, waitMs);
        } else {
          texts.set(pickKey, `transcript unavailable (${(e && e.message) || "error"})`);
          textsReady();
        }
        pumpTranscripts();
      });
    }
  }
  F.transcript = (a, c, ready) => {
    const k = a + ":" + c;
    textsReady = ready;
    const val = texts.get(k);
    const need = (val == null || textsStale.has(k)) && !textsLoading.has(k);
    if (need) {
      textsQueued.set(k, { a, c, pass: textsPass });
      if (!textsTimer) textsTimer = setTimeout(() => { textsTimer = null; pumpTranscripts(); }, 50);
    }
    return val ?? null;
  };
  F.detail = agentDetail;

  // a poll of a live run: refetch what changed (dirty tiles, the newest texture columns)
  F.update = p => {
    if (!p || typeof p !== "object") return;
    if (Number.isFinite(p.chunks)) F.chunks = Math.max(F.chunks, p.chunks);
    if (Number.isFinite(p.max_call)) F.maxCall = Math.max(F.maxCall, p.max_call);
    if (Number.isFinite(p.horizon) && p.horizon > 0 && p.horizon !== F.TD) {  // the textures' bins moved: drop them, they come again
      F.TD = p.horizon;
      for (const k in bands) delete bands[k];
      for (const k in canvases) delete canvases[k];
      banding.clear();
    }
    const dirtyTiles = p.dirty ? p.dirty.tiles : null;
    if (dirtyTiles == null || p.reset) { for (const k of tiles.keys()) stale.add(k); for (const k of texts.keys()) textsStale.add(k); }
    else for (const [b, c] of dirtyTiles) {
      const k = tkey(b, c);
      if (tiles.has(k)) stale.add(k);
      for (let a = b * M.block; a < Math.min(n, (b + 1) * M.block); a++) if (texts.has(a + ":" + c)) textsStale.add(a + ":" + c);
    }
    if ((p.dirty && p.dirty.from != null) || p.reset) refreshTexture(p.reset ? 0 : p.dirty.from, () => F.redraw());
    if (p.lines != null && p.lines > linesNext && linesServed !== false) F.loadLines(() => F.redraw());
    const T = p.T || {};
    if (Number.isFinite(p.now)) F.density = Math.max(F.density, ((T.calls || 0) * 3.2) / Math.max(1, n * Math.max(1, p.now)));
  };
  F.dispose = () => {
    disposed = true;
    if (texTimer) { clearTimeout(texTimer); texTimer = null; }
    if (flushTimer) { clearTimeout(flushTimer); flushTimer = null; }
    if (textsTimer) { clearTimeout(textsTimer); textsTimer = null; }
    textsQueued.clear();
  };
  return F;
}

function blocks(c, next) {
  const out = [], reply = normalizeReply(c.reply), tok = c.tokens || {};
  const total = c.seconds != null ? c.seconds + (c.admission_s || 0) : null;
  const time = total == null ? "" : c.queue_s != null ? `queued ${secs(c.queue_s)} · decoded ${secs(Math.max(0, total - c.queue_s))}` : secs(total);
  out.push([P.dim, `#${c.seq}  ${comma(tok.input || 0)} in  ${comma(tok.output || 0)} out  ${time}`]);
  for (const m of (c.prompt && c.prompt.messages) || []) {
    const s = typeof m.content === "string" ? m.content : "";
    for (const part of s.split(/(?=^\[message from )/m)) {
      const p = part.match(/^\[message from ([^\]\s]+)\]\s*/);
      if (p) out.push([P.signal, `✉ ${p[1]}: ${part.slice(p[0].length).trim()}`]);
    }
  }
  if (reply.text) out.push([P.ink, reply.text.trim()]);
  const ran = toolRuns(c);
  for (const t of reply.tool_calls || []) {
    const a = t.arguments || {};
    const facts = ran(t.name);
    if (t.arguments == null) out.push([t.name === "shell" ? P.mint : P.dim, [t.name, facts].filter(Boolean).join("  ")]);  // named by the trace only
    else if (t.name === "shell") out.push([P.mint, "$ " + (a.command || "")]);
    else if (t.name === "send_message") out.push([P.signal, `→ ${a.to}: ${a.text || ""}`]);
    else if (t.name === "send_channel_message") out.push([P.signal, `→ #${a.channel}: ${a.text || ""}`]);
    else if (t.name === "publish") out.push([P.mint, `publish (${a.kind || "update"}): ${a.text || ""}`.trim()]);
    else if (t.name === "set_notes" || t.name === "notes") out.push(["rgba(159,211,188,0.7)", "notes: " + (a.text ?? a.content ?? "")]);
    else if (t.name === "set_todo" || t.name === "todo") out.push(["rgba(159,211,188,0.7)", "todo: " + (a.items ?? a.text ?? "")]);
    else if (t.name === "wait") out.push([P.dim, `wait ${a.seconds != null ? a.seconds + " s" : JSON.stringify(a)}`]);
    else out.push([P.dim, `${t.name} ${typeof a === "string" ? a : JSON.stringify(a)}`]);
  }
  // what came back: the tool outputs arrive with the next call
  for (const m of (next && next.prompt && next.prompt.messages) || []) {
    if (m.role !== "tool" || typeof m.content !== "string") continue;
    const lines = m.content.split("\n").filter(l => l.trim() && !/^Read ~\/WHAT-THIS-HOST-HAS\.md$/.test(l.trim()));
    out.push(["rgba(232,233,214,0.38)", lines.slice(0, 8).join("\n")]);
  }
  return out;
}

pages.fleet = fleet;
