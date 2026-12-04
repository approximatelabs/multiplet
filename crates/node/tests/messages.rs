//! Customer messages on a real node state: accepted together in few fsyncs, replayed by
//! request id, recorded in the fleet's outbox, refused when blank or oversized, delivered to
//! every agent of a running fleet, and never lost once acknowledged, even when the node is
//! killed and the unsynced WAL tail is lost.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};
use std::path::Path;

fn rid(i: usize) -> String {
    format!("018f1234-1234-7000-8000-{i:012x}")
}

fn post(node: &TestNode, fleet: &str, request_id: &str, args: Value) -> (u16, Value) {
    node.post(&format!("/fleets/{fleet}/operations"), &json!({"op": "message", "request_id": request_id, "args": args}))
}

#[test]
fn a_burst_is_accepted_in_few_fsyncs_replays_like_one_message_and_reaches_every_agent() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let fleet = node.create_fleet(1, 8);
    node.run(&fleet);
    let group = nodecore::groupcommit::for_database(&node.root.join("control.sqlite"));
    let before = group.tickets().flushes;
    let ids: Vec<String> = (3..43).map(rid).collect();
    let gate = std::sync::Barrier::new(ids.len());
    std::thread::scope(|scope| {
        for id in &ids {
            let (node, fleet, gate) = (&node, &fleet, &gate);
            scope.spawn(move || {
                gate.wait();
                let (status, reply) = post(node, fleet, id, json!({"text": format!("burst {id}")}));
                assert_eq!((status, reply["operation_id"].as_str(), reply["status"].as_str()), (202, Some(id.as_str()), Some("pending")), "{reply}");
            });
        }
    });
    let flushes: u64 = (group.tickets().flushes - before).try_into().unwrap();
    assert!(flushes > 0 && flushes < (ids.len() / 2) as u64, "{} messages took {flushes} fsyncs", ids.len());

    // The same request again is the same message; the same id with other text is a conflict.
    let first = &ids[0];
    let (status, reply) = post(&node, &fleet, first, json!({"text": format!("burst {first}")}));
    assert_eq!((status, reply["operation_id"].as_str()), (202, Some(first.as_str())), "{reply}");
    let (status, err) = post(&node, &fleet, first, json!({"text": "something else"}));
    assert_eq!((status, err["error"]["code"].as_str()), (409, Some("conflict")), "{err}");

    for id in &ids {
        let (status, op) = node.get(&format!("/fleets/{fleet}/operations/{id}"));
        assert_eq!((status, op["op"].as_str()), (200, Some("message")), "{op}");
    }
    let (status, view) = node.get(&format!("/fleets/{fleet}/outbox/requests/{first}"));
    assert_eq!(status, 200, "{view}");
    assert_eq!((view["request_id"].as_str(), view["targets"].as_i64()), (Some(first.as_str()), Some(8)), "{view}");
    assert_eq!(view["request"]["text"], format!("burst {first}"));
    let (status, page) = node.get(&format!("/fleets/{fleet}/outbox"));
    assert_eq!((status, page["items"].as_array().map(Vec::len)), (200, Some(ids.len())), "{page}");
    let (status, err) = node.get(&format!("/fleets/{fleet}/outbox/requests/{}", rid(99)));
    assert_eq!(status, 404, "{err}");

    // Delivered as accepted: every operation done, every agent has every message once.
    let start = std::time::Instant::now();
    let idle = node::handlers::quiesce(&node.root, 10., |p| Ok(p.to_owned()), || start.elapsed().as_secs_f64(),
                                       |s| std::thread::sleep(std::time::Duration::from_secs_f64(s)));
    assert!(idle.unwrap(), "delivery still busy");
    for id in &ids {
        let (_, op) = node.get(&format!("/fleets/{fleet}/operations/{id}"));
        assert_eq!(op["status"], "done", "{op}");
    }
    for agent in 0..8 {
        let mut mailbox = node.mailbox(&fleet, &format!("a-{agent:04}"));
        mailbox.sort();
        assert_eq!(mailbox, ids, "agent {agent}");
    }
}

#[test]
fn a_message_with_blank_or_oversized_text_or_targets_is_refused_before_anything_is_recorded() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let fleet = node.create_fleet(1, 2);
    for (i, args) in [json!({"text": " \n\t"}), json!({"text": "a".repeat(16385)}), json!({"text": "\u{1f44d}".repeat(16385)}),
                      json!({"text": "hi", "targets": []}), json!({"text": "hi", "targets": [""]})].into_iter().enumerate() {
        let (status, v) = post(&node, &fleet, &rid(i + 1), args);
        assert_eq!(status, 400, "{v}");
    }
    // An unknown fleet: the body is checked first, then the fleet is not found.
    let unknown = rid(6);
    assert_eq!(post(&node, &unknown, &rid(7), json!({"text": " "})).0, 400);
    assert_eq!(post(&node, &unknown, &rid(8), json!({"text": "hello"})).0, 404);
    assert_eq!(node.get(&format!("/fleets/{fleet}/outbox")).1["items"], json!([]));
    // Padded text is kept; exactly 16384 characters to one named agent is accepted.
    assert_eq!(post(&node, &fleet, &rid(9), json!({"text": "  hello  "})).0, 202);
    assert_eq!(post(&node, &fleet, &rid(10), json!({"text": "\u{1f44d}".repeat(16384), "targets": ["a-0000"]})).0, 202);
    let (_, page) = node.get(&format!("/fleets/{fleet}/outbox"));
    assert_eq!(page["items"][0]["text"], "  hello  ");
    assert_eq!(page["items"][1]["data"]["targets"], json!(["a-0000"]));
}

