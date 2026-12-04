use node::handlers::*;
use serde_json::json;

#[test]
fn test_receipt_public_view_omits_private_effect_and_permission() {
    let input = json!({
        "status": "running",
        "operation_id": "op-1",
        "execution_receipt": {
            "version": 1,
            "action": "start",
            "operation_id": "op-1",
            "uid": "u-1",
            "at": 1000.0,
            "input_digest": "abc",
            "effect": {"pid": 1234, "private": "secret-path"},
            "permission": {"epoch": 7, "workspace": "/private/host/path"}
        }
    });
    let out = public_result(&input).unwrap();
    let wire = serde_json::to_string(&out).unwrap();
    assert!(!wire.contains("private"));
    assert!(!wire.contains("pid"));
    assert!(out["execution_receipt"].get("effect").is_none());
    assert!(out["execution_receipt"].get("permission").is_none());
    assert_eq!(out["execution_receipt"]["control_epoch"], 7);
}

#[test]
fn test_components_confines_relative_paths() {
    assert_eq!(components(Some("a/b")).unwrap(), vec!["a", "b"]);
    assert_eq!(components(Some("a/./b//")).unwrap(), vec!["a", "b"]);
    assert_eq!(components(Some("")).unwrap(), Vec::<String>::new());
    assert_eq!(components(Some("./")).unwrap(), Vec::<String>::new());

    for bad in [
        json!("../foo"),
        json!("a/../../b"),
        json!("/etc/passwd"),
        json!("///"),
        json!("a\0b"),
        json!(123),
        json!(null),
    ] {
        let Err(Error::Api(err)) = components(bad.as_str()) else {
            panic!("expected ApiError for {bad}");
        };
        assert_eq!(err.status, 400);
        assert_eq!(err.code, Code::BadRequest);
    }
}

#[test]
fn test_check_message_args_validates_text_and_targets() {
    assert!(check_message_args(&json!({"text": "hello"})).is_ok());
    assert!(check_message_args(&json!({"text": "hi", "targets": ["agent-0"]})).is_ok());

    for bad in [
        json!({}),
        json!({"text": ""}),
        json!({"text": "   \n\t"}),
        json!({"text": 42}),
        json!({"text": "x".repeat(16385)}),
        json!({"text": "hi", "targets": []}),
        json!({"text": "hi", "targets": [""]}),
    ] {
        let Err(Error::Api(err)) = check_message_args(&bad) else {
            panic!("expected ApiError for {bad}");
        };
        assert_eq!(err.status, 400);
        assert_eq!(err.code, Code::BadRequest);
    }
}

#[test]
fn test_fleet_id_and_fields_validation() {
    let valid = "018f1234-1234-7000-8000-123456789abc";
    assert_eq!(fleet_id(valid, None).unwrap(), valid);
    assert_eq!(
        fleet_id("legacy", Some(&valid.replace('-', ""))).unwrap(),
        valid
    );
    assert!(fleet_id("legacy", Some("not-a-uuid")).is_err());
    assert!(fleet_id("legacy", None).is_err());

    assert!(fields(&json!({"a": 1}), &["a", "b"], &["a"], "args").is_ok());
    let Err(Error::Api(err)) = fields(&json!({"k": 1}), &["a", "b"], &["a"], "args") else {
        panic!("expected ApiError");
    };
    assert_eq!(err.status, 400);
    assert_eq!(json!(err.details)["unknown"], json!(["k"]));
    assert_eq!(json!(err.details)["missing"], json!(["a"]));
}

#[test]
fn test_iso_and_percentile_basics() {
    assert_eq!(iso(None).unwrap(), None);
    assert_eq!(iso(Some(0.0)).unwrap().as_deref(), Some("1970-01-01T00:00:00Z"));
    assert_eq!(
        iso(Some(0.00125)).unwrap().as_deref(),
        Some("1970-01-01T00:00:00.001250Z")
    );
    assert_eq!(percentile(&mut [], 0.5).unwrap(), None);
    assert_eq!(
        percentile(&mut [10.0, 20.0, 30.0, 40.0], 0.5).unwrap(),
        Some(20.0)
    );
    assert_eq!(
        percentile(&mut [10.0, 20.0, 30.0, 40.0], 0.0).unwrap(),
        Some(10.0)
    );
    assert_eq!(
        percentile(&mut [10.0, 20.0, 30.0, 40.0], 1.0).unwrap(),
        Some(40.0)
    );
}
