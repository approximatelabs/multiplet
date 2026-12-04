use multiplet_spec::{
    bounds, endpoints, errors::*, fleet, hosted, ids, limit_registry as registry, names,
    phases, volumes,
};
use std::collections::HashSet;
use registry::{default, limit};
#[test]
fn test_the_bounds_are_registry_rows() {
    for (num, key) in [
        (*bounds::MAX_COMMAND_BYTES, "max_command_bytes"),
        (*bounds::MAX_PROMPT_BYTES, "max_prompt_bytes"),
        (*bounds::MAX_APP_CONFIG_BYTES, "max_app_config_bytes"),
        (*bounds::MAX_SPEC_BYTES, "max_spec_bytes"),
        (*bounds::MAX_DEPTH, "max_spec_depth"),
    ] {
        assert_eq!(num as u64, default(key))
    }
}
#[test]
fn test_the_grammar_bounds_are_the_rows_hard_maxima() {
    assert_eq!(*fleet::MAX_COUNT as u64, limit("max_agents_per_fleet").hard_max);
    assert_eq!(*fleet::MAX_COUNT, 10000);
    assert_eq!(*endpoints::MAX_ADMISSION as u64, limit("max_endpoint_admission").hard_max);
    assert_eq!(*endpoints::MAX_ADMISSION, 4096);
    assert_eq!(*fleet::MAX_DISK_MIB, 1 << 30);
    assert_eq!(*fleet::MAX_INODES, u32::MAX as i64);
}
#[test]
fn test_the_numbers_are_registry_rows() {
    assert_eq!(default("min_vm_memory_mib_per_ceiling_gib"), 32);
    assert_eq!(default("max_vm_memory_burst_ratio"), 8);
    assert!(limit("max_vm_memory_burst_ratio").layers.is_empty());
}
#[test]
fn test_the_fixed_rows_are_the_values_the_code_had() {
    let fixed: serde_json::Map<String, serde_json::Value> =
        registry::limits().filter(|r| r.layers.is_empty()).map(|r| (r.name.to_string(), r.default.into())).collect();
    assert_eq!(serde_json::Value::Object(fixed), serde_json::json!({"min_vm_memory_mib":512,"max_volumes_per_fleet":17,"max_message_chars":16384,"min_vm_memory_mib_per_ceiling_gib":32,"max_vm_memory_burst_ratio":8,"max_inline_asset_bytes":8388608,"max_build_setup_s":14400,"max_concurrent_builds":4,"max_command_bytes":32768,"max_prompt_bytes":32768,"max_app_config_bytes":16384,"max_spec_bytes":33554432,"max_spec_depth":64,"max_runtime_config_bytes":268435456}));
    assert_eq!(*volumes::MAX_VOLUMES, 17);
    assert_eq!(fleet::DEFAULT_LIFETIME_SECONDS, 3600);
    let numbers: Vec<_> = hosted::mirrored().into_iter().map(|(name, value, _)| (name, value)).collect();
    assert_eq!(numbers, [("STANDARD_CPU", 1), ("STANDARD_MEMORY_MIB", 2048), ("DEFAULT_LIFETIME_S", 3600), ("MAX_COUNT", 10000), ("MAX_BUILD_SETUP_S", 14400), ("MAX_CONCURRENT_BUILDS", 4)]);
}
#[test]
fn test_pools_are_clean() {
    for pool in [names::COMMON, names::FAMOUS, names::ADJECTIVES, names::NOUNS] {
        assert_eq!(pool.len(), pool.iter().collect::<HashSet<_>>().len());
        for name in pool {
            assert_eq!(fleet::ident(&serde_json::json!(name), "id").unwrap(), *name)
        }
    }
    let pool = names::COMMON;
    for (j, a) in pool.iter().enumerate() {
        for b in &pool[j + 1..] {
            if a.len() == b.len() {
                assert_ne!(a.bytes().zip(b.bytes()).filter(|(x, y)| x != y).count(), 1)
            } else if a.len().abs_diff(b.len()) == 1 {
                let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
                assert!(
                    !(0..long.len()).any(|j| format!("{}{}", &long[..j], &long[j + 1..]) == *short)
                )
            }
        }
    }
}
#[test]
fn test_every_row_is_complete_and_consistent() {
    for row in phases::PHASES {
        assert!(phases::STATES.contains(&row.state.as_str()));
        assert!(matches!(row.source, "node" | "control" | "both"));
        assert!(!row.description.is_empty());
        if row.serves {
            assert!(row.holds);
            assert_eq!(row.state, phases::State::Running)
        }
    }
    let row = phases::phase("stopped").unwrap();
    assert!(!row.holds && !row.serves);
}
#[test]
fn test_stop_reasons_and_refusals() {
    let reasons: Vec<_> = phases::STOP_REASONS.iter().map(|r| r.name).collect();
    assert_eq!(reasons.join(" "), "requested operator lifetime credits build_failed start_failed placement_failed recovery_failed disk_full runtime_incompatible");
    let refusals: Vec<_> = phases::NOT_RESUMABLE.iter().map(|r| r.0).collect();
    assert_eq!(refusals.join(" "), "lifetime_spent run_deleted run_archived dataset_deleted runtime_incompatible nothing_to_resume not_this_authority");
}
#[test]
fn test_contract_file_bytes() {
    assert_eq!(hosted::typescript(), include_str!("../../../spec/generated/contract.ts"));
}
#[test]
fn test_uuid7_layout() {
    let value = ids::uuid7(None).unwrap();
    assert_eq!(fleet::canonical_uuid(&value), Some(value.as_str()));
    let text = value.as_str();
    assert_eq!(&text[14..15], "7");
    assert!(matches!(text.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    assert!(ids::uuid7(Some(1)).unwrap() < ids::uuid7(Some(2)).unwrap());
    assert_eq!(fleet::canonical_uuid(&text.to_uppercase()), None);
    assert_eq!(fleet::canonical_uuid("not-a-uuid"), None);
    assert!(fleet::canonical_uuid("1b4e28ba-2fa1-41d2-883f-18b576515981").is_some())
}
#[test]
fn test_uuid7_failure_order() {
    use std::cell::{Cell, RefCell};
    struct Source {
        count: Cell<usize>,
        fail: Option<usize>,
        calls: RefCell<Vec<serde_json::Value>>,
    }
    impl Source {
        fn event(&self, v: serde_json::Value) -> Result<()> {
            self.calls.borrow_mut().push(v);
            self.count.set(self.count.get() + 1);
            if self.fail == Some(self.count.get()) {
                Err(Error::new("IoError", "injected failure"))
            } else {
                Ok(())
            }
        }
    }
    impl ids::Entropy for Source {
        fn time(&self) -> Result<f64> {
            self.event("time".into())?;
            Ok(123.456)
        }
        fn urandom(&self, buf: &mut [u8]) -> Result<()> {
            self.event(buf.len().into())?;
            for (j, n) in buf.iter_mut().enumerate() {
                *n = j as u8
            }
            Ok(())
        }
    }
    // Normal monotonic progression within and across timestamps.
    let seq = ids::Sequence::default();
    let src = Source { count: Cell::new(0), fail: None, calls: Default::default() };
    let first = seq.uuid7(None, &src).unwrap();
    assert_eq!(first, "00000001-e240-7001-8001-020304050607");
    let second = seq.uuid7(Some(123_455), &src).unwrap(); // clock step-back increments seq
    assert_eq!(second, "00000001-e240-7002-8001-020304050607");
    let third = seq.uuid7(Some(123_457), &src).unwrap(); // clock advance resets seq
    assert_eq!(third, "00000001-e241-7001-8001-020304050607");
    assert!(first < second && second < third);

    // Entropy failure on time() or urandom() propagates without advancing sequence state.
    for fail_step in [1usize, 2, 3] {
        let seq = ids::Sequence::default();
        let src = Source { count: Cell::new(0), fail: Some(fail_step), calls: Default::default() };
        let err = seq.uuid7(None, &src).unwrap_err();
        assert_eq!(err.message, "injected failure");
        let after = seq.uuid7(Some(123_457), &src).unwrap();
        assert_eq!(after, "00000001-e241-7001-8001-020304050607");
    }
}

#[test]
fn parsed_grant_exposes_the_effective_lease() {
    use multiplet_spec::grants::{self, Grant};
    use serde_json::{json, Value};

    let row = json!({"server":"s","url":"https://model/","admission":5,"cacheShare":0.8,
        "floor":{"admission":1,"cacheShare":0.2},"total":{"admission":8,"cacheShare":1.0},
        "seq":4,"issued_at":1,"received_at":2,"hold_s":3,"half_life_s":2});
    let parsed = Grant::parse(&row).unwrap();
    let effective: fn(&Grant, f64) -> multiplet_spec::Result<Value> = Grant::effective;
    let view = effective(&parsed, 7.0).unwrap();
    assert_eq!(view.to_string(), r#"{"server":"s","url":"https://model","admission":3,"cacheShare":0.5,"state":"decaying","age_s":5.0,"seq":4,"granted":{"admission":5,"cacheShare":0.8},"floor":{"admission":1,"cacheShare":0.2},"total":{"admission":8,"cacheShare":1.0}}"#);
    for (now, state) in [(5.0, "granted"), (7.0, "decaying"), (40.0, "floor")] {
        let view = effective(&parsed, now).unwrap();
        assert_eq!(view["state"], state);
        assert_eq!(grants::effective(&row, now).unwrap(), view);
    }
}
