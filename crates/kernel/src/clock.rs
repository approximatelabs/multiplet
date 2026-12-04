//! The one clock: wall time for people and records, CLOCK_MONOTONIC for durations.

pub trait Clock: Send + Sync {
    fn wall(&self) -> f64 {
        wall_time()
    }
    fn monotonic_ns(&self) -> i128 {
        monotonic_ns()
    }
    fn monotonic(&self) -> f64 {
        self.monotonic_ns() as f64 / 1e9
    }
    fn sleep(&self, seconds: f64) {
        if seconds > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        }
    }
}

/// The system's clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;
impl Clock for SystemClock {}

pub fn wall_time() -> f64 {
    wall_elapsed()
        .map(|d| d.as_secs_f64())
        .unwrap_or_else(|e| -e.duration().as_secs_f64())
}

pub fn wall_time_ns() -> i128 {
    wall_elapsed().map(|d| d.as_nanos() as i128).unwrap_or_else(|e| -(e.duration().as_nanos() as i128))
}

fn wall_elapsed() -> Result<std::time::Duration, std::time::SystemTimeError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
}

/// CLOCK_MONOTONIC in nanoseconds.
pub fn monotonic_ns() -> i128 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i128 * 1_000_000_000 + ts.tv_nsec as i128
}

pub fn monotonic() -> f64 {
    monotonic_ns() as f64 / 1e9
}

/// A single step slower than this is recorded (`slow`).
pub const SLOW_S: f64 = 20.0;

/// Record on stderr (the service's journal) a named step that took longer than `SLOW_S`:
/// `slow: <what> took <n> s`. Returns whether it did.
pub fn slow(what: &str, seconds: f64) -> bool {
    let over = seconds > SLOW_S;
    if over {
        eprintln!("slow: {what} took {seconds:.1} s");
    }
    over
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_text_has_a_fraction_only_when_there_is_one() {
        assert_eq!(super::utc_iso(0.0).unwrap(), "1970-01-01T00:00:00Z");
        assert_eq!(super::utc_iso(1_764_050_609.5).unwrap(), "2025-11-25T06:03:29.500000Z");
        assert_eq!(super::utc_iso(-0.25).unwrap(), "1969-12-31T23:59:59.750000Z");
        assert!(matches!(super::utc_text(253_402_300_800, 0), Err(super::UtcError::Year(10000))));
    }

    #[test]
    fn only_a_step_over_twenty_seconds_is_slow() {
        assert!(!super::slow("a quick step", 20.0));
        assert!(super::slow("a slow step", 20.5));
    }
}

/// Why a time has no UTC calendar text: the C library could not convert it, or its
/// year is outside 1..=9999.
#[derive(Debug)]
pub enum UtcError {
    Os(std::io::Error),
    Year(i64),
}
impl std::fmt::Display for UtcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UtcError::Os(e) => e.fmt(f),
            UtcError::Year(year) => write!(f, "year must be in 1..9999, not {year}"),
        }
    }
}

/// `at` seconds since the epoch as UTC ISO 8601 text, rounded to the microsecond
/// (half to even): `YYYY-MM-DDTHH:MM:SS[.ffffff]Z`.
pub fn utc_iso(at: f64) -> Result<String, UtcError> {
    let micro = (at.fract() * 1e6).round_ties_even() as i64;
    utc_text((at.trunc() as i64).saturating_add(micro.div_euclid(1_000_000)), micro.rem_euclid(1_000_000) as u32)
}

/// `sec` seconds and `micro` microseconds since the epoch as UTC ISO 8601 text, the
/// fraction only when it is not zero.
pub fn utc_text(sec: i64, micro: u32) -> Result<String, UtcError> {
    let mut utc = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: gmtime_r fills `utc` when it does not return null.
    if unsafe { libc::gmtime_r(&sec, utc.as_mut_ptr()) }.is_null() {
        return Err(UtcError::Os(std::io::Error::last_os_error()));
    }
    let utc = unsafe { utc.assume_init() };
    let year = i64::from(utc.tm_year) + 1900;
    if !(1..=9999).contains(&year) {
        return Err(UtcError::Year(year));
    }
    let (month, day, hour, minute, second) = (utc.tm_mon + 1, utc.tm_mday, utc.tm_hour, utc.tm_min, utc.tm_sec);
    let fraction = if micro == 0 { String::new() } else { format!(".{micro:06}") };
    Ok(format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{fraction}Z"))
}
