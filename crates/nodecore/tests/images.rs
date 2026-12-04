use nodecore::imagestore::{self, Candidate, EvictionNote, ImageRecord, ImageStore, Reason, TagSource};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[test]
fn test_plan() {
    let entries: Vec<Candidate> = [("a", 100.), ("b", 200.), ("c", 300.)]
        .map(|(tag, used)| Candidate { tag: tag.into(), bytes: 10, used })
        .into();
    use Reason::{Budget, Idle};
    for (limit, held, idle, expected) in [
        (30, vec![], 0., vec![]),
        (15, vec![], 0., vec![("a", Budget), ("b", Budget)]),
        (15, vec!["a"], 0., vec![("b", Budget), ("c", Budget)]),
        (15, vec!["a", "b", "c"], 0., vec![]),
        (30, vec![], 250., vec![("a", Idle)]),
        (5, vec!["b"], 250., vec![("a", Idle), ("c", Budget)]),
    ] {
        let held: BTreeSet<String> = held.into_iter().map(str::to_owned).collect();
        let out = imagestore::plan(&entries, limit, &held, 400., idle);
        assert_eq!(out.iter().map(|(c, r)| (c.tag.as_str(), *r)).collect::<Vec<_>>(), expected);
    }
}

#[test]
fn test_use_records() {
    let root = tempfile::tempdir().unwrap();
    let store = ImageStore::new(root.path()).unwrap();
    let tag = format!("img-sha256-{}", "a".repeat(64));
    store.put(&tag, &ImageRecord { at: Some(500.), ..Default::default() }).unwrap();
    assert_eq!(store.used_at(&tag), Some(500.));
    assert_eq!(store.reserved(Some(500. + imagestore::RESERVE_S - 1.)).unwrap(), BTreeSet::from([tag.clone()]));
    assert!(store.reserved(Some(500. + imagestore::RESERVE_S + 1.)).unwrap().is_empty());
    store.touch(&tag, Some(900.));
    assert_eq!(store.entries().unwrap().into_iter().map(|e| (e.tag, e.used)).collect::<Vec<_>>(), vec![(tag.clone(), 900.)]);
    let none = EvictionNote::default();
    assert!(!store.begin_evict(&format!("img-sha256-{}", "b".repeat(64)), &none, None).unwrap());
    let budget = EvictionNote { reason: Some(Reason::Budget), ..Default::default() };
    assert!(store.begin_evict(&tag, &budget, None).unwrap());
    assert_eq!(store.eviction(&tag).unwrap().unwrap().reason, Some(Reason::Budget));
    assert!(!store.has(&tag).unwrap());
    assert!(store.tags().unwrap().is_empty());
    assert!(store.entries().unwrap().is_empty());
    std::fs::create_dir(store.path(&tag)).unwrap();
    assert!(store.finish_evict(&tag).unwrap_err().is_control());
    std::fs::remove_dir(store.path(&tag)).unwrap();
    assert!(!store.begin_evict(&tag, &none, None).unwrap());
    assert!(store.finish_evict(&tag).unwrap());
    assert!(!store.finish_evict(&tag).unwrap());
    assert!(store.evicting().unwrap().is_empty());
    assert_eq!(store.used_at(&tag), None);
}

/// A put reads the manifest under its lock: what another writer stored while holding the
/// lock is kept.
#[test]
fn test_overlapping_puts_keep_every_tag() {
    let root = tempfile::tempdir().unwrap();
    let a = ImageStore::new(root.path()).unwrap();
    let b = ImageStore::new(root.path()).unwrap();
    std::thread::scope(|scope| {
        let held = a.locked().unwrap();
        let other = scope.spawn(|| b.put("b", &ImageRecord::default()).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!other.is_finished(), "the put waits for the lock");
        // The other writer, holding the lock, stores its tag.
        let mut manifest: BTreeMap<String, ImageRecord> = kernel::fs::read(&a.manifest_path).unwrap().unwrap_or_default();
        manifest.insert("a".into(), ImageRecord::default());
        kernel::fs::atomic_json(&a.manifest_path, &manifest).unwrap();
        drop(held);
        other.join().unwrap();
    });
    assert_eq!(a.tags().unwrap(), ["a", "b"]);
}

