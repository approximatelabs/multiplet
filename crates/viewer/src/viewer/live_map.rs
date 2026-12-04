//! LiveMap: the fleet map of a run in progress, in memory: fed like MapBuilder
//! (one decoded call at a time), read like FleetMap, and written by the same pieces.
use crate::viewer::mapbuilder::{self as fm, MapBuilder, Message, EventKind, BINS, BLOCK, CELL, CHUNK, LEVELS};
use crate::viewer::fleetmap::MapMeta;
use multiplet_kernel::{Error, Result};
use crate::json::Json;
use indexmap::IndexMap;
use multiplet_kernel::clock::wall_time as now_s;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

pub const HORIZON: f64 = 900.0;
pub const RECENT_WORDS: f64 = 600.0;
pub const WRITE_GAP: f64 = 60.0;


/// One texture level: busy, count, encoded cells, waiting, and tool shares (packed 32-bit floats).
#[derive(Default, Clone)]
pub struct Texture {
    pub busy: Vec<f32>,
    pub count: Vec<u8>,
    pub enc: Vec<u8>,
    pub wait: Vec<f32>,
    pub tool: Vec<f32>,
}

/// A live run as its map shows it: ``current.json``'s name (else the folder's), created time and phase.
#[derive(serde::Serialize, Default, Clone)]
pub struct RunRecord { pub id: String, pub name: String, pub created: Json, pub phase: Option<String>, pub live: bool,
    pub first_call: Option<f64>, pub last_call: Option<f64>, pub t0: f64, pub duration: f64 }

/// The live state of a fleet map.
pub struct LiveState {
    pub t0: f64,
    pub run: RunRecord,
    pub frozen: Option<f64>,
    pub h: f64,
    pub max_call: f64,
    pub latencies: VecDeque<f64>,
    pub tile_cache: IndexMap<(usize, usize, bool), Vec<u8>>,
    pub dirty_tiles: BTreeSet<(usize, usize)>,
    pub dirty_from: Option<f64>,
    pub reset: bool,
    pub tex: IndexMap<usize, Texture>,
    pub tele: IndexMap<&'static str, Vec<f64>>,
    pub writes: i128,
    pub results: HashMap<String, BTreeSet<String>>,
    /// path -> [size, mtime, last marker]
    pub volume_files: BTreeMap<String, (f64, f64, Option<f64>)>,
    pub volume_version: u64,
    volumes_tree: (u64, Option<fm::Volumes>),
    talk: (Option<usize>, f64, Option<Vec<usize>>),
    pub message_t: Vec<f64>,
    pub mids: Vec<usize>,
    pub cells: IndexMap<(usize, String), i128>,
    pub direct: HashMap<(usize, usize), Vec<(usize, f64, usize, usize)>>,
    pub line_t: Vec<f64>,
    pub line_a: Vec<u32>,
    pub line_b: Vec<u32>,
    pub words: HashMap<String, VecDeque<(f64, usize)>>,
    agents: usize,
}

impl LiveState {
    pub fn new(t0: f64, run: RunRecord) -> LiveState {
        LiveState { t0, run, frozen: None, h: HORIZON, max_call: 0.0, latencies: VecDeque::new(), tile_cache: IndexMap::new(),
            dirty_tiles: BTreeSet::new(), dirty_from: None, reset: false, tex: IndexMap::new(),
            tele: ["busy", "out", "msgs", "writes", "events"].iter().map(|k| (*k, vec![0.0; BINS])).collect(), writes: 0,
            results: HashMap::new(), volume_files: BTreeMap::new(), volume_version: 0, volumes_tree: (u64::MAX, None),
            talk: (None, 0.0, None), message_t: vec![], mids: vec![], cells: IndexMap::new(), direct: HashMap::new(),
            line_t: vec![], line_a: vec![], line_b: vec![], words: HashMap::new(), agents: 0 }
    }

