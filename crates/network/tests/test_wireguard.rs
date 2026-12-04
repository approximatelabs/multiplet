//! WireGuard fleet egress (src/wireguard.rs): config parsing, the exact commands of a
//! fleet's tunnel setup, assignment and teardown, and failing closed. Fake keys only.
mod common;

use common::sv;
use network::effects::RunOpts;
use network::network as net;
use network::wireguard::{self as wg, Exit};
use serde_json::{json, Value};
use std::net::Ipv4Addr;
use std::path::Path;

const UID: &str = "abcdef0123456789";
const SLOT: i64 = 140;

/// A key-shaped value that is no real key.
fn fake_key(c: char) -> String {
    format!("{}A=", c.to_string().repeat(42))
}

fn conf(c: char, endpoint: &str) -> String {
    format!(
        "[Interface]\n# Device: test\nPrivateKey = {}\nAddress = 10.66.1.6/32,fc00::1/128\nDNS = 10.64.0.1\n\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 0.0.0.0/0,::0/0\nEndpoint = {endpoint}\n",
        fake_key(c),
        fake_key(c.to_ascii_uppercase())
    )
}

fn pool_dir(names: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (i, name) in names.iter().enumerate() {
        let c = (b'a' + i as u8) as char;
        std::fs::write(dir.path().join(format!("{name}.conf")), conf(c, &format!("192.0.2.{}:51820", i + 1))).unwrap();
    }
    dir
}

fn settings(dir: &Path, per_fleet: u64) {
    multiplet_config::set_thread(multiplet_config::config_with(json!({
        "network.wireguard_dir": dir, "network.wireguard_per_fleet": per_fleet, "network.wireguard_handshake_s": 2.0,
    })));
}

fn vms(internet: &[bool]) -> Vec<network::policy::Vm> {
    let vms: Vec<Value> = internet.iter().enumerate()
        .map(|(i, on)| json!({"id": format!("vm-{i}"), "network": {"internet": on, "capture": if i == 0 { "proxy" } else { "connections" }}}))
        .collect();
    common::vm_policy(&vms)
}

fn addresses(vms: &[network::policy::Vm]) -> net::AddressMap {
    net::address_map(UID, SLOT as u8, vms, None).unwrap()
}

#[test]
fn parse_keeps_only_what_wg_setconf_takes_and_never_quotes_a_key() {
    let tunnel = wg::parse("us-x-001", &conf('k', "[2001:db8::1]:51820")).unwrap();
    assert_eq!(tunnel.address, Ipv4Addr::new(10, 66, 1, 6));
    assert_eq!(tunnel.dns, Ipv4Addr::new(10, 64, 0, 1));
    assert!(!format!("{tunnel:?}").contains(&fake_key('k')));
    let no_dns = conf('k', "192.0.2.1:51820").replace("DNS = 10.64.0.1\n", "");
    assert_eq!(wg::parse("n", &no_dns).unwrap().dns, wg::FALLBACK_DNS);
    let bad_key = conf('k', "192.0.2.1:51820").replace(&fake_key('k'), "secretsecretsecret");
    for (text, why) in [
        (bad_key, "PrivateKey is not a WireGuard key"),
        (conf('k', "e:1").replace("Address = 10.66.1.6/32,", "Address = "), "no IPv4 Address"),
        (conf('k', "e:1") + &format!("[Peer]\nPublicKey = {}\n", fake_key('z')), "2 [Peer] sections; one is needed"),
        (conf('k', "e:1").replace("Endpoint", "# Endpoint"), "no Endpoint"),
        ("PrivateKey = x\n".to_string(), "a setting outside [Interface] and [Peer]"),
    ] {
        let error = wg::parse("n", &text).unwrap_err();
        assert_eq!(error, why);
        assert!(!error.contains("secret"));
    }
}

#[test]
fn the_pool_reports_unusable_files_and_skips_other_names() {
    let dir = pool_dir(&["b", "a"]);
    std::fs::write(dir.path().join("broken.conf"), "[Interface]\n").unwrap();
    std::fs::write(dir.path().join("bad name.conf"), conf('q', "e:1")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
    let (tunnels, unusable) = wg::pool(dir.path()).unwrap();
    assert_eq!(tunnels.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(unusable, ["bad name.conf: the file name is not [A-Za-z0-9._-]", "broken.conf: no PrivateKey"]);
}

#[test]
fn the_tunnels_the_fleets_vms_use_are_chosen_first() {
    let dir = pool_dir(&["t0", "t1", "t2", "t3"]);
    settings(dir.path(), 2);
    let vms = vms(&[true, true]);
    let mut addresses = addresses(&vms);
    let old = |tunnel: &str| Some(Exit { tunnel: tunnel.into(), device: "old".into(), dns: wg::FALLBACK_DNS });
    addresses["vm-0"].exit = old("t3");
    addresses["vm-1"].exit = old("gone");
    let (pool, _) = wg::pool(dir.path()).unwrap();
    assert_eq!(wg::choose(7, &addresses, &pool.iter().collect::<Vec<_>>(), 2)[0].name, "t3", "the tunnels in use are chosen first");
}

#[test]
fn an_unreadable_pool_refuses_the_start_before_any_command() {
    let dir = tempfile::tempdir().unwrap();
    settings(&dir.path().join("missing"), 32);
    let vms = vms(&[true]);
    let error = wg::setup(UID, SLOT, &vms, &addresses(&vms), &|_, _| Ok(())).unwrap_err();
    assert!(error.to_string().starts_with("cannot read the WireGuard config directory"));
}

#[test]
fn off_is_untouched() {
    multiplet_config::set_thread(multiplet_config::config_with(json!({})));
    let vms = vms(&[true]);
    assert_eq!(wg::setup(UID, SLOT, &vms, &addresses(&vms), &|_, _| Ok(())).unwrap(), None);
}

#[test]
fn dns_through_the_tunnel_asks_for_a_records_and_reads_only_its_reply() {
    let query = wg::query(0x1234, "api.example.com.").unwrap();
    assert_eq!(query, [&[0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0][..], b"\x03api\x07example\x03com\x00", &[0, 1, 0, 1]].concat());
    assert_eq!(wg::query(1, "a..b"), None);
    let mut reply = query.clone();
    reply[2] = 0x81;
    reply[3] = 0x80;
    reply[7] = 2; // two answers: a CNAME, then an A by a compressed name
    reply.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 12]);
    reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34]);
    assert_eq!(wg::answers(&reply, 0x1234), Some(vec![Ipv4Addr::new(93, 184, 216, 34)]));
    assert_eq!(wg::answers(&reply, 0x9999), None, "another query's reply");
    assert_eq!(wg::answers(&reply[..reply.len() - 2], 0x1234), None, "truncated");
    reply[3] = 0x83;
    assert_eq!(wg::answers(&reply, 0x1234), Some(vec![]), "NXDOMAIN");
    let exit = Exit { tunnel: "t".into(), device: "mwnotthere0".into(), dns: wg::FALLBACK_DNS };
    assert_eq!(wg::resolve(&exit, "192.0.2.7", 2.0).unwrap(), ["192.0.2.7"]);
    assert!(matches!(wg::resolve(&exit, "example.com", 2.0).unwrap_err().underlying(), ::network::Error::Os { .. } | ::network::Error::Gai(_)), "no tunnel: no lookup");
}

// ---- The kernel state of a fleet's tunnels, against a fake kernel that keeps state: links,
// nftables tables and rules, as the commands change them.

#[test]
fn the_fleet_table_redirects_dns_and_relayed_tcp_and_rejects_anything_else_leaving() {
    let text = wg::rules(UID, 140, &[Ipv4Addr::new(10, 140, 1, 3)]);
    assert_eq!(text, "table ip mpw_abcdef0 {}\ndelete table ip mpw_abcdef0\ntable ip mpw_abcdef0 {\n\
        \tset relay { type ipv4_addr; elements = { 10.140.1.3 }; }\n\
        \tchain divert {\n\t\ttype nat hook prerouting priority dstnat; policy accept;\n\
        \t\tiifname \"mtabcdef0*\" udp dport 53 dnat to 10.140.0.1:28652\n\
        \t\tiifname \"mtabcdef0*\" ip daddr != 10.140.0.0/16 ip saddr @relay meta l4proto tcp dnat to 10.140.0.1:28396\n\t}\n\
        \tchain closed {\n\t\ttype filter hook forward priority filter; policy accept;\n\
        \t\tiifname \"mtabcdef0*\" oifname != \"mtabcdef0*\" ct direction original counter reject with icmp type admin-prohibited\n\t}\n}\n");
}

#[test]
fn the_proxy_policy_lists_every_internet_vm_of_a_tunnel_fleet() {
    let vms = vms(&[true, true, false]);
    let mut addresses = addresses(&vms);
    let plain = serde_json::to_value(network::egress::proxy_policy(&vms, &addresses, &[]).unwrap()).unwrap();
    assert!(plain.get("tunnels").is_none());
    assert_eq!(plain["vms"].as_object().unwrap().len(), 1, "without tunnels only the proxy-mode VM");
    for (vm, i) in [("vm-0", 0), ("vm-1", 1)] {
        addresses[vm].exit = Some(Exit { tunnel: format!("t{i}"), device: wg::device(UID, i), dns: wg::FALLBACK_DNS });
    }
    let policy = serde_json::to_value(network::egress::proxy_policy(&vms, &addresses, &[]).unwrap()).unwrap();
    assert_eq!(policy["tunnels"], true);
    assert_eq!(policy["vms"]["10.140.1.2"]["exit"], json!({"tunnel": "t0", "device": "mpwgabcdef000", "dns": "1.1.1.1"}));
    assert!(policy["vms"]["10.140.1.2"].get("relay").is_none(), "the proxy-mode VM keeps its policy");
    assert_eq!(policy["vms"]["10.140.1.3"]["relay"], true);
    assert_eq!(policy["vms"]["10.140.1.3"]["allow"], Value::Null);
    assert!(policy["vms"].get("10.140.1.4").is_none(), "no internet, no entry");
}

// ---- Fast failover (the proxy's choice, the probe on each observation, suspects).

fn exit_of(tunnel: &str, index: usize) -> Exit {
    Exit { tunnel: tunnel.into(), device: wg::device(UID, index), dns: Ipv4Addr::new(10, 64, 0, 1) }
}

