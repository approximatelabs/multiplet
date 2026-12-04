//! Reserved against used, per VM: the bounded utilization store and its analysis.
//!
//! The host driver's observe path samples each running VM's cgroup; this module owns the
//! on-disk format, so the node API can read it whatever backend wrote it.
//!
//! Store: ``<workspace>/telemetry/utilization/{current,previous}.jsonl``. One line per
//! sample, at most every ``SAMPLE_INTERVAL_S``::
//!
//! ```text
//! {"at": 1760700000.0, "v": {"<vm id>": [usage_usec, throttled_usec, nr_periods,
//!                                       nr_throttled, resident_mib, guest_available_mib]}}
//! ```
//!
//! Counters are the cgroup's cumulative ``cpu.stat`` values; rates are taken at read
//! time from consecutive samples, so a lost sample costs resolution, not accuracy.
//! ``resident_mib`` is the cgroup's anon + shmem + unreclaimable kernel memory (the
//! memreclaim ``_cgroup_mib`` basis, not ``memory.current``, which also counts the
//! VMM's reclaimable disk page cache). ``guest_available_mib`` is the guest's own
//! MemAvailable from the balloon statistics, null for VMs without a balloon.
//!
//! Bounded: when the current segment's first sample is older than `usage.utilization_window_s` or
//! it exceeds ``SEGMENT_BYTES``, it replaces the previous one. So 30-60 minutes are
//! kept, and never more than ``2 * SEGMENT_BYTES``.

pub const SAMPLE_INTERVAL_S: i64 = 15;

// Seconds: half the observe pass (about every 5 s), so a strict ">= 15" does not often wait to 20.
const SAMPLE_SLACK: f64 = 2.5;

const SEGMENT_BYTES: u64 = 33554432;

pub const CURRENT: &str = "current.jsonl";

pub const PREVIOUS: &str = "previous.jsonl";

// Seconds. An interval longer than this spans a stop, restart or stall: its counters may
// belong to two cgroups, so it is not a rate.
pub const RATE_SPAN_MAX: i64 = 120;

pub const UNDER_PCT: i64 = 20;

pub const THROTTLED_PCT: i64 = 10;

use kernel::json::round_decimals as round;
use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::{fd::AsRawFd, unix::fs::{MetadataExt, OpenOptionsExt}},
    path::{Path, PathBuf},
};

/// One VM's counters at a sample: usage_usec, throttled_usec, nr_periods, nr_throttled,
/// resident_mib, guest_available_mib.
pub use hostbase::records::UtilizationRow as Row;

/// One line of the store: when, and each sampled VM's row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub at: f64,
    pub v: BTreeMap<String, Row>,
}

pub fn folder(work: &Path) -> PathBuf {
    kernel::fs::normalize(work.join("telemetry").join("utilization"))
}

fn modified(path: &Path) -> Option<f64> {
    path.metadata().ok().map(|st| st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9)
}

/// Whether the next sample is due (the last one was written ``interval`` ago, less slack).
pub fn due(work: &Path, now: f64, interval: f64) -> bool {
    modified(&folder(work).join(CURRENT)).is_none_or(|last| now - last >= interval - SAMPLE_SLACK || now < last)
}

/// Create ``base`` under the workspace; as root, the new folders get the workspace's
/// owner so unprivileged telemetry writes are not blocked by root-owned directories.
fn make_owned(work: &Path, base: &Path) -> Result<()> {
    let owner = work.metadata().ok();
    let missing: Vec<&Path> = base.ancestors().take_while(|p| *p != work && !p.exists()).collect();
    kernel::fs::mkdirs(base)?;
    if let Some(st) = owner.filter(|_| unsafe { libc::geteuid() } == 0) {
        for p in missing {
            let _ = std::os::unix::fs::chown(p, Some(st.uid()), Some(st.gid()));
        }
    }
    Ok(())
}

/// The first sample's time in a segment, and the segment's size.
fn segment(path: &Path) -> Option<(u64, Option<f64>)> {
    let size = path.metadata().ok()?.len();
    let mut line = vec![];
    BufReader::new(File::open(path).ok()?).read_until(b'\n', &mut line).ok()?;
    Some((size, serde_json::from_slice::<Json>(&line).ok().and_then(|v| v.get("at")?.as_f64())))
}

