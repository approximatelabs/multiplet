//! The node API's routing and its error answers: a route answers only its methods (405
//! naming the ones it has), an unknown path is 404, and a failure becomes the wire error
//! body with its status and code, a retry hint where the caller should retry shortly.
#[path = "support/state.rs"]
mod state;
use node::handlers::{error_reply, quiesce_with_clock, Error};
use serde_json::Value;
use state::{serial, TestNode};

#[test]
fn a_route_answers_only_its_methods_and_an_unknown_path_is_not_found() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let id = node.create_fleet(1, 1);
    for (method, path, allowed) in [("PATCH", "/info".to_owned(), "GET"), ("PUT", "/fleets".to_owned(), "GET, POST"),
                                    ("POST", format!("/fleets/{id}/files"), "GET"),
                                    ("GET", format!("/fleets/{id}/operations"), "POST")] {
        let (status, v, _) = node.send(method, &path, "", None);
        assert_eq!((status, v["error"]["code"].as_str()), (405, Some("bad_request")), "{method} {path}: {v}");
        assert_eq!(v["error"]["message"], format!("method not allowed; use {allowed}"), "{method} {path}");
    }
    let (status, v, _) = node.send("GET", "/does-not-exist", "", None);
    assert_eq!((status, v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
    // A query parameter a route does not take is refused before anything is read.
    let (status, v, _) = node.send("GET", "/info", "k=v", None);
    assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{v}");
}

#[test]
fn server_faults_are_5xx_with_a_retry_hint_never_400() {
    for (error, status, code, retry) in [
        (Error::from(resources::Error::from(std::io::Error::from_raw_os_error(libc::EBUSY))), 503, "unavailable", true),
        (resources::Error::unavailable("driver restarting").into(), 503, "unavailable", true),
        (Error::ProviderFailure("driver error: setup exited 1".into()), 500, "provider_failure", false),
        (Error::Conflict("collision".into()), 409, "conflict", false),
        (Error::Unsupported("custom".into()), 422, "unsupported", false),
        (resources::Error::capacity("full").into(), 503, "capacity", false),
        (resources::Error::control("unknown fleet foo").into(), 404, "not_found", false),
        (resources::Error::control("other").into(), 400, "bad_request", false),
        (Error::NotResumable("no resume".into(), "r".into()), 409, "not_resumable", false),
        (resources::Error::other("a bug").into(), 500, "internal", false),
    ] {
        let label = format!("{error:?}");
        let (actual, headers, wire) = error_reply(error, "GET info").unwrap();
        let value: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!((actual, value["error"]["code"].as_str()), (status, Some(code)), "{label}: {value}");
        assert_eq!(headers.get("Retry-After").is_some(), retry, "{label}");
        if retry {
            let after: i64 = headers["Retry-After"].parse().unwrap();
            assert_eq!(value["error"]["details"]["retry_after_s"], after, "{label}");
        }
    }
    for (class, message, want) in [("Timeout", "", true), ("ConnectionReset", "", true),
                                   ("DatabaseError", "no such table: fleets", false), ("InvalidValue", "bad", false)] {
        assert_eq!(driver::Error::new(class, message).is_transient_fault(), want, "{class}");
    }
}

#[test]
fn a_clock_that_fails_stops_the_quiesce_wait_with_its_error() {
    for fail_on in [1u64, 2] {
        let reads = std::cell::Cell::new(0u64);
        let err = quiesce_with_clock(std::path::Path::new("."), 1., |p| Ok(p.into()), || {
            reads.set(reads.get() + 1);
            if reads.get() == fail_on {
                Err(resources::Error::io("clock failed").into())
            } else {
                Ok(10.)
            }
        }, |_| panic!("idle"))
        .unwrap_err();
        assert!(err.message().contains("clock failed"));
    }
}
