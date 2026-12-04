//! A fleet's network against a real kernel, in private network and mount namespaces of the
//! test thread (`common::private`): set up from its record and torn down to nothing, its tap
//! batches, and its published ports. Every test is `#[ignore]`; run them as root:
//!
//! ```text
//!     sudo <target>/debug/deps/test_fleet_kernel-<hash> --ignored --test-threads 1 local_
//! ```

mod common;

use common::private::{run, sh, Private};
use network::network::{self as net, Address, AddressMap};
use network::{ports, record};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const UID: &str = "5f1e000000000000";
const SLOT: u8 = 142;

fn vms(specs: &[Value]) -> Vec<network::policy::Vm> {
    common::vm_policy(specs)
}

fn rows(addresses: &AddressMap) -> Vec<Address> {
    addresses.values().cloned().collect()
}

/// Everything of the kernel and of /run a fleet could leave behind.
struct State {
    links: Vec<String>,
    namespaces: String,
    filter: String,
    nat: String,
    nft: String,
    routes: String,
    run: Vec<PathBuf>,
}

fn rules_of(table: &str) -> String {
    sh(&["iptables", "-w", "10", "-t", table, "-S"])
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

impl State {
    /// Field by field, so a difference names what was left.
    fn assert_same(&self, other: &State) {
        assert_eq!(self.links, other.links, "links");
        assert_eq!(self.namespaces, other.namespaces, "named network namespaces");
        assert_eq!(self.filter, other.filter, "iptables filter");
        assert_eq!(self.nat, other.nat, "iptables nat");
        assert_eq!(self.nft, other.nft, "nftables");
        assert_eq!(self.routes, other.routes, "routes");
        assert_eq!(self.run, other.run, "files under /run");
    }

    fn now() -> State {
        let mut links: Vec<String> = sh(&["ip", "-o", "link", "show"]).lines()
            .filter_map(|l| l.split(": ").nth(1).map(|n| n.split('@').next().unwrap().to_owned())).collect();
        links.sort();
        State {
            links,
            namespaces: sh(&["ip", "netns", "list"]),
            filter: rules_of("filter"),
            nat: rules_of("nat"),
            // iptables keeps its nat table once used; its rules are `nat` above.
            nft: sh(&["nft", "list", "ruleset"]).split("\ntable ").filter(|t| !t.starts_with("ip nat ")).collect::<Vec<_>>().join("\ntable ").trim_end().to_owned(),
            routes: sh(&["ip", "-4", "route", "show", "table", "all"]),
            // Lock files stay: they are the node's, shared by every fleet.
            run: files(Path::new("/run")).into_iter().filter(|p| p.extension().is_none_or(|e| e != "lock") && !p.starts_with("/run/systemd")).collect(),
        }
    }
}

/// Each link's ifindex: a link set up again gets a new one.
fn indexes() -> BTreeMap<String, String> {
    sh(&["ip", "-o", "link", "show"]).lines().filter_map(|l| {
        let mut parts = l.split(": ");
        let index = parts.next()?.to_owned();
        Some((parts.next()?.split('@').next()?.to_owned(), index))
    }).collect()
}

fn publish() -> ports::Policy {
    ports::policy(&json!({"publish": {"addresses": ["192.0.2.10", "192.0.2.11"], "hostLocal": ["192.0.2.11"]}})).unwrap()
}

/// The host addresses ports are published on.
fn host_addresses() {
    run(&["ip", "link", "add", "pub0", "type", "dummy"]);
    run(&["ip", "addr", "add", "192.0.2.10/32", "dev", "pub0"]);
    run(&["ip", "addr", "add", "192.0.2.11/32", "dev", "pub0"]);
    run(&["ip", "link", "set", "pub0", "up"]);
}

#[test]
#[ignore]
fn local_a_fleet_set_up_from_its_record_is_retired_and_torn_down_to_nothing() {
    let _private = Private::enter();
    host_addresses();
    // The node-wide chains stay: every fleet jumps through them.
    net::global_rules().unwrap();
    let before = State::now();
    let vms = vms(&[
        json!({"id": "out", "network": {"internet": true, "capture": "connections"}}),
        json!({"id": "peer", "network": {"internet": false, "capture": "connections", "groups": ["g"], "peers": ["g"],
                                         "expose": [{"port": 9000, "protocol": "tcp", "to": ["g"]}]}}),
        json!({"id": "pub", "network": {"internet": false, "capture": "connections", "groups": ["g"], "peers": ["g"],
                                        "ports": [{"hostIP": "192.0.2.10", "hostPort": 25567, "guestPort": 25565, "protocol": "tcp"},
                                                  {"hostIP": "192.0.2.11", "hostPort": 25568, "guestPort": 25565, "protocol": "tcp"}]}}),
    ]);
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    record::hold(&work, UID, SLOT, net::address_map(UID, SLOT, &vms, None).unwrap()).unwrap();
    let addresses = record::setup(&work, UID, &vms, Some(&publish()), &|_| Ok(0.0)).unwrap();
    net::taps(&rows(&addresses)).unwrap();
    // The jail's uid leases of the fleet's taps.
    for (n, row) in addresses.values().enumerate() {
        let tap = row.tap().unwrap();
        std::fs::create_dir_all("/run/multiplet-jail/taps").unwrap();
        std::fs::create_dir_all("/run/multiplet-jail/ids").unwrap();
        std::fs::write(format!("/run/multiplet-jail/taps/{tap}"), n.to_string()).unwrap();
        std::fs::write(format!("/run/multiplet-jail/ids/{n}"), tap).unwrap();
    }

    let up = State::now();
    let tap = |id: &str| addresses[id].tap().unwrap().to_owned();
    let ip = |id: &str| addresses[id].ip().unwrap().to_string();
    for id in ["out", "peer", "pub"] {
        assert!(up.links.contains(&tap(id)) && up.namespaces.contains(&tap(id)), "{id}");
        assert!(Path::new(net::WIRED).join(tap(id)).exists(), "{id}");
    }
    assert!(up.links.contains(&net::gateway_device(UID)));
    let stem = format!("MP{}", UID[..10].to_uppercase());
    assert!(up.filter.contains(&format!("-N {stem}I")) && up.filter.contains(&format!("-N {stem}F")));
    assert!(up.nft.contains(&net::guard_table(UID)) && up.nft.contains(&net::peer_table(UID)));
    assert!(up.nat.contains(&net::masquerade(SLOT.into(), &ip("out"))));
    assert!(up.nat.contains(&format!("multiplet-ports-{UID}")));
    let held = record::read(&work).unwrap();
    assert_eq!(held.lease, record::Lease::Leased);
    assert!(held.installed.nat.contains(&net::masquerade(SLOT.into(), &ip("out"))));

    // Retiring `pub` and `out` removes their taps, namespaces, published ports and NAT line;
    // the record forgets the line; `peer` keeps everything.
    record::retire(&work, UID, &["peer".to_string()]).unwrap();
    let retired = State::now();
    for id in ["out", "pub"] {
        assert!(!retired.links.contains(&tap(id)) && !retired.namespaces.contains(&tap(id)), "{id}");
        assert!(!Path::new(net::WIRED).join(tap(id)).exists(), "{id}");
        assert!(!Path::new("/run/multiplet-jail/taps").join(tap(id)).exists(), "{id}");
    }
    assert!(retired.links.contains(&tap("peer")) && retired.namespaces.contains(&tap("peer")));
    assert!(!retired.nat.contains(&format!("multiplet-ports-{UID}")), "{}", retired.nat);
    assert!(!retired.nat.contains(&net::masquerade(SLOT.into(), &ip("out"))));
    assert!(record::read(&work).unwrap().installed.nat.is_empty());
    assert_eq!(net::routed_ips(&rows(&addresses)).unwrap().into_iter().map(|i| i.to_string()).collect::<Vec<_>>(), [ip("peer")]);

    // A tunnel the section lists (its link was named and is gone with the rest).
    record::update(&work, |n| Ok(n.tunnels = vec![network::wireguard::Exit { tunnel: "t".into(), device: "mpwg5f1e00000".into(), dns: network::wireguard::FALLBACK_DNS }])).unwrap();
    record::teardown(&work, UID, None).unwrap();
    let after = State::now();
    after.assert_same(&before);
    let released = record::read(&work).unwrap();
    assert_eq!(released.lease, record::Lease::Released);
    assert_eq!(released.installed, record::Installed::default());
    assert!(released.tunnels.is_empty(), "a released section names no tunnel");
    assert_eq!(released.addresses, addresses, "the fleet keeps its addresses for its next start");
    // A repeated teardown finds nothing to do.
    record::teardown(&work, UID, None).unwrap();
    State::now().assert_same(&before);
}

#[test]
#[ignore]
fn local_tap_batches_set_up_only_what_is_not_ready() {
    let _private = Private::enter();
    let uid = "5f2e000000000000";
    // Two batches (network.link_create_batch).
    let specs: Vec<Value> = (0..multiplet_config::get().network.link_create_batch as usize + 2).map(|i| json!({"id": format!("vm-{i:03}"), "network": {"internet": false}})).collect();
    let vms = vms(&specs);
    let addresses = net::address_map(uid, SLOT, &vms, None).unwrap();
    let all = rows(&addresses);
    net::setup(uid, SLOT.into(), &vms, &addresses, None, &|_, _| Ok(())).unwrap();
    net::taps(&all).unwrap();
    assert_eq!(net::routed_ips(&all).unwrap().len(), all.len());
    for a in &all {
        assert!(net::tap_ready(a).unwrap(), "{}", a.tap().unwrap());
    }
    // Each tap is the host end of a veth into the VM's own namespace, where the VMM's tap0
    // and the inner end are joined by mirred both ways; the marker is the namespace's inode.
    use std::os::unix::fs::MetadataExt;
    for a in &all[..2] {
        let tap = a.tap().unwrap();
        let link = Path::new("/sys/class/net").join(tap);
        assert!(!link.join("tun_flags").exists() && !link.join("master").exists(), "{tap}: a veth, no bridge port");
        // Its hardware address is the one it was made with (3: set by its maker), so nothing replaces
        // it after a guest has resolved its gateway.
        let read = |name: &str| std::fs::read_to_string(link.join(name)).unwrap().trim().to_owned();
        assert_eq!((read("address"), read("addr_assign_type")), (a.link_mac().unwrap(), "3".to_owned()), "{tap}");
        assert_ne!(Some(a.link_mac().unwrap()), a.mac, "{tap}: not the guest's own address");
        let ns = Path::new(net::NETNS).join(tap);
        let marker = std::fs::read_to_string(Path::new(net::WIRED).join(tap)).unwrap();
        assert_eq!(marker, std::fs::metadata(&ns).unwrap().ino().to_string());
        let inside = |argv: &[&str]| sh(&net::in_netns(a, argv).unwrap().iter().map(String::as_str).collect::<Vec<_>>());
        let links = inside(&["ip", "-o", "link", "show"]);
        assert!(links.contains("tap0:") && links.contains("eth0@"), "{links}");
        for (from, to) in [("tap0", "eth0"), ("eth0", "tap0")] {
            let filters = inside(&["tc", "filter", "show", "dev", from, "ingress"]);
            assert!(filters.contains(&format!("Egress Redirect to device {to}")), "{from}: {filters}");
        }
        assert!(!inside(&["ip", "-o", "addr", "show", "dev", "eth0"]).contains("inet "), "no address of its own");
        for (key, value) in net::tap_sysctls(tap) {
            assert_eq!(std::fs::read_to_string(Path::new("/proc/sys").join(key)).unwrap().trim(), value);
        }
    }
    // Shaping: a download bucket on the root qdisc and an upload policer on the ingress,
    // replaced in place when applied again.
    let shaped: network::policy::VmNetwork = common::decode(&json!({"bandwidthMbps": 10, "uploadMbps": 5}));
    for _ in 0..2 {
        net::shape(&all[0], &shaped).unwrap();
    }
    let qdiscs = sh(&["tc", "qdisc", "show", "dev", all[0].tap().unwrap()]);
    assert!(qdiscs.contains("qdisc tbf") && qdiscs.matches("qdisc ingress").count() == 1, "{qdiscs}");
    assert!(sh(&["tc", "filter", "show", "dev", all[0].tap().unwrap(), "ingress"]).contains("police"));
    // Again: everything is ready, nothing is made again.
    let first = indexes();
    net::taps(&all).unwrap();
    assert_eq!(indexes(), first);

    // A lost route, a link that is down, a namespace whose wiring never finished, a missing
    // link: only these are set up again, and only the last two are made anew.
    let tap = |i: usize| all[i].tap().unwrap().to_owned();
    run(&["ip", "route", "del", &format!("{}/32", all[0].ip().unwrap()), "dev", &tap(0)]);
    run(&["ip", "link", "set", &tap(1), "down"]);
    std::fs::remove_file(Path::new(net::WIRED).join(tap(2))).unwrap();
    run(&["ip", "link", "delete", &tap(3)]);
    assert!(!net::tap_ready(&all[1]).unwrap() && !net::tap_ready(&all[2]).unwrap());
    net::taps(&all).unwrap();
    assert_eq!(net::routed_ips(&all).unwrap().len(), all.len());
    let second = indexes();
    for (i, a) in all.iter().enumerate() {
        assert!(net::tap_ready(a).unwrap(), "{}", tap(i));
        assert_eq!(second[&tap(i)] == first[&tap(i)], i > 3 || i < 2, "{}", tap(i));
    }

    // A tap that is a bridge port is refused before anything changes.
    run(&["ip", "link", "add", "br-test", "type", "bridge"]);
    run(&["ip", "link", "set", &tap(4), "master", "br-test"]);
    let refused = net::taps(&all[4..5]).unwrap_err();
    assert!(refused.to_string().contains("bridge port"), "{refused}");
    assert_eq!(indexes()[&tap(4)], second[&tap(4)]);
    assert!(sh(&["ip", "-o", "link", "show", &tap(4)]).contains("master br-test"));
}

#[test]
#[ignore]
fn local_published_ports_belong_to_their_fleet_in_the_kernel() {
    let _private = Private::enter();
    host_addresses();
    let rules = publish();
    let (a, b) = ("5f3a000000000000", "5f3b000000000000");
    let port = |host: &str, number: i64| json!({"hostIP": host, "hostPort": number, "guestPort": 22, "protocol": "tcp"});
    let fleet_a = vms(&[json!({"id": "a0", "network": {"ports": [port("192.0.2.10", 2201), port("192.0.2.11", 2202)]}})]);
    let fleet_b = vms(&[
        json!({"id": "b0", "network": {"ports": [port("192.0.2.10", 2301)]}}),
        json!({"id": "b1", "network": {"ports": [port("192.0.2.10", 2302)]}}),
    ]);
    let (addresses_a, addresses_b) = (net::address_map(a, 143, &fleet_a, None).unwrap(), net::address_map(b, 144, &fleet_b, None).unwrap());
    net::setup(a, 143, &fleet_a, &addresses_a, Some(&rules), &|_, _| Ok(())).unwrap();
    net::setup(b, 144, &fleet_b, &addresses_b, Some(&rules), &|_, _| Ok(())).unwrap();

    // DNAT in PREROUTING, bound to the exact host address; a hostLocal address in OUTPUT too.
    let prerouting = sh(&["iptables", "-t", "nat", "-S", "PREROUTING"]);
    let output = sh(&["iptables", "-t", "nat", "-S", "OUTPUT"]);
    let a0 = addresses_a["a0"].ip().unwrap().to_string();
    assert!(prerouting.contains(&format!("-d 192.0.2.10/32 -p tcp -m tcp --dport 2201 -m comment --comment multiplet-ports-{a} -j DNAT --to-destination {a0}:22")), "{prerouting}");
    assert!(output.contains("--dport 2202") && !output.contains("--dport 2201"), "{output}");
    // The forward accepts are for exactly the DNATed flow (its original destination).
    let filter = rules_of("filter");
    assert_eq!(filter.lines().filter(|l| l.contains("--ctorigdst 192.0.2.10 --ctorigdstport 2201")).count(), 2, "{filter}");
    let mut owners = ports::installed().unwrap();
    owners.sort();
    assert_eq!(owners, [
        (("192.0.2.10".to_string(), 2201), a.to_string()),
        (("192.0.2.10".to_string(), 2301), b.to_string()),
        (("192.0.2.10".to_string(), 2302), b.to_string()),
        (("192.0.2.11".to_string(), 2202), a.to_string()),
    ]);

    // Another fleet asking for a port a live fleet still has a rule for is refused.
    let wants = vms(&[json!({"id": "c0", "network": {"ports": [port("192.0.2.10", 2201)]}})]);
    let refused = ports::reserve(&wants, &[], None, Some(&rules), Some("5f3c000000000000"), &[a.to_string(), b.to_string()]).unwrap_err();
    assert!(refused.to_string().contains("owned by another fleet"), "{refused}");
    // A port something on the host listens on is unavailable.
    let listener = std::net::TcpListener::bind("192.0.2.10:2401").unwrap();
    let busy = vms(&[json!({"id": "c0", "network": {"ports": [port("192.0.2.10", 2401)]}})]);
    let unavailable = ports::reserve(&busy, &[], None, Some(&rules), Some("5f3c000000000000"), &[]).unwrap_err();
    assert!(unavailable.to_string().contains("is unavailable"), "{unavailable}");
    drop(listener);
    // With no allocation left for fleet a, its rules are orphans: removed, the port granted.
    ports::reserve(&wants, &[], None, Some(&rules), Some("5f3c000000000000"), &[b.to_string()]).unwrap();
    let nat = rules_nat();
    assert!(!nat.contains(&format!("multiplet-ports-{a}")), "{nat}");
    assert_eq!(nat.matches(&format!("multiplet-ports-{b}")).count(), 2);

    // Removing one guest's ports leaves the fleet's others.
    let b0 = addresses_b["b0"].ip().unwrap().to_string();
    ports::remove(b, Some(&[b0.clone()])).unwrap();
    let nat = rules_nat();
    assert!(!nat.contains(&format!("{b0}:22")) && nat.contains("--dport 2302"), "{nat}");
    ports::remove(b, None).unwrap();
    assert!(!rules_nat().contains("multiplet-ports-"));
}

fn rules_nat() -> String {
    rules_of("nat")
}

#[test]
#[ignore]
fn local_the_link_lock_holds_other_changes_through_the_quiet_interval() {
    let _private = Private::enter();
    // A batch that changed nothing does not wait.
    let begun = std::time::Instant::now();
    net::link_batch(|_| Ok(())).unwrap();
    assert!(begun.elapsed().as_secs_f64() < multiplet_config::get().network.link_quiet_s);
    for fail in [false, true] {
        let changed = std::sync::Mutex::new(None);
        let entered = std::sync::Mutex::new(None);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                net::link_batch(|change| {
                    change.run(&common::sv(&["ip", "link", "show", "lo"]), &network::RunOpts::new())?;
                    *changed.lock().unwrap() = Some(std::time::Instant::now());
                    if fail {
                        return Err(network::Error::control("partial mutation"));
                    }
                    Ok(())
                })
            });
            while changed.lock().unwrap().is_none() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let second = scope.spawn(|| net::link_batch(|_| Ok(*entered.lock().unwrap() = Some(std::time::Instant::now()))));
            assert_eq!(first.join().unwrap().is_err(), fail);
            second.join().unwrap().unwrap();
        });
        let waited = entered.into_inner().unwrap().unwrap() - changed.into_inner().unwrap().unwrap();
        assert!(waited.as_secs_f64() >= multiplet_config::get().network.link_quiet_s, "another batch got in {waited:?} after a change (failed: {fail})");
    }
}