/// Append a sample of the running VMs, rotating the segment when it is old or large.
pub fn append(work: &Path, at: f64, vms: &BTreeMap<String, Row>) -> Result<()> {
    let base = folder(work);
    make_owned(work, &base)?;
    let current = base.join(CURRENT);
    if let Some((size, first)) = segment(&current).filter(|(size, _)| *size != 0) {
        if size > SEGMENT_BYTES || first.is_none_or(|first| at - first >= multiplet_config::get().usage.utilization_window_s) {
            fs::rename(&current, base.join(PREVIOUS)).map_err(|e| Error::os(&e, Some(&current)))?;
        }
    }
    let mut line = serde_json::to_vec(&Sample { at: round(at, 3), v: vms.clone() })?;
    line.push(b'\n');
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o644)
        .open(&current)
        .map_err(|e| Error::os(&e, Some(&current)))?;
    // One write of a whole line with O_APPEND; telemetry, so no fsync. The file's time
    // is the sample's, which ``due`` reads.
    f.write_all(&line).map_err(|e| Error::os(&e, Some(&current)))?;
    let times = [libc::timespec { tv_sec: at.floor() as i64, tv_nsec: (at.fract() * 1e9) as i64 }; 2];
    let touched = unsafe { libc::futimens(f.as_raw_fd(), times.as_ptr()) } >= 0;
    let error = (!touched).then(|| Error::last_os(Some(&current)));
    kernel::fs::close_file(f)?;
    error.map_or(Ok(()), Err)
}