#[test]
fn a_failed_tunnel_moves_the_vm_to_another_healthy_one_and_none_left_is_closed() {
    let tunnels = [exit_of("t0", 0), exit_of("t1", 1), exit_of("t2", 2)];
    let none = std::collections::HashSet::new();
    // A connect failure through t0: another tunnel, never t0.
    for key in 0..6 {
        let moved = wg::failover(&tunnels[0].device, &tunnels, &none, key).unwrap();
        assert_ne!(moved.device, tunnels[0].device);
    }
    // VMs spread over the healthy tunnels by their key.
    assert_ne!(wg::failover(&tunnels[0].device, &tunnels, &none, 0), wg::failover(&tunnels[0].device, &tunnels, &none, 1));
    // Suspect tunnels are skipped.
    let suspect: std::collections::HashSet<String> = [tunnels[1].device.clone()].into();
    assert_eq!(wg::failover(&tunnels[0].device, &tunnels, &suspect, 7).unwrap().tunnel, "t2");
    // None left: closed.
    let all: std::collections::HashSet<String> = tunnels.iter().map(|t| t.device.clone()).collect();
    assert_eq!(wg::failover(&tunnels[0].device, &tunnels, &all, 0), None);
    assert_eq!(wg::failover(&tunnels[0].device, &tunnels[..1], &none, 0), None);
}

#[test]
fn only_a_timeout_or_a_gone_link_is_a_tunnel_failure() {
    use std::io::{Error as IoError, ErrorKind};
    assert!(wg::tunnel_failure(&IoError::from(ErrorKind::TimedOut)));
    for errno in [libc::ENODEV, libc::ENETUNREACH, libc::EHOSTUNREACH, libc::ETIMEDOUT, libc::ENETDOWN] {
        assert!(wg::tunnel_failure(&IoError::from_raw_os_error(errno)), "{errno}");
    }
    // A refusal is the far end answering through the tunnel; a TLS or policy error is not the tunnel's.
    assert!(!wg::tunnel_failure(&IoError::from_raw_os_error(libc::ECONNREFUSED)));
    assert!(!wg::tunnel_failure(&IoError::other("certificate verify failed")));
    assert!(!wg::tunnel_failure(&IoError::from(ErrorKind::WouldBlock)));
}

#[test]
fn the_probe_tries_the_configs_resolver_and_two_anycast_resolvers() {
    let targets = wg::probe_targets(&exit_of("t0", 0));
    assert_eq!(targets.iter().map(ToString::to_string).collect::<Vec<_>>(), ["10.64.0.1:53", "1.1.1.1:443", "9.9.9.9:443"]);
    // A device that does not exist answers nothing, at once.
    let started = std::time::Instant::now();
    assert_eq!(wg::probe(&[("mpwgnothere00".into(), targets)], 2.0), [false]);
    assert!(started.elapsed().as_secs_f64() < 1.0);
}

#[test]
fn the_proxys_reports_are_read_by_device_name_only_and_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let d0 = wg::device(UID, 0);
    wg::report_suspect(dir.path(), &d0, "connect: connection timed out").unwrap();
    assert!(wg::report_suspect(dir.path(), "eth0", "x").is_err(), "only tunnel devices are reported");
    let reports = dir.path().join(wg::SUSPECT_DIR);
    std::fs::write(reports.join("notes"), "x").unwrap();
    std::os::unix::fs::symlink("/etc/hostname", reports.join(wg::device(UID, 1))).unwrap();
    std::fs::write(reports.join(wg::device(UID, 2)), "a\u{1b}[31m reason\n").unwrap();
    let found = wg::suspects(dir.path());
    assert_eq!(found, [
        wg::Suspect { device: d0.clone(), reason: "connect: connection timed out".into() },
        wg::Suspect { device: wg::device(UID, 2), reason: "a[31m reason".into() },
    ]);
    wg::clear_suspects(dir.path(), &found);
    assert!(wg::suspects(dir.path()).is_empty());
    assert!(reports.join("notes").exists() && reports.join(wg::device(UID, 1)).is_symlink());
}

#[test]
fn tunnels_are_chosen_uniformly_at_random() {
    let dir = pool_dir(&["t0", "t1", "t2", "t3", "t4"]);
    let (pool, _) = wg::pool(dir.path()).unwrap();
    let pool: Vec<&wg::Tunnel> = pool.iter().collect();
    let vms = vms(&[true]);
    let addresses = addresses(&vms);
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    let mut state = 1u64;
    for _ in 0..20_000 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        for t in wg::choose(state, &addresses, &pool, 2) {
            *counts.entry(t.name.clone()).or_default() += 1;
        }
    }
    // 40,000 picks over 5 configs: 8,000 each, within 3%.
    for (name, count) in &counts {
        assert!((7760..=8240).contains(count), "{name} chosen {count} times");
    }
    assert_eq!(counts.len(), 5);
}

const BLOCK: &str = "e2ewg_block";

/// Drop everything this host sends to the tunnel's server, in this test's own table.
fn block(dir: &Path, exit: &Exit) -> std::time::Instant {
    let (pool, _) = wg::pool(dir).unwrap();
    let endpoint = pool.iter().find(|t| t.name == exit.tunnel).unwrap().endpoint.clone();
    let (host, port) = endpoint.rsplit_once(':').unwrap();
    let rule = format!("\t\tip daddr {host} udp dport {port} drop\n");
    let script = if sh(&["nft", "list", "tables"]).contains(BLOCK) {
        format!("add rule ip {BLOCK} out {}", rule.trim())
    } else {
        format!("table ip {BLOCK} {{\n\tchain out {{\n\t\ttype filter hook output priority 0; policy accept;\n{rule}\t}}\n}}\n")
    };
    let mut nft = std::process::Command::new("nft").args(["-f", "-"]).stdin(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut nft.stdin.take().unwrap(), script.as_bytes()).unwrap();
    assert!(nft.wait().unwrap().success());
    std::time::Instant::now()
}

/// The host's links, rules, nftables tables, namespaces and main routes before a test.
struct Baseline {
    links: Vec<String>,
    rules: String,
    tables: String,
    namespaces: String,
    routes: String,
}

impl Baseline {
    fn now() -> Baseline {
        let mut links: Vec<String> = sh(&["ip", "-o", "link", "show"]).lines()
            .filter_map(|l| l.split(": ").nth(1).map(|n| n.split('@').next().unwrap().to_owned())).collect();
        links.sort();
        Baseline {
            links,
            rules: sh(&["ip", "rule", "show"]).lines().filter(|l| !other_fleets(l)).map(|l| l.to_owned() + "\n").collect(),
            tables: sh(&["nft", "list", "tables"]).lines().filter(|l| !other_fleets(l)).map(|l| l.to_owned() + "\n").collect(),
            namespaces: sh(&["ip", "netns", "list"]),
            // Production's VM and gateway routes come and go with its fleets.
            routes: sh(&["ip", "route", "show", "table", "main"]).lines().filter(|l| !l.contains(" dev mt") && !l.contains(" dev mp")).map(|l| l.to_owned() + "\n").collect(),
        }
    }

    /// Everything as it was, apart from what production changed meanwhile (VM taps and
    /// their namespaces, other fleets' tunnels), which is reported, never touched.
    fn unchanged(&self) {
        let after = Baseline::now();
        let ours = |name: &str| name.contains("e2ewg");
        let mine_before: Vec<&String> = self.links.iter().filter(|l| ours(l)).collect();
        let mine_after: Vec<&String> = after.links.iter().filter(|l| ours(l)).collect();
        assert_eq!(mine_before, mine_after, "a link of this test is left");
        let others = |b: &Baseline| b.links.iter().filter(|l| !ours(l)).cloned().collect::<Vec<_>>();
        if others(self) != others(&after) {
            eprintln!("note: links of other software changed during the test (production VMs or fleets); not this test's");
        }
        assert_eq!(self.rules, after.rules, "ip rules differ from the baseline");
        assert_eq!(self.tables, after.tables, "nftables tables differ from the baseline");
        assert_eq!(self.routes, after.routes, "the main routing table differs from the baseline");
        assert!(!after.namespaces.contains("e2ewg"));
        eprintln!("cleanup: links, rules, nftables tables and main routes back to the baseline");
    }
}

// Real tunnels, as root, on a test machine (never a production node). The configs are read
// where they are, never copied or printed. Build the tests, then run the binary under sudo:
//
//   MULTIPLET_WG_TEST_DIR=/path/to/confs sudo -E <target>/debug/deps/test_wireguard-<hash> \
//       --ignored --test-threads 1 --nocapture real_
//
// Each brings tunnels up for a made-up fleet (uid `e2ewg..`, slot 251, no taps) and removes
// everything it made; `ip link`, `ip rule`, `nft list tables` and `wg show` are checked after.

const REAL_UID: &str = "e2ewg0000000test";
const REAL_SLOT: i64 = 251;

fn real_dir() -> std::path::PathBuf {
    std::env::var_os("MULTIPLET_WG_TEST_DIR").expect("MULTIPLET_WG_TEST_DIR names a directory of client configs").into()
}

fn real_settings(dir: &Path, per_fleet: u64) {
    multiplet_config::set_thread(multiplet_config::config_with(json!({
        "network.wireguard_dir": dir, "network.wireguard_per_fleet": per_fleet,
    })));
}

