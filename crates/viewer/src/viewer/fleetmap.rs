//! Reading side of a fleet map: reads through `read(path) -> bytes`,
//! a version's ``.multiplet/derived/map/``; the message pages and the lines payload.
//! (MapBuilder, which makes a map from a run's calls, is the live viewer's.)
use multiplet_kernel::{Error, Result};
use crate::json::{self as codec, Json};
use super::mapbuilder::{round_n, EventKind, BLOCK, CELL, CHUNK, EVENT_KINDS, LEVELS};
use serde::{Deserialize, Serialize, Serializer};
use serde::ser::SerializeMap;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub const ROOT: &str = ".multiplet/derived/map";
/// The packed map's derivation this module reads as current.
pub const DERIVATION: i128 = 3;
pub const LINES_MAGIC: &[u8; 4] = b"MPL1";
const TILE_CACHE: usize = 512;

pub type Read = Box<dyn Fn(&str) -> Result<Option<Vec<u8>>> + Send + Sync>;
pub type ReadMany = Box<dyn Fn(&[String]) -> Result<HashMap<String, Vec<u8>>> + Send + Sync>;

/// The fleet map layout. Saved summaries serve their original bytes, so the reader
/// only decodes fields needed to locate tiles and message pages.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct MapMeta {
    pub cell: Option<usize>, pub levels: Vec<i128>, pub message_offsets: Vec<i128>,
    pub blocks: i128, pub chunks: i128, pub derivation: Option<i128>,
    #[serde(skip_deserializing)] max_call: f64,
    #[serde(skip_deserializing)] horizon: Option<f64>,
}

impl MapMeta {
    pub(super) fn new(n: usize, chunks: usize, max_call: f64, offsets: Vec<usize>, horizon: Option<f64>) -> Self {
        Self { cell: Some(CELL), levels: LEVELS.into_iter().map(|n| n as i128).collect(),
            message_offsets: offsets.into_iter().map(|n| n as i128).collect(), blocks: n.div_ceil(BLOCK).max(1) as i128,
            chunks: chunks as i128, derivation: Some(DERIVATION), max_call: round_n(max_call, 2), horizon }
    }
}

impl Serialize for MapMeta {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use EventKind::*;
        static BITS: std::sync::LazyLock<indexmap::IndexMap<&str, u8>> = std::sync::LazyLock::new(||
            [Shell, Plan, Talk, Post, Write, Result, Error, Other].into_iter().map(|k| (k.name(), k.bit())).collect());
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("levels", &self.levels)?;
        map.serialize_entry("block", &BLOCK)?;
        map.serialize_entry("chunk", &(CHUNK as usize))?;
        map.serialize_entry("blocks", &self.blocks)?;
        map.serialize_entry("chunks", &self.chunks)?;
        map.serialize_entry("max_call", &self.max_call)?;
        map.serialize_entry("kinds", &EVENT_KINDS)?;
        map.serialize_entry("bits", &*BITS)?;
        map.serialize_entry("cell", &self.cell)?;
        map.serialize_entry("derivation", &self.derivation)?;
        map.serialize_entry("message_offsets", &self.message_offsets)?;
        if let Some(span) = self.horizon { map.serialize_entry("horizon", &span)?; }
        map.end()
    }
}

#[derive(Deserialize)] struct Id { #[serde(default)] id: String }
#[derive(Deserialize)] struct Started { t0: Option<f64> }