/// A line of the store, tolerant of what an older writer wrote (a time as text, a
/// counter that is not a number); None for a torn or foreign line.
fn parse(raw: &[u8]) -> Option<Sample> {
    let line: Json = serde_json::from_slice(raw).ok()?;
    let at = match line.get("at")? {
        Json::Number(n) => n.as_f64()?,
        Json::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    let v = line
        .get("v")?
        .as_object()?
        .iter()
        .filter_map(|(id, row)| Some((id.clone(), row.as_array()?.iter().map(Json::as_f64).collect())))
        .collect();
    Some(Sample { at, v })
}

/// The lines of a file from the last, each passed to ``each`` until it returns false;
/// whether every line was passed.
fn reversed_lines(path: &Path, block: u64, mut each: impl FnMut(&[u8]) -> bool) -> bool {
    let Ok(mut stream) = File::open(path) else { return true };
    let Ok(mut pos) = stream.seek(SeekFrom::End(0)) else { return true };
    let blank = |line: &[u8]| line.iter().all(u8::is_ascii_whitespace);
    let mut tail = vec![];
    while pos > 0 {
        let step = pos.min(block);
        pos -= step;
        let mut chunk = vec![];
        if stream.seek(SeekFrom::Start(pos)).is_err() || (&mut stream).take(step).read_to_end(&mut chunk).is_err() {
            return true;
        }
        chunk.append(&mut tail);
        let mut lines = chunk.split(|&b| b == b'\n');
        tail.extend_from_slice(lines.next().unwrap());
        for line in lines.rev() {
            if !blank(line) && !each(line) {
                return false;
            }
        }
    }
    blank(&tail) || each(&tail)
}

/// The samples of the last ``window_s`` before the newest, and the one before them (the
/// baseline of the first rate), oldest first.
pub fn read(work: &Path, window_s: f64) -> Vec<Sample> {
    let base = folder(work);
    let mut out: Vec<Sample> = vec![];
    let mut newest = None;
    for name in [CURRENT, PREVIOUS] {
        let complete = reversed_lines(&base.join(name), 256 * 1024, |raw| {
            let Some(sample) = parse(raw) else { return true };
            let newest = *newest.get_or_insert(sample.at);
            if out.last().is_some_and(|prev| sample.at >= prev.at) {
                return true;
            }
            let at = sample.at;
            out.push(sample);
            at > newest - window_s
        });
        if !complete {
            break;
        }
    }
    out.reverse();
    out
}
#[derive(Default)]
pub struct Series {
    pub rates: Vec<CpuRate>,
    pub resident: Vec<f64>,
    pub available: Vec<f64>,
}

pub struct CpuRate {
    end: f64,
    seconds: f64,
    pub cores: f64,
    throttled_s: f64,
    periods: f64,
    throttled_periods: f64,
}

pub fn vm_series(samples: &[Sample], vm: &str, since: f64) -> Series {
    let mut out = Series::default();
    let mut previous: Option<(f64, [Option<f64>; 4])> = None;
    for Sample { at, v } in samples {
        let at = *at;
        let Some(row) = v.get(vm).filter(|r| r.len() >= 6) else {
            previous = None;
            continue;
        };
        let counters = std::array::from_fn(|i| row[i].filter(|n| n.is_finite()));
        if at >= since {
            out.resident.extend(row[4].filter(|n| n.is_finite()));
            out.available.extend(row[5].filter(|n| n.is_finite()));
        }
        if let Some((start, old)) = previous {
            let seconds = at - start;
            let delta = |i: usize| {
                counters[i]
                    .zip(old[i])
                    .map(|(new, old)| new - old)
                    .filter(|d| *d >= 0.0)
            };
            if seconds > 0.0 && seconds <= RATE_SPAN_MAX as f64 {
                if let Some(usage) = delta(0) {
                    out.rates.push(CpuRate {
                        end: at,
                        seconds,
                        cores: usage / 1e6 / seconds,
                        throttled_s: delta(1).unwrap_or(0.0) / 1e6,
                        periods: delta(2).unwrap_or(0.0),
                        throttled_periods: delta(3).unwrap_or(0.0),
                    });
                }
            }
        }
        previous = Some((at, counters));
    }
    out
}

#[derive(Serialize)]
struct Spread {
    p50: Option<f64>,
    p95: Option<f64>,
    max: Option<f64>,
}
impl Spread {
    fn new(values: &[f64], digits: usize) -> Self {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        Self::from_sorted(&sorted, digits)
    }

    fn from_sorted(sorted: &[f64], digits: usize) -> Self {
        let rounded = |v: Option<f64>| v.map(|v| round(v, digits));
        Self {
            p50: rounded(percentile(sorted, 0.5)),
            p95: rounded(percentile(sorted, 0.95)),
            max: rounded(sorted.last().copied()),
        }
    }
}

fn percentile(sorted: &[f64], q: f64) -> Option<f64> {
    let index = ((q * sorted.len() as f64).ceil() as usize).saturating_sub(1);
    sorted.get(index).copied()
}

fn mean_over(rates: &[CpuRate], since: f64) -> Option<f64> {
    let (work, span) = rates
        .iter()
        .filter(|r| r.end - r.seconds >= since - 1e-6)
        .fold((0.0, 0.0), |(work, span), r| {
            (work + r.cores * r.seconds, span + r.seconds)
        });
    (span != 0.0).then(|| round(work / span, 3))
}
fn pct(value: Option<f64>, total: f64) -> Option<f64> {
    value
        .filter(|_| total != 0.0)
        .map(|v| round(100.0 * v / total, 1))
}
fn under(value: Option<f64>, total: f64) -> bool {
    total != 0.0 && value.is_some_and(|v| v < UNDER_PCT as f64 / 100.0 * total)
}

/// What a VM reserved: its vCPUs, CPU quota and limit, and memory guarantee and limit.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Reserved {
    #[serde(deserialize_with = "kernel::lenient::int")]
    pub vcpu: i64,
    #[serde(rename = "cpu_quota")]
    pub quota: f64,
    pub cpu_limit: f64,
    #[serde(rename = "memory_mib", deserialize_with = "kernel::lenient::int")]
    pub memory: i64,
    #[serde(rename = "memory_limit_mib", deserialize_with = "kernel::lenient::int")]
    pub memory_limit: i64,
}
impl Reserved {
    fn include(&mut self, r: &Self) -> Result<()> {
        let add = |a: i64, b| a.checked_add(b).ok_or_else(|| Error::invalid("fleet reservation total is too large"));
        self.vcpu = add(self.vcpu, r.vcpu)?;
        self.quota += r.quota;
        self.cpu_limit += r.cpu_limit;
        self.memory = add(self.memory, r.memory)?;
        self.memory_limit = add(self.memory_limit, r.memory_limit)?;
        Ok(())
    }
}