fn tag(image: Value, config: Value, seeds: &[(&str, &str)], platform: Value) -> String {
    let seeds: BTreeMap<String, String> = seeds.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let image: TagSource = serde_json::from_value(image).unwrap();
    imagestore::image_tag(&image, &config, &seeds, &platform).unwrap()
}

/// Tags are stored on nodes and named by tenants: the same inputs give the same tag
/// in every release (values computed by the release before the typed store).
#[test]
fn test_image_tags_are_stable_across_releases() {
    let a = "a".repeat(64);
    let setup = json!({"asset": a});
    for (got, want) in [
        (tag(json!({"base": "golden", "setup": setup}), Value::Null, &[], Value::Null),
         "img-sha256-2671a3652945a5ab890334d4c274c57d2e8fdb45cf86c015f752518d58c20f9c"),
        (tag(json!({"setup": setup, "sizeMiB": 32768}), json!({"golden": "v2", "n": 1.5, "k": [1, 2]}),
             &[("shared", "bb")], json!({"golden": "x", "guest": "é"})),
         "img-sha256-934906b7cca5f1c842e1ce5edd515e9c6b2e2523270fdefcde1067ac542c0898"),
        (tag(json!({"base": "ubuntü", "setup": setup}), json!({}), &[("z", "1"), ("a", "2")], json!({})),
         "img-sha256-6a495c5c1139eca5414114ea70009e89e4df8f4d20b8c21a68e21575ea0688e7"),
        (tag(json!({"base": "golden"}), json!({}), &[("z", "1")], json!({"p": 0})),
         "img-sha256-ea9c49d9963720d889ef188c50e380ad46ad541403264648f65899c13862d2ba"),
        (tag(json!({"base": null, "setup": setup, "sizeMiB": 0}), json!([]), &[], json!({"q": true})),
         "img-sha256-4a44ed596a89a21ae722b648e9502c517fedcaf49974ce5255c77ad64a0395d6"),
    ] {
        assert_eq!(got, want);
    }
}

#[test]
fn test_image_tag_is_content_addressed() {
    let a1 = json!({"base": "golden", "setup": {"asset": "a".repeat(64)}});
    let b1 = json!({"base": "golden", "setup": {"asset": "b".repeat(64)}});
    let t0 = tag(a1.clone(), Value::Null, &[], Value::Null);
    assert_eq!(t0, tag(a1.clone(), Value::Null, &[], Value::Null));
    assert_ne!(t0, tag(b1, Value::Null, &[], Value::Null));
    assert_ne!(t0, tag(a1.clone(), json!({"golden": "v2"}), &[], Value::Null));
    // An omitted or null size, or no seeds, is the same tag; a size makes a new one.
    assert_eq!(t0, tag(json!({"base": "golden", "setup": {"asset": "a".repeat(64)}, "sizeMiB": null}), Value::Null, &[], Value::Null));
    assert_eq!(tag(a1.clone(), json!({}), &[], Value::Null), tag(a1.clone(), json!({}), &[], Value::Null));
    let t32 = tag(json!({"base": "golden", "setup": {"asset": "a".repeat(64)}, "sizeMiB": 32768}), Value::Null, &[], Value::Null);
    let t64 = tag(json!({"base": "golden", "setup": {"asset": "a".repeat(64)}, "sizeMiB": 65536}), Value::Null, &[], Value::Null);
    assert_ne!(t0, t32);
    assert_ne!(t32, t64);
}

#[test]
fn test_found_beside_agent_boot() {
    use std::os::unix::fs::PermissionsExt;
    let guest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../node/platform/guest")
        .canonicalize()
        .unwrap();
    let watch = guest.join("aff-watch");
    assert!(watch.metadata().unwrap().permissions().mode() & 0o111 != 0);
    assert!(std::fs::read_to_string(watch)
        .unwrap()
        .starts_with("#!/bin/sh\n"));
}
