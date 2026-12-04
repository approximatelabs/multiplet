//! The image tests' `Sys`, for a test without root: a loop mount is the plain directory
//! (kept as mounted until unmounted), an unmount can be answered by a hook, and the image
//! tool runs unconfined unless a hook answers it.
#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use multiplet_disk::errors::Result;
use multiplet_disk::images::{Images, Sys};

type Hook<F> = Mutex<Option<Box<F>>>;

#[derive(Default)]
pub struct FakeSys {
    pub mounted: Mutex<HashSet<PathBuf>>,
    /// Every mount and unmount, in order (`mount <path>`, `unmount <path>`).
    pub calls: Mutex<Vec<String>>,
    pub unmount: Hook<dyn FnMut(&Path) -> Result<()> + Send>,
    pub image_tool: Hook<dyn FnMut(&[&str], &Path, Option<&str>, f64) -> Result<(i32, String, String)> + Send>,
}

impl Sys for FakeSys {
    fn mount(&self, _image: &Path, mount: &Path) -> Result<()> {
        self.calls.lock().unwrap().push(format!("mount {}", mount.display()));
        self.mounted.lock().unwrap().insert(mount.to_path_buf());
        Ok(())
    }

    fn unmount(&self, mount: &Path) -> Result<()> {
        if !self.mounted.lock().unwrap().contains(mount) {
            return Ok(());
        }
        self.calls.lock().unwrap().push(format!("unmount {}", mount.display()));
        if let Some(hook) = self.unmount.lock().unwrap().as_mut() {
            hook(mount)?;
        }
        self.mounted.lock().unwrap().remove(mount);
        Ok(())
    }

    fn image_tool(&self, tool: &[&str], image: &Path, input: Option<&str>, timeout: f64) -> Result<(i32, String, String)> {
        match self.image_tool.lock().unwrap().as_mut() {
            Some(hook) => hook(tool, image, input, timeout),
            None => unconfined(tool, image, input),
        }
    }
}

pub fn set<F: ?Sized>(hook: &Hook<F>, value: Box<F>) {
    *hook.lock().unwrap() = Some(value);
}

/// ``Images`` over ``sys``, and ``sys`` to look at afterwards.
pub fn images_over(sys: FakeSys) -> (Images, Arc<FakeSys>) {
    let sys = Arc::new(sys);
    (Images::new(sys.clone()), sys)
}

/// A directory for files of some size (a filesystem image): under the build's own
/// directory on the scratch disk, never on the memory disk /tmp.
pub fn scratch() -> tempfile::TempDir {
    let base = std::env::var_os("MULTIPLET_REFLINK_SCRATCH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")));
    std::fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

/// Check whether `tool` is present on `PATH`.
pub fn which(tool: &str) -> bool {
    std::env::var("PATH").unwrap_or_default().split(':').any(|dir| Path::new(dir).join(tool).is_file())
}


/// Fail, naming it, when a tool a test needs is not installed.
pub fn require(tool: &str) {
    assert!(which(tool), "this test needs `{tool}` (e2fsprogs) on PATH");
}

/// A real ext4 image of `size_mib` MiB at `image` holding the tree at `tree` (as the
/// current user: `mkfs.ext4 -d`).
pub fn ext4_image(image: &Path, tree: &Path, size_mib: u64) {
    require("mkfs.ext4");
    std::fs::File::create(image).unwrap().set_len(size_mib << 20).unwrap();
    let out = std::process::Command::new("mkfs.ext4").args(["-q", "-F", "-d"]).arg(tree).arg(image).output().unwrap();
    assert!(out.status.success(), "mkfs.ext4: {}", String::from_utf8_lossy(&out.stderr));
}

/// images.image_tool without its confinement (which needs root; the real one is
/// tested by test_image_tool_isolation): the tool on the image's path.
pub fn unconfined(tool: &[&str], image: &Path, input: Option<&str>) -> Result<(i32, String, String)> {
    use std::io::Write;
    let mut child = Command::new(tool[0]).args(&tool[1..]).arg(image)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    if let Some(input) = input {
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    }
    let done = child.wait_with_output().unwrap();
    Ok((done.status.code().unwrap_or(-1), String::from_utf8_lossy(&done.stdout).into_owned(), String::from_utf8_lossy(&done.stderr).into_owned()))
}

/// Wait until no process has `path` among its arguments (a cp reading a FIFO is gone).
pub fn wait_for_no_process_naming(path: &Path) {
    let named = || std::fs::read_dir("/proc").unwrap().flatten().any(|p| std::fs::read(p.path().join("cmdline"))
        .is_ok_and(|c| c.windows(path.as_os_str().len()).any(|w| w == path.as_os_str().as_encoded_bytes())));
    while named() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
