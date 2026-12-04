use nodecore::exposure as e;
use serde_json::json;
use std::sync::Arc;

#[test]
fn internal_addresses_are_the_model_endpoints_and_the_unpublished_own_addresses() {
    let own = || ["10.20.0.5", "100.67.4.5", "192.0.2.8"].map(String::from).to_vec();
    let platform = json!({"models": {"local": {"url": "http://100.65.2.3:30001"}, "hosted": {"url": "https://api.example.com/v1"}},
                          "publish": {"addresses": ["10.20.0.5"]}});
    let got = e::internal_addresses(own(), &platform);
    assert_eq!(got.endpoints, ["http://100.65.2.3:30001", "https://api.example.com/v1"]);
    assert_eq!(got.addresses, ["100.67.4.5", "192.0.2.8"]);

    // Without configuration every own address is internal.
    let empty = e::internal_addresses(own(), &json!(null));
    assert_eq!(empty.addresses, ["10.20.0.5", "100.67.4.5", "192.0.2.8"]);

    // The guard refuses an answer naming an internal endpoint or address, not a published one.
    let guard = got.guard().unwrap();
    assert!(guard.scan(&mut std::iter::once(b"see 100.65.2.3:30001".to_vec()), "t").is_err());
    assert!(guard.scan(&mut std::iter::once(b"from 192.0.2.8".to_vec()), "t").is_err());
    assert!(guard.scan(&mut std::iter::once(b"on 10.20.0.5".to_vec()), "t").is_ok());
}

#[test]
fn the_guard_is_cached_within_its_ttl_and_rebuilt_on_expiry_or_change() {
    let state = e::State::default();
    let platform = json!({"models": {"m": {"url": "http://100.65.2.3:30001"}}});
    let g1 = e::guard(&state, &platform, 1.0).unwrap();
    let g2 = e::guard(&state, &platform, 300.0).unwrap();
    assert!(Arc::ptr_eq(&g1, &g2));
    let g3 = e::guard(&state, &platform, 302.0).unwrap();
    assert!(!Arc::ptr_eq(&g1, &g3));
    let changed = json!({"models": {"m": {"url": "http://100.65.2.4:30001"}}});
    let g4 = e::guard(&state, &changed, 303.0).unwrap();
    assert!(!Arc::ptr_eq(&g3, &g4));
}

#[test]
fn an_incident_is_reported_once_per_fleet_and_route_an_hour() {
    let state = e::State::default();
    assert!(e::should_report(&state, "f", "node /view detail", 10.0));
    assert!(!e::should_report(&state, "f", "node /view next", 20.0));
    assert!(e::should_report(&state, "g", "node /view next", 20.0));
    assert!(e::should_report(&state, "f", "node /files", 20.0));
    assert!(e::should_report(&state, "f", "node /view", 3611.0));
    assert!(!e::should_report(&state, "f", "node /view", 3612.0));
}
#[test]
fn own_addresses_are_the_non_public_addresses_of_the_nodes_own_interfaces() {
    // As `ip -j addr show` lists them (trimmed to the fields read).
    let listed = r#"[
      {"ifindex":1,"ifname":"lo","addr_info":[{"family":"inet","local":"127.0.0.1"},{"family":"inet6","local":"::1"}]},
      {"ifindex":2,"ifname":"eno1","addr_info":[{"family":"inet","local":"192.168.1.8"},{"family":"inet","local":"9.9.9.9"},{"family":"inet6","local":"fe80::1"}]},
      {"ifindex":3,"ifname":"tailscale0","addr_info":[{"family":"inet","local":"100.67.4.5"},{"family":"inet6","local":"fd7a:115c:a1e0::5"}]},
      {"ifindex":4,"ifname":"mt0","addr_info":[{"family":"inet","local":"10.7.0.1"}]},
      {"ifindex":5,"ifname":"docker0","addr_info":[{"family":"inet","local":"172.17.0.1"}]},
      {"ifindex":6,"ifname":"wg0","addr_info":[{"family":"inet","local":"10.20.0.5"},{"family":"inet","local":"192.168.1.8"}]},
      {"ifindex":7,"ifname":"eno2"}
    ]"#;
    let links: Vec<e::Link> = serde_json::from_str(listed).unwrap();
    assert_eq!(e::addresses_of(&links), ["10.20.0.5", "100.67.4.5", "192.168.1.8", "fd7a:115c:a1e0::5"]);
}
