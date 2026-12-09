// Multiplet's long-session agent: its screen, tools, state and context policy (context.tsx).
// The agent's model binding chooses the template; the node supplies fleet and VM facts as props.
// A summary renders the agent's own context plus a maintenance request. The window is layout's
// (session.tss): every prompt fits the binding's `context` less the reply's room.
// Text from peers, tools and files is data: no added-token string in it becomes a control
// token.
"use safe_text";
import "./session.tss";
import { useLog, recordText } from "../lib/log.tsx";
import { ModelContext } from "../lib/model.tsx";
import { Tool } from "../lib/tool.tsx";
import { machineTools } from "../tools/machine.tsx";
import { CHANNEL_OPS, ChannelTools, channelIntro } from "./channel_tools.tsx";
import { MAX_TEXT } from "./channels.tsx";
import { GuestWaits } from "./tools/guest.tsx";
import { ViewImage } from "./tools/view_image.tsx";
import { branches, maintenance, recentBoundary, selectLog } from "./context.tsx";

const RELEASE_KEEP = ["kind", "name", "branch", "desc", "summary", "calls"];
const SYSTEM = "You are a long-running autonomous agent with a Linux VM. Work step by step, keep notes and a todo list current, and use branches for self-contained side investigations. Your context is folded automatically: older turns are summarized and your notes and todo carry over. Folding is routine and never ends your session; keep working after it. Your session runs until it is stopped, not until your context fills. The status line shows the current UTC time; use it for any time limits in your task.";

export function SessionContext({ intro, log, children, callable = true }) {
  return <ModelContext system={SYSTEM} strategy="unrolled" log={[{kind: "input", content: intro}, ...log]} callable={callable}>{children}</ModelContext>;
}

// A provider's refusal of a prompt longer than its context window (SGLang, OpenAI-style APIs).
const OVER_WINDOW = /context length|context window|maximum context|prompt is too long/i;
// Permanent provider configuration refusals (invalid key, no credits, unknown model/route).
const HARD_REFUSAL = /^(?:chat|anthropic|responses) HTTP (?:401|402|403)\b/;
const UNKNOWN_ROUTE_404 = /^(?:chat|anthropic|responses) HTTP 404\b.*(?:unknown (?:model|route)|(?:model|route) not found|no endpoints found|does not exist)/i;
const FORCED_TRIES = 3;      // refusals in a row, each after a forced fold step, before the agent stops
const RETRY_BASE_MS = 2000;  // backoff start after any transient model/fold/dispatch error
const RETRY_MAX_MS = 30000;  // backoff cap (agents keep retrying rather than dying on upstream hiccups)
const READ_MAX = 8000;      // characters one read_event returns
// The fold starts at this share of the window when c_hi is higher; the history's own cap
// (session.tss, 85win) is above it, so in normal work the policy folds before layout drops.
const FOLD_SHARE = 0.75;

// The fold threshold: c_hi, or FOLD_SHARE of the window (the binding's context less max_new) if lower.
function foldAt(c_hi, window) {
  return window != null ? Math.min(c_hi, Math.floor(FOLD_SHARE * window)) : c_hi;
}

// The facts of a ContextError's message, for the stop record (agent_stops reads tokens and limit).
function contextFacts(message) {
  const prompt = /a prompt of (\d+) tokens/.exec(message || "");
  const window = /window (\d+)/.exec(message || "");
  return {...(prompt ? {tokens: parseInt(prompt[1])} : {}), ...(window ? {limit: parseInt(window[1])} : {})};
}

// views/lib/loop.tsx's useLoop, one render per attempt, with the session's stops. Fitting the
// model is layout's: the window and the sheet's history cap keep every prompt in it, and the fold
// policy follows the layout event. A prompt that still does not fit (a ContextError: what layout
// cannot drop, the system, tools and screen, passes the window) is never sent, and the agent stops
// with `context_over_limit`. A provider that refuses a prompt as longer than its window (its count
// differs from the bound tokenizer's, or the binding states no context) gets `fold(true)` (a
// forced fold step) and the page is asked again; FORCED_TRIES refusals in a row stop the agent with
// `context_over_limit`. Hard provider auth/billing/unknown-model refusals (HTTP 401/402/403 or
// unknown-route 404) stop with `loop_error` if they repeat after a retry. Every other error
// (truncated replies, 4xx/5xx blips, fold or dispatch failures) backs off and retries instead of
// killing the agent.
function isHardRefusal(msg) {
  return HARD_REFUSAL.test(msg) || UNKNOWN_ROUTE_404.test(msg);
}