#[derive(Serialize)]
struct VmCpu {
    vcpu: i64,
    quota: f64,
    limit: f64,
    used_1m: Option<f64>,
    used_5m: Option<f64>,
    mean: Option<f64>,
    #[serde(flatten)]
    spread: Spread,
    p95_pct_of_quota: Option<f64>,
    throttled_s: Option<f64>,
    throttled_pct: Option<f64>,
}
#[derive(Serialize)]
struct VmMemory {
    guarantee_mib: i64,
    limit_mib: i64,
    resident_mib: Option<f64>,
    #[serde(flatten)]
    spread: Spread,
    p95_pct_of_guarantee: Option<f64>,
    guest_available_mib: Option<f64>,
    guest_available_min_mib: Option<f64>,
}
#[derive(Serialize)]
struct Under {
    cpu: bool,
    memory: bool,
}
#[derive(Serialize)]
pub struct VmUtilization {
    window_s: i64,
    intervals: usize,
    cpu: VmCpu,
    memory: VmMemory,
    under_20pct: Under,
}

fn totals(rates: &[CpuRate]) -> (f64, f64) {
    rates.iter().fold((0.0, 0.0), |(p, t), rate| {
        (p + rate.periods, t + rate.throttled_periods)
    })
}
fn vm_usage(series: &Series, r: &Reserved, newest: f64, window_s: i64) -> Option<VmUtilization> {
    let Series {
        rates,
        resident,
        available,
    } = series;
    if rates.is_empty() && resident.is_empty() {
        return None;
    }
    let mut cores = rates.iter().map(|r| r.cores).collect::<Vec<_>>();
    cores.sort_by(f64::total_cmp);
    let mut ram = resident.clone();
    ram.sort_by(f64::total_cmp);
    let cpu_p95 = percentile(&cores, 0.95);
    let memory_p95 = percentile(&ram, 0.95);
    let (periods, throttled) = totals(rates);
    Some(VmUtilization {
        window_s,
        intervals: rates.len(),
        cpu: VmCpu {
            vcpu: r.vcpu,
            quota: r.quota,
            limit: r.cpu_limit,
            used_1m: mean_over(rates, newest - 60.0),
            used_5m: mean_over(rates, newest - 300.0),
            mean: mean_over(rates, f64::NEG_INFINITY),
            spread: Spread::from_sorted(&cores, 3),
            p95_pct_of_quota: pct(cpu_p95, r.quota),
            throttled_s: (!rates.is_empty())
                .then(|| round(rates.iter().map(|r| r.throttled_s).sum(), 2)),
            throttled_pct: (!rates.is_empty())
                .then(|| pct(Some(throttled), periods).unwrap_or(0.0)),
        },
        memory: VmMemory {
            guarantee_mib: r.memory,
            limit_mib: r.memory_limit,
            resident_mib: resident.last().map(|&v| round(v, 1)),
            spread: Spread::from_sorted(&ram, 1),
            p95_pct_of_guarantee: pct(memory_p95, r.memory as f64),
            guest_available_mib: available.last().map(|&v| round(v, 1)),
            guest_available_min_mib: available
                .iter()
                .copied()
                .reduce(f64::min)
                .map(|v| round(v, 1)),
        },
        under_20pct: Under {
            cpu: under(cpu_p95, r.quota),
            memory: under(memory_p95, r.memory as f64),
        },
    })
}

/// A VM's reserved against used over the window; None without samples.
pub fn vm_utilization(vm: &str, samples: &[Sample], window: f64, reserved: &Reserved) -> Option<VmUtilization> {
    let (first, newest) = (samples.first()?.at, samples.last()?.at);
    let series = vm_series(samples, vm, newest - window);
    vm_usage(&series, reserved, newest, (newest - first).min(window).round_ties_even() as i64)
}

