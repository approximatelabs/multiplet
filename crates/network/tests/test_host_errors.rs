//! A network error as the host code's error: what a client body or the node log shows.
use network::Error as N;

fn host(e: N) -> hostbase::Error {
    hostbase::Error::from(e)
}

#[test]
fn an_os_error_names_its_files() {
    let e = host(N::Os { errno: libc::ENOENT, strerror: "No such file or directory".into(),
                         filename: Some("/state/a".into()), filename2: Some("/state/b".into()) });
    assert_eq!((e.class.as_str(), e.to_string(), e.repr()), ("NotFound",
        "[Errno 2] No such file or directory: '/state/a' -> '/state/b'".to_string(),
        "NotFound(2, 'No such file or directory')".to_string()));
    assert_eq!((e.filename.clone(), e.filename2.clone()), (Some(serde_json::json!("/state/a")), Some(serde_json::json!("/state/b"))));
    let e = host(N::Os { errno: libc::EACCES, strerror: "Permission denied".into(), filename: None, filename2: None });
    assert_eq!((e.to_string(), e.filename.clone()), ("[Errno 13] Permission denied".to_string(), None));
}

#[test]
fn a_timeout_keeps_its_output() {
    let e = host(N::Timeout { message: "timed out after 5 seconds".into(), output: Some(b"out\xff".to_vec()), stderr: None });
    assert_eq!((e.class.as_str(), e.to_string()), ("CommandTimeout", "timed out after 5 seconds".to_string()));
    assert_eq!(e.attrs.get("output"), Some(&serde_json::json!("out\u{fffd}")));
    assert_eq!(e.attrs.get("stderr"), Some(&serde_json::Value::Null));
    let e = host(N::TimeoutText { message: "slow".into(), output: "o".into(), stderr: "".into() });
    assert_eq!((e.attrs.get("output"), e.attrs.get("stderr")), (Some(&serde_json::json!("o")), Some(&serde_json::json!(""))));
    assert_eq!((e.repr(), e.to_string()), ("CommandTimeout()".to_string(), "slow".to_string()));
}
