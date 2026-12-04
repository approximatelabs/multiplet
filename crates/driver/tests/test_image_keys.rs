//! Fleet SSH keys stay out of the content-addressed image store.
//!
//! The invariant: a stored tag's bytes are fleet-INDEPENDENT (bytes == hash), and each
//! fleet's key is applied only to its own per-fleet `prepared.ext4`.
//!
//! On real ext4 images: setup (`Host::prepare`, stubbed here) leaves a key-free image;
//! the build publishes it to the store and writes the fleet's key into its own copy, and a
//! reuse copies a stored tag and keys the copy. The images' files are read back.

mod common;

use common::*;
use driver::doc::Value;
use std::path::{Path, PathBuf};

const KEY: &str = "/home/agent/.ssh/authorized_keys";
const TAG: &str = "img-sha256-aaa";

/// The line the fleet's public key is written into an image as.
fn key_line(work: &Path) -> String {
    let key = std::fs::read_to_string(work.join("keys/id_ed25519.pub")).unwrap();
    key.split_whitespace().take(2).collect::<Vec<_>>().join(" ") + "\n"
}

/// Run a host image build with `rebuild` names, optionally pre-seeding `stored` in the
/// image store, returning `(world, workspace, stored_image_path)`.
fn build(rebuild: &[&str], stored: bool) -> (World, PathBuf, PathBuf) {
    let world = World::new();
    let root = world.root();
    let work = root.join("projects").join("fleet");
    mkdirs(&work);
    let store = root.join("image-store").join(TAG).join("root.ext4");
    if stored {
        ext4(&store, &[("etc/hostname", "stored")]);
    }
    let host = world.host(dict(vec![("controlRoot", Value::String(s(&root))), ("hostRoot", Value::String(s(&root.join("host"))))]));
    // The setup makes the fleet's keys and leaves the image key-free (base_copy bakes no
    // key; the setup VM strips its authorized_keys before it powers off).
    let image = work.join("images/worker/prepared.ext4");
    let keys = work.join("keys/id_ed25519.pub");
    world.rec.on("Host.prepare", move |_| {
        if !image.exists() {
            write(&keys, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyOfTheFleet comment\n");
            ext4(&image, &[("etc/hostname", "built")]);
            write(&image.with_file_name("prepared.json"), "{}");
        }
        Ok(json(r#"{"status": "stopped"}"#))
    });
    let tags = json(&format!(r#"{{"worker": "{TAG}"}}"#));
    host.build(&operation(&dict(vec![("operation", Value::from("build")), ("fleet_uid", Value::from("u")), ("workspace", Value::String(s(&work))), ("payload", dict(vec![("tags", tags), ("build", strs(rebuild))]))]))).unwrap();
    (world, work, store)
}

#[test]
fn test_fresh_build_publishes_key_free_then_authorizes_per_fleet_copy() {
    let (_world, work, store) = build(&["worker"], false);
    // The store holds the built bytes without any key; the per-fleet copy has this fleet's.
    assert_eq!(ext4_file(&store, "/etc/hostname").as_deref(), Some("built"));
    assert_eq!(ext4_file(&store, KEY), None);
    let copy = work.join("images/worker/prepared.ext4");
    assert_eq!(ext4_file(&copy, KEY), Some(key_line(&work)));
    assert!(std::fs::read_to_string(store.with_file_name("manifest.json")).unwrap().contains("\"worker\""));
}

#[test]
fn test_reused_tag_takes_the_reuse_path_and_is_never_published() {
    let (_world, work, store) = build(&[], true);
    let before = std::fs::read(&store).unwrap();
    // The fleet's copy is the stored tag's, with this fleet's key; the stored bytes are
    // untouched and nothing is published.
    let copy = work.join("images/worker/prepared.ext4");
    assert_eq!(ext4_file(&copy, "/etc/hostname").as_deref(), Some("stored"));
    assert_eq!(ext4_file(&copy, KEY), Some(key_line(&work)));
    assert_eq!(ext4_file(&store, KEY), None);
    assert_eq!(std::fs::read(&store).unwrap(), before);
    assert!(!store.with_file_name("manifest.json").exists());
    assert!(std::fs::read_to_string(copy.with_file_name("prepared.json")).unwrap().contains("reused_from_store"));
}