#[test]
#[ignore]
fn local_a_failed_progress_write_stops_the_teardown_before_the_gateway() {
    let _private = Private::enter();
    let uid = "5f5e000000000000";
    let vms = vms(&[json!({"id": "vm-0", "network": {}})]);
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    record::hold(&work, uid, SLOT, net::address_map(uid, SLOT, &vms, None).unwrap()).unwrap();
    let addresses = record::setup(&work, uid, &vms, None, &|_| Ok(0.0)).unwrap();
    net::taps(&rows(&addresses)).unwrap();
    let stages = std::sync::Mutex::new(Vec::new());
    let progress = |stage: &str, _: &[(&str, i64)]| {
        stages.lock().unwrap().push(stage.to_owned());
        Err(network::Error::from_io(&std::io::Error::from_raw_os_error(libc::ENOSPC), None))
    };
    let error = record::teardown(&work, uid, Some(&progress)).unwrap_err();
    assert!(matches!(error.underlying(), ::network::Error::Os { .. } | ::network::Error::Gai(_)), "{error}");
    assert_eq!(*stages.lock().unwrap(), ["tap_cleanup"]);
    assert!(Path::new("/sys/class/net").join(net::gateway_device(uid)).exists(), "the gateway is still there");
    let held = record::read(&work).unwrap();
    assert_eq!(held.lease, record::Lease::Leased, "not released: the stop is retried");
    record::teardown(&work, uid, None).unwrap();
    assert!(!Path::new("/sys/class/net").join(net::gateway_device(uid)).exists());
}

