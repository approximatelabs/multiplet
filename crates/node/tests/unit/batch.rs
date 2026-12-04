use super::*;

/// One intake commit over steps that record their order and fail where told.
fn commit(fail_on: Option<&'static str>, slots: &[Arc<Slot>]) -> (Result<()>, Vec<&'static str>) {
    let calls = Mutex::new(vec![]);
    let event = |kind: &'static str| -> Result<()> {
        calls.lock().unwrap().push(kind);
        if fail_on == Some(kind) {
            return Err(resources::Error::io(format!("failed {kind}")).into());
        }
        Ok(())
    };
    let items = (0..slots.len()).map(message_request).collect::<Vec<_>>();
    let result = commit_batch_with(&items, slots, BatchSteps {
        accept: &|received| {
            assert_eq!(received, items);
            event("accept")?;
            Ok(vec![
                Accepted::New(json!({"control_epoch":1,"operation_id":"r","status":"pending"}), "op".into()),
                Accepted::Replay,
                Accepted::Error(Error::Unsupported("no".into())),
                Accepted::Error(Error::Conflict("duplicate".into())),
                Accepted::Error(resources::Error::control("invalid").into()),
            ])
        },
        durable: &|| event("durable"),
        record: &|operations| {
            assert_eq!(operations, ["op"]);
            event("record")
        },
        kick: &|| event("kick"),
    });
    (result, calls.into_inner().unwrap())
}

fn message_request(index: usize) -> controller::MessageItem {
    controller::MessageItem { request_id: index.to_string(), name: "fleet".into(), digest: String::new(),
                              text: format!("hello {index}"), targets: None, reply_id: None }
}

fn make_slots(n: usize) -> Vec<Arc<Slot>> {
    (0..n).map(|_| Arc::new(Slot::default())).collect()
}

#[test]
fn test_batch_commit_orders_accept_fsync_record_kick_and_never_acks_unflushed() {
    // Happy path: commits, fsyncs, records, kicks delivery, and maps each slot outcome
    let slots = make_slots(5);
    let (result, calls) = commit(None, &slots);
    result.unwrap();
    assert_eq!(calls, vec!["accept", "durable", "record", "kick"]);
    assert_eq!(
        slots[0].result.lock().unwrap().take().unwrap().unwrap(),
        Some(json!({"control_epoch":1,"operation_id":"r","status":"pending"}))
    );
    assert_eq!(
        slots[1].result.lock().unwrap().take().unwrap().unwrap(),
        None
    );
    for (idx, status) in [(2, 422), (3, 409), (4, 400)] {
        let Err(Error::Api(err)) = slots[idx].result.lock().unwrap().take().unwrap() else {
            panic!("expected ApiError at slot {idx}");
        };
        assert_eq!(err.status, status);
    }

    // Failure at durable (fsync) surfaces Unavailable and leaves all slots unacknowledged
    let slots = make_slots(5);
    let (result, calls) = commit(Some("durable"), &slots);
    // Unavailable: the caller gets 503 with Retry-After and resends the same request id.
    let err = result.unwrap_err();
    assert!(matches!(&err, Error::Dependency(e) if e.is(Kind::Unavailable)), "{err:?}");
    assert!(err.message().contains("not made durable"));
    assert_eq!(calls, vec!["accept", "durable"]);
    assert!(slots.iter().all(|s| s.result.lock().unwrap().is_none()));
}

#[test]
fn test_delivery_retries_after_thread_start_failure() {
    let root = Path::new("/fixture/start-retry");
    let mut starts = 0;
    let first = kick_delivery_with(root, |_, _| {
        starts += 1;
        Err(std::io::Error::from_raw_os_error(libc::EAGAIN))
    });
    assert!(first.is_err());

    // Subsequent kicks start the delivery thread once and set wake on the second call
    for _ in 0..2 {
        kick_delivery_with(root, |_, _| {
            starts += 1;
            Ok(())
        })
        .unwrap();
    }
    let worker = WORKERS
        .lock()
        .unwrap()
        .delivery
        .remove(root.as_os_str())
        .unwrap();
    assert_eq!(starts, 2);
    assert!(*worker.wake.lock().unwrap());
}