fn sh(argv: &[&str]) -> String {
    let out = std::process::Command::new(argv[0]).args(&argv[1..]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// GET https://api.ipify.org through `exit`: the name resolved through the tunnel's DNS,
/// the connection bound to its link (the egress proxy's two steps). Answers (address, s).
fn whats_my_ip(exit: Option<&Exit>) -> (String, f64) {
    let started = std::time::Instant::now();
    let mut argv = vec!["curl".to_string(), "-sS4".into(), "--max-time".into(), "20".into()];
    if let Some(exit) = exit {
        let ip = wg::resolve(exit, "api.ipify.org", 4.0).unwrap().into_iter().next().expect("api.ipify.org resolves through the tunnel");
        argv.extend(["--interface".into(), exit.device.clone(), "--resolve".into(), format!("api.ipify.org:443:{ip}")]);
    }
    argv.push("https://api.ipify.org".into());
    let out = std::process::Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
    (String::from_utf8_lossy(&out.stdout).trim().to_owned(), started.elapsed().as_secs_f64())
}

fn assert_nothing_left() {
    let prefix = format!("{}{}", wg::LINK_PREFIX, &REAL_UID[..7]);
    assert!(!sh(&["ip", "-o", "link", "show"]).contains(&prefix), "a tunnel link is left");
    assert!(!sh(&["wg", "show", "interfaces"]).contains(&prefix), "a WireGuard interface is left");
    assert!(!sh(&["ip", "rule", "show"]).lines().any(mine_rule), "a tunnel rule of this test is left");
    assert!(!sh(&["nft", "list", "tables"]).contains(&wg::nft_table(REAL_UID)), "the fleet table is left");
    assert!(sh(&["ip", "netns", "list"]).lines().all(|ns| !ns.contains("e2ewg")), "a namespace is left");
}

#[test]
#[ignore]
fn real_tunnels_exit_by_distinct_addresses_and_leave_nothing() {
    let dir = real_dir();
    let (pool, unusable) = wg::pool(&dir).unwrap();
    eprintln!("configs: {} usable, {} unusable", pool.len(), unusable.len());
    let routes_before = sh(&["ip", "route", "show", "table", "main"]);
    let (host_ip, _) = whats_my_ip(None);
    assert!(!host_ip.is_empty(), "the host reaches the what-is-my-ip service");
    real_settings(&dir, 3);
    let vms = vms(&[true, true, true]);
    let started = std::time::Instant::now();
    let result = wg::setup(REAL_UID, REAL_SLOT, &vms, &net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap(), &|_, _| Ok(()));
    let setup_s = started.elapsed().as_secs_f64();
    let checked = std::panic::catch_unwind(|| {
        let result = result.unwrap().unwrap();
        let report = result.report.unwrap();
        eprintln!("setup {setup_s:.2} s: {} of {} tunnels up (links {:.2} s, handshakes {:.2} s), dead {:?}",
            report.healthy, report.requested, report.up_s, report.handshake_s, report.dead.len());
        assert_eq!(report.healthy, 3);
        let mut seen = std::collections::BTreeSet::new();
        for vm in ["vm-0", "vm-1", "vm-2"] {
            let exit = result.addresses[vm].exit.clone().unwrap();
            let (ip, request_s) = whats_my_ip(Some(&exit));
            let differs = !ip.is_empty() && ip != host_ip;
            eprintln!("{vm} by {}: first request {request_s:.2} s, exit is not the host's: {differs}", exit.device);
            assert!(differs, "{vm}'s exit must not be the host's address");
            assert!(request_s < 20.0);
            seen.insert(ip);
        }
        eprintln!("distinct exit addresses: {} of 3", seen.len());
        assert_eq!(seen.len(), 3, "each tunnel exits by its own address");
        // Fail closed: a socket bound to a removed tunnel cannot leave by the host.
        let exit = result.addresses["vm-0"].exit.clone().unwrap();
        sh(&["ip", "link", "delete", &exit.device]);
        let (ip, _) = whats_my_ip_bound_only(&exit);
        assert!(ip.is_empty(), "a request bound to a deleted tunnel must fail, not leave by the host");
    });
    remove_fleet(REAL_UID).unwrap();
    assert_nothing_left();
    assert_eq!(sh(&["ip", "route", "show", "table", "main"]), routes_before, "the main table is untouched");
    checked.unwrap();
}

/// curl bound to the link, with a fixed address (no lookup): proves the socket path alone.
fn whats_my_ip_bound_only(exit: &Exit) -> (String, f64) {
    let started = std::time::Instant::now();
    let out = std::process::Command::new("curl")
        .args(["-sS4", "--max-time", "10", "--interface", &exit.device, "https://1.1.1.1/cdn-cgi/trace"])
        .output().unwrap();
    (String::from_utf8_lossy(&out.stdout).trim().to_owned(), started.elapsed().as_secs_f64())
}

#[test]
#[ignore]
fn real_dead_endpoint_is_replaced_by_another_config() {
    // A pool of one real config and one whose server never answers (a throwaway key, a
    // documentation address). The dead one is the VM's recorded exit, so it is tried first.
    let real = wg::pool(&real_dir()).unwrap().0.into_iter().next().unwrap().name;
    let pool = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(real_dir().join(format!("{real}.conf")), pool.path().join("live.conf")).unwrap();
    let key = sh(&["wg", "genkey"]);
    let public = {
        let mut child = std::process::Command::new("wg").arg("pubkey").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(key.as_bytes()).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    };
    std::fs::write(pool.path().join("dead.conf"), format!(
        "[Interface]\nPrivateKey = {}\nAddress = 10.99.0.2/32\n[Peer]\nPublicKey = {}\nAllowedIPs = 0.0.0.0/0\nEndpoint = 192.0.2.1:51820\n",
        key.trim(), public.trim())).unwrap();
    real_settings(pool.path(), 1);
    let vms = vms(&[true]);
    let mut addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    addresses["vm-0"].exit = Some(Exit { tunnel: "dead".into(), device: "old".into(), dns: wg::FALLBACK_DNS });
    let started = std::time::Instant::now();
    let result = wg::setup(REAL_UID, REAL_SLOT, &vms, &addresses, &|_, _| Ok(()));
    let setup_s = started.elapsed().as_secs_f64();
    remove_fleet(REAL_UID).unwrap();
    assert_nothing_left();
    let result = result.unwrap().unwrap();
    let report = result.report.unwrap();
    eprintln!("setup {setup_s:.2} s; report: healthy {} of {}, dead {:?}", report.healthy, report.requested, report.dead);
    assert_eq!(report.dead, ["dead"]);
    assert_eq!(report.healthy, 1);
    assert_eq!(result.addresses["vm-0"].exit.as_ref().unwrap().tunnel, "live");
}

#[test]
#[ignore]
fn real_killed_process_leaves_tunnels_the_start_up_sweep_removes() {
    if std::env::var_os("MULTIPLET_WG_TEST_CHILD").is_some() {
        // The child: bring tunnels up, then wait to be killed.
        real_settings(&real_dir(), 2);
        let vms = vms(&[true, true]);
        wg::setup(REAL_UID, REAL_SLOT, &vms,
            &net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap(), &|_, _| Ok(())).unwrap().unwrap();
        println!("UP");
        std::thread::sleep(std::time::Duration::from_secs(120));
        return;
    }
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--nocapture", "real_killed_process_leaves_tunnels_the_start_up_sweep_removes"])
        .env("MULTIPLET_WG_TEST_CHILD", "1").stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("UP") {
        line.clear();
        assert!(std::io::BufRead::read_line(&mut out, &mut line).unwrap() > 0, "the child failed before its tunnels were up");
    }
    child.kill().unwrap(); // SIGKILL: no teardown runs
    child.wait().unwrap();
    let prefix = format!("{}{}", wg::LINK_PREFIX, &REAL_UID[..7]);
    let left = sh(&["ip", "-o", "link", "show", "type", "wireguard"]).lines().filter(|l| l.contains(&prefix)).count();
    eprintln!("after SIGKILL: {left} tunnel links left");
    assert_eq!(left, 2);
    // Start-up: this fleet has no workspace on the node, so its leftovers go. Every other
    // fleet with tunnels here (a production node on the same machine) counts as present.
    let others = network::record::Installed {
        devices: sh(&["ip", "-o", "link", "show", "type", "wireguard"]).lines().filter_map(|l| Some(l.split(": ").nth(1)?.split('@').next()?.to_owned()))
            .filter(|name| !name.starts_with(&prefix)).collect(),
        nft: sh(&["nft", "list", "tables", "ip"]).lines().filter_map(|l| l.strip_prefix("table ")).filter(|t| !t.contains(&wg::nft_table(REAL_UID))).map(str::to_owned).collect(),
        ..Default::default()
    };
    let gone = wg::sweep(&others).unwrap();
    eprintln!("sweep removed {} links", gone.len());
    assert_nothing_left();
}

/// A per-tunnel rule (earlier versions) or the node's tunnel rule.
fn mine_rule(line: &str) -> bool {
    line.contains(&format!("fwmark 0x{:x}", wg::ROUTE_MARK))
}

/// Lines of `nft list tables` that belong to other fleets, which a production node on the
/// same machine may add or remove during a test.
fn other_fleets(line: &str) -> bool {
    line.split_whitespace().nth(2).is_some_and(|t| t.starts_with("mp") && !t.contains("e2ewg"))
}

// ---- Local real tests: the kernel, the fleet's own network code and a WireGuard provider
// of the test's own (throwaway keys). Each runs in private network and mount namespaces of
// its thread (`common::private`): every link, rule, nftables table, iptables rule, named
// namespace and /run file it makes is there, out of sight and reach of anything on the
// machine, and nothing is sent to any real provider. Run them as root:
//
//   sudo <target>/debug/deps/test_wireguard-<hash> --ignored --test-threads 1 --nocapture local_

/// The test thread in private namespaces; dropped, it is back in the machine's own, whose
/// links, rules, tables and routes are checked unchanged.
struct Isolated {
    private: common::private::Private,
    baseline: Baseline,
}

impl Isolated {
    fn enter() -> Isolated {
        let baseline = Baseline::now();
        Isolated { private: common::private::Private::enter(), baseline }
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        self.private.leave();
        if !std::thread::panicking() {
            self.baseline.unchanged();
        }
    }
}

// The provider: one network namespace with a server interface per config, whose
// "internet" is 1.1.1.1 on its loopback: dnsmasq answers DNS there (UDP and TCP, every name
// as 1.1.1.1) and a small server on port 80 answers each request with the address it came
// from. It is also the private host's only way out (its default route), so a packet that
// left by the host's own interface instead of a tunnel is answered with the host's
// address, HOST_ADDRESS, and caught.

const PROVIDER_NS: &str = "e2ewg-prov";
const PROVIDER_HOST: &str = "e2ewgp0";
const HOST_ADDRESS: &str = "172.31.251.1";

struct Provider {
    dir: tempfile::TempDir,
    dnsmasq: std::process::Child,
}

fn run(argv: &[&str]) {
    let status = std::process::Command::new(argv[0]).args(&argv[1..]).status().unwrap();
    assert!(status.success(), "{argv:?}");
}

fn genkey() -> (String, String) {
    let private = sh(&["wg", "genkey"]).trim().to_owned();
    let mut child = std::process::Command::new("wg").arg("pubkey").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), private.as_bytes()).unwrap();
    let public = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap().trim().to_owned();
    (private, public)
}