function useSessionLoop(log, { fold, foldGen, start_idle = false, hasInput = () => false }) {
  const [step, setStep] = useState(0, "loop");
  const [overs, setOvers] = useState(0, "loop_overs");
  const [errs, setErrs] = useState(0, "loop_errs");
  const [awake, setAwake] = useState(!start_idle, "loop_awake");
  useEffect(() => {
    const backoff = async () => {
      const delay = Math.min(RETRY_BASE_MS * Math.pow(2, Math.min(errs, 4)), RETRY_MAX_MS);
      await harness.wait({ms: delay});
      setErrs(n => n + 1);
      setStep(s => s + 1);
    };
    const run = async () => {
      if (!awake) {
        if (!hasInput()) {
          await harness.wait({events: ["message", "channel_msg"]});
        }
        setAwake(true);
        setStep(s => s + 1);
        return;
      }
      let out = null;
      const gen = foldGen();
      try {
        out = await log.call();
      } catch (e) {
        const msg = e.message || "";
        if (e.name === "ContextError") {
          harness.stop({reason: "context_over_limit", ...contextFacts(msg), error: msg});
          return;
        }
        if (OVER_WINDOW.test(msg)) {
          if (overs >= FORCED_TRIES) {
            harness.stop({reason: "context_over_limit", tokens: harness.prompt_tokens, error: msg});
            return;
          }
          let waited = false;
          try {
            waited = await fold(gen);
          } catch (e2) {
            await backoff();
            return;
          }
          // A fold that ran meanwhile (or the summary just waited for) is what makes the prompt fit:
          // the page is asked again, and that is not a refusal after a forced step.
          if (!waited) setOvers(n => n + 1);
          if (errs) setErrs(0);
          setStep(s => s + 1);
          return;
        }
        if (isHardRefusal(msg) && errs >= 1) {
          harness.stop({reason: "loop_error", error: msg});
          return;
        }
        await backoff();
        return;
      }
      try {
        await log.dispatch(out);
      } catch (e) {
        await backoff();
        return;
      }
      if (overs) setOvers(0);
      if (errs) setErrs(0);
      setStep(s => s + 1);
    };
    run();
  }, [step]);
}

// Derived from the log: unread messages, the text-only reply streak, whether the last reply was cut off.
const NO_ACTIVITY = {unread: 0, streak: 0, cut_off: false};
function activity_step(s, r) {
  s = s ?? NO_ACTIVITY;
  if (r.kind == "screen") return [{...s, unread: 0}, null];
  if (r.kind == "input") return [{...s, unread: s.unread + 1}, null];
  if (r.kind == "model") return [{...s, streak: r.calls.length ? 0 : s.streak + 1, cut_off: r.cut_off}, null];
  return [s, null];
}

