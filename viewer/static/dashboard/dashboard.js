// The local dashboard: this machine's fleets through the node's public API (/cp/v1, with the
// admin token this tab keeps), a fleet file pasted, validated and launched, and each fleet's
// page with its actions. A run opens in the run viewer (/dashboard/fleets/ID/SOURCE/).
"use strict";
const $ = id => document.getElementById(id);
const TOKEN = "multiplet-token";
let timer = null;

function show(id) {
  for (const s of ["signin", "fleets", "fleet"]) $(s).hidden = s !== id;
  $("signout").hidden = id === "signin";
}
async function api(method, path, body) {
  const r = await fetch("/cp/v1" + path, {
    method,
    headers: { Authorization: "Bearer " + sessionStorage.getItem(TOKEN), "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await r.text();
  let v = null;
  try { v = text ? JSON.parse(text) : null; } catch { v = text; }
  if (r.status === 401) { signedOut(); throw new Error("signed out"); }
  if (!r.ok) throw new Error((v && v.error && (v.error.message || v.error)) || "HTTP " + r.status);
  return v;
}
const esc = s => String(s ?? "").replace(/[&<>"]/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
const secs = s => s == null ? "" : s >= 3600 ? (s / 3600).toFixed(1) + " h" : s >= 120 ? Math.round(s / 60) + " min" : Math.round(s) + " s";

async function signIn(token) {
  const r = await fetch("/dashboard/session", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ token }) });
  if (!r.ok) throw new Error("the token was not accepted");
  sessionStorage.setItem(TOKEN, token);
  route();
}
function signedOut() {
  sessionStorage.removeItem(TOKEN);
  fetch("/dashboard/logout", { method: "POST" }).catch(() => {});
  clearInterval(timer);
  show("signin");
}

// ---- fleets
async function listFleets() {
  const f = new FormData($("filters"));
  const q = new URLSearchParams({ order: "desc", limit: "100" });
  if (f.get("q")) q.set("q", f.get("q"));
  if (f.get("state")) q.set("state", f.get("state"));
  const v = await api("GET", "/fleets?" + q);
  $("fleetrows").innerHTML = v.items.map(x => `<tr data-id="${esc(x.fleet_id)}">
    <td><a href="#/fleet/${esc(x.fleet_id)}">${esc(x.display_name)}</a><small>${esc(x.fleet_id)}</small></td>
    <td>${esc(x.state)}</td><td>${esc(x.phase)}${x.waiting_for ? " (" + esc(x.waiting_for) + ")" : ""}</td>
    <td>${esc(x.agents)}</td><td>${secs(x.active_seconds)}</td><td>${esc((x.created_at || "").slice(0, 19).replace("T", " "))}</td></tr>`).join("")
    || `<tr><td colspan="6">no fleets yet</td></tr>`;
  $("asof").textContent = new Date().toLocaleTimeString();
}
async function validate() {
  $("launch").disabled = true;
  const v = await api("POST", "/validate", { fleet_file: $("file").value });
  $("plan").textContent = v.valid
    ? "valid\n" + JSON.stringify({ summary: v.summary, warnings: v.warnings, datasets: v.datasets }, null, 2)
    : "not valid:\n- " + v.errors.join("\n- ");
  $("launch").disabled = !v.valid;
}
async function launch() {
  $("launch").disabled = true;
  const v = await api("POST", "/fleets", { request_id: crypto.randomUUID(), fleet_file: $("file").value });
  $("launchmsg").textContent = `launched ${v.display_name}`;
  location.hash = "#/fleet/" + v.fleet_id;
}

// ---- one fleet
async function fleetPage(id) {
  const [s, live, view, events] = await Promise.all([
    api("GET", `/fleets/${id}`),
    api("GET", `/fleets/${id}/live`).catch(() => null),
    api("GET", `/fleets/${id}/view`).catch(() => null),
    api("GET", `/fleets/${id}/events?limit=50`).catch(() => null),
  ]);
  $("fname").textContent = s.display_name;
  $("fstate").textContent = `${s.state} · ${s.phase}`;
  const facts = { id: s.fleet_id, agents: s.agents, vms: s.vms, "active time": secs(s.active_seconds), lifetime: secs(s.lifetime_s),
    remaining: secs(s.remaining_seconds), "Multiplet time": secs(s.multiplet_seconds), stop: s.stop && `${s.stop.reason} ${s.stop.error || ""}`,
    error: s.error, "tokens/s": live && live.metrics && live.metrics.model && live.metrics.model.output_tokens_per_s };
  $("facts").innerHTML = Object.entries(facts).filter(([, v]) => v != null && v !== "")
    .map(([k, v]) => `<div><b>${esc(k)}</b><span>${esc(v)}</span></div>`).join("");
  const counts = (live && live.metrics && live.metrics.agents) || {};
  $("agents").innerHTML = Object.entries(counts).filter(([, n]) => typeof n === "number")
    .map(([k, n]) => `<div><b>${esc(k.replace(/_/g, " "))}</b><span>${n}</span></div>`).join("") || "no agents at work";
  $("sources").innerHTML = ((view && view.sources) || []).map(src => {
    const label = src.kind === "run_folder" ? (src.running ? "live run" : "run folder") : `saved run ${src.source} (${src.state})`;
    const open = src.kind === "run_folder" || src.state === "saved";
    return `<li>${open ? `<a href="/dashboard/fleets/${esc(id)}/${esc(src.source)}/">${esc(label)}</a>` : esc(label)}</li>`;
  }).join("") || "<li>no run yet</li>";
  $("events").textContent = ((events && events.items) || []).slice(-50).map(e => `${e.at} ${e.kind} ${JSON.stringify(e.body)}`).join("\n");
}
async function operate(id, op) {
  const name = $("fname").textContent;
  let args = {};
  if (op === "delete") {
    if (prompt(`Type the fleet's name (${name}) to delete it and everything it holds`) !== name) return;
    for (;;) {
      const v = await api("DELETE", `/fleets/${id}`);
      if (v.complete !== false) break;
      $("opmsg").textContent = "deleting…";
      await new Promise(r => setTimeout(r, 2000));
    }
    location.hash = "#/";
    return;
  }
  if (op === "extend") {
    const n = parseInt(prompt("Seconds to add", "3600"), 10);
    if (!(n > 0)) return;
    args = { seconds: n };
  }
  if (op === "message") {
    const text = prompt("Message to every agent (or prefix 'agent-0001: ' for one)");
    if (!text) return;
    const m = text.match(/^([\w.-]+):\s+(.*)$/s);
    args = m ? { text: m[2], targets: [m[1]] } : { text };
  }
  const v = await api("POST", `/fleets/${id}/operations`, { request_id: crypto.randomUUID(), op, args, expect_display_name: name });
  $("opmsg").textContent = `${op}: ${v.status || "accepted"}`;
  fleetPage(id);
}

// ---- routing
function route() {
  clearInterval(timer);
  if (!sessionStorage.getItem(TOKEN)) return show("signin");
  const m = location.hash.match(/^#\/fleet\/([0-9a-f-]{36})/);
  const tick = m ? () => fleetPage(m[1]).catch(e => $("opmsg").textContent = e.message) : () => listFleets().catch(e => $("asof").textContent = e.message);
  show(m ? "fleet" : "fleets");
  tick();
  timer = setInterval(tick, m ? 3000 : 5000);
}
$("signinform").onsubmit = e => {
  e.preventDefault();
  signIn(new FormData(e.target).get("token").trim()).catch(err => $("signinerr").textContent = err.message);
};
$("signout").onclick = signedOut;
$("filters").oninput = () => listFleets().catch(() => {});
$("filters").onsubmit = e => e.preventDefault();
$("validate").onclick = () => validate().catch(e => $("plan").textContent = e.message);
$("launch").onclick = () => launch().catch(e => $("launchmsg").textContent = e.message);
$("file").oninput = () => { $("launch").disabled = true; };
for (const b of document.querySelectorAll(".actions button")) {
  b.onclick = () => {
    const m = location.hash.match(/^#\/fleet\/([0-9a-f-]{36})/);
    if (m) operate(m[1], b.dataset.op).catch(e => $("opmsg").textContent = e.message);
  };
}
window.onhashchange = route;
// A link may carry the token in its fragment (never sent to a server): sign in, then forget it.
const carried = location.hash.match(/^#token=([^&]+)/);
if (carried) {
  history.replaceState(null, "", location.pathname);
  signIn(decodeURIComponent(carried[1])).catch(e => { show("signin"); $("signinerr").textContent = e.message; });
} else {
  route();
}
