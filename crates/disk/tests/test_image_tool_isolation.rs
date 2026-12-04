//! Verify that e2fsprogs on a guest-written image run confined (`images::image_tool`):
//! as an unprivileged uid with no capabilities and no new privileges, in their own
//! mount, network, IPC, UTS and PID namespaces, with CPU, memory, process and
//! file-size limits, reaching the image only through an inherited descriptor.
//! This runs the real helper on a scratch image, and `images::authorize` through it.
//!
//! Root, util-linux and e2fsprogs: opt-in, every test `#[ignore]`, and never on a
//! shared host. Everything is made below a new directory in the scratch
//! directory and removed afterwards:
//!
//!     sudo -n env MULTIPLET_IMAGE_TOOL_TESTS=1 MULTIPLET_IMAGE_TOOL_SCRATCH=/path/to/scratch \
//!         CARGO_TARGET_DIR=... cargo test --test test_image_tool_isolation -- --ignored
//!
//! Without the confinement (the tools run as root on the image's path), the identity,
//! namespace and limit checks of ``test_the_tool_runs_unprivileged_and_confined`` fail.

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use common::imagesys::*;
use multiplet_disk::errors::{Error, Result};
use multiplet_disk::images::{self, Images, Sys};

fn enabled() -> Option<String> {
    let scratch = std::env::var("MULTIPLET_IMAGE_TOOL_SCRATCH").ok().filter(|dir| !dir.is_empty());
    let on = std::env::var("MULTIPLET_IMAGE_TOOL_TESTS").as_deref() == Ok("1") && unsafe { libc::geteuid() } == 0 && scratch.is_some()
        && ["unshare", "setpriv", "prlimit", "mkfs.ext4", "e2fsck", "debugfs"].iter().all(|tool| which(tool));
    if !on {
        eprintln!("skipped: root only: MULTIPLET_IMAGE_TOOL_TESTS=1, MULTIPLET_IMAGE_TOOL_SCRATCH, util-linux, e2fsprogs");
        return None;
    }
    scratch
}

// Shell builtins only so we inspect the tool's own process limits and identity directly.
const PROBE: &str = r#"
while read key value rest; do
  case $key in Uid:|Gid:|Groups:|CapEff:|CapPrm:|CapBnd:|NoNewPrivs:) echo "$key $value";; esac
done < /proc/self/status
while read a b soft hard rest; do
  case "$a $b" in "Max processes") echo "nproc $soft";; esac
done < /proc/self/limits
echo "pid $$"
printf 'cpu '; ulimit -t
printf 'memory '; ulimit -v
while read line; do echo "net $line"; done < /proc/net/dev
test -w "$0" && echo "image writable"
test -r /etc/shadow && echo "shadow readable"
echo end
"#;

/// The host's own `Sys`, keeping the tools run on the image; a mount is refused.
#[derive(Default)]
struct RealSys {
    ran: Arc<Mutex<Vec<String>>>,
}

impl Sys for RealSys {
    fn mount(&self, _: &Path, mount: &Path) -> Result<()> {
        Err(Error::control(format!("{} is not to be mounted here", mount.display())))
    }

    fn unmount(&self, mount: &Path) -> Result<()> {
        images::HostSys.unmount(mount)
    }

    fn image_tool(&self, tool: &[&str], path: &Path, input: Option<&str>, timeout: f64) -> Result<(i32, String, String)> {
        self.ran.lock().unwrap().push(tool[0].into());
        images::HostSys.image_tool(tool, path, input, timeout)
    }
}

struct Isolation {
    dir: tempfile::TempDir,
    image: PathBuf,
}

fn set_up(scratch: &str) -> Isolation {
    let dir = tempfile::Builder::new().prefix("image-tool-").tempdir_in(scratch).unwrap();
    let image = dir.path().join("prepared.ext4");
    std::fs::File::create(&image).unwrap().set_len(64 << 20).unwrap();
    assert!(Command::new("mkfs.ext4").args(["-q", "-F"]).arg(&image).status().unwrap().success());
    std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o644)).unwrap(); // as a built image is (jail: root's, world-readable)
    Isolation { dir, image }
}

fn owner_and_mode(image: &Path) -> (u32, u32, u32) {
    let info = std::fs::metadata(image).unwrap();
    (info.uid(), info.gid(), info.permissions().mode() & 0o7777)
}