    pub fn rel(&self, t: f64) -> f64 {
        fm::round_n(t - self.t0, 2)
    }
    pub fn now(&self) -> f64 {
        (self.frozen.unwrap_or_else(now_s) - self.t0).max(0.0)
    }
    pub fn chunks(&self) -> usize {
        1usize.max((self.now() / CHUNK).floor() as usize + 1)
    }
    fn chunk(&self, t: f64) -> usize {
        fm::chunk_of(t - self.t0)
    }
    fn bin(&self, r: f64, l: usize) -> usize {
        fm::bin(r, self.h, l)
    }

    /// ``add_agent``: one more row per texture level; the viewer reloads when the fleet grows.
    pub fn agent_added(&mut self, n: usize) {
        self.agents = n;
        for l in LEVELS {
            let t = self.tex.entry(l).or_default();
            t.busy.extend(std::iter::repeat_n(0.0, l));
            t.wait.extend(std::iter::repeat_n(0.0, l));
            t.tool.extend(std::iter::repeat_n(0.0, l));
            t.count.extend(std::iter::repeat_n(0, l));
            t.enc.extend(std::iter::repeat_n(0, CELL * l));
        }
        self.reset = n > 1;
    }

    fn ensure(&mut self, r: f64) {
        let r = r.min(self.now() + 60.0);
        while r > self.h {
            self.double();
        }
    }

    /// ``_double``: the run passed the horizon: twice the span, half as many bins in use.
    fn double(&mut self) {
        let n = self.agents;
        for (l, t) in self.tex.iter_mut() {
            let (l, half) = (*l, *l / 2);
            let mut new = Texture { busy: vec![0.0; n * l], count: vec![0; n * l], enc: vec![0; CELL * n * l], wait: vec![0.0; n * l], tool: vec![0.0; n * l] };
            for a in 0..n {
                let o = a * l;
                for b in 0..half {
                    let dest = o + b;
                    let left = o + 2 * b;
                    let right = left + 1;
                    new.busy[dest] = (t.busy[left] + t.busy[right]) / 2.0;
                    new.wait[dest] = (t.wait[left] + t.wait[right]) / 2.0;
                    new.tool[dest] = (t.tool[left] + t.tool[right]) / 2.0;
                    new.count[dest] = t.count[left].saturating_add(t.count[right]);
                    new.enc[CELL * dest] = fm::cell(new.busy[dest] as f64, new.count[dest] as usize);
                    new.enc[CELL * dest + 1] = t.enc[CELL * left + 1] | t.enc[CELL * right + 1];
                    new.enc[CELL * dest + 2] = fm::states(new.wait[dest] as f64, new.tool[dest] as f64);
                }
            }
            *t = new;
        }
        for (k, v) in self.tele.iter_mut() {
            let divisor = if *k == "busy" { 2.0 } else { 1.0 };
            for i in 0..BINS / 2 { v[i] = (v[2 * i] + v[2 * i + 1]) / divisor; }
            v[BINS / 2..].fill(0.0);
        }
        self.h *= 2.0;
        self.reset = true;
    }

    fn encode(&mut self, l: usize, i: usize) {
        let t = self.tex.get_mut(&l).unwrap();
        t.enc[CELL * i] = fm::cell(t.busy[i] as f64, t.count[i] as usize);
        t.enc[CELL * i + 2] = fm::states(t.wait[i] as f64, t.tool[i] as f64);
    }

    /// A span added to texture shares (0 model, 3 waiting, 4 tools).
    fn cover(&mut self, index: usize, s: f64, e: f64, shares: &[usize]) {
        for l in LEVELS {
            let width = self.h / l as f64;
            for b in fm::bin(s, self.h, l)..=fm::bin(e, self.h, l) {
                let lo = s.max(b as f64 * width);
                let hi = e.min((b + 1) as f64 * width);
                if hi <= lo { continue; }
                let f = ((hi - lo) / width) as f32;
                let i = index * l + b;
                let t = self.tex.get_mut(&l).unwrap();
                for k in shares {
                    match k { 0 => t.busy[i] += f, 3 => t.wait[i] += f, 4 => t.tool[i] += f, _ => {} }
                }
                self.encode(l, i);
            }
        }
    }

