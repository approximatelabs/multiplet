//! A node's run folder layout as packing and restores read it.
use multiplet_kernel::run_layout;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// Agents nest their volumes deeper than PATH_MAX: the kernel is handed at most this
/// many bytes of a path at a time.
pub const LONG: usize = 3072;

/// The archive escapes each byte of a filesystem name that is not valid UTF-8 as `\xHH`,
/// and the backslash of `\xHH` text that is part of the name as `\x5c`, so that
/// `restore::run_path` gives back every name exactly. (A packer before this wrote such
/// text as it was, and its name came back with the text decoded. The decoder did not
/// change: an older release restores what this one writes.)
pub fn archive_name(path: &Path) -> String {
    use std::fmt::Write;
    let mut name = String::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        let mut rest = chunk.valid();
        while let Some(at) = rest.find('\\') {
            name.push_str(&rest[..at]);
            let after = rest[at + 1..].as_bytes();
            let hex = |b: &u8| b.is_ascii_digit() || (b'a'..=b'f').contains(b);
            let escape_like = after.len() >= 3 && after[0] == b'x' && after[1..3].iter().all(hex);
            name.push_str(if escape_like { "\\x5c" } else { "\\" });
            rest = &rest[at + 1..];
        }
        name.push_str(rest);
        for byte in chunk.invalid() {
            write!(name, "\\x{byte:02x}").unwrap();
        }
    }
    name
}

/// A name the kernel resolves for ``path`` however long it is, valid
/// while the value lives (it holds the opened parent).
pub struct Short {
    pub path: PathBuf,
    /// The opened parent a long path is reached through (held while the name is used).
    pub parent: Option<File>,
}

pub fn short(path: &Path) -> std::io::Result<Short> {
    if path.as_os_str().as_bytes().len() <= LONG {
        return Ok(Short { path: path.into(), parent: None });
    }
    let fd_path = |f: &File| PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()));
    let mut parent = File::open(if path.is_absolute() { "/" } else { "." })?;
    let mut chunk = PathBuf::new();
    for part in path.parent().unwrap_or(Path::new("")).components() {
        if part == Component::RootDir {
            continue;
        }
        if !chunk.as_os_str().is_empty() && chunk.as_os_str().len() + part.as_os_str().len() + 1 > LONG {
            parent = File::open(fd_path(&parent).join(&chunk))?;
            chunk.clear();
        }
        chunk.push(part);
    }
    if !chunk.as_os_str().is_empty() {
        parent = File::open(fd_path(&parent).join(chunk))?;
    }
    let name = path.file_name().ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    Ok(Short { path: fd_path(&parent).join(name), parent: Some(parent) })
}

/// The fleet's network capture records: the connection log every fleet writes, and the
/// egress proxy's directory.
pub const CAPTURE_RECORDS: [&str; 2] = ["network/connections.log", "network/egress"];

/// An older segment's suffix, ``.<n>`` with n >= 1.
fn segment(suffix: &str) -> bool {
    let Some(digits) = suffix.strip_prefix('.') else { return false };
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) && !digits.starts_with('0')
}

/// Those of ``records`` in run folder ``root`` that
/// exist, each with every older segment of it, as run-folder paths.
pub fn capture_records(root: &Path, records: &[&str]) -> std::io::Result<Vec<String>> {
    let mut found = vec![];
    for record in records {
        let path = root.join(record);
        if path.exists() || std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            found.push(record.to_string());
        }
        let parent = path.parent().unwrap_or(root);
        if parent.is_dir() {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let mut older: Vec<String> = vec![];
            for entry in std::fs::read_dir(parent)? {
                let other = entry?.file_name().to_string_lossy().into_owned();
                if let Some(suffix) = other.strip_prefix(&name) {
                    if segment(suffix) {
                        older.push(format!("{record}{suffix}"));
                    }
                }
            }
            older.sort();
            found.extend(older);
        }
    }
    Ok(found)
}

