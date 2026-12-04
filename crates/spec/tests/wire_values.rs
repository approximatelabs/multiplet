use multiplet_spec::{json, limit_registry, phases, publish};

#[test]
fn test_json_malformed_and_encoding_handling() {
    // Malformed JSON inputs are rejected.
    for bad in [
        b"".as_slice(),
        b"[1,]",
        b"{\"a\":1,}",
        b"\"\\uF\"",
        b"\"\\q\"",
        b"1e",
        b"00",
        b" 2 0",
    ] {
        assert!(
            json::parse(bad).is_err(),
            "expected error for {:?}",
            bad
        );
    }

    assert!(json::parse(b"\xff").is_err());
    assert!(json::parse(br#""\uD800""#).is_err());
    let payload = r#"{"é":"🙂","large":18446744073709551616,"tiny":1e-20}"#;
    let decoded = json::parse(payload.as_bytes()).unwrap();
    assert_eq!(decoded["é"], "🙂");
    assert_eq!(json::display(&decoded["large"]), "18446744073709551616");
    let encoded = json::write(&json::reencode(&decoded).unwrap(), false, false, true);
    assert_eq!(json::parse(encoded.as_bytes()).unwrap(), json::reencode(&decoded).unwrap());
}

#[test]
fn test_registry_and_phase_projections() {
    let disk = multiplet_config::Limits::default();
    assert_eq!(disk.default_fleet_disk_mib, 16_384);
    assert_eq!(disk.default_vm_disk_mib, 1_024);
    assert_eq!(disk.max_fleet_disk_mib, 4_194_304);

    assert_eq!(multiplet_config::get().limits.max_published_ports, 16);
    assert_eq!(*publish::MAX_PER_FLEET, 64);

    for key in [
        "total_fleets",
        "total_agents",
        "total_cpu",
        "total_memory_mib",
        "total_vms",
    ] {
        assert!(limit_registry::org_limit_names().contains(&key));
    }

    assert!(phases::billable().contains(&"running"));
    assert!(!phases::billable().contains(&"stopped"));
    assert!(phases::SETTLED.contains(&"stopped"));
    assert!(phases::NOT_RESUMABLE.iter().any(|r| r.0 == "lifetime_spent"));
}

#[test]
fn excessive_json_nesting_returns_an_error() {
    let deep = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
    assert!(json::parse(deep.as_bytes()).is_err());
}

#[test]
fn stored_endpoint_ids_survive_json_codec_changes() {
    let endpoint = json::parse(
        r#"{"url":"https://m.example/v1","model":"café","sampling":{"temperature":0.00001}}"#.as_bytes(),
    )
    .unwrap();
    assert_eq!(multiplet_spec::endpoints::name(&endpoint), "ep-0462eee41c74");
}