#[test]
#[ignore]
fn local_the_fleet_chains_admit_only_the_fleets_own_host_addresses() {
    let _private = Private::enter();
    net::global_rules().unwrap();
    // The proxy ports are dropped unless they come from a guest tap (TCP: the proxies and
    // relays; UDP: the resolvers of WireGuard fleets).
    let mangle = sh(&["iptables", "-t", "mangle", "-S", "PREROUTING"]);
    for protocol in ["tcp", "udp"] {
        assert!(mangle.lines().any(|l| l.contains("! -i mt+") && l.contains(&format!("-p {protocol}")) && l.contains("28000:28999")
            && l.contains("NEW") && l.ends_with("-j DROP")), "{protocol}: {mangle}");
    }
    let uid = "abcdef0123456789";
    let stem = "MPABCDEF0123";
    let port = network::egress::proxy_port(140).unwrap().to_string();
    let chains = |name: &str, proxy: bool| -> (String, String) {
        let (mut vms, addresses, _, _) = common::spec(name);
        if proxy {
            for vm in &mut vms {
                let network = vm["network"].as_object_mut().unwrap();
                network.insert("internet".into(), json!(true));
                network.insert("capture".into(), json!("proxy"));
            }
        }
        let (vms, addresses): (Vec<network::policy::Vm>, AddressMap) = (common::decode(&vms), common::decode(&addresses));
        net::setup(uid, 140, &vms, &addresses, None, &|_, _| Ok(())).unwrap();
        let shown = (sh(&["iptables", "-S", &format!("{stem}I")]), sh(&["iptables", "-S", &format!("{stem}F")]));
        net::teardown(uid, &common::everything(uid, 140, &addresses), &addresses, None).unwrap();
        shown
    };
    let (input, forward) = chains("legacy_plain", false);
    let (isolated_input, isolated_forward) = chains("legacy_no_peers", false);
    let (proxy_input, _) = chains("legacy_plain", true);
    let echo: Vec<&str> = input.lines().filter(|l| l.contains("icmp")).collect();
    assert!(echo.len() == 1 && echo[0].contains("-d 10.140.0.0/16") && echo[0].ends_with("-j ACCEPT"), "{input}");
    assert!(input.lines().any(|l| l.contains("-d 10.140.0.1/32") && l.contains("--dport 2049") && l.ends_with("-j ACCEPT")), "{input}");
    assert!(!input.contains(&format!("--dport {port}")));
    let proxied: Vec<&str> = proxy_input.lines().filter(|l| l.contains(&format!("--dport {port}"))).collect();
    assert!(proxied.len() == 1 && proxied[0].contains("-d 10.140.0.0/16"), "{proxy_input}");
    // The peer-network switch changes VM-to-VM forwarding and nothing else.
    let fleet = format!("-A {stem}F -s 10.140.0.0/16 -d 10.140.0.0/16 -j");
    assert!(forward.contains(&format!("{fleet} ACCEPT")) && !forward.contains(&format!("{fleet} DROP")), "{forward}");
    assert_eq!(isolated_forward, forward.replace(&format!("{fleet} ACCEPT"), &format!("{fleet} DROP")));
    assert_eq!(isolated_input, input);
    // The fleet's NFS address is on its gateway device.
    let (vms, addresses, _, _) = common::spec("legacy_plain");
    let addresses: AddressMap = common::decode(&addresses);
    net::setup(uid, 140, &common::decode::<Vec<_>>(&vms), &addresses, None, &|_, _| Ok(())).unwrap();
    assert!(sh(&["ip", "-4", "-o", "addr", "show", "dev", &net::gateway_device(uid)]).contains("inet 10.140.0.1/"));
    net::teardown(uid, &common::everything(uid, 140, &addresses), &addresses, None).unwrap();
}