impl Provider {
    /// `count` servers at 172.31.251.2:51820.., client i at 10.99.0.(i+2).
    fn start(count: usize) -> Provider {
        let dir = tempfile::tempdir().unwrap();
        run(&["ip", "netns", "add", PROVIDER_NS]);
        run(&["ip", "link", "add", PROVIDER_HOST, "type", "veth", "peer", "name", "eth0", "netns", PROVIDER_NS]);
        run(&["ip", "addr", "add", &format!("{HOST_ADDRESS}/32"), "peer", "172.31.251.2/32", "dev", PROVIDER_HOST]);
        run(&["ip", "link", "set", PROVIDER_HOST, "up"]);
        run(&["ip", "route", "add", "default", "via", "172.31.251.2"]);
        let inside = |argv: &[&str]| {
            let mut full = vec!["ip", "netns", "exec", PROVIDER_NS];
            full.extend_from_slice(argv);
            run(&full);
        };
        inside(&["ip", "addr", "add", "172.31.251.2/32", "peer", &format!("{HOST_ADDRESS}/32"), "dev", "eth0"]);
        inside(&["ip", "link", "set", "eth0", "up"]);
        inside(&["ip", "link", "set", "lo", "up"]);
        inside(&["ip", "addr", "add", "1.1.1.1/32", "dev", "lo"]);
        for i in 0..count {
            let (server_private, server_public) = genkey();
            let (client_private, client_public) = genkey();
            let (wg, client) = (format!("wg{i}"), format!("10.99.0.{}", i + 2));
            inside(&["ip", "link", "add", &wg, "type", "wireguard"]);
            let key_file = dir.path().join(format!("s{i}.key"));
            std::fs::write(&key_file, &server_private).unwrap();
            inside(&["wg", "set", &wg, "listen-port", &(51820 + i).to_string(), "private-key", key_file.to_str().unwrap(),
                     "peer", &client_public, "allowed-ips", &format!("{client}/32")]);
            inside(&["ip", "addr", "add", "10.99.0.1/32", "dev", &wg]);
            inside(&["ip", "link", "set", &wg, "up"]);
            inside(&["ip", "route", "add", &format!("{client}/32"), "dev", &wg]);
            let conf = format!(
                "[Interface]\nPrivateKey = {client_private}\nAddress = {client}/32\nDNS = 1.1.1.1\n\n[Peer]\nPublicKey = {server_public}\n\
                 AllowedIPs = 0.0.0.0/0\nEndpoint = 172.31.251.2:{}\n", 51820 + i);
            std::fs::write(dir.path().join(format!("local-{i:02}.conf")), conf).unwrap();
        }
        let dnsmasq = std::process::Command::new("ip")
            .args(["netns", "exec", PROVIDER_NS, "dnsmasq", "--keep-in-foreground", "--conf-file=/dev/null", "--no-resolv", "--no-hosts",
                   "--listen-address=1.1.1.1", "--bind-interfaces", "--address=/#/1.1.1.1", "--user=root", "--pid-file="])
            .spawn().unwrap();
        std::thread::spawn(|| {
            let ns = std::fs::File::open(format!("/run/netns/{PROVIDER_NS}")).unwrap();
            assert_eq!(unsafe { libc::setns(std::os::fd::AsRawFd::as_raw_fd(&ns), libc::CLONE_NEWNET) }, 0);
            let listener = std::net::TcpListener::bind("1.1.1.1:80").unwrap();
            for mut stream in listener.incoming().flatten() {
                let peer = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
                let mut buf = [0u8; 2048];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let _ = std::io::Write::write_all(&mut stream, format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{peer}", peer.len()).as_bytes());
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(500));
        Provider { dir, dnsmasq }
    }

    fn confs(&self) -> &Path {
        self.dir.path()
    }

    fn settings(&self, per_fleet: u64) {
        multiplet_config::set_thread(multiplet_config::config_with(json!({
            "network.wireguard_dir": self.confs(), "network.wireguard_per_fleet": per_fleet,
        })));
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        let _ = self.dnsmasq.kill();
        let _ = self.dnsmasq.wait();
        sh(&["ip", "netns", "delete", PROVIDER_NS]);
    }
}

/// A guest: a named namespace behind a veth named and routed like its tap (the link's peer
/// route stands for production's `route ... dev tap src gateway`), resolver 1.1.1.1.
struct Guests(Vec<(String, String, String, String)>);

impl Guests {
    fn add(vms: &[network::policy::Vm], addresses: &net::AddressMap) -> Guests {
        let guests = Guests(vms.iter().map(|vm| {
            let row = &addresses[&vm.id];
            let ip = row.ip().unwrap().to_string();
            (format!("e2ewg-{}", vm.id), row.tap().unwrap().to_owned(), ip.clone(), format!("{}.1", ip.rsplit_once('.').unwrap().0))
        }).collect());
        for (ns, tap, ip, gateway) in &guests.0 {
            std::fs::create_dir_all(format!("/etc/netns/{ns}")).unwrap();
            std::fs::write(format!("/etc/netns/{ns}/resolv.conf"), "nameserver 1.1.1.1\n").unwrap();
            run(&["ip", "netns", "add", ns]);
            run(&["ip", "link", "add", tap, "type", "veth", "peer", "name", "eth0", "netns", ns]);
            run(&["ip", "-n", ns, "addr", "add", &format!("{ip}/32"), "peer", &format!("{gateway}/32"), "dev", "eth0"]);
            run(&["ip", "-n", ns, "link", "set", "eth0", "up"]);
            run(&["ip", "-n", ns, "link", "set", "lo", "up"]);
            run(&["ip", "-n", ns, "route", "add", "default", "via", gateway]);
            run(&["ip", "addr", "add", &format!("{gateway}/32"), "peer", &format!("{ip}/32"), "dev", tap]);
            run(&["sysctl", "-q", "-w", &format!("net.ipv4.conf.{tap}.proxy_arp=1")]);
            run(&["ip", "link", "set", tap, "up"]);
        }
        guests
    }

    fn exec(&self, i: usize, argv: &[&str]) -> (bool, String) {
        let out = std::process::Command::new("ip").args(["netns", "exec", &self.0[i].0]).args(argv).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

impl Drop for Guests {
    fn drop(&mut self) {
        for (ns, _, _, _) in &self.0 {
            sh(&["ip", "netns", "delete", ns]);
            let _ = std::fs::remove_dir_all(format!("/etc/netns/{ns}"));
        }
        let _ = std::fs::remove_dir("/etc/netns");
    }
}

/// The fleet's egress proxy for its proxy-mode VMs, as the fleet runs it (here a thread).
fn start_proxy(work: &Path, vms: &[network::policy::Vm], assigned: &net::AddressMap, tunnels: &[Exit], listen: &str) -> (String, std::path::PathBuf) {
    let confdir = work.join("proxy-ca");
    network::egress::generate_native_ca(&confdir).unwrap();
    let policy_path = work.join(network::egress::POLICY_FILE);
    network::egress::write_policy(&policy_path, &network::egress::proxy_policy(vms, assigned, tunnels).unwrap()).unwrap();
    let port = network::egress::proxy_port(REAL_SLOT).unwrap() as u16;
    // SAFETY: set before the proxy thread starts; one proxy per test process run.
    unsafe {
        std::env::set_var(network::egress::EGRESS_POLICY_ENV, &policy_path);
        std::env::set_var("MULTIPLET_EGRESS_RECORD_DIR", work.join("egress"));
        std::env::set_var("MULTIPLET_EGRESS_FLEET", "e2ewg-test");
    }
    let listen = listen.to_owned();
    let address = format!("http://{listen}:{port}");
    std::thread::spawn(move || {
        // The proxy runs in the test's private namespace too.
        network::native_proxy::run(&confdir, &listen, port)
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    (address, policy_path)
}

fn tunnel_address(device: &str) -> String {
    sh(&["ip", "-4", "-o", "addr", "show", "dev", device]).split_whitespace().nth(3).unwrap_or("").split('/').next().unwrap().to_owned()
}

#[test]
#[ignore]
fn local_blocked_tunnel_fails_over_in_seconds_and_is_replaced_at_the_next_pass() {
    // Three of the provider's tunnels for a fleet; vm-0 is proxy-mode. One tunnel's server is
    // blocked: vm-0's next request must succeed by another tunnel within ~2.5 s, the
    // observation pass (here `repair`, every 5 s) must replace it, and the exit is never the
    // host's. Then a tunnel no request uses is blocked: one pass finds it.
    let isolated = Isolated::enter();
    let provider = Provider::start(8);
    provider.settings(3);
    let vms = vms(&[true; 3]); // as many internet VMs as tunnels: a fleet brings up no more
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let work = tempfile::tempdir().unwrap();
    let guests = Guests::add(&vms[..1], &addresses);
    let up = net::setup(REAL_UID, REAL_SLOT, &vms, &addresses, None, &|_, _| Ok(())).unwrap().unwrap();
    let (mut assigned, mut tunnels) = (up.addresses, up.tunnels);
    assert_eq!(tunnels.len(), 3);
    let (proxy, policy_path) = start_proxy(work.path(), &vms, &assigned, &tunnels, &guests.0[0].3);
    let records = work.path().join("egress");
    let request = || guests.exec(0, &["curl", "-fsS4", "--max-time", "10", "-x", &proxy, "http://api.ipify.org/"]);
    let victim = assigned["vm-0"].exit.clone().unwrap();
    let (ok, before) = request();
    assert!(ok && before == tunnel_address(&victim.device), "vm-0 leaves by its tunnel");
    let blocked = block(provider.confs(), &victim);
    let (ok, after) = request();
    let failover_s = blocked.elapsed().as_secs_f64();
    eprintln!("blocked {}: the VM's next request succeeded {ok} after {failover_s:.2} s, by another tunnel: {}",
        victim.device, ok && after != before && after != HOST_ADDRESS);
    assert!(ok && after != before && after != HOST_ADDRESS);
    assert!(failover_s < 2.6, "failover took {failover_s:.2} s");
    let reported = wg::suspects(&records);
    assert_eq!(reported.iter().map(|s| s.device.as_str()).collect::<Vec<_>>(), [victim.device.as_str()]);
    // The observation pass, every 5 s from the block.
    std::thread::sleep(std::time::Duration::from_secs_f64(5.0 - blocked.elapsed().as_secs_f64().min(5.0)));
    let pass = std::time::Instant::now();
    let repaired = wg::repair(REAL_UID, &vms, &assigned, &tunnels, &reported, true, &[], &|_, _| Ok(())).unwrap().expect("replaced at the first pass");
    network::egress::write_policy(&policy_path, &network::egress::proxy_policy(&vms, &repaired.addresses, &repaired.tunnels).unwrap()).unwrap();
    wg::clear_suspects(&records, &reported);
    let report = repaired.report.unwrap();
    eprintln!("replaced {:.2} s after the block (that pass {:.2} s), {} healthy, {} added; reason: {}",
        blocked.elapsed().as_secs_f64(), pass.elapsed().as_secs_f64(), report.healthy, report.added, report.reasons.values().next().unwrap());
    assert_eq!(report.dead, [victim.tunnel.clone()]);
    (assigned, tunnels) = (repaired.addresses, repaired.tunnels);
    assert_eq!(tunnels.len(), 3);
    let (ok, now) = request();
    assert!(ok && now == tunnel_address(&assigned["vm-0"].exit.clone().unwrap().device));
    // A tunnel no request goes through (only vm-0 sends any): blocked, found by one pass, and
    // not replaced within the interval.
    let idle = tunnels.iter().find(|t| assigned["vm-0"].exit.as_ref() != Some(t)).cloned().unwrap();
    block(provider.confs(), &idle);
    let pass = std::time::Instant::now();
    let report = wg::repair(REAL_UID, &vms, &assigned, &tunnels, &[], false, &[], &|_, _| Ok(())).unwrap().unwrap().report.unwrap();
    eprintln!("unused tunnel blocked: found by one pass in {:.2} s; reason: {}; added within the interval: {}",
        pass.elapsed().as_secs_f64(), report.reasons[&idle.tunnel], report.added);
    assert!(report.reasons[&idle.tunnel].starts_with("its probe got no answer"));
    assert_eq!(report.added, 0);
    net::teardown(REAL_UID, &common::everything(REAL_UID, REAL_SLOT, &addresses), &addresses, None).unwrap();
    drop(guests);
    drop(provider);
    assert_nothing_left();
    drop(isolated);
}

#[test]
#[ignore]
fn local_provider_unavailable_holds_without_churn_and_recovers() {
    // Every server stops answering (the provider or the key): the pass reports once that it
    // holds, deletes and adds nothing; when the servers answer again the tunnels carry
    // traffic as before, with no replacement.
    let isolated = Isolated::enter();
    let provider = Provider::start(6);
    provider.settings(4);
    let vms = vms(&[true; 4]); // as many internet VMs as tunnels: a fleet brings up no more
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let up = net::setup(REAL_UID, REAL_SLOT, &vms, &addresses, None, &|_, _| Ok(())).unwrap().unwrap();
    for t in &up.tunnels {
        block(provider.confs(), t);
    }
    let links = sh(&["ip", "-o", "link", "show", "type", "wireguard"]);
    let report = wg::repair(REAL_UID, &vms, &up.addresses, &up.tunnels, &[], true, &[], &|_, _| Ok(())).unwrap().unwrap().report.unwrap();
    eprintln!("provider silent: held {}, added {}: {}", report.held, report.added, report.error.clone().unwrap());
    assert!(report.held && report.added == 0);
    assert_eq!(sh(&["ip", "-o", "link", "show", "type", "wireguard"]), links, "no link deleted or added");
    sh(&["nft", "delete", "table", "ip", BLOCK]);
    std::thread::sleep(std::time::Duration::from_secs(1));
    let after = wg::repair(REAL_UID, &vms, &up.addresses, &up.tunnels, &[], true, &[], &|_, _| Ok(())).unwrap();
    eprintln!("provider back: {}", if after.is_none() { "every tunnel answers, nothing changed" } else { "CHANGED" });
    assert_eq!(after, None);
    net::teardown(REAL_UID, &common::everything(REAL_UID, REAL_SLOT, &addresses), &addresses, None).unwrap();
    drop(provider);
    assert_nothing_left();
    drop(isolated);
}

#[test]
#[ignore]
fn local_one_internet_vm_among_many_brings_up_one_tunnel_and_a_failed_one_is_replaced() {
    // 16 tunnels per fleet, but one internet VM among five: one tunnel comes up. Blocked,
    // it is replaced by one other, and the fleet still has one.
    let isolated = Isolated::enter();
    let provider = Provider::start(4);
    provider.settings(16);
    let vms = vms(&[true, false, false, false, false]);
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let wireguard_links = || sh(&["ip", "-o", "link", "show", "type", "wireguard"]).lines().count();
    let up = wg::setup(REAL_UID, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap().unwrap();
    assert_eq!(up.tunnels.len(), 1);
    assert_eq!(up.report.as_ref().unwrap().requested, 1);
    assert_eq!(wireguard_links(), 1);
    let victim = up.addresses["vm-0"].exit.clone().unwrap();
    assert!(vms[1..].iter().all(|vm| up.addresses[&vm.id].exit.is_none()));
    block(provider.confs(), &victim);
    let repaired = wg::repair(REAL_UID, &vms, &up.addresses, &up.tunnels, &[], true, &[], &|_, _| Ok(())).unwrap().expect("replaced");
    let report = repaired.report.unwrap();
    eprintln!("replaced {}: {:?}", victim.tunnel, report.reasons);
    assert_eq!((report.dead.clone(), report.added, report.requested), (vec![victim.tunnel.clone()], 1, 1));
    assert_eq!(repaired.tunnels.len(), 1);
    let exit = repaired.addresses["vm-0"].exit.clone().unwrap();
    assert_ne!(exit.tunnel, victim.tunnel);
    assert_eq!(bound_get(&exit.device), tunnel_address(&exit.device));
    assert_eq!(wireguard_links(), 1);
    // A tunnel is its link and an address on it: no route but the kernel's own local ones,
    // and no routing rule.
    let routes = sh(&["ip", "-4", "route", "show", "table", "all"]);
    assert!(routes.lines().filter(|l| l.contains("dev mpwg")).all(|l| l.starts_with("local ") || l.starts_with("broadcast ")), "{routes}");
    assert_eq!(sh(&["ip", "rule", "show"]).lines().count(), 3, "only the kernel's default rules");
    // A tunnel the proxy reports as failing whose probe answers is kept.
    let suspect = [wg::Suspect { device: exit.device.clone(), reason: "connect: connection timed out".into() }];
    let kept = wg::repair(REAL_UID, &vms, &repaired.addresses, &repaired.tunnels, &suspect, true, &[], &|_, _| Ok(())).unwrap().expect("kept");
    assert_eq!((kept.report.unwrap().kept, kept.addresses.clone()), (vec![exit.tunnel.clone()], repaired.addresses.clone()));
    // Started again (a resumed fleet), the VM keeps its tunnel.
    remove_fleet(REAL_UID).unwrap();
    let resumed = wg::setup(REAL_UID, REAL_SLOT, &vms, &repaired.addresses, &|_, _| Ok(())).unwrap().unwrap();
    assert_eq!(resumed.addresses["vm-0"].exit.as_ref().unwrap().tunnel, exit.tunnel);
    // Turned off on the node: the recorded exits are cleared and the fleet table goes.
    multiplet_config::set_thread(multiplet_config::config_with(json!({})));
    let cleared = wg::setup(REAL_UID, REAL_SLOT, &vms, &resumed.addresses, &|_, _| Ok(())).unwrap().unwrap();
    assert!(cleared.addresses.values().all(|a| a.exit.is_none()) && cleared.tunnels.is_empty());
    assert!(!sh(&["nft", "list", "tables"]).contains(&wg::nft_table(REAL_UID)));
    remove_fleet(REAL_UID).unwrap();
    sh(&["nft", "delete", "table", "ip", BLOCK]);
    drop(provider);
    assert_nothing_left();
    drop(isolated);
}

#[test]
#[ignore]
fn local_teardown_of_sixteen_tunnels_is_quick_and_complete() {
    // 16 live tunnels; the teardown removes every link, rule and table by the fleet's name,
    // whatever the setting or the record says now.
    let isolated = Isolated::enter();
    let provider = Provider::start(16);
    provider.settings(16);
    let vms = vms(&[true; 16]); // as many internet VMs as tunnels: a fleet brings up no more
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let up = wg::setup(REAL_UID, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap().unwrap();
    assert_eq!(up.tunnels.len(), 16);
    multiplet_config::set_thread(multiplet_config::config_with(json!({})));
    let started = std::time::Instant::now();
    net::teardown(REAL_UID, &common::everything(REAL_UID, REAL_SLOT, &addresses), &addresses, None).unwrap();
    let removed_s = started.elapsed().as_secs_f64();
    eprintln!("teardown of 16 tunnels (feature off since the start, record without exits): {removed_s:.2} s");
    drop(provider);
    assert_nothing_left();
    drop(isolated);
    assert!(removed_s < 5.0, "teardown took {removed_s:.2} s");
}

/// The provider's TLS server on 1.1.1.1:443 (a throwaway self-signed certificate).
fn tls_server(dir: &Path) -> std::process::Child {
    let (key, cert) = (dir.join("tls.key"), dir.join("tls.crt"));
    let made = std::process::Command::new("openssl").args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=e2ewg",
          "-keyout", key.to_str().unwrap(), "-out", cert.to_str().unwrap()]).stderr(std::process::Stdio::null()).status().unwrap();
    assert!(made.success());
    let child = std::process::Command::new("ip")
        .args(["netns", "exec", PROVIDER_NS, "openssl", "s_server", "-quiet", "-www", "-accept", "1.1.1.1:443",
               "-cert", cert.to_str().unwrap(), "-key", key.to_str().unwrap()])
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    child
}

/// Packets the fleet table rejected (its `closed` chain's counter).
fn rejected(uid: &str) -> u64 {
    let listed = sh(&["nft", "list", "chain", "ip", &wg::nft_table(uid), "closed"]);
    listed.split_whitespace().skip_while(|w| *w != "packets").nth(1).and_then(|n| n.parse().ok()).unwrap_or(0)
}

#[test]
#[ignore]
fn local_guests_reach_the_internet_only_through_the_proxy_and_fail_closed() {
    // 16 tunnels for 16 internet VMs, five of them guests, set up by the fleet's network code (`network::setup`), the
    // fleet's proxy running as it does on a node (here a thread). vm-0 is proxy-mode (its
    // proxy settings); vm-1..4 use plain `internet`: their DNS is answered by the proxy's
    // resolver and their TCP relayed, both through their own tunnel. No guest packet is
    // routed out: other UDP and ICMP are rejected. With every tunnel gone, everything fails
    // closed and nothing ever leaves by the host's address.
    let isolated = Isolated::enter();
    let provider = Provider::start(16);
    provider.settings(16);
    let work = tempfile::tempdir().unwrap();
    let mut tls = tls_server(work.path());
    let vms = vms(&[true; 16]); // as many internet VMs as tunnels: a fleet brings up no more
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let guests = Guests::add(&vms[..5], &addresses);
    let started = std::time::Instant::now();
    let assigned = net::setup(REAL_UID, REAL_SLOT, &vms, &addresses, None, &|_, _| Ok(())).unwrap().unwrap();
    let report = assigned.report.clone().unwrap();
    eprintln!("network setup {:.2} s: {} of {} tunnels healthy (links up {:.2} s, handshakes {:.2} s)",
        started.elapsed().as_secs_f64(), report.healthy, report.requested, report.up_s, report.handshake_s);
    assert_eq!(report.healthy, 16);
    let (proxy, _) = start_proxy(work.path(), &vms, &assigned.addresses, &assigned.tunnels, "0.0.0.0");
    let proxy = proxy.replace("0.0.0.0", &guests.0[0].3);
    let mut exits = std::collections::BTreeSet::new();
    let check = |label: &str, open: bool, exits: &mut std::collections::BTreeSet<String>| {
        for i in 0..guests.0.len() {
            let exit = assigned.addresses[&vms[i].id].exit.clone().unwrap();
            let expected = tunnel_address(&exit.device);
            if i == 0 {
                let (ok, seen) = guests.exec(0, &["curl", "-fsS4", "--max-time", "8", "-x", &proxy, "http://api.ipify.org/"]);
                let (direct, _) = guests.exec(0, &["curl", "-fsS4", "--max-time", "4", "http://1.1.1.1/"]);
                eprintln!("{label}: vm-0 (proxy-mode) by {}: through the proxy {ok} (by its tunnel: {}); direct (must fail) {direct}",
                    exit.device, ok && seen == expected);
                assert!(!direct, "a proxy-mode guest has no other path");
                assert_ne!(seen, HOST_ADDRESS, "never the host's address");
                assert_eq!(ok && seen == expected, open, "{label}: vm-0 through the proxy");
                continue;
            }
            let (dns, resolved) = guests.exec(i, &["getent", "hosts", "api.ipify.org"]);
            let (ok, seen) = guests.exec(i, &["curl", "-fsS4", "--max-time", "6", "http://api.ipify.org/"]);
            let (https, _) = guests.exec(i, &["curl", "-ksS4", "-o", "/dev/null", "--max-time", "6", "https://api.ipify.org/"]);
            let before = rejected(REAL_UID);
            let (icmp, _) = guests.exec(i, &["ping", "-c", "1", "-W", "2", "1.1.1.1"]);
            let _ = guests.exec(i, &["bash", "-c", "echo x > /dev/udp/1.1.1.1/9999"]);
            let refused = rejected(REAL_UID) - before;
            eprintln!("{label}: vm-{i} by {}: getent {dns} ({resolved}), HTTP {ok} (from its tunnel's address {expected}: {}), HTTPS {https}, ICMP {icmp}, rejected {refused}",
                exit.device, ok && seen == expected);
            assert_ne!(seen, HOST_ADDRESS, "{label}: vm-{i} never leaves by the host's address");
            assert_eq!(dns, open, "{label}: vm-{i} getent");
            assert_eq!(ok && seen == expected, open, "{label}: vm-{i} HTTP by its tunnel");
            assert_eq!(https, open, "{label}: vm-{i} HTTPS");
            assert!(!icmp, "{label}: vm-{i} ICMP is never routed out");
            assert!(refused >= 2, "{label}: vm-{i}'s ICMP and UDP were rejected by the fleet table");
            if ok {
                exits.insert(seen);
            }
        }
    };
    check("tunnels up", true, &mut exits);
    eprintln!("distinct exit addresses of the four relayed guests: {exits:?}");
    assert_eq!(exits.len(), 4, "each guest leaves by its own tunnel");
    // Every request is in the proxy's connection log, with its tunnel.
    let log = std::fs::read_to_string(work.path().join("egress").join(network::egress::CONNECTION_LOG)).unwrap();
    for i in 1..5 {
        let ip = addresses[&vms[i].id].ip().unwrap().to_string();
        let tunnel = assigned.addresses[&vms[i].id].exit.clone().unwrap().tunnel;
        let mine: Vec<Value> = log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|r| r["src_ip"] == ip.as_str()).collect();
        for (port, what) in [(53, "a DNS query"), (80, "an HTTP request"), (443, "an HTTPS connection")] {
            assert!(mine.iter().any(|r| r["dst_port"] == port && r["dst_host"] == "api.ipify.org" && r["exit"] == tunnel.as_str() && r["success"] == true),
                "vm-{i}: {what} logged with its tunnel: {mine:?}");
        }
    }
    eprintln!("connection log: {} records, each with its tunnel", log.lines().count());
    for t in &assigned.tunnels {
        sh(&["ip", "link", "delete", &t.device]);
    }
    check("all tunnels down", false, &mut exits);
    let started = std::time::Instant::now();
    net::teardown(REAL_UID, &common::everything(REAL_UID, REAL_SLOT, &addresses), &addresses, None).unwrap();
    eprintln!("teardown {:.2} s", started.elapsed().as_secs_f64());
    let _ = tls.kill();
    let _ = tls.wait();
    drop(guests);
    drop(provider);
    assert_nothing_left();
    drop(isolated);
}

const UID_A: &str = "e2ewgA000000test";
const UID_B: &str = "e2ewgB000000test";

/// GET http://1.1.1.1/ from a socket bound to `device` (the proxy's way): the address the
/// provider saw, or empty.
fn bound_get(device: &str) -> String {
    sh(&["curl", "-sS4", "--max-time", "5", "--interface", device, "http://1.1.1.1/"]).trim().to_owned()
}

#[test]
#[ignore]
fn local_two_fleets_sharing_a_slot_never_touch_each_others_state() {
    // Fleet B starts in fleet A's slot while A's links are up; then A's teardown runs (a
    // retried stop or a deletion), and a stale observation pass of A. B keeps every link,
    // its table, and carries traffic; no rule exists.
    let isolated = Isolated::enter();
    let provider = Provider::start(12);
    provider.settings(4);
    let vms = vms(&[true; 4]); // as many internet VMs as tunnels: a fleet brings up no more
    let a_addresses = net::address_map(UID_A, REAL_SLOT as u8, &vms, None).unwrap();
    let b_addresses = net::address_map(UID_B, REAL_SLOT as u8, &vms, None).unwrap();
    let a = wg::setup(UID_A, REAL_SLOT, &vms, &a_addresses, &|_, _| Ok(())).unwrap().unwrap();
    let b = wg::setup(UID_B, REAL_SLOT, &vms, &b_addresses, &|_, _| Ok(())).unwrap().unwrap();
    // Two fleets never take the same config: one key on two links to one server would take
    // turns at being its peer.
    assert!(a.tunnels.iter().all(|t| b.tunnels.iter().all(|u| u.tunnel != t.tunnel)));
    let rules = sh(&["ip", "rule", "show"]);
    remove_fleet(UID_A).unwrap();
    let stale = wg::repair(UID_A, &vms, &a.addresses, &a.tunnels, &[], true, &[], &|_, _| Ok(())).unwrap();
    let b_links = sh(&["ip", "-o", "link", "show", "type", "wireguard"]).lines().filter(|l| l.contains(&wg::device_prefix(UID_B))).count();
    let answers: Vec<String> = b.tunnels.iter().map(|t| bound_get(&t.device)).collect();
    let expected: Vec<String> = b.tunnels.iter().map(|t| tunnel_address(&t.device)).collect();
    eprintln!("after A's teardown and a stale pass of A (held: {}): B's links {b_links}, B's tunnels answer from {answers:?}",
        stale.as_ref().and_then(|s| s.report.as_ref()).is_some_and(|r| r.held));
    assert_eq!(b_links, 4);
    assert_eq!(answers, expected, "each of B's tunnels carries traffic from its own address");
    assert!(sh(&["nft", "list", "tables"]).contains(&wg::nft_table(UID_B)));
    assert!(!sh(&["ip", "-o", "link", "show"]).contains(&wg::device_prefix(UID_A)));
    assert_eq!(sh(&["ip", "rule", "show"]), rules, "no tunnel rule was ever added");
    remove_fleet(UID_B).unwrap();
    drop(provider);
    drop(isolated);
}

#[test]
#[ignore]
fn local_a_start_whose_servers_do_not_answer_is_bounded_and_starts_with_the_healthy() {
    // Half of the provider's servers are silent: 4 requested, at most 1 replacement, the
    // fleet starts with what answered and says how many.
    let isolated = Isolated::enter();
    let provider = Provider::start(12);
    multiplet_config::set_thread(multiplet_config::config_with(json!({
        "network.wireguard_dir": provider.confs(), "network.wireguard_per_fleet": 4, "network.wireguard_handshake_s": 2.0,
    })));
    let (pool, _) = wg::pool(provider.confs()).unwrap();
    for t in pool.iter().step_by(2) {
        block(provider.confs(), &Exit { tunnel: t.name.clone(), device: String::new(), dns: t.dns });
    }
    let vms = vms(&[true, true]);
    let addresses = net::address_map(UID_B, REAL_SLOT as u8, &vms, None).unwrap();
    let started = std::time::Instant::now();
    let b = wg::setup(UID_B, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap().unwrap();
    let report = b.report.clone().unwrap();
    eprintln!("{:.2} s: {} healthy of {}, {} attempts, dead {:?}", started.elapsed().as_secs_f64(), report.healthy, report.requested, report.attempts, report.dead);
    assert!(report.attempts <= 5 && report.healthy >= 1);
    for t in &b.tunnels {
        assert_eq!(bound_get(&t.device), tunnel_address(&t.device));
    }
    remove_fleet(UID_B).unwrap();
    sh(&["nft", "delete", "table", "ip", BLOCK]);
    drop(provider);
    drop(isolated);
}

#[test]
#[ignore]
fn local_the_route_table_key_sends_the_tunnels_own_packets_out_the_chosen_interface() {
    // A second uplink to the provider (172.31.252.1) with its own table 140; the default
    // route is the first. With `network.wireguard_route_table: 140` the provider's servers see
    // the tunnels come from the second uplink; without it, from the first.
    let isolated = Isolated::enter();
    let provider = Provider::start(4);
    run(&["ip", "link", "add", "e2ewgp1", "type", "veth", "peer", "name", "eth1", "netns", PROVIDER_NS]);
    run(&["ip", "addr", "add", "172.31.252.1/32", "peer", "172.31.252.2/32", "dev", "e2ewgp1"]);
    run(&["ip", "link", "set", "e2ewgp1", "up"]);
    run(&["ip", "route", "add", "default", "via", "172.31.252.2", "dev", "e2ewgp1", "table", "140"]);
    run(&["ip", "netns", "exec", PROVIDER_NS, "ip", "addr", "add", "172.31.252.2/32", "peer", "172.31.252.1/32", "dev", "eth1"]);
    run(&["ip", "netns", "exec", PROVIDER_NS, "ip", "link", "set", "eth1", "up"]);
    let vms = vms(&[true]);
    let addresses = net::address_map(UID_A, REAL_SLOT as u8, &vms, None).unwrap();
    // A table with no default route: refused before anything is brought up.
    multiplet_config::set_thread(multiplet_config::config_with(json!({
        "network.wireguard_dir": provider.confs(), "network.wireguard_per_fleet": 2, "network.wireguard_route_table": 141,
    })));
    let error = wg::setup(UID_A, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap_err().to_string();
    assert!(error.starts_with("network.wireguard_route_table is 141, which has no default route"), "{error}");
    assert_eq!(wireguard_links(UID_A), 0);
    let seen_from = || sh(&["ip", "netns", "exec", PROVIDER_NS, "wg", "show", "all", "endpoints"]).lines()
        .filter_map(|l| l.split_whitespace().nth(2)?.split(':').next().map(str::to_owned)).filter(|e| e != "(none)" && e != "127.0.0.9").collect::<std::collections::BTreeSet<_>>();
    for (table, uplink) in [(Some(140), "172.31.252.1"), (None, HOST_ADDRESS)] {
        let mut config = json!({"network.wireguard_dir": provider.confs(), "network.wireguard_per_fleet": 2});
        if let Some(table) = table {
            config["network.wireguard_route_table"] = json!(table);
        }
        multiplet_config::set_thread(multiplet_config::config_with(config));
        let up = wg::setup(UID_A, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap().unwrap();
        let from = seen_from();
        let answers: Vec<String> = up.tunnels.iter().map(|t| bound_get(&t.device)).collect();
        eprintln!("route table {table:?}: the provider sees the tunnels from {from:?}; they answer from {answers:?}");
        assert_eq!(from, [uplink.to_string()].into_iter().collect());
        assert!(up.tunnels.iter().zip(&answers).all(|(t, a)| *a == tunnel_address(&t.device)));
        remove_fleet(UID_A).unwrap();
        // The provider forgets the endpoints with the next config only: reset its peers' endpoints.
        sh(&["ip", "netns", "exec", PROVIDER_NS, "sh", "-c", "for i in $(wg show interfaces); do for p in $(wg show $i peers); do wg set $i peer $p endpoint 127.0.0.9:9; done; done"]);
    }
    // The table without its default route: the start is refused, nothing is brought up.
    run(&["ip", "route", "del", "default", "table", "140"]);
    multiplet_config::set_thread(multiplet_config::config_with(json!({
        "network.wireguard_dir": provider.confs(), "network.wireguard_per_fleet": 2, "network.wireguard_route_table": 140,
    })));
    let error = wg::setup(UID_A, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap_err();
    eprintln!("table 140 without a default route: {error}");
    assert!(error.to_string().contains("has no default route"));
    sh(&["ip", "rule", "del", "priority", "5100"]);
    sh(&["ip", "rule", "del", "priority", "5101"]);
    sh(&["nft", "delete", "table", "ip", &wg::nft_table(UID_A)]);
    drop(provider);
    drop(isolated);
}

#[test]
#[ignore]
fn local_a_fleet_of_128_tunnels_comes_up_in_one_batch_and_goes_at_once() {
    // `network.wireguard_per_fleet: 128` against a provider of 136 servers: bring-up and
    // teardown times, every tunnel carrying traffic from its own address.
    let isolated = Isolated::enter();
    let provider = Provider::start(136);
    multiplet_config::set_thread(multiplet_config::config_with(json!({
        "network.wireguard_dir": provider.confs(), "network.wireguard_per_fleet": 128, "network.wireguard_handshakes_per_min": 128,
    })));
    let vms = vms(&[true; 128]); // as many internet VMs as tunnels: a fleet brings up no more
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let started = std::time::Instant::now();
    let up = wg::setup(REAL_UID, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap().unwrap();
    let report = up.report.clone().unwrap();
    eprintln!("128 tunnels: {} healthy in {:.2} s (links up {:.2} s, handshakes {:.2} s), {} attempts",
        report.healthy, started.elapsed().as_secs_f64(), report.up_s, report.handshake_s, report.attempts);
    assert_eq!((report.healthy, report.attempts), (128, 128));
    let distinct: std::collections::BTreeSet<String> = up.tunnels.iter().map(|t| bound_get(&t.device)).collect();
    eprintln!("distinct exit addresses: {}", distinct.len());
    assert_eq!(distinct.len(), 128);
    let started = std::time::Instant::now();
    net::teardown(REAL_UID, &common::everything(REAL_UID, REAL_SLOT, &addresses), &addresses, None).unwrap();
    let removed_s = started.elapsed().as_secs_f64();
    eprintln!("teardown of 128 tunnels: {removed_s:.2} s");
    drop(provider);
    assert_nothing_left();
    drop(isolated);
}

fn guest_vm(id: &str) -> Vec<network::policy::Vm> {
    common::vm_policy(&[json!({"id": id, "network": {"internet": true, "capture": "connections"}})])
}

/// Kernel objects belonging to this fleet.
fn fleet_kernel_state(uid: &str, slot: u8) -> String {
    let table = (0x6d00_0000u32 | u32::from(slot) << 8).to_string();
    let stem = format!("MP{}", uid[..10].to_uppercase());
    let net = format!("10.{slot}.");
    [
        sh(&["ip", "rule", "show"]).lines().filter(|l| l.contains(&table) || l.contains(&wg::device_prefix(uid))).collect::<Vec<_>>().join("\n"),
        sh(&["ip", "route", "show", "table", &table]),
        sh(&["ip", "-o", "link", "show"]).lines().filter(|l| l.contains(&wg::device_prefix(uid)) || l.contains(&net::fleet_taps(uid)) || l.contains(&net::gateway_device(uid)))
            .map(|l| l.split_whitespace().nth(1).unwrap_or("").to_owned()).collect::<Vec<_>>().join(" "),
        sh(&["nft", "list", "table", "ip", &wg::nft_table(uid)]).lines().filter(|l| !l.contains("counter")).collect::<Vec<_>>().join("\n"),
        sh(&["nft", "list", "table", "ip", &net::guard_table(uid)]).lines().filter(|l| !l.contains("counter") && !(l.contains("elements") && l.contains("ct count"))).collect::<Vec<_>>().join("\n"),
        sh(&["iptables", "-S"]).lines().filter(|l| l.contains(&stem)).collect::<Vec<_>>().join("\n"),
        sh(&["iptables", "-t", "nat", "-S"]).lines().filter(|l| l.contains(&net)).collect::<Vec<_>>().join("\n"),
    ].join("\n--\n")
}

/// A test's cleanup of a fleet's tunnels it brought up without a record: its links as the
/// kernel lists them, and its tunnel table.
fn remove_fleet(uid: &str) -> network::Result<()> {
    let named = common::everything(uid, 0, &Default::default());
    let links: Vec<String> = named.devices.into_iter().filter(|d| d.starts_with(wg::LINK_PREFIX)).collect();
    network::effects::run(&sv(&["nft", "delete", "table", "ip", &wg::nft_table(uid)]), &RunOpts::new().check(false))?;
    wg::remove(&links)
}

#[test]
#[ignore]
fn local_two_fleets_through_one_slot_with_nat_keep_each_others_lines_and_a_crashed_start_tears_down() {
    // No tunnels: plain `internet` VMs leave by their NAT line. Fleet A stops, B takes the
    // same slot (so its VM has A's address and the same NAT line), then A's stop runs again
    // and a stale observation pass of A: B's line, and its traffic, are untouched.
    let isolated = Isolated::enter();
    let provider = Provider::start(1);
    multiplet_config::set_thread(multiplet_config::config_with(json!({})));
    let root = tempfile::tempdir().unwrap();
    let (a, b, slot) = ("e2ewgA111111test", "e2ewgB222222test", 247u8);
    let (work_a, work_b) = (root.path().join("projects/a"), root.path().join("projects/b"));
    let (vms_a, vms_b) = (guest_vm("a-0"), guest_vm("b-0"));
    let up = |work: &Path, uid: &str, vms: &[network::policy::Vm]| {
        let rows = net::address_map(uid, slot, vms, None).unwrap();
        let guests = Guests::add(vms, &rows);
        network::record::hold(work, uid, slot, rows).unwrap();
        network::record::setup(work, uid, vms, None, &|_| Ok(0.0)).unwrap();
        let (ok, seen) = guests.exec(0, &["curl", "-fsS4", "--max-time", "5", "http://1.1.1.1/"]);
        assert!(ok && seen == HOST_ADDRESS, "{uid}'s VM leaves by its NAT line");
        guests
    };
    let guests_a = up(&work_a, a, &vms_a);
    network::record::teardown(&work_a, a, None).unwrap();
    drop(guests_a);
    let guests_b = up(&work_b, b, &vms_b);
    let line = net::masquerade(slot.into(), "10.247.1.2");
    let nat = || sh(&["iptables", "-t", "nat", "-S", "POSTROUTING"]);
    assert!(nat().contains(&line), "B's NAT line is the same text A's was");
    assert_eq!(network::record::read(&work_b).unwrap().installed.nat, [line.clone()]);
    let before = fleet_kernel_state(b, slot);
    network::record::teardown(&work_a, a, None).unwrap();
    assert!(network::record::repair(&work_a, a, &vms_a, &[], 1e9).unwrap().is_none());
    assert_eq!(fleet_kernel_state(b, slot), before, "A's repeated stop and stale pass changed nothing of B's");
    assert!(nat().contains(&line));
    let (ok, seen) = guests_b.exec(0, &["curl", "-fsS4", "--max-time", "5", "http://1.1.1.1/"]);
    assert!(ok && seen == HOST_ADDRESS, "B's VM still leaves by its line");
    eprintln!("A's repeated stop and stale pass left B's NAT line {line:?} and its traffic");
    // A start that crashed after its record named what it would create, before creating it:
    // its teardown completes, and B is untouched.
    let (c, work_c) = ("e2ewgC333333test", root.path().join("projects/c"));
    let vms_c = guest_vm("c-0");
    let rows = net::address_map(c, 246, &vms_c, None).unwrap();
    network::record::hold(&work_c, c, 246, rows.clone()).unwrap();
    let mut named = net::planned(c, 246, &vms_c, &rows).unwrap();
    named.devices.push(wg::device(c, 0));
    network::record::update(&work_c, |n| Ok(n.installed = named.clone())).unwrap();
    network::record::teardown(&work_c, c, None).unwrap();
    let after = network::record::read(&work_c).unwrap();
    assert_eq!((after.lease, after.installed), (network::record::Lease::Released, network::record::Installed::default()));
    assert_eq!(fleet_kernel_state(b, slot), before);
    eprintln!("a start that named its objects and created none tore down cleanly");
    network::record::teardown(&work_b, b, None).unwrap();
    drop(guests_b);
    assert!(!nat().contains("MASQUERADE"));
    drop(provider);
    drop(isolated);
}

fn wireguard_links(uid: &str) -> usize {
    sh(&["ip", "-o", "link", "show", "type", "wireguard"]).lines().filter(|l| l.contains(&wg::device_prefix(uid))).count()
}

fn blocked_all(provider: &Provider) {
    let (pool, _) = wg::pool(provider.confs()).unwrap();
    for t in &pool {
        block(provider.confs(), &Exit { tunnel: t.name.clone(), device: String::new(), dns: t.dns });
    }
}

#[test]
#[ignore]
fn local_no_tunnel_answering_or_an_empty_pool_refuses_the_start_before_any_nat_and_leaves_nothing() {
    let isolated = Isolated::enter();
    let provider = Provider::start(4);
    settings(provider.confs(), 4);
    blocked_all(&provider);
    let vms = vms(&[true; 4]);
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let error = net::setup(REAL_UID, REAL_SLOT, &vms, &addresses, None, &|_, _| Ok(())).unwrap_err().to_string();
    assert!(error.starts_with("no WireGuard egress tunnel completed a handshake within 2 s (0 of 4 tried)"), "{error}");
    assert!(!sh(&["iptables", "-t", "nat", "-S"]).contains("MASQUERADE"), "no NAT rule was installed");
    assert_eq!(wireguard_links(REAL_UID), 0);
    assert!(!sh(&["nft", "list", "tables"]).contains(&wg::nft_table(REAL_UID)));
    // A directory with no config: refused, and the fleet table it installed first is gone.
    let empty = tempfile::tempdir().unwrap();
    settings(empty.path(), 4);
    let error = wg::setup(REAL_UID, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap_err().to_string();
    assert!(error.contains("has no usable *.conf that no other fleet is using; the fleet is not started"), "{error}");
    assert!(!sh(&["nft", "list", "tables"]).contains(&wg::nft_table(REAL_UID)));
    net::teardown(REAL_UID, &common::everything(REAL_UID, REAL_SLOT, &addresses), &addresses, None).unwrap();
    sh(&["nft", "delete", "table", "ip", BLOCK]);
    drop(provider);
    assert_nothing_left();
    drop(isolated);
}

#[test]
#[ignore]
fn local_fresh_and_running_fleet_setups_store_their_own_waits() {
    let _isolated = Isolated::enter();
    let provider = Provider::start(1);
    provider.settings(1);
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    let slot = REAL_SLOT as u8;
    let vms = vms(&[true]);
    let rows = net::address_map(REAL_UID, slot, &vms, None).unwrap();
    network::record::hold(&work, REAL_UID, slot, rows).unwrap();
    let file = kernel::fleet_record::home(&work).unwrap().join(kernel::fleet_record::NAME);
    let stored = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();

    network::record::setup(&work, REAL_UID, &vms, None, &|_| Ok(1.23456)).unwrap();
    assert_eq!(stored()["network"]["wireguard"]["waited_s"], 1.235);
    assert!(network::record::read(&work).unwrap().installed.devices.contains(&wg::device(REAL_UID, 0)));

    network::record::setup(&work, REAL_UID, &vms, None, &|_| Ok(0.75678)).unwrap();
    let record = stored();
    let report = &record["network"]["wireguard"];
    assert_eq!(report["healthy"], 1);
    assert_eq!(report["waited_s"], 0.757);
    network::record::teardown(&work, REAL_UID, None).unwrap();
}

#[test]
#[ignore]
fn local_the_node_caps_handshake_attempts_per_minute_across_fleets() {
    // The record of attempts is the node's (/run, here the test's own).
    let isolated = Isolated::enter();
    let provider = Provider::start(10);
    multiplet_config::set_thread(multiplet_config::config_with(json!({
        "network.wireguard_dir": provider.confs(), "network.wireguard_per_fleet": 4, "network.wireguard_handshake_s": 2.0,
        "network.wireguard_handshakes_per_min": 6,
    })));
    let vms = vms(&[true; 4]);
    let up = |uid: &str, slot: i64| wg::setup(uid, slot, &vms, &net::address_map(uid, slot as u8, &vms, None).unwrap(), &|_, _| Ok(()));
    let first = up(UID_A, REAL_SLOT).unwrap().unwrap().report.unwrap();
    assert_eq!((first.healthy, first.throttled), (4, 0));
    let second = up(UID_B, REAL_SLOT - 1).unwrap().unwrap().report.unwrap();
    assert_eq!((second.healthy, second.attempts, second.throttled), (2, 2, 2), "2 left in this minute");
    let third = "e2ewgC000000test";
    let error = up(third, REAL_SLOT - 2).unwrap_err().to_string();
    assert!(error.starts_with("the node reached network.wireguard_handshakes_per_min (6)"), "{error}");
    assert_eq!(wireguard_links(third), 0);
    assert!(!sh(&["nft", "list", "tables"]).contains(&wg::nft_table(third)));
    for uid in [UID_A, UID_B] {
        remove_fleet(uid).unwrap();
    }
    drop(provider);
    drop(isolated);
}

#[test]
#[ignore]
fn local_with_no_config_left_a_dead_tunnels_vms_move_and_with_none_healthy_they_are_closed() {
    let isolated = Isolated::enter();
    let provider = Provider::start(3);
    settings(provider.confs(), 3);
    let vms = vms(&[true; 3]);
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let up = wg::setup(REAL_UID, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap().unwrap();
    assert_eq!(up.tunnels.len(), 3, "every config of the pool");
    let victim = up.addresses["vm-0"].exit.clone().unwrap();
    block(provider.confs(), &victim);
    let repaired = wg::repair(REAL_UID, &vms, &up.addresses, &up.tunnels, &[], true, &[], &|_, _| Ok(())).unwrap().unwrap();
    let report = repaired.report.unwrap();
    assert_eq!((report.dead.clone(), report.added, report.healthy), (vec![victim.tunnel.clone()], 0, 2));
    for vm in &vms {
        let exit = repaired.addresses[&vm.id].exit.clone().unwrap();
        assert_ne!(exit.tunnel, victim.tunnel, "{} moved to the fleet's other tunnels", vm.id);
        assert_eq!(bound_get(&exit.device), tunnel_address(&exit.device));
    }
    remove_fleet(REAL_UID).unwrap();
    // One tunnel, and no config left that answers: the VM's egress is closed, never sent by
    // the node's address; it keeps its dead exit, whose sockets cannot connect.
    settings(provider.confs(), 1);
    let vms = &vms[..1];
    let addresses = net::address_map(REAL_UID, REAL_SLOT as u8, &vms, None).unwrap();
    let up = wg::setup(REAL_UID, REAL_SLOT, &vms, &addresses, &|_, _| Ok(())).unwrap().unwrap();
    blocked_all(&provider);
    let repaired = wg::repair(REAL_UID, &vms, &up.addresses, &up.tunnels, &[], true, &[], &|_, _| Ok(())).unwrap().unwrap();
    let report = repaired.report.unwrap();
    assert_eq!(report.healthy, 0);
    assert!(report.error.clone().unwrap().contains("the internet egress of 1 VM(s) is closed (never sent by the node's address)"), "{report:?}");
    assert_eq!(repaired.addresses["vm-0"].exit, up.addresses["vm-0"].exit);
    assert!(repaired.tunnels.is_empty());
    assert!(sh(&["nft", "list", "tables"]).contains(&wg::nft_table(REAL_UID)), "the fleet table stays: closed");
    remove_fleet(REAL_UID).unwrap();
    sh(&["nft", "delete", "table", "ip", BLOCK]);
    drop(provider);
    assert_nothing_left();
    drop(isolated);
}