fn ceil_to(value: f64, step: f64) -> f64 {
    (round(value / step, 9).ceil() * step).max(step)
}
fn quota_text(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum HintAmount {
    Integer(i64),
    Fractional(f64),
}

#[derive(Serialize)]
struct Hint {
    resource: &'static str,
    vms: usize,
    field: &'static str,
    current: HintAmount,
    suggested: Option<HintAmount>,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    p95: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    throttled_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guest_available_min_mib: Option<f64>,
}

fn groups<K: PartialEq, T>(
    mut items: Vec<(K, T)>,
    compare: impl Fn(&K, &K) -> std::cmp::Ordering,
) -> Vec<(K, Vec<T>)> {
    items.sort_by(|a, b| compare(&a.0, &b.0));
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    for (key, item) in items {
        if let Some((_, rows)) = groups.last_mut().filter(|(last, _)| *last == key) {
            rows.push(item);
        } else {
            groups.push((key, vec![item]));
        }
    }
    groups
}

fn hints(
    cpu: Vec<((f64, f64, i64), Vec<CpuRate>)>,
    memory: Vec<([i64; 2], [Option<f64>; 2])>,
) -> Vec<Hint> {
    let mut hints = Vec::new();
    let by_cpu_shape = |a: &(f64, f64, i64), b: &(f64, f64, i64)| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.total_cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    };
    for ((quota, limit, vcpu), vms) in groups(cpu, by_cpu_shape) {
        let rates: Vec<_> = vms.iter().flatten().collect();
        if rates.len() < 4 {
            continue;
        }
        let mut cores: Vec<_> = rates.iter().map(|r| r.cores).collect();
        cores.sort_by(f64::total_cmp);
        let p95 = percentile(&cores, 0.95).unwrap();
        let periods: f64 = rates.iter().map(|r| r.periods).sum();
        let throttled: f64 = rates.iter().map(|r| r.throttled_periods).sum();
        let suggested = ceil_to(p95 * 1.25, 0.25);
        let next = if suggested <= 0.75 * quota {
            Some(suggested)
        } else if p95 > quota && suggested > quota {
            Some(suggested.min(limit))
        } else {
            None
        };
        let base = || Hint {
            resource: "cpu",
            vms: vms.len(),
            field: "cpuQuota",
            current: HintAmount::Fractional(quota),
            suggested: next.map(HintAmount::Fractional),
            text: String::new(),
            p95: Some(round(p95, 3)),
            throttled_pct: None,
            max_mib: None,
            guest_available_min_mib: None,
        };
        if let Some(next) = next {
            let text = format!(
                "cpuQuota {}, p95 {p95:.2}: consider {}",
                quota_text(quota),
                quota_text(next)
            );
            hints.push(Hint { text, ..base() });
        }
        let throttled_pct = if periods != 0.0 {
            100.0 * throttled / periods
        } else {
            0.0
        };
        if throttled_pct >= THROTTLED_PCT as f64 {
            let (field, current, advice) = if limit < vcpu as f64 {
                (
                    "cpuLimit",
                    HintAmount::Fractional(limit),
                    "consider a higher cpuLimit",
                )
            } else {
                ("vcpu", HintAmount::Integer(vcpu), "consider more vcpu and cpuLimit")
            };
            let text = format!(
                "cpuLimit {}, throttled in {throttled_pct:.0}% of CPU periods: {advice}",
                quota_text(limit)
            );
            hints.push(Hint {
                field,
                current,
                suggested: None,
                text,
                throttled_pct: Some(round(throttled_pct, 1)),
                ..base()
            });
        }
    }
    for ([guarantee, limit], vms) in groups(memory, Ord::cmp) {
        let Some(peak) = vms.iter().filter_map(|v| v[0]).reduce(f64::max) else {
            continue;
        };
        let suggested = ceil_to(peak * 1.25, 256.0);
        let base = || Hint {
            resource: "memory",
            vms: vms.len(),
            field: "memoryMiB",
            current: HintAmount::Integer(guarantee),
            suggested: None,
            text: String::new(),
            p95: None,
            throttled_pct: None,
            max_mib: Some(round(peak, 1)),
            guest_available_min_mib: None,
        };
        if suggested <= 0.75 * guarantee as f64 {
            let suggested = suggested as i64;
            let text =
                format!("memoryMiB {guarantee}, peak resident {peak:.0} MiB: consider {suggested}");
            hints.push(Hint {
                suggested: Some(HintAmount::Integer(suggested)),
                text,
                ..base()
            });
        }
        if let Some(low) = vms
            .iter()
            .filter_map(|v| v[1])
            .reduce(f64::min)
            .filter(|low| *low < 0.05 * limit as f64)
        {
            let field = if limit > guarantee {
                "memoryLimitMiB"
            } else {
                "memoryMiB"
            };
            let text = format!("memoryLimitMiB {limit}, guest available fell to {low:.0} MiB: consider more memory");
            hints.push(Hint {
                field,
                current: HintAmount::Integer(limit),
                text,
                guest_available_min_mib: Some(round(low, 1)),
                ..base()
            });
        }
    }
    hints
}