/// A stand-in program: a shell script any account may run.
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
#[ignore]
fn local_the_proxy_starts_as_its_own_account_with_only_its_files_and_a_dead_start_fails() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let _private = Private::enter();
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let (confdir, records) = (root.path().join("network/proxy-ca"), root.path().join("network/egress"));
    let Some((uid, gid)) = network::effects::getpwnam(network::egress::PROXY_USER) else {
        let missing = network::egress::prepare_proxy_files(&confdir, &records).unwrap_err();
        assert!(matches!(missing.underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)) && missing.to_string().contains("install.sh"), "{missing}");
        return;
    };
    // The launcher enters the group named after it, here nothing: it runs the rest.
    let launcher = script(root.path(), "launcher", "shift\nexec \"$@\"");
    let start = |program: &Path, log: &Path| network::egress::start_native_proxy(
        &launcher, program, &confdir, "127.0.0.1", 28142, &records, "f",
        &network::egress::ProxyStart { log_path: log.to_owned(), group: Some("g".as_ref()), ..Default::default() },
    );
    let dying = script(root.path(), "dying", "echo 'bind: address already in use' >&2\nexit 1");
    let error = start(&dying, &root.path().join("dying.log")).unwrap_err();
    let message = error.to_string();
    assert!(matches!(error.underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)) && message.contains("exited at launch with code 1") && message.contains("address already in use"), "{message}");

    let running = script(root.path(), "running", "exec sleep 30");
    let pid = start(&running, &root.path().join("running.log")).unwrap();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    // SAFETY: the process this test started.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    let ids = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).unwrap().split_whitespace().map(|n| n.parse::<u32>().unwrap()).collect::<Vec<_>>();
    assert!(ids("Uid:").iter().all(|&id| id == uid) && ids("Gid:").iter().all(|&id| id == gid), "{status}");
    assert!(status.lines().any(|l| l.starts_with("CapEff:") && l.ends_with("0000000000000000")), "{status}");
    assert!(environ.split(|b| *b == 0).any(|e| e == b"MULTIPLET_EGRESS_FLEET=f"));
    // Its CA readable by its group, root's; its record directory its own.
    let meta = |p: &Path| std::fs::symlink_metadata(p).unwrap();
    let key = confdir.join(network::egress::CA_COMBINED);
    assert_eq!((meta(&confdir).uid(), meta(&confdir).gid(), meta(&confdir).mode() & 0o777), (0, gid, 0o750));
    assert_eq!((meta(&key).uid(), meta(&key).gid(), meta(&key).mode() & 0o777), (0, gid, 0o640));
    assert_eq!((meta(&records).uid(), meta(&records).gid()), (uid, gid));
}