#[test]
fn test_intake_batch_boundaries_timeout_and_delivery_idle_restart() {
    let root = Path::new("/fixture/boundary");
    let i = intake(root);
    i.state.lock().unwrap().queue.extend((0..513).map(|n| (message_request(n), Arc::new(Slot::default()))));
    let idle = || {
        let readings = std::cell::Cell::new(0);
        quiesce(
            root,
            1.,
            |p| Ok(p.into()),
            || {
                let n = readings.get();
                readings.set(n + 1);
                if n < 2 { 0. } else { 2. }
            },
            |_| {},
        )
        .unwrap()
    };
    let mut batches = vec![];
    i.run_batches(Duration::ZERO, |b, slots| {
        assert_eq!(b.len(), slots.len());
        batches.push((b.len(), b[0].request_id.parse::<usize>().unwrap(), b.last().unwrap().request_id.parse::<usize>().unwrap(), idle()));
        Ok(())
    });
    assert_eq!(batches, vec![(512, 0, 511, false), (1, 512, 512, false)]);
    assert!(idle());

    let mut starts = 0;
    assert!(i
        .submit_with(message_request(1), Duration::ZERO, || {
            starts += 1;
            Err(std::io::Error::from_raw_os_error(libc::EAGAIN))
        })
        .is_err());
    let timeout = i
        .submit_with(message_request(2), Duration::ZERO, || {
            starts += 1;
            Ok(())
        })
        .unwrap_err();
    assert!(timeout.message().contains("did not answer in time"));
    assert_eq!(starts, 1);
    WORKERS.lock().unwrap().intakes.remove(root.as_os_str());

    for _ in 0..2 {
        kick_delivery_with(root, |_, _| Ok(())).unwrap();
        let w = WORKERS.lock().unwrap().delivery[root.as_os_str()].clone();
        let mut saw_busy = false;
        delivery_loop(root, w, Duration::ZERO, || saw_busy = !idle());
        assert!(saw_busy);
        assert!(!WORKERS.lock().unwrap().delivery.contains_key(root.as_os_str()));
        assert!(idle());
    }
}

#[test]
fn intake_and_replay_use_the_same_validated_message() {
    let args = json!({"text":" hi ","targets":["b","a","b"],"reply_id":"original"});
    let message = check_message_args(&args).unwrap();
    assert_eq!(serde_json::to_string(&message.intake_item("fleet", "r", "d".into())).unwrap(),
        r#"{"request_id":"r","name":"fleet","text":" hi ","digest":"d","targets":["b","a","b"],"reply_id":"original"}"#);
    assert_eq!(message.command_payload("fleet", "r").to_string(),
        r#"{"name":"fleet","text":" hi ","requestKey":"r","replyId":"original","targets":["b","a","b"]}"#);
    let broadcast = json!({"text":"all"});
    let message = check_message_args(&broadcast).unwrap();
    assert_eq!(json!(message.intake_item("fleet", "r", "d".into())), json!({"request_id":"r","name":"fleet","text":"all","digest":"d"}));
    assert_eq!(message.command_payload("fleet", "r"), json!({"name":"fleet","text":"all","requestKey":"r"}));
}

#[test]
fn batch_forwards_the_controller_receipt_and_operation_unchanged() {
    let slots = make_slots(1);
    let receipt = json!({"control_epoch":null,"extra":{"received":true},"operation_id":"r","status":"future"});
    let op = "controller-op";
    commit_batch_with(&[message_request(0)], &slots, BatchSteps {
        accept: &|_| Ok(vec![Accepted::New(receipt.clone(), op.into())]),
        durable: &|| Ok(()),
        record: &|operations| { assert_eq!(operations, std::slice::from_ref(&op)); Ok(()) },
        kick: &|| Ok(()),
    }).unwrap();
    assert_eq!(slots[0].result.lock().unwrap().take().unwrap().unwrap(), Some(receipt));
}