/// The direct messages as the viewer
/// draws them: a 16-byte header (``MPL1``, u32 count, u32 next, u16 agent width, u16 0),
/// then the times (hundredths of a second, each the difference from the one before),
/// senders and receivers, little-endian, in time order.
pub fn lines_bytes(t: &[f64], src: &[u32], dst: &[u32], n: usize, since: usize, total: Option<usize>) -> Vec<u8> {
    let end = t.len();
    let since = since.min(end);
    let width: u16 = if n < 0x10000 { 2 } else { 4 };
    let mut order: Vec<usize> = (since..end).collect();
    // sorted() is stable: equal times keep their order.
    order.sort_by(|a, b| t[*a].partial_cmp(&t[*b]).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = Vec::with_capacity(16 + order.len() * (4 + 2 * width as usize));
    out.extend_from_slice(LINES_MAGIC);
    out.extend_from_slice(&((end - since) as u32).to_le_bytes());
    out.extend_from_slice(&(total.unwrap_or(end) as u32).to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    let mut last: i64 = 0;
    for &k in &order {
        // Round half to even.
        let cs = (t[k] * 100.0).round_ties_even() as i64;
        out.extend_from_slice(&((cs - last) as i32).to_le_bytes());
        last = cs;
    }
    for column in [src, dst] {
        for &k in &order {
            if width == 2 {
                out.extend_from_slice(&(column[k] as u16).to_le_bytes());
            } else {
                out.extend_from_slice(&column[k].to_le_bytes());
            }
        }
    }
    out
}

/// Parse a binary lines payload encoded by `encode_lines`.
pub fn parse_lines(data: &[u8]) -> Result<(Vec<f64>, Vec<u32>, Vec<u32>, usize)> {
    if data.len() < 16 || &data[..4] != LINES_MAGIC {
        return Err(Error::invalid("not a lines payload"));
    }
    let u32_at = |k: usize| u32::from_le_bytes(data[k..k + 4].try_into().unwrap()) as usize;
    let (count, next) = (u32_at(4), u32_at(8));
    let width = u16::from_le_bytes(data[12..14].try_into().unwrap()) as usize;
    if width != 2 && width != 4 {
        return Err(Error::invalid(format!("invalid lines agent width {width}")));
    }
    let needed = count
        .checked_mul(4 + 2 * width)
        .and_then(|n| n.checked_add(16))
        .ok_or_else(|| Error::invalid("lines payload size overflow"))?;
    if needed > data.len() {
        return Err(Error::invalid("truncated lines payload"));
    }
    let mut at = 16;
    let mut times = Vec::with_capacity(count);
    let mut cs: i64 = 0;
    for _ in 0..count {
        let bytes = &data[at..at + 4];
        cs += i32::from_le_bytes(bytes.try_into().unwrap()) as i64;
        times.push(cs as f64 / 100.0);
        at += 4;
    }
    let column = |at: &mut usize| {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let bytes = &data[*at..*at + width];
            out.push(if width == 2 { u16::from_le_bytes(bytes.try_into().unwrap()) as u32 } else { u32::from_le_bytes(bytes.try_into().unwrap()) });
            *at += width;
        }
        out
    };
    let a = column(&mut at);
    let b = column(&mut at);
    Ok((times, a, b, next))
}

#[derive(Serialize)]
pub(super) struct MessagePage<T> { total: i128, offset: i128, rows: Vec<T> }

pub(super) struct MessageQuery<'a> {
    offset: i128, limit: i128, scope: &'a str, sender: Option<&'a str>, to: Option<&'a str>, needle: String, agent: Option<&'a str>,
}

impl<'a> MessageQuery<'a> {
    pub(super) fn read(query: &'a super::Query) -> Result<Self> {
        let field = |k: &str| query.get(k).map(String::as_str).filter(|s| !s.is_empty());
        Ok(Self { offset: super::number_i(query, "offset", 0)?.max(0), limit: super::number_i(query, "limit", 500)?.clamp(1, super::MAX_MESSAGES),
            scope: query.get("scope").map_or("all", String::as_str), sender: field("from"), to: field("to"),
            needle: field("q").unwrap_or_default().to_lowercase(), agent: field("agent") })
    }

    pub(super) fn matches(&self, from: &str, dest: &str, text: &str) -> bool {
        (self.scope == "all" || (self.scope == "channel") == dest.starts_with('#'))
            && self.sender.is_none_or(|s| s == from) && self.to.is_none_or(|s| s == dest)
            && self.agent.is_none_or(|s| s == from || s == dest)
            && (self.needle.is_empty() || text.to_lowercase().contains(&self.needle) || from.contains(&self.needle) || dest.contains(&self.needle))
    }

