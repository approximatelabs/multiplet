//! The image store's eviction as root does it: only a tag the controller marked loses its
//! bytes, never another tag's and never on a malformed request.

mod common;

use common::*;
use driver::doc::DocExt as _;
use common::group_d::platform;
use driver::dispatch::dispatch;
use driver::doc::Value;
use std::path::Path;

/// Construct a synthetic image content tag from `n`.
fn tag_of(n: u32) -> String {
    format!("img-sha256-{n:064x}")
}

#[test]
fn test_the_host_deletes_only_a_marked_tag() {
    let world = World::new();
    let root = world.root();
    let control = root.join("control");
    let config = platform(&root, &control);
    let (marked, kept) = (tag_of(1), tag_of(2));
    let store = control.join("image-store");
    for tag in [&marked, &kept] {
        std::fs::create_dir_all(store.join(tag)).unwrap();
        std::fs::write(store.join(tag).join("prepared.ext4"), vec![1u8; 8192]).unwrap();
    }
    let call = |pairs: Vec<(&str, Value)>| {
        let mut request = vec![("protocol", serde_json::json!(driver::driver::PROTOCOL)), ("operation", serde_json::json!("images"))];
        request.extend(pairs);
        dispatch(&dict(request), &config, Path::new("/bin/true"), &world.deps())
    };
    assert_eq!(call(vec![("action", serde_json::json!("status"))]).unwrap(), json(r#"{"evicting": []}"#));
    for refused in [
        vec![("action", serde_json::json!("evict")), ("tag", Value::String(kept.clone()))],
        vec![("action", serde_json::json!("evict")), ("tag", serde_json::json!("../projects"))],
        vec![("action", serde_json::json!("evict"))],
        vec![("action", serde_json::json!("delete")), ("tag", Value::String(kept.clone()))],
        vec![("action", serde_json::json!("evict")), ("tag", Value::String(marked.clone()))], // not marked yet
    ] {
        let named = format!("{refused:?}");
        let error = call(refused).unwrap_err();
        assert!(error.is_control(), "{named}: {}", error.repr());
    }
    assert!(store.join(&marked).is_dir() && store.join(&kept).is_dir(), "a refused eviction deleted nothing");
    // The controller marks the tag.
    std::fs::create_dir_all(store.join(".evicting")).unwrap();
    std::fs::write(store.join(".evicting").join(&marked), "{}").unwrap();
    assert_eq!(call(vec![("action", serde_json::json!("status"))]).unwrap(), dict(vec![("evicting", strs(&[&marked]))]));
    let done = call(vec![("action", serde_json::json!("evict")), ("tag", Value::String(marked.clone()))]).unwrap();
    assert_eq!(done.item("tag").unwrap(), &Value::String(marked.clone()));
    assert!(done.item("freed_bytes").unwrap().as_i64().unwrap() >= 8192);
    assert!(!store.join(&marked).exists());
    assert!(store.join(&kept).join("prepared.ext4").is_file());
}