    pub(crate) fn dirty(&mut self, b: usize, c: usize, r: f64) {
        self.dirty_tiles.insert((b, c));
        self.tile_cache.shift_remove(&(b, c, false));
        self.tile_cache.shift_remove(&(b, c, true));
        if self.dirty_from.is_none_or(|d| r < d) {
            self.dirty_from = Some(r.max(0.0));
        }
    }

    /// Record a completed call's duration, output, and queue wait in the live map tiles.
    pub fn call_added(&mut self, index: usize, at: f64, seconds: f64, out: f64, queue: f64) {
        let (s, e) = (at - self.t0, at - self.t0 + seconds);
        self.ensure(e);
        self.cover(index, s, e, &[0]);
        if queue > 0.0 {
            self.cover(index, s, s + queue, &[3]);
        }
        let h = self.h;
        let width = h / BINS as f64;
        for b in fm::bin(s, h, BINS)..=fm::bin(e, h, BINS) {
            let lo = s.max(b as f64 * width);
            let hi = e.min((b + 1) as f64 * width);
            if hi > lo { self.tele["busy"][b] += (hi - lo) / width; }
        }
        let ob = self.bin(s, BINS);
        self.tele["out"][ob] += out;
        self.max_call = self.max_call.max(seconds);
        if seconds > 0.0 {
            self.latencies.push_back(seconds);
            while self.latencies.len() > 20000 { self.latencies.pop_front(); }
        }
        let c = self.chunk(at);
        self.dirty(index / BLOCK, c, s);
    }

    /// Record an agent event at timestamp `t` in the live map tiles.
    pub fn event_added(&mut self, index: usize, t: f64, kind: EventKind, seconds: Option<f64>) {
        let r = t - self.t0;
        self.ensure(r);
        for l in LEVELS {
            let i = index * l + self.bin(r, l);
            let tex = self.tex.get_mut(&l).unwrap();
            if kind != EventKind::Think {
                tex.count[i] = tex.count[i].saturating_add(1);
            }
            tex.enc[CELL * i + 1] |= kind.bit();
            self.encode(l, i);
        }
        if let Some(s) = seconds.filter(|s| *s > 0.0) {
            if kind != EventKind::Wait {
                self.ensure(r + s);
                self.cover(index, r, r + s, &[4]);
            }
        }
        let eb = self.bin(r, BINS);
        self.tele["events"][eb] += 1.0;
        let c = self.chunk(t);
        self.dirty(index / BLOCK, c, r);
    }

    /// Kept in time order, its id, cells, lines and tiles.
    pub fn message(&mut self, msgs: &mut Vec<Message>, m: Message, receiver: Option<usize>) {
        let (t, sender) = (m.0, m.1);
        let mid = msgs.len();
        let k = self.message_t.partition_point(|x| *x <= t);
        self.message_t.insert(k, t);
        self.mids.insert(k, mid);
        let to = m.2.clone();
        msgs.insert(k, m);
        let r = t - self.t0;
        self.ensure(r);
        let mb = self.bin(r, BINS);
        self.tele["msgs"][mb] += 1.0;
        *self.cells.entry((sender, to)).or_insert(0) += 1;
        if let Some(ri) = receiver {
            let c = self.chunk(t);
            let line = (mid, self.rel(t), sender, ri);
            self.line_t.push(line.1);
            self.line_a.push(sender as u32);
            self.line_b.push(ri as u32);
            self.direct.entry((sender / BLOCK, c)).or_default().push(line);
            self.dirty(sender / BLOCK, c, r);
            if ri / BLOCK != sender / BLOCK {
                self.direct.entry((ri / BLOCK, c)).or_default().push(line);
                self.dirty(ri / BLOCK, c, r);
            }
        }
    }