/// Walk `top` top down for trees of arbitrary depth, passing `(folder, subdirs, names)`
/// with `subdirs` containing real directories (symlinks are never followed). `visit` may
/// prune `subdirs`; a directory that cannot be listed is passed to `onerror`.
pub fn walk(top: &Path, onerror: &mut dyn FnMut(&Path, std::io::Error),
            visit: &mut dyn FnMut(&Path, &mut Vec<std::ffi::OsString>, &[std::ffi::OsString]) -> std::io::Result<()>) -> std::io::Result<()> {
    let mut stack = vec![top.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let (mut subdirs, mut names) = (vec![], vec![]);
        let listed = (|| {
            let reachable = short(&folder)?;
            for entry in std::fs::read_dir(&reachable.path)? {
                let entry = entry?;
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir { subdirs.push(entry.file_name()) } else { names.push(entry.file_name()) }
            }
            Ok::<_, std::io::Error>(())
        })();
        if let Err(e) = listed {
            onerror(&folder, e);
            continue;
        }
        visit(&folder, &mut subdirs, &names)?;
        stack.extend(subdirs.iter().rev().map(|d| folder.join(d)));
    }
    Ok(())
}

/// Run-folder paths that never leave the node: the fleet's SSH keys, its base images and
/// the holds on its mounts (run_storage `HOLDS`).
pub const HIDDEN: [&str; 4] = ["keys", "images", "holds", "ingress-last-seen"];
/// Written at a run's first harness start: the run is guarded against internal-address exposure.
pub const ADDRESS_GUARD: &str = "runtime/address-guard.json";
/// Of each VM's folder, what leaves the node: its console.
pub const VM_RECORDS: [&str; 1] = ["console.log"];

/// ``path`` is ``record``, one of its older segments, or below it.
pub fn member(path: &str, record: &str) -> bool {
    path == record || path.starts_with(&format!("{record}/"))
        || path.strip_prefix(record).is_some_and(segment)
}

/// ``NODE_FOLDERS``: of each node folder, the members that leave the node.
fn node_folder(top: &str) -> Option<&'static [&'static str]> {
    match top {
        "runtime" => Some(&["runtime/models.json", ADDRESS_GUARD]),
        "network" => Some(&CAPTURE_RECORDS),
        _ => None,
    }
}

/// Whether a run-folder path never leaves the node (never packed,
/// indexed, listed or served).
pub fn hidden(path: &str) -> bool {
    let path = path.trim_matches('/');
    let (top, inside) = path.split_once('/').unwrap_or((path, ""));
    if !inside.is_empty() {
        if let Some(members) = node_folder(top) {
            return !members.iter().any(|m| member(path, m));
        }
    }
    if top == "vms" {
        let rest = inside.split_once('/').map(|(_, r)| r).unwrap_or("");
        return !rest.is_empty() && !VM_RECORDS.iter().any(|m| member(rest, m));
    }
    HIDDEN.iter().any(|h| path == *h || path.starts_with(&format!("{h}/")))
}

pub fn rewritten(path: &str) -> bool {
    if matches!(path, "current.json" | "runtime/models.json") || path.starts_with("history/") {
        return true;
    }
    if matches!(run_layout::instance_file(path), Some((_, "agent.json" | "instance.json"))) {
        return true;
    }
    let mut parts = path.split('/');
    matches!((parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("vms"), Some(_), Some("console.log"), None))
}

/// Absolute paths to redact from records, in longest-first order. An alias can
/// appear in records even when the snapshot was packed from its canonical path.
pub struct HostPaths(Vec<(Vec<u8>, usize)>);

impl HostPaths {
    pub fn new(runs: &[&Path], node: Option<&Path>) -> io::Result<Self> {
        let mut named = std::collections::BTreeMap::new();
        for (paths, kind) in [(runs, 0), (node.as_slice(), 1)] {
            for path in paths {
                let absolute = std::path::absolute(path)?;
                for form in [Some(absolute), path.canonicalize().ok()].into_iter().flatten() {
                    if form != Path::new("/") {
                        named.insert(form.as_os_str().as_bytes().to_vec(), kind);
                    }
                }
            }
        }
        let mut named: Vec<_> = named.into_iter().collect();
        named.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
        Ok(Self(named))
    }

