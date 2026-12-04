use super::*;
#[test]
fn test_token_picks_the_prefix() {
    for (url, token, want) in [
        ("https://api.example/", TOKEN, "https://api.example/v1"),
        (
            "https://cp.example:8200",
            "admin",
            "https://cp.example:8200/cp/v1",
        ),
        (
            "http://127.0.0.1:8787/api",
            TOKEN,
            "http://127.0.0.1:8787/api/v1",
        ),
    ] {
        assert_eq!(Client::new(url, token).unwrap().url(), want)
    }
}
#[test]
fn test_an_explicit_prefix_wins() {
    for (url, t, want, p, h) in [
        (
            "https://cp.example:8200/cp/v1/",
            "admin",
            "https://cp.example:8200",
            "/cp/v1",
            false,
        ),
        (
            "https://api.example/v1",
            TOKEN,
            "https://api.example",
            "/v1",
            true,
        ),
    ] {
        let c = Client::new(url, t).unwrap();
        assert_eq!((c.base.as_str(), c.prefix, c.hosted), (want, p, h))
    }
}
#[test]
fn test_mismatched_tokens_and_node_urls_are_refused() {
    for (url, t) in [
        ("https://api.example/v1", "admin"),
        ("https://cp.example/cp/v1", TOKEN),
        ("http://node.example:8118/node/v1", "admin"),
        ("http://node.example:8118/v1/commands", "admin"),
    ] {
        let err = Client::new(url, t).err().unwrap();
        assert_eq!((err.class.as_str(), err.code), ("ClientError", 2));
    }
}
#[test]
fn test_operation_paths() {
    let tag = format!("img-sha256-{}", "2".repeat(64));
    for (url, t, build, img) in [
        ("https://a", TOKEN, "/v1/images/build", "/v1/images/"),
        ("https://b", "admin", "/cp/v1/builds", "/cp/v1/builds/"),
    ] {
        let c = Client::new(url, t).unwrap();
        assert_eq!(c.path(c.build_route()), build);
        assert_eq!(c.path(&c.image_route(&tag)), format!("{img}{tag}"));
        assert_eq!(c.path(&c.image_route("a/b")), format!("{img}a%2Fb"));
    }
}
#[test]
fn test_an_api_key_never_goes_over_plain_http_but_to_loopback() {
    for url in [
        "http://api.example",
        "http://10.0.0.5:8787/v1",
        "http://localhost.example",
        "http://cp.example:8200",
    ] {
        for tok in [TOKEN, "admin"] {
            assert!(Client::new(url, tok)
                .err()
                .unwrap()
                .message
                .contains("plain http"))
        }
    }
    for url in [
        "http://127.0.0.1:8787",
        "http://localhost:8787",
        "http://[::1]:8787",
        "https://api.example",
    ] {
        assert!(Client::new(url, TOKEN).unwrap().hosted);
        assert!(!Client::new(url, "admin").unwrap().hosted);
    }
    assert!(
        !Client::new("https://cp.example:8200", "admin")
            .unwrap()
            .hosted
    )
}
#[test]
fn test_origins_compare_scheme_host_and_port() {
    let origin = |t| client::origin_of(t).unwrap();
    assert_eq!(origin("HTTPS://API.Example:443/v1"), "https://api.example");
    assert_eq!(origin("http://cp.example:80/cp/v1"), "http://cp.example");
    assert_ne!(origin("http://api.example"), origin("https://api.example"));
    assert_ne!(
        origin("https://api.example:8443"),
        origin("https://api.example")
    );
    assert!(client::origin_of("file:///etc/passwd").is_err())
}
#[test]
fn origin_and_token_validation_guards() {
    // Malformed IPv6, confusable authorities, and embedded credentials are rejected.
    for bad in [
        "http://[::1]junk:80",
        "http://test\u{ff0f}other",
        "http://t\u{ff0f}@ok",
        "https://user:password@ok",
    ] {
        let err = client::origin_of(bad).unwrap_err();
        assert_eq!((err.class.as_str(), err.code), ("ClientError", 2), "{bad}");
    }
    // Non-ASCII mpt_ token is refused for the hosted API.
    let err = Client::new("https://localhost", "mpt_\u{00e9}\u{00e9}\u{00e9}")
        .err()
        .unwrap();
    assert_eq!((err.class.as_str(), err.code), ("ClientError", 2));
}