#[derive(Serialize)]
struct FleetCpu {
    vcpu: i64,
    quota: f64,
    limit: f64,
    used_mean: f64,
    per_vm_p95: Spread,
    per_vm_p95_pct_of_quota: Spread,
    vms_under_20pct: usize,
    vms_throttled: usize,
    throttled_s: f64,
}
#[derive(Serialize)]
struct FleetMemory {
    guarantee_mib: i64,
    limit_mib: i64,
    resident_mib: f64,
    per_vm_p95_mib: Spread,
    per_vm_p95_pct_of_guarantee: Spread,
    vms_under_20pct: usize,
}
#[derive(Serialize)]
pub struct FleetUtilization {
    /// The newest sample's time.
    pub as_of: f64,
    stale: bool,
    window_s: i64,
    sample_interval_s: i64,
    vms_measured: usize,
    under_pct: i64,
    cpu: FleetCpu,
    memory: FleetMemory,
    hints: Vec<Hint>,
}

/// The fleet's VMs (id and reservation) reserved against used over the window; None
/// without samples.
pub fn fleet_utilization(
    vms: &[(String, Reserved)],
    samples: &[Sample],
    window: f64,
    now: f64,
) -> Result<Option<FleetUtilization>> {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else { return Ok(None) };
    let newest = last.at;
    let span = (newest - first.at).min(window).round_ties_even() as i64;
    let mut reserved = Reserved::default();
    let (mut cpu_groups, mut memory_groups, mut views) = (vec![], vec![], vec![]);
    for (id, r) in vms {
        reserved.include(r)?;
        let series = vm_series(samples, id, newest - window);
        if let Some(view) = vm_usage(&series, r, newest, span) {
            cpu_groups.push(((r.quota, r.cpu_limit, r.vcpu), series.rates));
            memory_groups.push((
                [r.memory, r.memory_limit],
                [view.memory.spread.max, view.memory.guest_available_min_mib],
            ));
            views.push(view);
        }
    }
    if views.is_empty() {
        return Ok(None);
    }
    let spread = |field: fn(&VmUtilization) -> Option<f64>, digits| {
        Spread::new(&views.iter().filter_map(field).collect::<Vec<_>>(), digits)
    };
    Ok(Some(FleetUtilization {
        as_of: newest,
        stale: now - newest > (4 * SAMPLE_INTERVAL_S) as f64,
        window_s: span,
        sample_interval_s: SAMPLE_INTERVAL_S,
        vms_measured: views.len(),
        under_pct: UNDER_PCT,
        cpu: FleetCpu {
            vcpu: reserved.vcpu,
            quota: round(reserved.quota, 3),
            limit: round(reserved.cpu_limit, 3),
            used_mean: round(views.iter().filter_map(|v| v.cpu.mean).sum(), 3),
            per_vm_p95: spread(|v| v.cpu.spread.p95, 3),
            per_vm_p95_pct_of_quota: spread(|v| v.cpu.p95_pct_of_quota, 1),
            vms_under_20pct: views.iter().filter(|v| v.under_20pct.cpu).count(),
            vms_throttled: views
                .iter()
                .filter(|v| {
                    v.cpu
                        .throttled_pct
                        .is_some_and(|p| p >= THROTTLED_PCT as f64)
                })
                .count(),
            throttled_s: round(views.iter().filter_map(|v| v.cpu.throttled_s).sum(), 2),
        },
        memory: FleetMemory {
            guarantee_mib: reserved.memory,
            limit_mib: reserved.memory_limit,
            resident_mib: round(views.iter().filter_map(|v| v.memory.resident_mib).sum(), 1),
            per_vm_p95_mib: spread(|v| v.memory.spread.p95, 1),
            per_vm_p95_pct_of_guarantee: spread(|v| v.memory.p95_pct_of_guarantee, 1),
            vms_under_20pct: views.iter().filter(|v| v.under_20pct.memory).count(),
        },
        hints: hints(cpu_groups, memory_groups),
    }))
}