#[test]
#[ignore = "needs root: MULTIPLET_IMAGE_TOOL_TESTS=1 and MULTIPLET_IMAGE_TOOL_SCRATCH, in a disposable VM"]
fn test_the_tool_runs_unprivileged_and_confined() {
    let Some(scratch) = enabled() else { return };
    let test = set_up(&scratch);
    let images = Images::new(Arc::new(RealSys::default()));
    // sh -c PROBE <the image as /proc/self/fd/N>: the image is "$0".
    let (code, out, err) = images.image_tool(&["sh", "-c", PROBE], &test.image, None, multiplet_config::get().images.guest_tool_timeout_s).unwrap();
    let lines: Vec<&str> = out.lines().collect();
    let uid = images::IMAGE_TOOL_ID.to_string();
    assert!(lines.contains(&format!("Uid: {uid}").as_str()), "{out}{err}");
    assert!(lines.contains(&format!("Gid: {uid}").as_str()));
    assert!(lines.iter().any(|line| line.trim() == "Groups:")); // none
    for caps in ["CapEff", "CapPrm", "CapBnd"] {
        assert!(lines.contains(&format!("{caps}: 0000000000000000").as_str()));
    }
    assert!(lines.contains(&"NoNewPrivs: 1"));
    assert!(lines.contains(&"pid 1")); // its own PID namespace: no other process to see or signal
    assert!(lines.contains(&format!("cpu {}", multiplet_config::get().images.guest_tool_timeout_s as i64).as_str()));
    assert!(lines.contains(&format!("memory {}", (multiplet_config::get().images.guest_tool_memory_mib << 20) / 1024).as_str())); // KiB
    assert!(lines.contains(&format!("nproc {}", images::image_tool_nproc()).as_str()));
    let interfaces: Vec<&str> = lines.iter().filter(|line| line.starts_with("net ") && line.contains(':'))
        .map(|line| line.split(':').next().unwrap().split_whitespace().last().unwrap()).collect();
    assert_eq!(interfaces, vec!["lo"]); // its own network namespace
    // The image through its descriptor; none of root's own files.
    assert!(lines.contains(&"image writable"));
    assert!(!lines.contains(&"shadow readable"));
    assert_eq!(*lines.last().unwrap(), "end", "{out}{err}");
    assert_eq!(code, 0);
    // Given back as it was.
    assert_eq!(owner_and_mode(&test.image), (0, 0, 0o644));
}

#[test]
#[ignore = "needs root: MULTIPLET_IMAGE_TOOL_TESTS=1 and MULTIPLET_IMAGE_TOOL_SCRATCH, in a disposable VM"]
fn test_authorize_writes_the_key_through_the_confined_tools() {
    let Some(scratch) = enabled() else { return };
    let test = set_up(&scratch);
    let pubkey = test.dir.path().join("id_ed25519.pub");
    std::fs::write(&pubkey, "ssh-ed25519 AAAAC3Nza test@node\n").unwrap();
    let sys = Arc::new(RealSys::default());
    let images = Images::new(sys.clone());
    images.authorize(&test.image, &pubkey).unwrap();
    // Every tool on the image went through image_tool: e2fsck, then debugfs.
    assert_eq!(*sys.ran.lock().unwrap(), ["e2fsck", "debugfs"]);
    assert_eq!(images.entry(&test.image, "/home/agent/.ssh/authorized_keys", 100).unwrap(),
               Some((0o100600, 2500, 2500, b"ssh-ed25519 AAAAC3Nza\n".to_vec())));
    let fsck = Command::new("e2fsck").arg("-fn").arg(&test.image).output().unwrap();
    assert_eq!(fsck.status.code(), Some(0), "{}", String::from_utf8_lossy(&fsck.stdout));
    assert_eq!(owner_and_mode(&test.image), (0, 0, 0o644));
}

#[test]
#[ignore = "needs root: MULTIPLET_IMAGE_TOOL_TESTS=1 and MULTIPLET_IMAGE_TOOL_SCRATCH, in a disposable VM"]
fn test_a_tool_past_its_time_is_killed_with_everything_it_started() {
    let Some(scratch) = enabled() else { return };
    let test = set_up(&scratch);
    let images = Images::new(Arc::new(RealSys::default()));
    // Blocked, using no CPU: a new pseudo-terminal's master side, which nothing writes.
    let expired = images.image_tool(&["sh", "-c", "read line < /dev/ptmx"], &test.image, None, 2.0).unwrap_err();
    assert!(matches!(expired, Error::Timeout { .. }), "{expired:?}");
    // No process of the tool's uid is left.
    let mut left = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(st) = std::fs::metadata(entry.path()) {
                if st.uid() == images::IMAGE_TOOL_ID {
                    left.push(name);
                }
            }
        }
    }
    assert_eq!(left, Vec::<String>::new());
    assert_eq!(std::fs::metadata(&test.image).unwrap().uid(), 0);
}
