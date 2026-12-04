//! Workspace files the controller reads and writes: texts, directories, request captures.
use std::path::Path;

fn modified(path: &Path) -> Option<f64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0))
}

/// The earliest request capture (``requests/<agent>/*.request.json``) of the run in
/// ``work`` whose ``at`` is in [since, now]: what the runtime timestamped just before
/// dispatching a model call. Folders and files last changed more than a second before
/// ``since`` are skipped unread.
pub fn earliest_capture(work: &Path, since: f64, now: f64) -> Option<f64> {
    let mut earliest: Option<f64> = None;
    let Ok(agents) = std::fs::read_dir(work.join("requests")) else { return None };
    for agent in agents.flatten() {
        let agent = agent.path();
        match modified(&agent) { Some(t) if t >= since - 1.0 => {}, _ => continue }
        let Ok(files) = std::fs::read_dir(&agent) else { continue };
        for file in files.flatten() {
            let path = file.path();
            if !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".request.json")) { continue }
            match modified(&path) { Some(t) if t >= since - 1.0 => {}, _ => continue }
            if let Some(at) = capture_at(&path) {
                if since <= at && at <= now {
                    earliest = Some(earliest.map_or(at, |e| e.min(at)));
                }
            }
        }
    }
    earliest
}

/// The capture timestamp, usually near the beginning of the file.
pub fn capture_at(path: &Path) -> Option<f64> {
    use std::io::Read;
    let mut head = vec![0u8; 512];
    let n = std::fs::File::open(path).ok()?.read(&mut head).ok()?;
    head.truncate(n);
    if let Some(at) = leading_at(&head) { return Some(at) }
    #[derive(serde::Deserialize)]
    struct Capture { at: f64 }
    kernel::fs::read::<Capture>(path).ok().flatten().map(|capture| capture.at)
}

/// ``_LEADING_AT``: ``{ ["agent": "<text>",] "at": <number> [,}]`` at the start.
fn leading_at(b: &[u8]) -> Option<f64> {
    let ws = |b: &[u8], mut i: usize| { while i < b.len() && b[i].is_ascii_whitespace() { i += 1 } i };
    let lit = |b: &[u8], i: usize, s: &[u8]| b.len() >= i + s.len() && &b[i..i + s.len()] == s;
    let mut i = 0;
    if b.first() != Some(&b'{') { return None }
    i = ws(b, i + 1);
    // optional "agent": "<string>",
    let save = i;
    let agent = (|| {
        let mut j = i;
        if !lit(b, j, b"\"agent\"") { return None }
        j = ws(b, j + 7);
        if b.get(j) != Some(&b':') { return None }
        j = ws(b, j + 1);
        if b.get(j) != Some(&b'"') { return None }
        j += 1;
        loop {
            match b.get(j)? { b'"' => break, b'\\' => j += 2, _ => j += 1 }
        }
        j = ws(b, j + 1);
        if b.get(j) != Some(&b',') { return None }
        Some(ws(b, j + 1))
    })();
    i = agent.unwrap_or(save);
    if !lit(b, i, b"\"at\"") { return None }
    i = ws(b, i + 4);
    if b.get(i) != Some(&b':') { return None }
    i = ws(b, i + 1);
    let start = i;
    if b.get(i) == Some(&b'-') { i += 1 }
    let digits = |b: &[u8], mut i: usize| { let s = i; while i < b.len() && b[i].is_ascii_digit() { i += 1 } (i, i > s) };
    let (j, any) = digits(b, i); if !any { return None } i = j;
    if b.get(i) == Some(&b'.') { let (j, any) = digits(b, i + 1); if any { i = j } }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut k = i + 1;
        if matches!(b.get(k), Some(b'+' | b'-')) { k += 1 }
        let (j, any) = digits(b, k); if any { i = j }
    }
    let number = std::str::from_utf8(&b[start..i]).ok()?;
    let after = ws(b, i);
    if !matches!(b.get(after), Some(b',' | b'}')) { return None }
    number.parse().ok()
}

/// A file's text; an OS error keeps its class (a missing file is the caller's choice).
pub(crate) fn read_text(path: &Path) -> crate::Result<String> {
    Ok(kernel::fs::read_text(path)?)
}

/// Create a directory, optionally creating parent directories and ignoring an existing directory.
pub(crate) fn make_directory(path: &Path, parents: bool, exist_ok: bool) -> crate::Result<()> {
    if parents && exist_ok {
        return Ok(kernel::fs::mkdirs(path)?);
    }
    if parents {
        if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            kernel::fs::mkdirs(parent)?;
        }
    }
    match std::fs::create_dir(path) {
        Err(error) if exist_ok && error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(error) => {
            let error = driver::Error::io(error, Some(path));
            Err(crate::Error::os_text(&error.class, error.to_string()))
        }
        Ok(()) => Ok(()),
    }
}

/// ``.prepare.lock`` in the workspace, held (non-blocking) for ``body``: Pending "fleet
/// image preparation is in progress" while another worker prepares it.
pub(crate) fn with_prepare_lock<T>(work: &Path, body: impl FnOnce() -> crate::Result<T>) -> crate::Result<T> {
    use std::os::unix::io::AsRawFd;
    let path = work.join(".prepare.lock");
    let file = std::fs::OpenOptions::new().append(true).create(true).open(&path)
        .map_err(|e| crate::Error::from(driver::errors::Error::io(e, Some(&path))))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::WouldBlock {
            return Err(crate::Error::class("Pending", crate::errkind::ErrorKind::Control, "fleet image preparation is in progress".to_string()));
        }
        return Err(crate::Error::from(driver::errors::Error::io(e, Some(&path))));
    }
    let _held = kernel::fs::Locked::held(file); // released, unlocked, when dropped
    body()
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn captures_are_read_from_their_leading_at_or_whole_and_windowed() {
        let dir = std::env::temp_dir().join(format!("captures-{}", std::process::id()));
        let agent = dir.join("requests/a-0");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("1.request.json"), r#"{"at": 1000.5, "body": "x"}"#).unwrap();
        std::fs::write(agent.join("2.request.json"), r#"{"agent": "a \"0\"", "at":999,"body":1}"#).unwrap();
        std::fs::write(agent.join("3.request.json"), r#"{"body": "y", "at": 1500}"#).unwrap();
        std::fs::write(agent.join("4.request.json"), r#"not json"#).unwrap();
        std::fs::write(agent.join("notes.txt"), r#"{"at": 1}"#).unwrap();
        assert_eq!(capture_at(&agent.join("1.request.json")), Some(1000.5));
        assert_eq!(capture_at(&agent.join("2.request.json")), Some(999.0));
        assert_eq!(capture_at(&agent.join("3.request.json")), Some(1500.0)); // not leading: whole file
        assert_eq!(capture_at(&agent.join("4.request.json")), None);
        // Files modified now are newer than any `since` in the past, so the window decides.
        assert_eq!(earliest_capture(&dir, 999.5, 2000.0), Some(1000.5));
        assert_eq!(earliest_capture(&dir, 900.0, 2000.0), Some(999.0));
        assert_eq!(earliest_capture(&dir, 1001.0, 1400.0), None);
        assert_eq!(earliest_capture(&dir.join("nothing-here"), 0.0, 2000.0), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