    pub(super) fn page<T: Clone, C: AsRef<[T]>>(&self, offsets: &[i128], chunk: impl Fn(usize) -> Result<C>,
        matches: impl Fn(&T) -> bool) -> Result<MessagePage<T>> {
        let (offset, limit) = (self.offset, self.limit);
        let mut rows = Vec::new();
        if self.scope == "all" && self.sender.is_none() && self.to.is_none() && self.needle.is_empty() && self.agent.is_none() {
            let mut c = offsets.partition_point(|x| *x <= offset).saturating_sub(1);
            while (rows.len() as i128) < limit && c + 1 < offsets.len() {
                let relative = offset.saturating_add(rows.len() as i128).saturating_sub(offsets[c]);
                let start = usize::try_from(relative.max(0)).unwrap_or(usize::MAX);
                let want = (limit - rows.len() as i128) as usize;
                rows.extend(chunk(c)?.as_ref().iter().skip(start).take(want).cloned());
                c += 1;
            }
            return Ok(MessagePage { total: offsets.last().copied().unwrap_or(0), offset, rows });
        }
        let mut total = 0;
        for (c, pair) in offsets.windows(2).enumerate() {
            if pair[0] == pair[1] { continue; }
            for row in chunk(c)?.as_ref().iter().filter(|row| matches(row)) {
                if total >= offset && (rows.len() as i128) < limit { rows.push(row.clone()); }
                total += 1;
            }
        }
        Ok(MessagePage { total, offset, rows })
    }
}

/// A fleet map read through ``read``.
pub struct FleetMap {
    read: Read,
    read_many: Option<ReadMany>,
    pub summary_bytes: Vec<u8>,
    pub t0: f64,
    pub meta: MapMeta,
    pub n: usize,
    pub index: Vec<String>,
    textures: Mutex<HashMap<i128, Arc<[u8]>>>,
    tile_cache: Mutex<indexmap::IndexMap<(i128, i128), Option<Arc<[u8]>>>>,
    label_cache: Mutex<indexmap::IndexMap<(i128, i128), Option<Arc<[u8]>>>>,
    messages: Mutex<VecDeque<(usize, Arc<[Json]>)>>,
    lines: Mutex<Option<Vec<u8>>>,
}

impl FleetMap {
    pub fn new(read: Read) -> Result<FleetMap> {
        let summary_bytes = read(&format!("{ROOT}/summary.json"))?.ok_or_else(|| Error::invalid("missing summary.json"))?;
        let summary = codec::load_bytes(&summary_bytes)?;
        let invalid = |e: serde_json::Error| Error::not_found(e.to_string());
        let map = summary.get("map").ok_or_else(|| Error::not_found("missing field `map`"))?;
        let index: Vec<_> = Vec::<Id>::deserialize(&summary["agents"]).map_err(invalid)?.into_iter().map(|a| a.id).collect();
        let start = Option::<Started>::deserialize(&summary["run"]).map_err(invalid)?.and_then(|r| r.t0);
        Ok(FleetMap {
            read,
            read_many: None,
            summary_bytes,
            t0: start.unwrap_or_default(),
            meta: MapMeta::deserialize(map).unwrap_or_default(),
            n: index.len(),
            index,
            textures: Mutex::new(HashMap::new()),
            tile_cache: Mutex::new(indexmap::IndexMap::new()),
            label_cache: Mutex::new(indexmap::IndexMap::new()),
            messages: Mutex::new(VecDeque::new()),
            lines: Mutex::new(None),
        })
    }

    pub fn with_read_many(mut self, read_many: ReadMany) -> Self {
        self.read_many = Some(read_many);
        self
    }

    /// ``index[aid]``: an agent's position.
    pub fn position(&self, aid: &str) -> Option<usize> {
        self.index.iter().position(|a| a == aid)
    }

    /// `cell`: bytes per texture cell (2 in older packed maps).
    pub fn cell(&self) -> usize {
        self.meta.cell.unwrap_or(2)
    }