    /// ``_writer``'s live part: shell words of the last RECENT_WORDS seconds.
    pub fn remember_words(&mut self, at: f64, index: usize, command: &str) {
        if at >= now_s() - RECENT_WORDS && !command.is_empty() {
            static WORDS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"[\s'"=;|&<>()`,:/]+"#).unwrap());
            let words: BTreeSet<&str> = WORDS.split(command).filter(|w| !w.is_empty()).collect();
            for w in words {
                self.words.entry(w.to_string()).or_default().push_back((at, index));
            }
        }
    }

    /// Dirty tiles, the earliest time touched, whether to reload.
    pub fn take_changes(&mut self) -> (BTreeSet<(usize, usize)>, Option<f64>, bool) {
        let out = (std::mem::take(&mut self.dirty_tiles), self.dirty_from.take(), self.reset);
        self.reset = false;
        out
    }
}

impl MapBuilder {
    /// Create a live map builder initialized with `agents`, start time `t0`, run metadata, and written files.
    pub fn live(agents: &[fm::Member], t0: f64, run: RunRecord, written: Vec<(String, f64, f64)>) -> MapBuilder {
        let mut b = MapBuilder::new(&[], written);
        b.live = Some(LiveState::new(t0, run));
        for a in agents {
            b.add_agent(a);
        }
        b
    }
    fn state(&self) -> &LiveState {
        self.live.as_ref().expect("a live map")
    }

    /// A call's admission wait told after it was mapped.
    pub fn admitted(&mut self, aid: &str, seq: i128, at: f64, admission: f64) {
        if admission < 0.005 { return; }
        let Some(p) = self.by.get_mut(aid) else { return };
        let k = p.ct.partition_point(|x| *x < at - 1e-6);
        let lo = k.saturating_sub(2);
        let hi = (k + 3).min(p.ct.len());
        for i in lo..hi {
            if p.cs[i] == seq {
                let start = (at - admission).max(if i > 0 { p.ct[i - 1] } else { at - admission });
                let gained = p.ct[i] - start;
                if gained <= 0.0 { return; }
                p.ct[i] = start;
                p.cd[i] += gained;
                p.cq[i] = p.cq[i].max(0.0) + gained;
                p.model_seconds += gained;
                let (index, cd) = (p.index, p.cd[i]);
                let live = self.live.as_mut().unwrap();
                live.max_call = live.max_call.max(cd);
                let s = start - live.t0;
                live.cover(index, s, s + gained, &[0, 3]);
                let (c1, c2) = (live.chunk(start), live.chunk(at));
                live.dirty(index / BLOCK, c1, s);
                live.dirty(index / BLOCK, c2, s);
                return;
            }
        }
    }

    /// A volume file appeared or changed.
    pub fn write(&mut self, path: &str, size: f64, mtime: f64, initial_writer: Option<i64>) {
        let aid = fm::result_owner(path);
        let result = aid.is_some();
        let live = self.live.as_mut().unwrap();
        live.volume_version += 1;
        let known = live.volume_files.entry(path.to_string()).or_insert_with(|| (size, mtime, None));
        if result && known.2.is_none() && known.0 == size && known.1 == mtime {
            live.results.entry(aid.clone().unwrap()).or_default().insert(path.splitn(6, '/').take(5).collect::<Vec<_>>().join("/"));
        }
        known.0 = size;
        known.1 = mtime;
        if known.2.is_some_and(|m| mtime - m < WRITE_GAP) { return; }
        known.2 = Some(mtime);
        let r = mtime - live.t0;
        live.ensure(r);
        live.writes += 1;
        if r >= 0.0 {
            let wb = live.bin(r, BINS);
            live.tele["writes"][wb] += 1.0;
        }
        let owner = if result {
            aid.clone().filter(|a| self.by.contains_key(a))
        } else if let Some(w) = initial_writer {
            usize::try_from(w).ok().and_then(|w| self.by.get_index(w)).map(|(id, _)| id.clone())
        } else {
            let name = path.rsplit('/').next().unwrap_or("");
            let mut best: Option<(f64, usize)> = None;
            for (at, index) in self.live.as_ref().unwrap().words.get(name).cloned().unwrap_or_default() {
                if at - 5.0 <= mtime && mtime <= at + 120.0 && best.is_none_or(|b| at > b.0) {
                    best = Some((at, index));
                }
            }
            best.and_then(|(_, i)| self.by.get_index(i)).map(|(id, _)| id.clone())
        };
        if let Some(o) = owner {
            let label = format!("{}{path}", if result { "▸ " } else { "✎ " });
            self.event_on(&o, mtime, if result { EventKind::Result } else { EventKind::Write }, label, -1, None);
        }
    }

    pub fn forget_words(&mut self, now: f64) {
        let live = self.live.as_mut().unwrap();
        live.words.retain(|_, q| {
            while q.front().is_some_and(|x| x.0 < now - RECENT_WORDS) { q.pop_front(); }
            !q.is_empty()
        });
    }

    /// ``meta``: the map's cuts as they stand, and its horizon.
    pub(super) fn live_meta(&self) -> MapMeta {
        let live = self.state();
        let chunks = live.chunks();
        let mut offsets = vec![0usize];
        for c in 1..chunks {
            let t = live.t0 + c as f64 * CHUNK;
            offsets.push(live.message_t.partition_point(|x| *x < t));
        }
        offsets.push(self.msgs.len());
        MapMeta::new(self.by.len(), chunks, live.max_call, offsets, Some(live.h))
    }

    pub(super) fn live_texture(&self, level: i128) -> Result<&[u8]> {
        usize::try_from(level).ok().and_then(|l| self.state().tex.get(&l)).map(|t| t.enc.as_slice())
            .ok_or_else(|| Error::not_found(format!("'no texture level {level}'")))
    }

    /// Cut from the agents' columns as they stand (cached).
    pub fn live_tile_bytes(&mut self, b: usize, c: usize, labels: bool) -> Result<Vec<u8>> {
        if let Some(hit) = self.state().tile_cache.get(&(b, c, labels)).cloned() {
            let live = self.live.as_mut().unwrap();
            if let Some(i) = live.tile_cache.get_index_of(&(b, c, labels)) { live.tile_cache.move_index(i, live.tile_cache.len() - 1); }
            return Ok(hit);
        }
        let members = self.by.values().skip(b * BLOCK).take(BLOCK).map(|p| (p, p.labels.as_slice()));
        let live = self.state();
        let mut lines = live.direct.get(&(b, c)).cloned().unwrap_or_default();
        lines.sort_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal));
        let (lo, hi) = fm::tile_bounds(live.t0, c, live.chunks());
        let t0 = live.t0;
        let rel = move |t: f64| fm::round_n(t - t0, 2);
        let (mut body, words) = fm::tile(members, b, c, lo, hi, &rel, lines);
        if labels {
            body.labels = Some(words);
        }
        let data = serde_json::to_vec(&body).map_err(|e| Error::invalid(e.to_string()))?;
        let live = self.live.as_mut().unwrap();
        live.tile_cache.insert((b, c, labels), data.clone());
        while live.tile_cache.len() > 4096 { live.tile_cache.shift_remove_index(0); }
        Ok(data)
    }

    fn live_row<'a>(&self, id: &str, p: &'a fm::Agent) -> fm::AgentRow<'a> {
        let live = self.state();
        let t0 = live.t0;
        fm::agent_row(p, &move |t| fm::round_n(t - t0, 2), live.results.get(id).map(|r| r.len()).unwrap_or(0), 0, 0)
    }

    pub fn live_agent_bytes(&self, aid: &str) -> Result<Option<Vec<u8>>> {
        let Some(p) = self.by.get(aid) else { return Ok(None) };
        let live = self.state();
        let entries: Vec<(String, String, f64)> = live.volume_files.iter().filter(|(path, _)| fm::result_owner(path).as_deref() == Some(aid))
            .map(|(path, f)| (path.clone(), "file".to_string(), f.0)).collect();
        let results = fm::results_of(&entries).remove(aid).unwrap_or_default();
        let t0 = live.t0;
        Ok(Some(fm::agent_file(p, &move |t| fm::round_n(t - t0, 2), &self.live_row(aid, p), &results)?))
    }

    pub fn live_matrix_bytes(&self) -> Result<Vec<u8>> {
        let index: HashMap<String, usize> = self.by.keys().enumerate().map(|(i, id)| (id.clone(), i)).collect();
        fm::matrix(self.by.len(), &index, &self.channels, &self.state().cells)
    }

    pub(super) fn live_messages(&self, query: &super::fleetmap::MessageQuery) -> Result<super::fleetmap::MessagePage<(f64, &str, &str, &str, Option<i128>)>> {
        let offsets = self.live_meta().message_offsets;
        let live = self.state();
        query.page(&offsets, |c| {
            let range = offsets[c] as usize..offsets[c + 1] as usize;
            Ok(self.msgs[range].iter().map(|m| (live.rel(m.0), self.by.get_index(m.1).map_or("", |(id, _)| id.as_str()),
                m.2.as_str(), m.3.as_str(), m.4)).collect::<Vec<_>>())
        }, |m| query.matches(m.1, m.2, m.3))
    }

    pub fn live_lines_bytes(&self, since: usize) -> Vec<u8> {
        let live = self.state();
        crate::viewer::fleetmap::lines_bytes(&live.line_t, &live.line_a, &live.line_b, self.by.len(), since, None)
    }

    /// Recomputed when direct messages changed, at most every 10 s.
    pub fn live_talk_order(&mut self) -> Vec<usize> {
        let n = self.by.len();
        let direct: usize = self.state().direct.values().map(|v| v.len()).sum();
        let (count, when, order) = &self.state().talk;
        if let Some(order) = order.as_ref().filter(|o| o.len() == n && (Some(direct) == *count || now_s() - when <= 10.0)) {
            return order.clone();
        }
        let pairs = self.state().cells.iter().filter_map(|((sender, to), count)| Some((*sender, self.by.get(to)?.index, *count)));
        let order = fm::talk_order(n, pairs);
        self.live.as_mut().unwrap().talk = (Some(direct), now_s(), Some(order.clone()));
        order
    }

    /// The summary as it stands.
    pub fn write_live_summary<S: serde::Serializer, L: serde::Serialize + Default, M: serde::Serialize + Default>(
        &mut self, serializer: S, totals: &Json, live_doc: Option<&L>, metrics: Option<&M>)
        -> std::result::Result<S::Ok, S::Error> {
        let talk = self.live_talk_order();
        let live = self.state();
        let first = self.by.values().filter_map(|p| p.ct.first().copied()).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.min(x))));
        let last = self.by.values().filter_map(|p| p.ct.last().copied()).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
        let run = RunRecord { first_call: first, last_call: last, t0: live.t0, duration: fm::round_n(live.now(), 2), ..live.run.clone() };
        let version = live.volume_version;
        if live.volumes_tree.0 != version {
            let entries: Vec<(String, String, f64)> = live.volume_files.iter().map(|(p, f)| (p.clone(), "file".into(), f.0)).collect();
            let tree = fm::volumes_tree(&entries);
            self.live.as_mut().unwrap().volumes_tree = (version, tree);
        }
        let live = self.state();
        let rows: Vec<_> = self.by.iter().map(|(id, p)| self.live_row(id, p)).collect();
        let mut latencies: Vec<f64> = live.latencies.iter().copied().collect();
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let t0 = live.t0;
        let rel = move |t: f64| fm::round_n(t - t0, 2);
        self.summary_of(serializer, &run, run.duration, self.by.values().map(|p| p.et.len()).sum(), &rows, &self.msgs, &rel, &latencies,
            live.writes as usize, &live.tele, self.live_meta(), talk, vec![], live.volumes_tree.1.as_ref(), totals, &Json::Null, metrics.unwrap_or(&M::default()),
            Some((live.h, live_doc.unwrap_or(&L::default()))))
    }
}