function Screen({ handle, todo_open, unread, in_branch, warn, nudge, act, has_vm, vm, images, messaging, channels, hub, outbox, cap }) {
  const text = name => ({type: "object", properties: {[name]: {type: "string"}}, required: [name]});
  return <>
    <box label="status">{`${handle} | ${formatNow("%Y-%m-%d %H:%M")} UTC | todo open: ${todo_open} | unread: ${unread}${in_branch ? " | IN BRANCH" : ""}\n`}</box>
    {warn ? <box label="warn">{"Older turns will be summarized soon. This is routine and your session continues: put anything you must keep into your notes and todo, then carry on with your task.\n"}</box> : ""}
    {nudge ? <box label="nudge">{nudge + "\n"}</box> : ""}
    {has_vm ? <Tool label="shell" name="shell" description="Run a shell command in your home VM, with a 60-second foreground limit. Long output is truncated with a read_event pointer."
      schema={text("command")} fn={act.shell}>{"[shell]\n"}</Tool> : ""}
    {has_vm ? <GuestWaits machine={vm} cap={cap}/> : ""}
    {has_vm && images ? <ViewImage machine={vm}/> : ""}
    <Tool label="event" name="read_event" description="Read the full text of a past event (e.g. an elided tool output) by id."
      schema={{type: "object", properties: {id: {type: "string"}, offset: {type: "integer"}, limit: {type: "integer"}}, required: ["id"]}} fn={act.read}>{"[read_event]\n"}</Tool>
    <Tool label="history" name="search_history" description="Search your whole session history (including folded parts) for text. Returns event ids and snippets."
      schema={text("query")} fn={act.search}>{"[search_history]\n"}</Tool>
    <Tool label="notes" name="set_notes" description="Replace your notes (facts to keep across context folds)." schema={text("text")} fn={act.notes}>{"[notes]\n"}</Tool>
    <Tool label="todo" name="set_todo" description="Replace your todo list (one item per line, prefix done items with [x])." schema={text("items")} fn={act.todo}>{"[todo]\n"}</Tool>
    <Tool label="branch" name="branch" description="Start a side branch for a self-contained subtask; its steps are removed from context when you return."
      schema={text("description")} fn={act.branch}>{"[branch]\n"}</Tool>
    <Tool label="branch_return" name="branch_return" description="Finish the current branch and return a summary of what it found or did."
      schema={text("summary")} fn={act.ret}>{"[return]\n"}</Tool>
    {messaging ? <Tool label="message" name="send_message" description="Send a direct message to another agent by its id. It arrives in their context before their next turn, marked with your id. At most 4000 characters."
      schema={{type: "object", properties: {to: {type: "string"}, text: {type: "string"}}, required: ["to", "text"]}} fn={act.send}>{"[send_message]\n"}</Tool> : ""}
    {messaging && channels.enabled ? <ChannelTools hub={hub} allow={channels.allow || CHANNEL_OPS}/> : ""}
    {outbox ? <Tool label="publish" name="publish" description="Publish a result to the fleet outbox, the log the people and programs driving this fleet read (they do not read your messages or replies). One entry per finding: a short text and/or structured data, with files in a writable volume for anything long. Answer an operator request with reply_to set to its request id."
      schema={{type: "object", properties: {kind: {type: "string", description: "result (default), source, progress, done, error, metric (data {metric, value, note?}: charted on the Metrics page), or your own lowercase word"},
        text: {type: "string", description: "at most 4000 characters"}, data: {type: "object", description: "optional JSON object (at most 16 KiB), e.g. {title, url, claim}"},
        files: {type: "array", items: {type: "string"}, description: "optional paths of files in a writable volume"}, reply_to: {type: "string", description: "the request id this answers"}}}}
      fn={act.publish}>{"[publish]\n"}</Tool> : ""}
    <Tool label="wait" name="wait" description={`Pause until a message arrives or the given number of seconds (at most ${cap}) passes; with until_message true instead, until a message arrives. Use this when you have nothing useful to do.`}
      schema={{type: "object", properties: {seconds: {type: "integer"}, until_message: {type: "boolean"}}}} fn={act.wait}>{"[wait]\n"}</Tool>
    <aff event="message" onCallback={act.message}/>
  </>;
}

