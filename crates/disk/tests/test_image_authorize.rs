//! Image SSH authorization tests.
//!
//! These tests read their ext4 images with the native userspace image reader.

mod common;


use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use common::imagesys::*;
use multiplet_disk::images::{self, Images};
use multiplet_disk::system::{self, RunOptions};


fn strings(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|a| a.to_string()).collect()
}

fn run(argv: &[&str]) -> String {
    system::run(&strings(argv), &RunOptions::default()).unwrap()
}

/// images.authorize writes a fleet's SSH key into its image without mounting
/// it: a loop mount's slow release under load made reusing an image take minutes.
struct AuthorizeFixture {
    _temp: tempfile::TempDir,
    image: PathBuf,
    pubkey: PathBuf,
    tools: Arc<Mutex<Vec<String>>>,
    images: Images,
    sys: Arc<FakeSys>,
}

impl AuthorizeFixture {
    fn new() -> Option<Self> {
        require("mkfs.ext4");
        require("debugfs");
        let temp = scratch();
        let image = temp.path().join("prepared.ext4");
        std::fs::File::create(&image).unwrap().set_len(32 << 20).unwrap();
        assert!(Command::new("mkfs.ext4").args(["-q", "-F"]).arg(&image).status().unwrap().success());
        let pubkey = temp.path().join("id_ed25519.pub");
        let tools: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sys = FakeSys::default();
        let log = tools.clone();
        set(&sys.image_tool, Box::new(move |argv: &[&str], image: &Path, input: Option<&str>, _timeout: f64| {
            log.lock().unwrap().push(argv.join(" "));
            unconfined(argv, image, input)
        }));
        let (images, sys) = images_over(sys);
        Some(AuthorizeFixture { _temp: temp, image, pubkey, tools, images, sys })
    }

    fn image(&self) -> String {
        self.image.to_string_lossy().into_owned()
    }

    fn key(&self) -> (String, bool) {
        let text = run(&["debugfs", "-R", "cat /home/agent/.ssh/authorized_keys", &self.image()]);
        let stat = run(&["debugfs", "-R", "stat /home/agent/.ssh/authorized_keys", &self.image()]).split_whitespace().collect::<Vec<_>>().join(" ");
        (text, stat.contains("Mode: 0600") && stat.contains("User: 2500 Group: 2500"))
    }
}

#[test]
fn test_the_key_is_written_and_replaced_without_a_mount() {
    let Some(test) = AuthorizeFixture::new() else { return };
    // The key's comment (ssh-keygen's default names the machine that made it) is left out.
    for (text, line) in [("ssh-ed25519 AAAA root@node-name\n", "ssh-ed25519 AAAA\n"), ("ssh-ed25519 BBBB \n", "ssh-ed25519 BBBB\n")] {
        std::fs::write(&test.pubkey, text).unwrap();
        test.images.authorize(&test.image, &test.pubkey).unwrap();
        assert_eq!(test.key(), (line.to_string(), true));
    }
    let fsck = Command::new("e2fsck").arg("-fn").arg(&test.image).output().unwrap();
    assert_eq!(fsck.status.code(), Some(0), "{}", String::from_utf8_lossy(&fsck.stdout));
}

#[test]
fn test_an_unreplayed_journal_is_replayed_first() {
    // A 64-agent fleet: every guest failed 'Cannot open root device' (EROFS).
    let Some(test) = AuthorizeFixture::new() else { return };
    run(&["debugfs", "-w", "-R", "feature needs_recovery", &test.image()]);
    std::fs::write(&test.pubkey, "ssh-ed25519 AAAA test\n").unwrap();
    test.images.authorize(&test.image, &test.pubkey).unwrap();
    assert!(!run(&["dumpe2fs", "-h", &test.image()]).contains("needs_recovery"));
}

#[test]
fn test_a_leftover_loop_mount_is_removed_first() {
    let Some(test) = AuthorizeFixture::new() else { return };
    std::fs::write(&test.pubkey, "ssh-ed25519 AAAA test\n").unwrap();
    let mount = test.image.with_file_name("mount");
    test.sys.mounted.lock().unwrap().insert(mount.clone());
    let log = test.tools.clone();
    set(&test.sys.unmount, Box::new(move |_: &Path| {
        log.lock().unwrap().push("umount".into());
        Ok(())
    }));
    test.images.authorize(&test.image, &test.pubkey).unwrap();
    assert_eq!(test.tools.lock().unwrap()[0], "umount");
    assert_eq!(*test.sys.calls.lock().unwrap(), vec![format!("unmount {}", mount.display())]);
    assert!(test.sys.mounted.lock().unwrap().is_empty());
}

#[test]
fn test_a_key_path_left_as_a_huge_directory_is_refused_without_reading_it() {
    // A setup script (root in its VM) leaves the key's path as a directory of terabyte
    // length: ``rm`` and ``write`` fail, ``sif mode`` makes it a regular file, and reading
    // it back with ``debugfs cat`` streamed that many zeros into the node's process.
    let Some(test) = AuthorizeFixture::new() else { return };
    let script: String = ["mkdir /home", "mkdir /home/agent", "mkdir /home/agent/.ssh", "mkdir /home/agent/.ssh/authorized_keys",
                          "sif /home/agent/.ssh/authorized_keys size 0x20000000000"].iter().map(|c| format!("{c}\n")).collect();
    system::run(&strings(&["debugfs", "-w", "-f", "-", &test.image()]), &RunOptions { input: Some(script), ..Default::default() }).unwrap();
    std::fs::write(&test.pubkey, "ssh-ed25519 AAAA test\n").unwrap();
    let error = test.images.authorize(&test.image, &test.pubkey).unwrap_err();
    assert!(error.is_control() && error.to_string().contains("could not write the fleet key"), "{error:?}");
    // Every tool run on the image is a confined one, and none reads a file out of it.
    assert_eq!(*test.tools.lock().unwrap(), vec!["e2fsck -E journal_only -y", "debugfs -w -f -"]);
}