const CHILD: &str = "MULTIPLET_TEST_MESSAGE_CRASH_CHILD";

/// The child: open the node at `root`, post messages forever, print each acknowledgment
/// with the WAL's size at that moment.
fn crash_child(root: &Path) {
    let node = TestNode::open(root);
    let fleet = std::fs::read_to_string(root.join("fleet-id")).unwrap();
    for i in 1.. {
        let id = rid(i);
        let (status, reply) = post(&node, &fleet, &id, json!({"text": format!("m{i}")}));
        assert_eq!((status, reply["operation_id"].as_str()), (202, Some(id.as_str())), "{reply}");
        let size = root.join("control.sqlite-wal").metadata().unwrap().len();
        println!("ACK {id} {size}");
    }
}

#[test]
fn an_acknowledged_message_survives_a_kill_that_loses_the_unsynced_wal_tail_and_reaches_every_agent() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    if let Some(root) = std::env::var_os(CHILD) {
        return crash_child(Path::new(&root));
    }
    let _turn = serial();
    for kill_after in [4_usize, 7, 10] {
        // The fleet is not started yet: what the child acknowledges stays to be delivered.
        let node = TestNode::new().with_fleet_host();
        let fleet = node.create_fleet(1, 4);
        std::fs::write(node.root.join("fleet-id"), &fleet).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "an_acknowledged_message_survives_a_kill_that_loses_the_unsynced_wal_tail_and_reaches_every_agent", "--nocapture"])
            .env(CHILD, &node.root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut acked, mut size) = (Vec::new(), 0);
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            if let Some((id, len)) = line.strip_prefix("ACK ").and_then(|a| a.split_once(' ')) {
                acked.push(id.to_owned());
                size = len.parse::<u64>().unwrap();
                if acked.len() == kill_after {
                    child.kill().unwrap();
                    break;
                }
            }
        }
        child.wait().unwrap();
        // A crash drops whatever was not synced: the WAL keeps only what it held at the last
        // acknowledgment, and the shared-memory index is rebuilt.
        let _ = std::fs::remove_file(node.root.join("control.sqlite-shm"));
        std::fs::OpenOptions::new().write(true).open(node.root.join("control.sqlite-wal")).unwrap().set_len(size).unwrap();
        for id in &acked {
            let (status, op) = node.get(&format!("/fleets/{fleet}/operations/{id}"));
            assert_eq!(status, 200, "acknowledged {id} lost after {kill_after}: {op}");
        }
        let (_, page) = node.get(&format!("/fleets/{fleet}/outbox"));
        assert!(page["items"].as_array().unwrap().len() >= acked.len(), "{page}");
        // The fleet starts after the restart: every acknowledged message reaches every agent,
        // in order, and no message operation is left undelivered.
        node.run(&fleet);
        node.tick();
        for agent in 0..4 {
            assert_eq!(node.mailbox(&fleet, &format!("a-{agent:04}")), acked, "agent {agent} after {kill_after}");
        }
        for id in &acked {
            let (_, op) = node.get(&format!("/fleets/{fleet}/operations/{id}"));
            assert_eq!(op["status"], "done", "{op}");
        }
    }
}

#[test]
fn eight_outbox_polls_may_wait_the_ninth_answers_at_once_and_bad_filters_are_400() {
    use std::time::{Duration, Instant};
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let fleet = node.create_fleet(1, 1);
    let poll = |query: &str| {
        let start = Instant::now();
        let (status, v, _) = node.send("GET", &format!("/fleets/{fleet}/outbox"), query, None);
        (status, v, start.elapsed())
    };
    std::thread::scope(|scope| {
        let waiters: Vec<_> = (0..8).map(|_| scope.spawn(|| poll("wait_s=2"))).collect();
        std::thread::sleep(Duration::from_millis(500));
        let (status, v, took) = poll("wait_s=2");
        assert_eq!((status, &v["items"]), (200, &json!([])), "{v}");
        assert!(took < Duration::from_millis(1000), "the ninth poll waited {took:?}");
        for waiter in waiters {
            let (status, _, took) = waiter.join().unwrap();
            assert!(status == 200 && took >= Duration::from_millis(1500), "{status} {took:?}");
        }
    });
    // The permits come back: a poll waits again.
    assert!(poll("wait_s=1").2 >= Duration::from_millis(800));
    for query in ["wait_s=21", "after=-1", "limit=0", "bogus=1"] {
        let (status, v, _) = poll(query);
        assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{query}: {v}");
    }
}

#[test]
fn messages_a_host_refuses_as_a_batch_are_delivered_one_by_one() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host_refusing(&["messages"]);
    let fleet = node.create_fleet(1, 4);
    node.run(&fleet);
    let ids: Vec<String> = (3..8).map(rid).collect();
    for id in &ids {
        assert_eq!(post(&node, &fleet, id, json!({"text": format!("one {id}")})).0, 202);
    }
    // Delivery runs off the request (and again on the reconciler's tick).
    let start = std::time::Instant::now();
    let idle = node::handlers::quiesce(&node.root, 10., |p| Ok(p.to_owned()), || start.elapsed().as_secs_f64(),
                                       |s| std::thread::sleep(std::time::Duration::from_secs_f64(s)));
    assert!(idle.unwrap(), "delivery still busy");
    node.tick();
    for id in &ids {
        let (_, op) = node.get(&format!("/fleets/{fleet}/operations/{id}"));
        assert_eq!(op["status"], "done", "{op}");
    }
    for agent in 0..4 {
        let mut mailbox = node.mailbox(&fleet, &format!("a-{agent:04}"));
        mailbox.sort();
        assert_eq!(mailbox, ids, "agent {agent}");
    }
}