// The agent, called as a plain function from Main so its hook state keeps the entry's keys.
// `home_vm` (null: none) is the VM at start; an operator message with `assigned_identity` /
// `assigned_vm` ("unbound": none) changes them (clone, rebind). `messaging` false (best-of-N)
// leaves out every peer tool. `fleet_intro` and `vm_intro` are the node's fleet and VM facts;
// `images` (set by the node where the binding takes images) adds view_image; `channels` is
// apps.session.config.channels; `summary` the summary call's model options.
// Fold (tokenizer tokens; multiplet_spec.session.FOLD_DEFAULTS mirrors these defaults): while a
// laid-out prompt passes `c_hi` (or 75% of the window, if lower), one fold step per turn. Cached
// input costs a small fraction of uncached input on prefix-caching servers, so a high c_hi is cheap per turn,
// while each fold re-prefills what follows its change and may pay a summary call. A summary is
// skipped when what it would replace is under `min_freed` tokens; a skipped or failed one waits
// until the prompt grows `cooldown` more. `c_lo` is accepted for compatibility: nothing measures
// candidate folds against it any more. `limit` is the node's window (profile contextTokens less
// maxNewTokens, the binding's `context` less max_new), for the screen's warning.
// Waits (config harness.capped_wait_s and harness.event_wait_s; the node always passes both): a
// timer, a process or a file is waited on for at most `capped_wait_s`; the wait tool's explicit
// `until_message` waits for a message alone, for at most `event_wait_s` (null: until one arrives).
export function SessionAgent({ id, task, fleet_intro = "", vm_intro = "", c_hi = 64000, c_lo = 24000, min_freed = 16000, keep_recent = 3, cooldown = 4000, limit = null,
                               home_vm = "assigned", messaging = true, summary = {}, images = false, channel_hub = "multiplet-channels", outbox = false,
                               start_idle = false, capped_wait_s, event_wait_s,
                               channels = {enabled: true, join: ["full_fleet"], allow: CHANNEL_OPS} }) {
  const [identity, setIdentity] = useState(id, "identity");
  const [hasVm, setHasVm] = useState(home_vm != null, "hasVm");
  const [notes, setNotes] = useState("(empty)", "notes");
  const [todo, setTodo] = useState("(empty)", "todo");
  const [fold, setFold] = useState({epoch: 0, boundary: 0, level: 0, summary_upto: 0, summaries: [], notes: "", todo: "", last_attempt: 0}, "fold");
  const log = useLog();
  useEvent("channel_msg", (p) => {
    if (p.from != channel_hub) return;
    log.append({kind: "input", content: `[message in ${p.channel} from ${p.from_member}] ${p.text}`});
  });
  // The VM bound to this agent (role "exec"; the node binds at most one). "outbox" is the fleet outbox.
  const vm = harness.machines.includes("exec") ? harness.machine.get("exec") : null;
  const t = log.records;
  const f = fold;
  const b = branches(t);

  const {unread, streak, cut_off} = (memoScan(t, null, activity_step, null).state ?? NO_ACTIVITY);
  // A reply cut off by the token budget did not choose to skip acting: it ran out of room.
  const nudge = cut_off ? "Your last reply hit the token limit before it finished, so no tool call was made. Think more briefly and act sooner, or split the work into smaller steps."
    : streak == 0 ? "" : streak < 3
    ? `Your last reply had no tool call. No human reads plain replies: act with tools, ${messaging ? "talk to agents with send_message, " : ""}or call wait if there is nothing useful to do.`
    : `${streak} replies in a row without a tool call. If you are blocked or done, call wait(seconds) so you are woken when a message arrives.`;
  const todo_open = todo.split("\n").filter(l => l.trim() && !l.trim().startsWith("[x]")).length;
  const intro = `You are ${identity}. This id is permanent${messaging ? "; other agents use it to message you" : ""}.\n` + fleet_intro +
    (hasVm ? "- `shell` runs commands in your home VM. " + vm_intro
      : `- You have no home VM or shell capability. ${messaging ? "Collaborate through messages and maintain" : "Maintain"} your notes.\n`) +
    (messaging ? "- `send_message(to, text)` delivers a direct message; replies arrive in your context marked [message from agent-XXXX].\n" +
      (channels.enabled ? channelIntro(channels.join, channels.allow || CHANNEL_OPS) : "") +
      "- How the agents organize is up to you.\n" : "") +
    (outbox ? "- `publish` puts a result in the fleet outbox, which is what the people driving this fleet read. Publish each finding as you make it.\n" : "") +
    (start_idle ? "- You started in warm standby (`start: idle`) and woke on an incoming message. Between tasks, call `wait(until_message: true)` to return to standby with zero model calls.\n" : "") +
    `\nTask: ${task}`;

  const act = {
    // The full output is the record; layout shows its head and tail (session.tss), read_event the rest.
    shell: async ({ command }) => {
      const r = await machineTools(vm).shell({command, timeout_s: 60});
      let out = r.result;
      if (r.timed_out) out += "\n[timed out; run long jobs in the background, e.g. nohup cmd > log 2>&1 &]";
      const full_tokens = countTokens(out);
      // The last lines, read from the end: splitting a whole large output would copy it into lines.
      const err_tail = r.exit != 0 ? out.slice(-4000).split("\n").slice(-5).join("\n") : "";
      return {result: out, full_tokens, exit: r.exit, timed_out: r.timed_out, seconds: r.seconds, err_tail};
    },
    // A record by its id (its full text, released or not); a "b..." key is an output stored by
    // an earlier version of this app (a record with `blob`). At most READ_MAX characters a read,
    // with full_tokens so a fold masks it like a shell output: an unbounded read would put a whole
    // 16 MiB output in every later prompt.
    read: async ({ id, offset = 0, limit = 4000 }) => {
      let text = null;
      if (id.startsWith("b")) {
        const r = await harness.store.get({key: id});
        if (!r.missing) text = r.text;
      } else {
        const r = await log.get(id);
        if (r) text = recordText(r);
      }
      if (text == null) return `no event ${id}`;
      const want = Math.trunc(Number(limit)) || 4000;
      const n = Math.min(Math.max(want, 1), READ_MAX);
      const from = Math.max(Math.trunc(Number(offset)) || 0, 0);
      const end = Math.min(from + n, text.length);
      const start = Math.min(from, end);
      const result = `event ${id}, chars ${start}..${end} of ${text.length}${want > READ_MAX ? ` (at most ${READ_MAX} characters per read)` : ""}:\n${text.slice(start, end)}`;
      return {result, full_tokens: countTokens(result), exit: 0};
    },
    search: async ({ query }) => {
      const q = query.toLowerCase();
      const hits = [];
      for (let lo = 0; lo < t.length; lo += 500) {
        const hi = Math.min(lo + 500, t.length);
        const rs = t.slice(lo, hi).some(r => r.released) ? await log.read(lo, hi) : t.slice(lo, hi);
        for (const r of rs) {
          const text = recordText(r);
          const at = text.toLowerCase().indexOf(q);
          if (at >= 0) hits.push(`${r.id} [${r.kind}${r.name ? " " + r.name : ""}]: ...${text.slice(Math.max(0, at - 80), at + q.length + 80).replaceAll("\n", " ")}...`);
        }
      }
      const blobs = await harness.store.search({query, limit: 5});
      for (const h of blobs.hits.filter(h => !h.key.startsWith("log:"))) hits.push(`${h.key} [stored output]: ...${h.snippet.replaceAll("\n", " ")}...`);
      if (!hits.length) return `no matches for ${JSON.stringify(query)}`;
      return `${hits.length} matching events (showing up to 5, oldest first):\n${hits.slice(0, 5).join("\n")}`;
    },
    notes: ({ text }) => { setNotes(text); return `notes saved (${text.length} chars)`; },
    todo: ({ items }) => { setTodo(items); return `todo now:\n${items}`; },
    branch: ({ description }) => b.open
      ? "error: already in a branch"
      : {result: `Branch started: ${description}. Call branch_return with a summary when done.`, branch: "open", desc: description},
    ret: ({ summary }) => b.open
      ? {result: "Returned from branch.", branch: "return", summary}
      : "error: not in a branch",
    send: async ({ to, text }) => {
      if (text.length > MAX_TEXT) return `error: text is longer than ${MAX_TEXT} characters; put long results in a file in a writable volume and send its path`;
      const r = await harness.send(to, {text});
      return r.delivered ? `delivered to ${to}` : `error: no agent named ${to}`;
    },
    wait: async ({ seconds, until_message = false }) => {
      if (!until_message && !Number.isInteger(seconds)) return "error: give seconds, or until_message: true to wait only for a message";
      const s = until_message ? event_wait_s : Math.min(Math.max(seconds, 0), capped_wait_s);
      const r = await harness.wait({...(s == null ? {} : {ms: s * 1000}), events: ["message", "channel_msg"]});
      return r.woke == "timeout" ? `waited ${s}s; no messages` : "woken by a new message";
    },
    // One outbox entry through the node's executor (role "outbox"), which stamps the author.
    publish: async ({ kind = "result", text, data, files, reply_to }) => {
      const r = await harness.machine.get("outbox").call({kind, text, data, files, reply_to});
      if (r.error) return `error: ${r.error.message}${r.error.retry_after_s != null ? ` (retry in ${r.error.retry_after_s}s)` : ""}`;
      return r.duplicate ? `already published as entry ${r.seq}` : `published as entry ${r.seq}`;
    },
    // Messages arrive between turns, stamped by the runtime; the app shows them as input.
    // An operator message carries its request id: answers go to the outbox with reply_to. Only an
    // operator's message (no `from`; the harness sets it on every peer's) may rebind identity or VM.
    message: async ({ from, text, channel, message_id, delivery_kind, assigned_identity, assigned_vm, request_id }) => {
      if (from == null) {
        from = "operator";
        if (assigned_identity) setIdentity(assigned_identity);
        if (assigned_vm != null) setHasVm(assigned_vm != "unbound");
      }
      log.append({kind: "input", content: delivery_kind == "channel" ? `[message in ${channel} from ${from}; id ${message_id}] ${text}`
        : request_id && outbox ? `[message from ${from}; request ${request_id}: answer with publish(reply_to="${request_id}")] ${text}` : `[message from ${from}] ${text}`});
    },
  };

  // The fold policy, from layout facts (useEvent("layout"), after each prompt is laid out): while
  // a prompt passes the threshold (foldAt), one step per turn over the records before the recent
  // window (all but the last keep_recent model turns): mask long tool outputs, then drop reasoning
  // and old screens, then summarize them into the epoch block and release them. Each step shows in
  // the next prompt's layout; nothing measures candidate renders. When layout has begun dropping
  // turns from the history (urgent: a burst of messages, or a prompt near the history's cap), the
  // step summarizes at once. The summary replaces the earlier one, so one stays in the context.
  // `folding` (null, or {seen}) keeps a summary in flight from starting another while the agent
  // works on; `seen` is the last prompt laid out meanwhile, where a failed attempt's cooldown starts.
  // It is a ref (Affordance useRef): bookkeeping the page never shows, so its writes (a summary
  // starting or ending, each layout while one is in flight) do not make the page evaluate again.
  // Read in handlers only, where it is the current value, not the value of the last render.
  const [folding, setFolding] = useRef(null, "folding");
  // Fold changes so far: the loop's closure is its render's, and a fold (above all a summary that
  // released records) after that render makes its fold and log stale.
  const [foldGen, setFoldGen] = useRef(0, "fold_gen");
  const putFold = next => { setFold(next); setFoldGen(n => n + 1); };
  const latest = () => { const x = folding(); return x ? x.seen : 0; };
  const foldStep = async (prompt_tokens, urgent, {providerRefused = false} = {}) => {
    const boundary = Math.max(recentBoundary(t, keep_recent), fold.boundary);
    const next = {...fold, epoch: fold.epoch + 1, notes, todo, boundary};
    if (fold.level < 2 && !urgent) {
      putFold({...next, level: fold.level + 1, last: {before: prompt_tokens, summarized: false}});
      return;
    }
    // Urgent, or both levels taken: everything before the recent window at level 2, summarized.
    const reduced = {...next, level: 2, last: {before: prompt_tokens, summarized: false}};
    if (boundary <= fold.summary_upto) {
      if (fold.level < 2) putFold(reduced);
      return;
    }
    // A summary is paid for whether or not it frees much: wait for more history (cooldown). An
    // urgent step that does not summarize still reduces (level 2).
    const wait = () => {
      const at = Math.max(prompt_tokens, latest());
      putFold(fold.level < 2 ? {...reduced, last_attempt: at} : {...fold, last_attempt: at});
    };
    if (!urgent) {
      let covered = 0;
      for (const r of t.slice(fold.summary_upto, boundary)) covered += countTokens(recordText(r));
      if (covered < min_freed) return wait();
    }
    setFolding({seen: prompt_tokens});
    try {
      let text = "";
      let firstUnquotedTurn = boundary;
      let turnStart = fold.summary_upto;
      for (let i = fold.summary_upto; i < boundary; i++) {
        const r = t[i];
        if (r.kind == "model") turnStart = i;
        if (text.length > 24000) {
          firstUnquotedTurn = turnStart;
          text += "(later events in this range are shown above)\n";
          break;
        }
        text += `${r.kind}: ${recordText(r).slice(0, 300)}\n`;
      }
      // A refused summary render (a provider 4xx, e.g. an unsupported sampling parameter, or a
      // ContextError) skips this fold and is logged; it must not stop the agent. The summary
      // renders the agent's own context (its prefix is cached) plus the request; layout fits it to
      // the summary call's window as it fits the page.
      let s;
      try {
        // Affordance 3693032 returns an over-window refusal immediately by default.
        // The recovery request keeps the previous summary and the excerpts above. Only
        // turns those excerpts didn't cover also need to appear in the rendered history.
        const history = providerRefused
          ? selectLog(t.slice(0, boundary), {...fold, summary_upto: firstUnquotedTurn}, b)
          : selectLog(t, fold, b);
        s = await model(<SessionContext callable={false} intro={intro} log={history}>
          {screen}<box label="maintenance">{maintenance(fold.summary_upto, boundary, text, notes, todo)}</box>
        </SessionContext>, {...summary, tag: "summary", priority: true});
      } catch (e) {
        log.append({kind: "event", event: "summary_failed", error: String(e && e.message || e).slice(0, 500)});
        return wait();
      }
      // A reply without summary text (e.g. only a tool call) would replace the history with nothing.
      if (!(s.text || "").trim()) {
        log.append({kind: "event", event: "summary_failed", error: "the summary reply has no text"});
        return wait();
      }
      const old = fold.summaries;
      putFold({...reduced, summary_upto: boundary, last_attempt: 0,
               summaries: [{from: old.length ? old[0].from : fold.summary_upto, to: boundary, text: s.text}],
               last: {before: prompt_tokens, summarized: true}});
      // What the summary now covers leaves the prompt for good: release it.
      await log.release(boundary, RELEASE_KEEP);
    } finally {
      setFolding(null);
    }
  };
  useEvent("layout", async ({ prompt_tokens, window, boxes }) => {
    if (folding()) { setFolding(x => x && {seen: Math.max(x.seen, prompt_tokens)}); return; }
    if (prompt_tokens <= foldAt(c_hi, window) || prompt_tokens < fold.last_attempt + cooldown) return;
    const dropped = (boxes || []).some(x => x.label == "history" && x.dropped_items > 0);
    await foldStep(prompt_tokens, dropped || (window != null && prompt_tokens > 0.8 * window));
  });

  const screen = <Screen handle={identity} todo_open={todo_open} unread={unread} in_branch={b.open != null} warn={harness.prompt_tokens > 0.85 * foldAt(c_hi, limit)}
                         nudge={nudge} act={act} has_vm={hasVm} vm={vm} images={images} messaging={messaging} channels={channels} hub={channel_hub} outbox={outbox} cap={capped_wait_s}/>;

  // Channels assigned at start (channels.join) are already in the hub's book (its props), so
  // the agent asks nothing before its first turn.
  // A provider's over-window refusal: one urgent fold step, from this render's state only if no
  // fold ran since. Else (a summary in flight, or one done meanwhile) it waits for the summary and the
  // page is asked again with the new state: forced steps that were no-ops while a summary ran used up
  // the agent's three tries, and one from a stale closure read released records.
  const forcedFold = async gen => {
    if (!folding() && foldGen() == gen) { await foldStep(harness.prompt_tokens, true, {providerRefused: true}); return false; }
    while (folding()) await harness.wait({ms: 1000, events: []});
    return true;
  };
  useSessionLoop(log, {fold: forcedFold, foldGen, start_idle, hasInput: () => log.records.some(r => r.kind == "input")});
  return <SessionContext intro={intro} log={selectLog(t, f, b)}>{screen}</SessionContext>;
}

export default function Main(props) {
  return SessionAgent(props);
}