#[test]
fn test_a_tools_output_is_kept_to_its_bound() {
    let out = system::run(&strings(&["head", "-c", "5000000", "/dev/zero"]), &RunOptions { limit: Some(4096), ..Default::default() }).unwrap();
    assert_eq!(out.len(), 4096);
}

#[test]
fn test_a_key_that_did_not_land_fails() {
    let Some(test) = AuthorizeFixture::new() else { return };
    std::fs::write(&test.pubkey, "ssh-ed25519 AAAA test\n").unwrap();
    set(&test.sys.image_tool, Box::new(|argv: &[&str], image: &Path, input: Option<&str>, _timeout: f64| {
        if argv[..2] == ["debugfs", "-w"] { Ok((0, String::new(), String::new())) } else { unconfined(argv, image, input) }
    }));
    assert!(test.images.authorize(&test.image, &test.pubkey).unwrap_err().is_control());
}

// ---------------------------------------------------------------- Image tool confinement
// e2fsprogs parse a guest-written filesystem: images.image_tool runs them confined.
// The command and environment it builds are checked here; test_image_tool_isolation
// runs the real one as root.

#[test]
fn test_the_tool_runs_unprivileged_in_its_own_namespaces_with_limits() {
    let argv = images::image_tool_argv(&["debugfs", "-w", "-f", "-"], 7, 1 << 30, 300.0).unwrap();
    let cut = |argv: &[String]| -> (Vec<String>, Vec<String>) {
        let at = argv.iter().position(|a| a == "--").unwrap();
        (argv[..at].to_vec(), argv[at + 1..].to_vec())
    };
    let (sandbox, rest) = cut(&argv);
    assert_eq!(sandbox[0], "unshare");
    let propagation = sandbox.iter().position(|a| a == "--propagation").map(|at| sandbox[at + 1].as_str());
    assert_eq!(propagation, Some("slave"), "the machine's unmounts reach the tool's copy of the mount table");
    for flag in ["--mount", "--net", "--ipc", "--uts", "--pid", "--fork", "--kill-child", "--mount-proc"] {
        assert!(sandbox.contains(&flag.to_string()), "{flag}");
    }
    let (drop, rest) = cut(&rest);
    let uid = images::IMAGE_TOOL_ID;
    assert_eq!(drop, vec!["setpriv".to_string(), format!("--reuid={uid}"), format!("--regid={uid}"), "--clear-groups".into(),
                          "--inh-caps=-all".into(), "--bounding-set=-all".into(), "--no-new-privs".into(), "--pdeathsig=KILL".into()]);
    assert!(uid > 65535);
    let (limits, tool) = cut(&rest);
    let nproc = images::image_tool_nproc();
    assert!((32..=1024).contains(&nproc), "image_tool_nproc={nproc} must stay bounded");
    assert_eq!(limits, vec!["prlimit".to_string(), "--cpu=300".into(), format!("--as={}", (multiplet_config::get().images.guest_tool_memory_mib << 20)), "--core=0".into(),
                            format!("--nproc={nproc}"), format!("--fsize={}", 1u64 << 30)]);
    // The image only as the inherited descriptor.
    assert_eq!(tool, strings(&["debugfs", "-w", "-f", "-", "/proc/self/fd/7"]));
}


#[test]
fn test_a_directory_or_symlink_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(temp.path(), &link).unwrap();
    // The host's own tool, as this user: refused at the open, before anything needs root.
    use multiplet_disk::images::Sys;
    assert!(images::HostSys.image_tool(&["e2fsck"], &link, None, multiplet_config::get().images.guest_tool_timeout_s).unwrap_err().is_os());
}

// ---------------------------------------------------------------- Key comment stripping
// ssh-keygen's default comment is ``user@<machine name>``, and a fleet's public key is
// written into every one of its VMs.

#[test]
fn test_a_fleet_key_has_no_comment() {
    require("ssh-keygen");
    let temp = tempfile::tempdir().unwrap();
    let images = Images::default();
    images.keys(temp.path()).unwrap();
    let public = std::fs::read_to_string(temp.path().join("keys/id_ed25519.pub")).unwrap();
    assert_eq!(public.split_whitespace().count(), 2, "{public}");
    assert!(!public.contains('@'));
}

#[test]
fn test_a_key_made_with_a_comment_is_authorized_without_it() {
    let temp = tempfile::tempdir().unwrap();
    let public = temp.path().join("id_ed25519.pub");
    std::fs::write(&public, "ssh-ed25519 AAAAC3Nza root@node-name\n").unwrap();
    assert_eq!(images::authorized_line(&public).unwrap(), "ssh-ed25519 AAAAC3Nza\n");
}
