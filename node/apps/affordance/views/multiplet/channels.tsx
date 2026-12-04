// Fleet channels implemented with stock Affordance messaging and a model-free app.
// Direct sends stay ordinary peer-to-peer.
//
// The node assigns the Hub id and the membership at start (props.members), so agents start in
// their channels without asking. Ops arrive as event channel_op. Each ask names its own reply
// event (reply_event) so a concurrent ask cannot consume it. A send fans out as channel_msg. The
// runtime overwrites payload.from with the sender, so the member id is from_member.
//
// Every op costs what its channel costs, never the fleet: it replaces only the touched
// channel's member list, and a reply carries counts, never member lists (except a list of one
// channel); only ``list`` looks at every channel. Keeping replies small avoids quadratic
// copy overhead when many startup operations are outstanding before acknowledgement.

const FULL_FLEET = "full_fleet";
// The longest message text, matching the outbox limit: one post is copied into every member's prompt.
export const MAX_TEXT = 4000;

function validName(name) {
  if (typeof name != "string" || name.length < 1 || name.length > 128) return false;
  for (let i = 0; i < name.length; i++) {
    const c = name.charCodeAt(i);
    const ok = (c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122)
      || name[i] == " " || name[i] == "_" || name[i] == "-" || name[i] == ".";
    if (!ok) return false;
  }
  return true;
}

// Member lists are kept sorted: where `id` is or would go, by binary search.
function place(list, id) {
  let lo = 0;
  let hi = list.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (list[mid] < id) lo = mid + 1; else hi = mid;
  }
  return lo;
}

function has(list, id) {
  if (!list) return false;
  const at = place(list, id);
  return at < list.length && list[at] == id;
}

// The channels `who` belongs to, with member counts.
function summary(channels, who) {
  const out = [];
  for (const name in channels) { if (has(channels[name], who)) out.push({channel: name, members: channels[name].length}); }
  return out;
}

function replyEventName(name) {
  if (typeof name != "string" || name.length < 1 || name.length > 160) return "channel_reply";
  if (name.indexOf("cr.") != 0) return "channel_reply";
  for (let i = 0; i < name.length; i++) {
    const c = name.charCodeAt(i);
    const ok = (c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122)
      || name[i] == "." || name[i] == "_" || name[i] == "-";
    if (!ok) return "channel_reply";
  }
  return name;
}

function replyOf(src) {
  const out = {request: src.request, op: src.op, ok: src.ok, error: src.error, channel: src.channel};
  for (const key of ["channels", "members", "ids", "recipients"]) { if (src[key] !== undefined) out[key] = src[key]; }
  return out;
}

// Ask the hub. One wait on this request's event, so another ask's reply cannot be dropped.
export async function channelAsk(hub, op, fields) {
  if (hub == null) throw new Error("channels require a model-free channel hub");
  const request = String(harness.now()) + "." + String(harness.random());
  const replyEvent = "cr." + request;
  const payload = {op, request, reply_event: replyEvent};
  if (fields) { for (const key in fields) payload[key] = fields[key]; }
  const sent = await harness.send(hub, payload, {event: "channel_op"});
  if (!sent.delivered) return {ok: false, error: "hub did not accept the operation", op, request};
  const woke = await harness.wait({ms: 10000, events: [replyEvent]});
  if (woke.woke == "event" && woke.payload && woke.payload.from == hub && woke.payload.request == request) return replyOf(woke.payload);
  return {ok: false, error: "no channel reply", op, request};
}

// Ordinary peer-to-peer. Not a channel send.
export async function sendDirect(to, text) {
  return await harness.send(to, {text}, {event: "message"});
}

// The book at start: the assigned membership, each list sorted once.
function initialBook(fullFleetChannel, members) {
  const channels = {};
  if (members) { for (const name in members) channels[name] = members[name].slice().sort(); }
  if (fullFleetChannel && !channels[FULL_FLEET]) channels[FULL_FLEET] = [];
  return {channels};
}

// Model-free registry. Mount or launch it as its own instance; do not give it a loop.
// From spec.apps.session.config.channels: ``fullFleetChannel`` false starts the book without full_fleet;
// ``members`` is the membership at start (every agent's assigned channels, full_fleet included);
// ``allow`` the operations agents may use beyond posting in their own channels. Joining a
// channel one already belongs to always succeeds. A reply counts members; ``list`` names the
// asker's channels with their counts, and only ``list`` of one channel gives member ids.
export function Hub({ fullFleetChannel = true, members = null, allow = null }) {
  const [book, setBook] = useState(() => initialBook(fullFleetChannel, members), "book");
  useEvent("channel_op", (p) => {
    const from = p.from;
    const op = p.op;
    const channel = p.channel;
    const channels = book.channels;
    const list = channels[channel];
    const member = has(list, from);
    let error = "";
    let next = null;
    const reply = {request: p.request, op, channel: channel || ""};
    const named = op == "create" || op == "join" || op == "leave" || op == "send" || (op == "list" && channel != null);
    const already = (op == "create" || op == "join") && member;
    if (named && !validName(channel)) error = "bad channel name";
    else if (allow && op != "send" && !already && !allow.includes(op)) error = op + " is not allowed in this fleet";
    // Creating a channel that exists joins it: not where the fleet withholds join.
    else if (allow && op == "create" && list && !member && !allow.includes("join")) error = "join is not allowed in this fleet";
    else if (op == "create" || op == "join") {
      if (!list && op == "join") error = "no such channel";
      else if (!member) {
        const old = list || [];
        const at = place(old, from);
        next = [...old.slice(0, at), from, ...old.slice(at)];
      }
    } else if (op == "leave") {
      if (member) {
        const at = place(list, from);
        next = [...list.slice(0, at), ...list.slice(at + 1)];
      }
    } else if (op == "send") {
      if (!list) error = "no such channel";
      else if (!member) error = "not a member";
      else if (typeof p.text != "string") error = "text must be a string";
      else if (p.text.length > MAX_TEXT) error = `text is longer than ${MAX_TEXT} characters`;
    } else if (op == "list") {
      if (channel != null && !list) error = "no such channel";
    } else error = "unknown op";
    // Only the touched channel's list is new; the others are shared with the old book.
    const updated = next ? {...channels, [channel]: next} : channels;
    if (next) setBook({channels: updated});
    reply.ok = !error;
    reply.error = error;
    if (!error && op == "send") {
      // Fan out at once and reply without waiting for the members: a member journals its copy
      // when its worker gets to it, which under load took longer than the asker's 10 s wait
      // (every send then reported "no channel reply"), and a handler waiting on hundreds of
      // deliveries per post kept that much more outstanding work on every later input.
      // One multicast send per post, not one send per member: every send is an outstanding task
      // and its acknowledgement a durable hub input (render, journal fsync, and a flush that
      // copies every outstanding task). A multicast send has one task and one result however
      // many members it reaches.
      const recipients = list.filter(id => id != from);
      if (recipients.length) harness.send(recipients, {channel, text: p.text, from_member: from, request: p.request}, {event: "channel_msg"});
      reply.recipients = recipients.length;
    } else if (!error && op == "list" && channel != null) {
      reply.members = list.length;
      reply.ids = list;
    } else if (!error && op == "list") {
      reply.channels = summary(channels, from);
    } else if (!error) {
      reply.members = updated[channel] ? updated[channel].length : 0;
    }
    // Not awaited: the handler ends here, so no suspended frame per reply waits on its ack.
    harness.send(from, reply, {event: replyEventName(p.reply_event)});
  });
  return <box label="channels">{"channel hub\n"}</box>;
}
