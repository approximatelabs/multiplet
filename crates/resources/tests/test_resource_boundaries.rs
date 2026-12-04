//! Resource boundary checks: ownership and pure policy modules must not acquire
//! host I/O or control-plane dependencies by accident.

use std::path::PathBuf;

fn sources() -> Vec<(String, String)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if path.extension().map(|e| e == "rs").unwrap_or(false) {
                found.push((
                    path.strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .to_string(),
                    std::fs::read_to_string(&path).unwrap(),
                ));
            }
        }
    }
    found.sort();
    found
}

/// The code of a source file: its lines without comments.
fn code(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn test_pure_policy_has_no_host_or_control_plane_dependency() {
    // Pure resource policy modules (`model`, `policy`) must not use the
    // filesystem, processes, SQLite, paths, or this crate's host modules.
    let banned = [
        "std::fs",
        "std::process",
        "std::path",
        "std::os",
        "rusqlite",
        "libc::",
        "crate::host",
        "crate::system",
        "crate::enforce",
        "crate::observe",
        "crate::manager",
        "crate::ledger",
        "crate::writes",
        "crate::memory",
        "crate::placement",
        "crate::admission",
    ];
    let mut offenders = Vec::new();
    for (name, text) in sources() {
        if name != "model.rs" && name != "policy.rs" {
            continue;
        }
        let text = code(&text);
        for (number, line) in text.lines().enumerate() {
            if banned.iter().any(|b| line.contains(b)) {
                offenders.push(format!("{name}:{}", number + 1));
            }
        }
    }
    assert_eq!(offenders, Vec::<String>::new());
}
