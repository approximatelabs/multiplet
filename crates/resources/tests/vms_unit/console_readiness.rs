use super::*;

#[test]
fn only_console_metadata_naming_this_vm_can_confirm_its_boot() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("projects/f");
    let root = work.join("vms/vm-1");
    std::fs::create_dir_all(&root).unwrap();
    record::update(&work, "vm-1", |row| Ok(row.process = PidIdentity::of(std::process::id().into()))).unwrap();
    let vm: VmSpec = serde_json::from_value(serde_json::json!({"id":"vm-1","memoryMiB":512})).unwrap();
    let mut config = (*multiplet_config::get()).clone();
    config.vm.ready_marker_grace_s = 0.0;
    config.vm.ready_marker_poll_s = 0.01;
    multiplet_config::set_thread(Arc::new(config));
    let console = root.join("console.log");
    for (metadata, probes) in [
        (None, 1), (Some(r#""vm-1""#), 1), (Some("{}"), 1),
        (Some(r#"{"vm":"other"}"#), 1), (Some(r#"{"vm":"vm-1"}"#), 0),
    ] {
        let extra = metadata.map(|raw| format!(r#","metadata":{raw}"#)).unwrap_or_default();
        std::fs::write(&console, format!("MULTIPLET_READY {{\"vm\":\"vm-1\",\"boot\":\"n1\"{extra}}}\n")).unwrap();
        let mut deadline = Patience::new(console.clone(), None, 1.0, Box::new(|| Ok(false)), Some(0), vm.clone(), None);
        let mut attempts = 0;
        let ready = confirmed(&work, &vm, Some("n1"), &mut deadline, |_, marker| {
            attempts += 1;
            assert!(!marker.unwrap().seen);
            Ok(Ready { guest: serde_json::json!({"vm":"vm-1","via":"ssh"}), host_operation: None,
                ssh_attempts: attempts, marker: marker.cloned() })
        }).unwrap();
        assert_eq!((attempts, ready.ssh_attempts), (probes, probes));
        assert_eq!(ready.guest.get("via").and_then(Value::as_str), (probes == 1).then_some("ssh"));
    }
}
