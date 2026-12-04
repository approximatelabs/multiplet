// Waits on a Multiplet guest: its aff-watch helper (node/platform/guest/aff-watch, in every image)
// watches a process or file in bounded one-second slices, which a peer message interrupts.
import { Tool } from "../../lib/tool.tsx";

// A path as one shell word: quoted, with a leading ~/ kept as $HOME.
export function shellPath(p) {
  const q = s => "'" + s.replaceAll("'", "'\\''") + "'";
  return p.startsWith("~/") ? `"$HOME"/${q(p.slice(2))}` : q(p);
}

// No background watcher or model polling loop: each slice is one short machine call. `cap` is
// config harness.capped_wait_s, which the node passes the session app.
export async function waitGuest(machine, query, timeout_s, cap) {
  if (!Number.isInteger(timeout_s) || timeout_s < 0 || timeout_s > cap) return `error: timeout_s must be between 0 and ${cap}`;
  const end = harness.now() + timeout_s * 1000;
  while (harness.now() < end) {
    const result = await Promise.race([
      machine.call({cmd: `aff-watch --slice 1 ${query}`, timeout_s: 3}).then(value => ({kind: "watch", value})),
      harness.wait({ms: Math.min(1000, end - harness.now()), events: ["message", "channel_msg"]}).then(value => ({kind: "event", value})),
    ]);
    if (result.kind == "event" && result.value.woke == "event") return "woken by a new message";
    if (result.kind == "watch") {
      if (result.value.exit == 0) return result.value.output;
      if (result.value.exit != 75) return `error: ${result.value.output}`;
    }
  }
  return "wait timed out";
}

export function GuestWaits({ machine, cap }) {
  const wait_process = async ({ pid, timeout_s = cap }) => {
    if (!Number.isInteger(pid) || pid < 1) return "error: pid must be a positive integer";
    return await waitGuest(machine, `pid ${pid}`, timeout_s, cap);
  };
  const wait_file = async ({ path, timeout_s = cap }) => {
    const stat = await machine.call({cmd: `aff-watch stat ${shellPath(path)}`, timeout_s: 3});
    if (stat.exit != 0) return `error: ${stat.output}`;
    const since = JSON.parse(stat.output).token;
    return await waitGuest(machine, `file ${shellPath(path)} --since ${shellPath(since)}`, timeout_s, cap);
  };
  const timeout_s = {type: "integer", minimum: 0, maximum: cap};
  return <>
    <Tool label="wait_process" name="wait_process" description={`Wait for a VM process to exit, or for a peer message, with a maximum timeout of ${cap} seconds.`}
      schema={{type: "object", properties: {pid: {type: "integer", minimum: 1}, timeout_s}, required: ["pid"]}} fn={wait_process}>{"[wait_process]\n"}</Tool>
    <Tool label="wait_file" name="wait_file" description={`Wait for a file to change from its current state, or for a peer message, with a maximum timeout of ${cap} seconds.`}
      schema={{type: "object", properties: {path: {type: "string"}, timeout_s}, required: ["path"]}} fn={wait_file}>{"[wait_file]\n"}</Tool>
  </>;
}