    /// Encoded rows of the requested texture level.
    pub(super) fn texture(&self, level: i128) -> Result<Arc<[u8]>> {
        if !self.meta.levels.contains(&level) {
            return Err(Error::not_found(format!("'no texture level {level}'")));
        }
        let mut textures = self.textures.lock().unwrap();
        let data = match textures.entry(level) {
            std::collections::hash_map::Entry::Occupied(hit) => hit.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((self.read)(&format!("{ROOT}/texture/{level}.bin"))?.unwrap_or_default().into())
            }
        };
        Ok(data.clone())
    }

    fn cache_get(cache: &Mutex<indexmap::IndexMap<(i128, i128), Option<Arc<[u8]>>>>, key: (i128, i128)) -> Option<Option<Arc<[u8]>>> {
        let mut map = cache.lock().unwrap();
        let val = map.shift_remove(&key)?;
        map.insert(key, val.clone());
        Some(val)
    }

    fn cache_put(cache: &Mutex<indexmap::IndexMap<(i128, i128), Option<Arc<[u8]>>>>, key: (i128, i128), val: Option<Arc<[u8]>>) {
        let mut map = cache.lock().unwrap();
        map.shift_remove(&key);
        map.insert(key, val);
        while map.len() > TILE_CACHE {
            map.shift_remove_index(0);
        }
    }

    fn assemble_tile(b: i128, c: i128, geo: Option<&[u8]>, label: Option<&[u8]>, labels: bool) -> Vec<u8> {
        let Some(geo) = geo else {
            return if labels {
                format!(r#"{{"b":{b},"c":{c},"agents":[],"messages":[],"labels":[]}}"#).into_bytes()
            } else {
                format!(r#"{{"b":{b},"c":{c},"agents":[],"messages":[]}}"#).into_bytes()
            };
        };
        if !labels {
            return geo.to_vec();
        }
        let mut out = Vec::with_capacity(geo.len() + label.map_or(2, |l| l.len()) + 12);
        out.extend_from_slice(geo);
        out.pop();
        out.extend_from_slice(b",\"labels\":");
        out.extend_from_slice(label.unwrap_or(b"[]"));
        out.push(b'}');
        out
    }

    /// One tile as JSON bytes (the stored JSON passed through).
    pub fn tile_bytes(&self, b: i128, c: i128, labels: bool) -> Result<Vec<u8>> {
        Ok(self.tiles_bytes(&[(b, c)], labels)?.pop().unwrap_or_default())
    }

    /// Many tiles as JSON bytes: serves cached tiles immediately and fetches all
    /// uncached tile and label files in one coalesced batch (`read_many`).
    pub fn tiles_bytes(&self, pairs: &[(i128, i128)], labels: bool) -> Result<Vec<Vec<u8>>> {
        let mut geos: Vec<Option<Option<Arc<[u8]>>>> = Vec::with_capacity(pairs.len());
        let mut lbls: Vec<Option<Option<Arc<[u8]>>>> = Vec::with_capacity(if labels { pairs.len() } else { 0 });
        let mut need_paths: Vec<String> = Vec::new();
        let mut need_geo_idx: Vec<(usize, (i128, i128), String)> = Vec::new();
        let mut need_lbl_idx: Vec<(usize, (i128, i128), String)> = Vec::new();

        for (i, &(b, c)) in pairs.iter().enumerate() {
            let g = Self::cache_get(&self.tile_cache, (b, c));
            if g.is_none() {
                let path = format!("{ROOT}/tiles/{b}/{c}.json");
                need_paths.push(path.clone());
                need_geo_idx.push((i, (b, c), path));
            }
            geos.push(g);
            if labels {
                let l = Self::cache_get(&self.label_cache, (b, c));
                if l.is_none() {
                    let path = format!("{ROOT}/labels/{b}/{c}.json");
                    need_paths.push(path.clone());
                    need_lbl_idx.push((i, (b, c), path));
                }
                lbls.push(l);
            }
        }

        if !need_paths.is_empty() {
            let mut fetched = if let Some(read_many) = &self.read_many {
                read_many(&need_paths)?
            } else {
                let mut m = HashMap::with_capacity(need_paths.len());
                for p in &need_paths {
                    if let Some(bytes) = (self.read)(p)? {
                        m.insert(p.clone(), bytes);
                    }
                }
                m
            };
            for (i, key, path) in need_geo_idx {
                let val: Option<Arc<[u8]>> = fetched.remove(&path).map(Into::into);
                Self::cache_put(&self.tile_cache, key, val.clone());
                geos[i] = Some(val);
            }
            for (i, key, path) in need_lbl_idx {
                let val: Option<Arc<[u8]>> = fetched.remove(&path).map(Into::into);
                Self::cache_put(&self.label_cache, key, val.clone());
                lbls[i] = Some(val);
            }
        }

        let mut out = Vec::with_capacity(pairs.len());
        for (i, &(b, c)) in pairs.iter().enumerate() {
            let geo = geos[i].as_ref().and_then(|v| v.as_deref());
            let lbl = if labels { lbls[i].as_ref().and_then(|v| v.as_deref()) } else { None };
            out.push(Self::assemble_tile(b, c, geo, lbl, labels));
        }
        Ok(out)
    }

    pub fn agent_bytes(&self, aid: &str) -> Result<Option<Vec<u8>>> {
        (self.read)(&format!("{ROOT}/agents/{aid}.json"))
    }

    pub fn matrix_bytes(&self) -> Result<Option<Vec<u8>>> {
        (self.read)(&format!("{ROOT}/matrix.json"))
    }

    /// One chunk of messages (the last 16 kept).
    fn message_chunk(&self, c: usize) -> Result<Arc<[Json]>> {
        let mut cache = self.messages.lock().unwrap();
        if let Some(k) = cache.iter().position(|(n, _)| *n == c) {
            return Ok(cache[k].1.clone());
        }
        let data = (self.read)(&format!("{ROOT}/messages/{c}.json"))?.unwrap_or_else(|| b"[]".to_vec());
        let rows: Arc<[Json]> = match codec::load_bytes(&data)? { Json::Array(rows) => rows.into(), _ => Arc::default() };
        cache.push_back((c, rows.clone()));
        while cache.len() > 16 {
            cache.pop_front();
        }
        Ok(rows)
    }

    pub(super) fn messages(&self, query: &MessageQuery) -> Result<MessagePage<Json>> {
        query.page(&self.meta.message_offsets, |c| self.message_chunk(c), |row| {
            let field = |k: usize| row.get(k).map(codec::display).unwrap_or_default();
            query.matches(&field(1), &field(2), &field(3))
        })
    }

    /// Every direct message as a line (the map's lines.bin, or for a
    /// map packed before it, read once from its message chunks).
    pub fn lines_bytes(&self, since: usize) -> Result<Vec<u8>> {
        let mut lines = self.lines.lock().unwrap();
        if lines.is_none() {
            let data = match (self.read)(&format!("{ROOT}/lines.bin"))? {
                Some(d) => d,
                None => {
                    let (mut t, mut a, mut b) = (vec![], vec![], vec![]);
                    let offsets = &self.meta.message_offsets;
                    for c in 0..offsets.len().saturating_sub(1) {
                        if offsets[c + 1] == offsets[c] {
                            continue;
                        }
                        for m in self.message_chunk(c)?.iter() {
                            let Some(l) = m.as_array() else { continue };
                            let (from, dest) = (l.get(1).map(codec::display), l.get(2).map(codec::display));
                            if let (Some(x), Some(y)) = (from.as_deref().and_then(|f| self.position(f)), dest.as_deref().and_then(|d| self.position(d))) {
                                t.push(l.first().and_then(Json::as_f64).unwrap_or(0.0));
                                a.push(x as u32);
                                b.push(y as u32);
                            }
                        }
                    }
                    lines_bytes(&t, &a, &b, self.n, 0, None)
                }
            };
            *lines = Some(data);
        }
        let data = lines.as_ref().unwrap();
        if since == 0 {
            return Ok(data.clone());
        }
        let (t, a, b, _) = parse_lines(data)?;
        Ok(lines_bytes(&t, &a, &b, self.n, since, None))
    }
}
