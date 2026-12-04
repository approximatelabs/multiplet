//! Verify that the fleet SSH key stays out of the content-addressed image store.
//!
//! The invariant: a stored tag's bytes are fleet-INDEPENDENT (bytes == hash), and
//! each fleet's key is applied only to its OWN per-fleet prepared.ext4. base_copy no
//! longer bakes a key; the fresh-build path publishes key-free bytes and then calls
//! authorize() on the per-fleet copy, mirroring the reuse path.

mod common;

use std::path::Path;

use common::imagesys::*;
use multiplet_disk::images;

#[test]
fn test_base_copy_does_not_bake_any_authorized_keys() {
    // Regression guard: base_copy must not write a fleet key into the image it
    // produces for the store. Check the function's source without comments: no
    // string names the pubkey or the guest authorized_keys path, and it never
    // calls authorize -- authorize() is the only path a key gets into an image.
    let source = include_str!("../src/images.rs");
    let start = source.find("    pub fn base_copy(").expect("base_copy");
    let end = start + source[start..].find("\n    }\n").expect("the end of base_copy");
    let code: String = source[start..end].lines().filter(|line| !line.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
    assert!(code.contains("--reflink=always"), "the body of base_copy was not found");
    assert!(!code.contains("authorized_keys"));
    assert!(!code.contains("id_ed25519"));
    assert!(!code.contains("authorize"));
}


// ---------------------------------------------------------------- Atomic store copy
// B10: an interrupted copy never leaves a truncated image under the final name.

struct Copy {
    temp: tempfile::TempDir,
}

impl Copy {
    fn set_up() -> Self {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("prepared.ext4"), b"ext4".repeat(1024)).unwrap();
        Copy { temp }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn source(&self) -> std::path::PathBuf {
        self.root().join("prepared.ext4")
    }
}

fn partials(directory: &Path) -> Vec<String> {
    // target.parent.glob(".*.partial")
    std::fs::read_dir(directory).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.') && name.ends_with(".partial") && name.len() >= ".".len() + ".partial".len()).collect()
}

#[test]
fn test_copy_publishes_complete_bytes_once() {
    let test = Copy::set_up();
    let target = test.root().join("store/tag/root.ext4");
    let images = images::Images::default();
    assert!(images.copy_atomic(&test.source(), &target, 600.0).unwrap());
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(test.source()).unwrap());
    assert!(!images.copy_atomic(&test.source(), &target, 600.0).unwrap());
    assert_eq!(partials(target.parent().unwrap()), Vec::<String>::new());
}

#[test]
fn test_interrupted_copy_leaves_no_target_and_the_next_one_completes() {
    let test = Copy::set_up();
    let target = test.root().join("store/tag/root.ext4");
    let images = images::Images::default();
    // cp fails (its source is not there yet): no target and no partial left.
    let error = images.copy_atomic(&test.root().join("missing.ext4"), &target, 600.0).unwrap_err();
    assert!(error.is_control() && error.to_string().contains("cp failed"), "{error:?}");
    assert!(!target.exists());
    assert_eq!(partials(target.parent().unwrap()), Vec::<String>::new());
    images.copy_atomic(&test.source(), &target, 600.0).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(test.source()).unwrap());
}

/// The fleet key is in the fleet's own copy, never in the stored tag's bytes.
#[test]
fn test_publish_and_reuse_copy_atomically() {
    require("ssh-keygen");
    let test = scratch();
    let root = test.path();
    let (built, reused) = (root.join("built"), root.join("reused"));
    std::fs::create_dir_all(built.join("images/base")).unwrap();
    std::fs::create_dir(root.join("empty")).unwrap();
    ext4_image(&built.join("images/base/prepared.ext4"), &root.join("empty"), 8);
    std::fs::write(built.join("images/base/prepared.json"), r#"{"base": "golden"}"#).unwrap();
    let store = root.join("image-store/tag");
    let (images, _sys) = images_over(FakeSys::default());
    images.publish_to_store(&built, "base", &store).unwrap();
    let stored = std::fs::read(store.join("root.ext4")).unwrap();
    assert_eq!(stored, std::fs::read(built.join("images/base/prepared.ext4")).unwrap());
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(store.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest, serde_json::json!({"image": "base", "metadata": {"base": "golden"}}));
    images.reuse_from_store(&reused, "base", &store).unwrap();
    let copy = reused.join("images/base/prepared.ext4");
    let public = std::fs::read_to_string(reused.join("keys/id_ed25519.pub")).unwrap();
    let key = images.entry(&copy, "/home/agent/.ssh/authorized_keys", 4096).unwrap().expect("the fleet key");
    assert_eq!(String::from_utf8(key.3).unwrap(), images::authorized_line(&reused.join("keys/id_ed25519.pub")).unwrap());
    assert!(public.starts_with("ssh-ed25519 "));
    assert!(reused.join("images/base/prepared.json").exists());
    assert_eq!(std::fs::read(store.join("root.ext4")).unwrap(), stored);
    assert_eq!(images.entry(&store.join("root.ext4"), "/home/agent", 0).unwrap(), None);
}

#[test]
fn test_stale_partials_of_killed_copies_are_removed() {
    let test = Copy::set_up();
    let target = test.root().join("root.ext4");
    let stale = test.root().join(".root.ext4.abc.partial");
    let fresh = test.root().join(".root.ext4.def.partial");
    std::fs::write(&stale, b"x").unwrap();
    std::fs::write(&fresh, b"y").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs_f64(multiplet_config::get().images.stale_partial_s + 10.0);
    std::fs::File::options().write(true).open(&stale).unwrap().set_modified(old).unwrap();
    let images = images::Images::default();
    images.copy_atomic(&test.source(), &target, 600.0).unwrap();
    assert!(!stale.exists());
    assert!(fresh.exists()); // may belong to a copy still running
}
