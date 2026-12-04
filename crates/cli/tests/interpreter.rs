use regex::Regex;
use std::{fs, path::Path};

#[test]
fn shipped_targets_are_native() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let bindings = Regex::new(concat!(
        r"(?i)\b(?:pyo3[\w-]*|(?:lib)?python(?:[23][\d.]*)?(?:[-_]sys)?|",
        r"cpython[\w-]*|rustpython[\w-]*|pyembed|pythonize|inline-python|pyoxidizer)\b"
    ))
    .unwrap();
    // The lock file is the workspace's (Cargo.lock).
    for (name, path) in [("Cargo.toml", root.join("Cargo.toml")), ("Cargo.lock", root.join("../../Cargo.lock"))] {
        let data = fs::read_to_string(path).unwrap();
        assert!(
            !bindings.is_match(&data),
            "interpreter dependency in {name}"
        );
    }
    let launch = Regex::new(concat!(
        r"\b(?:process\s*::\s*(?:\{[^}]*\b)?Command\b|Command\s*::\s*new|",
        r"(?:execv\w*|execl\w*|posix_spawn\w*|popen|system)\s*\()"
    ))
    .unwrap();
    let abi = Regex::new(r#"(?i)\blibpython|\bPy_(?:Initialize|Run|Import|Main|Config)\w*|\bPyImport_\w*|\bPyRun_\w*|#![^\n]*\bpython\d*\b"#).unwrap();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if !["tests", "tools", "target", ".git"]
                    .iter()
                    .any(|n| path == root.join(n))
                {
                    dirs.push(path);
                }
                continue;
            }
            let ext = path.extension().and_then(|x| x.to_str());
            assert!(
                !matches!(ext, Some("py" | "pyc" | "pyo")),
                "shipped interpreter script {}",
                path.display()
            );
            if matches!(ext, Some("rs" | "c" | "h" | "cc" | "cpp" | "sh")) {
                let code = fs::read_to_string(&path).unwrap();
                assert!(
                    !abi.is_match(&code),
                    "interpreter ABI in {}",
                    path.display()
                );
                let code = if path == root.join("src/commands.rs") {
                    // The node operator launches the ELF sibling in the same package.
                    assert!(code.contains(r#"std::env::current_exe()?.with_file_name("multiplet-node")"#));
                    assert!(code.contains(r#"&header != b"\x7fELF""#));
                    code.replacen("std::process::Command::new(node).args(argv).status()?", "", 1)
                } else {
                    code
                };
                assert!(!launch.is_match(&code), "process launcher in {}; verify its command and arguments before extending this guard",path.display());
            }
        }
    }
    println!(
        "Cargo.toml, Cargo.lock and shipped source: no interpreter dependencies and only the packaged node launcher"
    );
}
