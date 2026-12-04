use nodecore::message_view as v;
use std::{fs, os::unix::fs::symlink, path::Path, sync::Mutex};

static RUN: Mutex<()> = Mutex::new(());

fn agents(ids: &[&str]) -> Vec<v::Agent> {
    ids.iter().map(|id| v::Agent { id: id.to_string(), app: None }).collect()
}

fn page(root: &Path, agents: &[v::Agent], limit: usize, cursor: Option<v::Cursor>, q: &str) -> v::Snapshot {
    let query = v::Query { limit: Some(limit), cursor, q: q.into(), ..Default::default() };
    v::snapshot(37.5, root, agents, &query, 1024 * 1024).unwrap()
}

fn event(clock: u64, payload: &str) -> String {
    format!("{{\"input\":\"event\",\"name\":\"message\",\"clock_ms\":{clock},\"payload\":{payload}}}\n")
}

#[test]
fn messages_are_deduplicated_paged_newest_first_searched_and_confined() {
    let _guard = RUN.lock().unwrap_or_else(|e| e.into_inner());
    v::clear();
    let root = tempfile::tempdir().unwrap();
    // Laid out as the node lays a fleet out: its state directory is the control root.
    let work = root.path().join("control/projects/fleet");
    fs::create_dir_all(work.join("agents/a")).unwrap();
    fs::create_dir_all(work.join("agents/b")).unwrap();
    let alpha = event(10, r#"{"from":"a","text":"hello alpha","request":"r1"}"#);
    let journal = [alpha.clone(),
                   event(20, r#"{"from":"a","text":"broadcast beta","request":"r2"}"#),
                   event(30, r#"{"from":"a","text":"hello gamma","request":"r3"}"#)].concat();
    fs::write(work.join("agents/a/journal.jsonl"), journal).unwrap();
    // The same request delivered to agent b is one item with two deliveries.
    fs::write(work.join("agents/b/journal.jsonl"), &alpha).unwrap();
    let fleet = agents(&["a", "b"]);

    let first = page(&work, &fleet, 2, None, "");
    assert_eq!(first.filtered_count, 3);
    let items = &first.page.as_ref().unwrap().items;
    assert_eq!(items.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["hello gamma", "broadcast beta"]);
    let next = first.page.as_ref().unwrap().next_cursor.clone().unwrap();

    let second = page(&work, &fleet, 2, Some(v::Cursor::parse(&next).unwrap()), "");
    let items = &second.page.as_ref().unwrap().items;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].delivery_count, 2);
    assert_eq!(items[0].recipients.iter().collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(second.page.as_ref().unwrap().next_cursor, None);

    // Search filters before paging, case-insensitively.
    let search = page(&work, &fleet, 10, None, "  BETA ");
    assert_eq!(search.page.unwrap().items.len(), 1);

    // A journal replaced by a symlink is not read: nothing outside the run is shown.
    let secret = root.path().join("outside.txt");
    fs::write(&secret, event(40, r#"{"from":"x","text":"leaked","request":"r99"}"#)).unwrap();
    fs::remove_file(work.join("agents/b/journal.jsonl")).unwrap();
    symlink(&secret, work.join("agents/b/journal.jsonl")).unwrap();
    v::clear();
    assert!(page(&work, &fleet, 10, None, "leaked").page.unwrap().items.is_empty());
}

#[test]
fn channel_registries_list_their_members() {
    let _guard = RUN.lock().unwrap_or_else(|e| e.into_inner());
    v::clear();
    let root = tempfile::tempdir().unwrap();
    // Laid out as the node lays a fleet out: its state directory is the control root.
    let work = root.path().join("control/projects/fleet");
    for dir in ["agents/hub", "agents/a"] {
        fs::create_dir_all(work.join(dir)).unwrap();
    }
    let op = |clock: u64, payload: &str| format!("{{\"input\":\"event\",\"name\":\"channel_op\",\"clock_ms\":{clock},\"payload\":{payload}}}\n");
    fs::write(work.join("agents/hub/journal.jsonl"), [
        op(1, r#"{"op":"create","channel":"team","from":"a"}"#),
        op(2, r#"{"op":"join","channel":"team","from":"b"}"#),
        op(3, r#"{"op":"leave","channel":"team","from":"a"}"#),
        op(4, r#"{"op":"join","channel":"bad/name","from":"a"}"#),
    ].concat()).unwrap();
    fs::write(work.join("agents/a/journal.jsonl"),
        "{\"input\":\"event\",\"name\":\"channel_msg\",\"clock_ms\":5,\"payload\":{\"from_member\":\"b\",\"channel\":\"team\",\"text\":\"hi team\"}}\n").unwrap();
    let mut fleet = vec![v::Agent { id: "hub".into(), app: Some("channel-hub".into()) }];
    fleet.extend(agents(&["a"]));
    let snap = page(&work, &fleet, 10, None, "");
    assert!(snap.registry_complete && snap.caught_up);
    let page = snap.page.unwrap();
    let channels: Vec<_> = page.channels.iter().map(|c| (c.name.as_str(), c.members.iter().cloned().collect::<Vec<_>>())).collect();
    assert_eq!(channels, [("full_fleet", vec![]), ("team", vec!["b".to_string()])]);
    assert_eq!(page.items.len(), 1);
    assert_eq!((page.items[0].kind, page.items[0].channel.as_deref()), (v::Kind::Channel, Some("team")));
}

#[test]
fn cursors_are_a_clock_and_a_message_id() {
    let c = v::Cursor::parse("0.000000000000000000000000").unwrap();
    assert_eq!((c.clock_ms, c.id.as_str()), (0, "000000000000000000000000"));
    let text = "123456789123456789.ffffffffffffffffffffffff";
    assert_eq!(v::Cursor::parse(text).unwrap().to_string(), text);
    for bad in ["bad", "1.", "-1.aaaaaaaaaaaaaaaaaaaaaaaa", "1.xxxxxxxxxxxxxxxxxxxxxxxx", "1111111111111111111.ffffffffffffffffffffffff"] {
        assert_eq!(v::Cursor::parse(bad).unwrap_err().kind, kernel::Kind::Invalid, "{bad}");
    }
}
