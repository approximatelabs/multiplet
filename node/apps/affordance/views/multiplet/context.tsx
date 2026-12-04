// What a session agent's model sees of its log, and how it folds. Most stable first: system and
// tools, the intro, the epoch block (summaries, notes and todo at the fold, finished branches;
// changes only at folds), the folded region (records before fold.boundary at a reduced level), the
// recent window (full model records, including their token ids), the screen. Level 1 masks long tool outputs to a
// pointer (errors keep their tail); level 2 also drops reasoning (with a hosted reply's opaque
// provider_state, which must not travel beside a rewritten record) and old screens. Records a
// summary covers (before fold.summary_upto) are left out and released from the log. What still
// passes the window is layout's (session.tss): the history drops whole turns from its start.
import { imageStub } from "./tools/view_image.tsx";

// The raw records a summary covers are quoted, so it describes exactly that range even where
// the context shows it reduced. It replaces the earlier summaries; the length bound keeps the
// fold's floor low.
export function maintenance(from, to, text, notes, todo) {
  return `[Context maintenance, not a task step] Older events ${from}..${to} are about to be removed from your context. ` +
    "Write the summary you will rely on afterwards: the task, what was done and found (exact names, numbers, paths, error codes), " +
    "what failed, and what is still open. It replaces any earlier summary in your context, so keep what still matters from those too. " +
    "Stay under about 1,000 words. Do not call tools; reply with the summary only.\n\n" +
    `Your notes: ${notes}\nYour todo: ${todo}\n\nEvents ${from}..${to}:\n${text}`;
}

// Scans (memoScan) over the log: each render computes only what is new.
// Branches: an action marked branch=open, closed by one marked branch=return. What a finished
// branch hides starts after the opening turn's actions (`end`: the results of calls made beside
// `branch`, whose model record stays) and ends with the returning turn's (`last`: beside
// `branch_return`, whose model record is hidden); hiding only (open, ret] left a call without its
// result in the opening turn and a result without its call after the return, which a hosted
// provider refuses.
const NO_BRANCHES = {done: [], open: null, closing: false};
function branch_step(b, r, i) {
  b = b ?? NO_BRANCHES;
  if (r.kind == "action" && r.branch == "return" && b.open) {
    const br = {open: b.open.open, end: b.open.end, ret: i, last: i, desc: b.open.desc, summary: r.summary};
    return [{done: [...b.done, br], open: null, closing: true}, null];
  }
  if (r.kind == "action" && r.branch == "open" && !b.open) return [{...b, open: {open: i, end: i, desc: r.desc, sealed: false}, closing: false}, null];
  if (r.kind == "model") {
    if (b.open && !b.open.sealed) return [{...b, open: {...b.open, sealed: true}}, null];
    if (b.closing) return [{...b, closing: false}, null];
  }
  if (r.kind == "action" && b.open && !b.open.sealed) return [{...b, open: {...b.open, end: i}}, null];
  if (r.kind == "action" && b.closing) {
    const done = [...b.done.slice(0, -1), {...b.done[b.done.length - 1], last: i}];
    return [{...b, done}, null];
  }
  return [b, null];
}

export function branches(t) {
  return memoScan(t, null, branch_step, null).state ?? NO_BRANCHES;
}

function placeholder(r) {
  let s = `[output elided: ${r.full_tokens} tokens from ${r.name}, exit ${r.exit}. read_event("${r.blob || r.id}") to view]`;
  if (r.exit != 0 && r.err_tail) s += `\nlast lines:\n${r.err_tail}`;
  return s;
}

function epochBlock(fold, done) {
  let s = `[Context folded. Older turns are shortened; use search_history or read_event to recall exact text.]\n`;
  for (const sm of fold.summaries) s += `\n## Summary of events ${sm.from}..${sm.to}\n${sm.text}\n`;
  if (done.length) {
    s += "\n## Finished branches\n";
    for (const b of done) s += `- ${b.desc}: ${b.summary.slice(0, 160)}\n`;
  }
  return s + `\n## Your notes (at fold)\n${fold.notes}\n\n## Your todo (at fold)\n${fold.todo}`;
}

// Record `i` as the model sees it at fold level `lvl`. A finished branch collapses to its
// summary. An image goes only to the turn right after it (`keep_image`): SGLang's prefix cache
// stops at the first image, so one left in the context would be prefilled again every turn.
function selectOne(r, i, lvl, summary_upto, done, keep_image = false) {
  if (i < summary_upto) return [];
  // Inputs (messages, operator requests) that arrived during the branch stay: hiding them lost them.
  const hidden = done.find(br => i > br.end && i <= br.last);
  if (hidden) return i == hidden.ret ? [{kind: "input", content: `[branch finished: ${hidden.desc}]\n${hidden.summary}`}]
    : r.kind == "input" ? [r] : [];
  if (r.kind == "screen") return lvl < 2 ? [r] : [];
  if (r.kind == "model") return [lvl >= 2 ? {...r, reasoning: "", provider_state: null, ids: null} : r];
  if (r.kind == "action" && r.image && Array.isArray(r.result) && !keep_image) return [{...r, result: imageStub(r), ids: null}];
  if (r.kind == "action") return [lvl >= 1 && (r.full_tokens || 0) > 64 ? {...r, result: placeholder(r), ids: null} : r];
  return [r];
}

// The records the model sees. The binding's template decides how to render past replies.
// With keep_replies it reuses their token ids. The records after the last model turn are selected again
// with their images kept; the scans stub every image, so they stay incremental.
export function selectLog(t, fold, b) {
  const {summary_upto, boundary, level} = fold;
  const head = memoScan(t.slice(0, boundary), null, (s, r, i) => [null, selectOne(r, i, level, summary_upto, b.done)], [summary_upto, level, b.done]);
  const tail = memoScan(t.slice(boundary), null, (s, r, j) => [null, selectOne(r, boundary + j, 0, summary_upto, b.done)], [summary_upto, boundary, b.done]);
  let last = t.length;
  while (last > boundary && t[last - 1].kind != "model") last -= 1;
  const outs = last == t.length ? tail.outs
    : [...tail.outs.slice(0, last - boundary), ...t.slice(last).map((r, j) => selectOne(r, last + j, 0, summary_upto, b.done, true))];
  return [...(fold.epoch > 0 ? [{kind: "input", content: epochBlock(fold, b.done)}] : []), ...head.outs.flat(), ...outs.flat()];
}

// Index of the model record `k` model turns back (the start of the verbatim window).
export function recentBoundary(t, k) {
  const models = [];
  for (const [i, r] of t.entries()) { if (r.kind == "model") models.push(i); }
  return models.length <= k ? 0 : models[models.length - k];
}