    fn replace(&self, bytes: &[u8], out: &mut impl Write, tokens: &[String; 2], counts: &mut [u64; 2]) -> io::Result<()> {
        let name_byte = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-');
        let mut from = 0;
        let mut scan = 0;
        while let Some(next) = bytes[scan..].iter().position(|&b| b == b'/') {
            let at = scan + next;
            scan = at + 1;
            if at > 0 && (bytes[at - 1] == b'/' || name_byte(bytes[at - 1])) {
                continue;
            }
            if let Some((matched, kind)) = self.0.iter().find(|(path, _)| {
                bytes[at..].starts_with(path)
                    && !bytes.get(at + path.len()).copied().is_some_and(name_byte)
            }) {
                out.write_all(&bytes[from..at])?;
                out.write_all(tokens[*kind].as_bytes())?;
                counts[*kind] += 1;
                from = at + matched.len();
                scan = from;
            }
        }
        out.write_all(&bytes[from..])
    }

    /// Stream a record to private staging and return the substitutions needed
    /// by restore. Tokens present literally in the source retain their meaning.
    pub fn hide(&self, source: &mut File, output: &mut File, progress: impl Fn()) -> io::Result<Vec<(String, u64)>> {
        use std::collections::HashSet;
        use std::sync::LazyLock;
        static TOKEN: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
            regex::bytes::Regex::new(r"<(?:run|node)(?:-[0-9]+)?>").expect("host token pattern")
        });
        let run = |source: &mut File, output: &mut File, tokens: &[String; 2], mut seen: Option<&mut HashSet<Vec<u8>>>| {
            let mut buffer = Vec::new();
            let mut source = BufReader::new(source);
            let mut counts = [0, 0];
            while source.read_until(b'\n', &mut buffer)? != 0 {
                progress();
                if let Some(found) = seen.as_deref_mut() {
                    found.extend(TOKEN.find_iter(&buffer).map(|m| m.as_bytes().to_vec()));
                }
                self.replace(&buffer, output, tokens, &mut counts)?;
                buffer.clear();
            }
            Ok::<_, io::Error>(counts)
        };
        let names = ["run", "node"];
        let mut tokens = names.map(|name| format!("<{name}>"));
        let mut seen = HashSet::new();
        let mut counts = run(source, output, &tokens, Some(&mut seen))?;
        if tokens.iter().any(|token| seen.contains(token.as_bytes())) {
            for (name, token) in names.iter().zip(&mut tokens) {
                let mut index = 2;
                while seen.contains(token.as_bytes()) {
                    *token = format!("<{name}-{index}>");
                    index += 1;
                }
            }
            source.seek(SeekFrom::Start(0))?;
            output.seek(SeekFrom::Start(0))?;
            output.set_len(0)?;
            counts = run(source, output, &tokens, None)?;
        }
        Ok(tokens.into_iter().zip(counts).filter(|(_, count)| *count > 0).collect())
    }

    pub fn hide_text(&self, text: &str) -> String {
        let mut output = Vec::new();
        self.replace(text.as_bytes(), &mut output, &["<run>".into(), "<node>".into()], &mut [0, 0])
            .expect("write to memory");
        String::from_utf8_lossy(&output).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn rewrites_only_whole_paths_and_preserves_literal_tokens() {
        let places = HostPaths::new(&[Path::new("/host/project")], Some(Path::new("/host"))).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"<run> /host/project/a /host/tools x/host/project /hosted\n").unwrap();
        file.rewind().unwrap();
        let mut output = tempfile::tempfile().unwrap();
        let tokens = places.hide(&mut file, &mut output, || {}).unwrap();
        assert_eq!(tokens, [("<run-2>".to_string(), 1), ("<node>".to_string(), 1)]);
        output.rewind().unwrap();
        let mut data = String::new();
        output.read_to_string(&mut data).unwrap();
        assert_eq!(data, "<run> <run-2>/a <node>/tools x/host/project /hosted\n");
    }
}
