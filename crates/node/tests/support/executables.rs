//! Executables the release-tree tests write and then run.
use std::path::Path;
use std::process::Command;

/// Write an executable script from a child process. Written here, its open write handle
/// could be inherited by a fork in another test thread until that child execs, and running
/// the script then fails with ETXTBSY (text file busy); the child's handle dies with it.
pub fn write_executable(path: &Path, script: &str) {
    use std::io::Write as _;
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success(), "could not write {}", path.display());
}
