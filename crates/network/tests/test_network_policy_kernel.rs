//! The network policy against a real kernel:
//! routed taps, the gateway device, the fleet's chains, its source guard and peer table,
//! with network namespaces standing in for the VMs (each VM's namespace, as `network::taps`
//! wires it, with the guest standing at its inner end); and the harness's egress rules for a
//! cgroup.
//!
//! The driver's own code wires the host side: `network::global_rules`, `network::setup`
//! and `network::taps`, run in this process. Each test runs in private network and mount
//! namespaces of its own thread (`common::private`), so the "host" is that namespace and
//! nothing on the machine changes. Needs root, ip, nft, tc, nc and ping. Every test is
//! `#[ignore]`; run them as root:
//!
//! ```text
//!     sudo <target>/debug/deps/test_network_policy_kernel-<hash> --ignored --test-threads 1 local_
//! ```
//!
//! The helpers (a listener that holds connections, a client that opens N, a process that
//! connects) are this test binary run again as `helper_process` with MPK_HELPER set.

mod common;

use common::private::Private;
use common::spec;
use network::{harness_egress, network as net};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const UID: &str = "4b3e000000000000";
const BOUND: u64 = 24;
const SLOT: i64 = 140;

struct Output {
    code: i32,
    stdout: String,
}

fn sh(argv: &[&str], ns: Option<&str>, check: bool, input: Option<&str>, timeout: f64) -> Output {
    let mut full: Vec<&str> = match ns {
        Some(ns) => vec!["ip", "netns", "exec", ns],
        None => Vec::new(),
    };
    full.extend(argv);
    let mut child = Command::new(full[0])
        .args(&full[1..])
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{}: {e}", full.join(" ")));
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        let _ = stdin.write_all(input.as_bytes());
    }
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let read_out = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = out.read_to_string(&mut text);
        text
    });
    let read_err = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = err.read_to_string(&mut text);
        text
    });
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{}: timed out after {timeout} s", full.join(" "));
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let (stdout, stderr) = (read_out.join().unwrap(), read_err.join().unwrap());
    let code = status.code().unwrap_or(-1);
    if check && code != 0 {
        panic!("{}: {}", full.join(" "), stderr.trim());
    }
    Output { code, stdout }
}

fn wait_bounded(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("helper timed out after {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// This test binary run again as a helper program (see `helper_process`).
fn helper(ns: Option<&str>, mode: &str, args: &[&str]) -> Command {
    let exe = std::env::current_exe().unwrap();
    let mut command = match ns {
        Some(ns) => {
            let mut c = Command::new("ip");
            c.args(["netns", "exec", ns]).arg(&exe);
            c
        }
        None => Command::new(&exe),
    };
    command.args(["--ignored", "--exact", "helper_process", "--nocapture", "--test-threads=1"]);
    command.env("MPK_HELPER", mode).env("MPK_ARGS", args.join(" "));
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    command
}

/// The helper's last `MPK:` marker. libtest frames a helper's output (`--nocapture
/// --test-threads=1` prints `test helper_process ... ` before the test runs), so the helper
/// starts each marker on a fresh line and this also finds one inside a framed line.
fn marker(output: &str) -> Option<String> {
    output.lines().filter_map(marker_in).last()
}

fn marker_in(line: &str) -> Option<String> {
    line.rfind("MPK:").map(|i| line[i + 4..].trim().to_string())
}

/// How long a helper may live at most, whatever its parent does: a hung test must not outlive
/// the gate's timeout with its helpers.
const HELPER_LIFETIME: Duration = Duration::from_secs(180);

/// The helper modes HOLD_SERVER, HOLD_CLIENT and CONNECT.
#[test]
#[ignore]
fn helper_process() {
    let Ok(mode) = std::env::var("MPK_HELPER") else { return };
    let args: Vec<String> = std::env::var("MPK_ARGS").unwrap_or_default().split(' ').map(str::to_string).collect();
    std::thread::spawn(|| {
        std::thread::sleep(HELPER_LIFETIME);
        std::process::exit(124);
    });
    match mode.as_str() {
        // A listener with a deep backlog on port 7100 that keeps every connection open.
        "hold_server" => {
            let listener = std::net::TcpListener::bind(("0.0.0.0", 7100)).unwrap();
            println!("\nMPK:ready");
            let mut held = Vec::new();
            loop {
                held.push(listener.accept().unwrap().0);
            }
        }
        // A client that opens N connections at once and prints how many were established.
        "hold_client" => {
            let (target, n): (std::net::IpAddr, usize) = (args[0].parse().unwrap(), args[1].parse().unwrap());
            // Every attempt at once: the refused ones wait out their 1.5 s connect timeout
            // together, not one after another (16 over the bound took 24 s).
            let attempts: Vec<_> = (0..n)
                .map(|_| {
                    std::thread::spawn(move || {
                        std::net::TcpStream::connect_timeout(&(target, 7100).into(), Duration::from_millis(1500)).ok()
                    })
                })
                .collect();
            let done: Vec<std::net::TcpStream> = attempts.into_iter().filter_map(|a| a.join().unwrap()).collect();
            println!("\nMPK:{}", done.len());
        }
        // Opens one TCP connection, or sends one UDP datagram, from the cgroup it was
        // started in, and prints whether it went out.
        "connect" => {
            let (host, port, proto) = (&args[0], args[1].parse::<u16>().unwrap(), &args[2]);
            let address: std::net::IpAddr = host.parse().unwrap();
            let sent = if proto == "udp" {
                let bind = if address.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
                std::net::UdpSocket::bind(bind).and_then(|s| s.send_to(b"x", (address, port))).is_ok()
            } else {
                std::net::TcpStream::connect_timeout(&(address, port).into(), Duration::from_millis(1500)).is_ok()
            };
            println!("\nMPK:{}", if sent { "open" } else { "closed" });
        }
        other => panic!("unknown helper {other}"),
    }
}

/// A child process killed when dropped.
struct Listener(std::process::Child);

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn listener_cleanup_after_parse_failure() {
    let child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
    let pid = child.id() as i32;
    let parse = || -> std::result::Result<u64, std::num::ParseIntError> {
        let _listener = Listener(child);
        "invalid".parse()
    };
    assert!(parse().is_err());
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
}

fn with_cleanup(body: impl FnOnce(), cleanup: impl FnOnce()) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    cleanup();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic)
    }
}

// --------------------------------------------------------------------------- Kernel policy

/// The rivals fleet (spec `kernel_rivals`) set up and wired by the driver's code in this
/// thread's namespace, each guest at its namespace's eth0 with listeners on 22 and 9000.
struct Policy {
    addresses: Map<String, Value>,
    /// VM id -> its namespace (named after its tap)
    ns: std::collections::HashMap<String, String>,
    _listeners: Vec<Listener>,
    _private: Private,
}

impl Policy {
    fn build() -> Policy {
        let private = Private::enter();
        let (vms, _, network, _) = spec("kernel_rivals");
        let mut addresses = common::object(&net::address_map(UID, SLOT as u8, &common::decode::<Vec<_>>(&vms), None).unwrap());
        addresses = common::apply_network(&addresses, &network, false);
        net::global_rules().unwrap();
        net::setup(UID, SLOT, &common::decode::<Vec<_>>(&vms), &common::decode(&addresses), None, &|_, _| Ok(())).unwrap();
        // The same guard as rendered by the fleet's code, with a bound small enough to reach.
        let guard = net::guard_rules_bounded(UID, &common::decode::<Vec<_>>(&vms), &common::decode(&addresses), BOUND).unwrap();
        sh(&["nft", "-f", "-"], None, true, Some(&guard), 30.0);
        // The driver's own wiring: each VM's namespace, the veth into it and the
        // mirred wire between its eth0 and the VMM's tap0 (network.taps).
        let ordered: Vec<Value> = vms.iter().map(|v| addresses[v["id"].as_str().unwrap()].clone()).collect();
        net::taps(&common::decode::<Vec<_>>(&ordered)).unwrap();
        let mut ns = std::collections::HashMap::new();
        let mut listeners = Vec::new();
        for vm in &vms {
            let address = &addresses[vm["id"].as_str().unwrap()];
            let name = address["tap"].as_str().unwrap().to_string(); // the VM's namespace
            ns.insert(vm["id"].as_str().unwrap().to_string(), name.clone());
            // The guest stands at eth0 itself: the wire to tap0 (which no VMM reads
            // here) is lifted, and eth0 is configured as agent-boot configures the
            // guest's interface. The host side is exactly what a VM's start leaves.
            let (ip, mac, gateway) = (address["ip"].as_str().unwrap(), address["mac"].as_str().unwrap(), address["gateway"].as_str().unwrap());
            let inside = Some(name.as_str());
            sh(&["tc", "qdisc", "del", "dev", net::INSIDE_LINK, "ingress"], inside, true, None, 30.0);
            sh(&["ip", "link", "set", "lo", "up"], inside, true, None, 30.0);
            sh(&["ip", "link", "set", net::INSIDE_LINK, "down"], inside, true, None, 30.0);
            sh(&["ip", "link", "set", net::INSIDE_LINK, "address", mac], inside, true, None, 30.0);
            sh(&["ip", "addr", "add", &format!("{ip}/24"), "dev", net::INSIDE_LINK], inside, true, None, 30.0);
            sh(&["ip", "link", "set", net::INSIDE_LINK, "up"], inside, true, None, 30.0);
            sh(&["ip", "route", "add", "default", "via", gateway], inside, true, None, 30.0);
            for port in ["22", "9000"] {
                let listener = Command::new("ip")
                    .args(["netns", "exec", &name, "nc", "-lk", "-p", port])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                listeners.push(Listener(listener));
            }
        }
        for vm in &vms {
            net::shape(&common::decode(&addresses[vm["id"].as_str().unwrap()]), &common::decode(vm.get("network").unwrap())).unwrap();
        }
        std::thread::sleep(Duration::from_millis(500)); // the listeners
        Policy { addresses, ns, _listeners: listeners, _private: private }
    }

    fn ip(&self, vm: &str) -> String {
        self.addresses[vm]["ip"].as_str().unwrap().to_string()
    }

    fn connects(&self, src: &str, dst: &str, port: u16) -> bool {
        sh(&["nc", "-z", "-w", "2", &self.ip(dst), &port.to_string()], Some(&self.ns[src]), false, None, 30.0).code == 0
    }

    fn pings(&self, src: &str, dst: &str) -> bool {
        sh(&["ping", "-c", "1", "-W", "1", &self.ip(dst)], Some(&self.ns[src]), false, None, 30.0).code == 0
    }

    /// Whether one UDP datagram from `sender` (with source address `source`)
    /// reaches north-0000, which north's peers rule admits from north-0001.
    fn received(&self, sender: &str, source: Option<&str>) -> bool {
        let listener = Command::new("ip")
            .args(["netns", "exec", &self.ns["north-0000"], "timeout", "3", "nc", "-u", "-l", "-p", "7001"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let target = self.ip("north-0000");
        let mut argv = vec!["nc", "-u", "-w", "1"];
        if let Some(source) = source {
            argv.extend(["-s", source]);
        }
        argv.extend([target.as_str(), "7001"]);
        sh(&argv, Some(&self.ns[sender]), false, Some("hello\n"), 30.0);
        let out = listener.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains("hello")
    }
}

#[test]
#[ignore]
fn local_no_bridge_and_every_vm_routed_through_its_own_tap() {
    let k = Policy::build();
    let links = sh(&["ip", "-o", "link", "show", "type", "bridge"], None, true, None, 30.0).stdout;
    assert_eq!(links, "");
    let all: Vec<Value> = k.addresses.values().cloned().collect();
    let mut routed: Vec<_> = net::routed_ips(&common::decode::<Vec<_>>(&all)).unwrap().into_iter().map(|ip| ip.to_string()).collect();
    let mut expected: Vec<String> = all.iter().map(|a| a["ip"].as_str().unwrap().to_string()).collect();
    routed.sort();
    expected.sort();
    assert_eq!(routed, expected);
}

#[test]
#[ignore]
fn local_peers_are_directional_and_scoped() {
    let k = Policy::build();
    assert!(k.connects("north-0000", "north-0001", 22));
    assert!(k.pings("north-0001", "north-0000"));
    assert!(!k.connects("north-0000", "south", 22));
    assert!(!k.pings("south", "north-0000"));
    assert!(k.connects("organizer", "north-0001", 22));
    assert!(!k.connects("north-0001", "organizer", 22));
    assert!(!k.connects("bench", "north-0000", 22));
}

#[test]
#[ignore]
fn local_expose_opens_one_port_to_its_audience() {
    let k = Policy::build();
    assert!(k.connects("north-0000", "bench", 9000));
    assert!(k.connects("organizer", "bench", 9000));
    assert!(!k.connects("north-0000", "bench", 22));
    assert!(!k.connects("south", "bench", 9000));
}

#[test]
#[ignore]
fn local_the_gateway_answers_and_other_host_services_do_not() {
    let k = Policy::build();
    let gateway = k.addresses["south"]["gateway"].as_str().unwrap().to_string();
    assert!(sh(&["ping", "-c", "1", "-W", "1", &gateway], Some(&k.ns["south"]), false, None, 30.0).code == 0);
    let _listener = Listener(Command::new("nc").args(["-l", "-p", "7002"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_millis(300));
    let code = sh(&["nc", "-z", "-w", "2", &gateway, "7002"], Some(&k.ns["south"]), false, None, 30.0).code;
    assert_ne!(code, 0);
}

#[test]
#[ignore]
fn local_a_vm_cannot_borrow_another_vms_address() {
    let k = Policy::build();
    assert!(k.received("north-0001", None)); // the check can see a datagram
    let (south, north) = (k.ns["south"].clone(), k.ip("north-0001"));
    sh(&["ip", "addr", "add", &format!("{north}/32"), "dev", "eth0"], Some(&south), true, None, 30.0);
    // One-way traffic needs no reply: only the source guard stops it.
    with_cleanup(|| assert!(!k.received("south", Some(&north))), || {
        sh(&["ip", "addr", "del", &format!("{north}/32"), "dev", "eth0"], Some(&south), true, None, 30.0);
    });
    assert!(k.connects("north-0000", "north-0001", 22));
}

#[test]
#[ignore]
fn local_the_connection_bound_is_installed() {
    // A VM holding its bound of connections cannot open another; a second VM still can.
    let k = Policy::build();
    let listed = sh(&["nft", "list", "table", "ip", &net::guard_table(UID)], None, true, None, 30.0).stdout;
    assert!(listed.contains(&format!("ct count over {BOUND}")));
    let target = k.ip("north-0001");
    let mut server = Listener(helper(Some(&k.ns["north-0001"]), "hold_server", &[]).spawn().unwrap());
    // Wait (bounded) for the listener's ready marker; the reader stops when the server dies.
    let (ready, ready_rx) = std::sync::mpsc::channel();
    let out = server.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if marker_in(&line).as_deref() == Some("ready") {
                let _ = ready.send(());
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(30)).expect("hold_server did not report ready in 30 s");
    let mut client = helper(Some(&k.ns["north-0000"]), "hold_client", &[&target, &(BOUND + 16).to_string()]).spawn().unwrap();
    // The 16 connections over the bound wait out their 1.5 s connect timeout together.
    wait_bounded(&mut client, Duration::from_secs(90));
    let opened = client.wait_with_output().unwrap();
    let established: u64 = marker(&String::from_utf8_lossy(&opened.stdout)).unwrap().parse().unwrap();
    assert_eq!(established, BOUND);
    assert!(k.connects("organizer", "north-0001", 22)); // another VM is not held by it
}

#[test]
#[ignore]
fn local_upload_is_policed() {
    // south has up: 8 Mbit/s; 4 MB to the gateway takes about 4 s. north has no cap.
    let k = Policy::build();
    let gateway = k.addresses["south"]["gateway"].as_str().unwrap().to_string();
    let chain = format!("MP{}I", UID[..10].to_uppercase());
    sh(&["iptables", "-I", &chain, "-p", "tcp", "--dport", "7000", "-j", "ACCEPT"], None, true, None, 30.0);
    let mut listener = Command::new("nc").args(["-l", "-p", "7000"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let begun = Instant::now();
    sh(&["sh", "-c", &format!("head -c 4000000 /dev/zero | nc -N -w 30 {gateway} 7000")], Some(&k.ns["south"]), true, None, 60.0);
    let elapsed = begun.elapsed().as_secs_f64();
    wait_bounded(&mut listener, Duration::from_secs(10));
    assert!(elapsed > 2.5);
    assert!(elapsed < 15.0);
}

// --------------------------------------------------------------------------- Kernel harness egress
// The harness's egress rules (harness_egress), installed by their own code for the cgroup this
// test process runs in, standing in for a fleet's harness cgroup: a process in it reaches public
// addresses that are not the host's own, the node's model server and the operator's allowed
// network (each on its model port only), the resolver (port 53 only) and its own fleet's VMs
// (SSH only), and nothing else that is not public or that is the host's own (a service bound
// to every address); with the table installed for another cgroup, a process outside it is
// unaffected. The model server, the allowed network and the host's public address are the
// private namespace's own, as a model server on the node's own address is; the remote public
// address is in a peer namespace behind a veth. No cgroup is made or joined.

const H_UID: &str = "4a7e000000000000";
const PORT: u16 = 7300; // the model port
const OTHER_PORT: u16 = 7301; // a service on every address of the host
const MODEL: &str = "192.168.77.2"; // the node's model server (private, allowed on PORT)
const PRIVATE: &str = "192.168.77.1"; // a private service (not allowed)
const ALLOWED: &str = "192.168.78.2"; // in the operator's modelEndpoints.allow, a fleet endpoint's address
const OWN_PUBLIC: &str = "93.184.216.35"; // the host's own public address
const PUBLIC: &str = "93.184.216.34"; // a public address elsewhere (the peer namespace)
const PEER_LINK: (&str, &str) = ("192.168.79.1", "192.168.79.2"); // the veth to the peer namespace: host, peer
const RESOLVER: &str = "127.0.0.53";
const OWN_VM: &str = "10.150.1.2";
const OTHER_VM: &str = "10.151.1.2";
const LINK: &str = "mphx0";
const VETH: &str = "mphx1";
const PEER: &str = "mpk-hpeer";

/// This process's own cgroup, below the cgroup filesystem.
fn own_cgroup() -> PathBuf {
    let line = std::fs::read_to_string("/proc/thread-self/cgroup").unwrap();
    let relative = line.lines().find_map(|l| l.strip_prefix("0::")).unwrap().trim_start_matches('/').to_owned();
    Path::new(harness_egress::CGROUP_FS).join(relative)
}

struct Harness {
    group: PathBuf,
    ipv6: bool,
    addresses: net::AddressMap,
    _servers: Vec<std::net::TcpListener>,
    _remote: Listener,
    _private: Private,
}

impl Harness {
    fn build() -> Harness {
        let private = Private::enter();
        private.resolv_conf(&format!("nameserver {RESOLVER}\n"));
        let group = own_cgroup();
        let ip = |argv: &[&str]| sh(argv, None, true, None, 30.0);
        ip(&["ip", "link", "add", LINK, "type", "dummy"]);
        for address in [MODEL, PRIVATE, ALLOWED, OWN_PUBLIC, OWN_VM, OTHER_VM] {
            ip(&["ip", "addr", "add", &format!("{address}/32"), "dev", LINK]);
        }
        ip(&["ip", "link", "set", LINK, "up"]);
        // The remote public address: a peer namespace behind a veth, with a listener on PORT.
        ip(&["ip", "netns", "add", PEER]);
        ip(&["ip", "link", "add", VETH, "type", "veth", "peer", "name", "eth0", "netns", PEER]);
        ip(&["ip", "addr", "add", &format!("{}/24", PEER_LINK.0), "dev", VETH]);
        ip(&["ip", "link", "set", VETH, "up"]);
        ip(&["ip", "route", "add", &format!("{PUBLIC}/32"), "via", PEER_LINK.1]);
        let (peer_address, public_address) = (format!("{}/24", PEER_LINK.1), format!("{PUBLIC}/32"));
        for argv in [
            vec!["ip", "link", "set", "lo", "up"],
            vec!["ip", "addr", "add", peer_address.as_str(), "dev", "eth0"],
            vec!["ip", "addr", "add", public_address.as_str(), "dev", "eth0"],
            vec!["ip", "link", "set", "eth0", "up"],
            vec!["ip", "route", "add", "default", "via", PEER_LINK.0],
        ] {
            sh(&argv, Some(PEER), true, None, 30.0);
        }
        let remote = Listener(
            Command::new("ip")
                .args(["netns", "exec", PEER, "nc", "-lk", "-p", &PORT.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut listen: Vec<(&str, u16)> = [MODEL, PRIVATE, ALLOWED, OWN_PUBLIC, RESOLVER, "127.0.0.1"].iter().map(|a| (*a, PORT)).collect();
        listen.extend([(RESOLVER, 53), (OWN_VM, 22), (OTHER_VM, 22), (OWN_VM, PORT), ("0.0.0.0", OTHER_PORT)]);
        let mut servers: Vec<std::net::TcpListener> = listen.iter().map(|address| std::net::TcpListener::bind(address).unwrap()).collect();
        let ipv6 = match std::net::TcpListener::bind(("::1", PORT)) {
            Ok(server) => {
                servers.push(server);
                true
            }
            Err(_) => false,
        };
        let addresses = net::address_map(H_UID, 150, &common::decode::<Vec<_>>(&[json!({"id": "a"})]), None).unwrap();
        let harness = Harness { group, ipv6, addresses, _servers: servers, _remote: remote, _private: private };
        harness.apply(&harness.group);
        harness.apply(&harness.group); // replaces itself
        std::thread::sleep(Duration::from_millis(300)); // the remote listener
        harness
    }

    /// The fleet's harness egress table, for the harness cgroup `group`.
    fn apply(&self, group: &Path) -> Option<String> {
        let allowed_net = format!("{}.0/24", ALLOWED.rsplit_once('.').unwrap().0);
        let config = json!({"models": {"local": {"url": format!("http://{MODEL}:{PORT}")}}, "modelEndpoints": {"allow": [allowed_net]}});
        let spec = json!({"endpoints": {"own": {"url": format!("http://{ALLOWED}:{PORT}/v1"), "model": "m"}}});
        harness_egress::apply(H_UID, group, Some(&self.addresses), &common::decode(&config), &common::decode(&spec)).unwrap()
    }
}

/// Whether a process of this test's cgroup reaches `host:port`.
fn reaches(host: &str, port: u16, proto: &str) -> bool {
    checked_reach(helper(None, "connect", &[host, &port.to_string(), proto]))
}

const REACH_TIMEOUT: Duration = Duration::from_secs(20);

fn checked_reach(mut command: Command) -> bool {
    let mut child = command.spawn().unwrap();
    let mut pipe = child.stdout.take().unwrap();
    let output = std::thread::spawn(move || {
        let mut text = String::new();
        pipe.read_to_string(&mut text).unwrap();
        text
    });
    wait_bounded(&mut child, REACH_TIMEOUT);
    let text = output.join().unwrap();
    assert!(child.wait().unwrap().success(), "reachability helper failed: {text}");
    marker(&text).as_deref() == Some("open")
}

#[test]
#[ignore]
fn local_the_harness_table_matches_the_harness_cgroup_and_replaces_itself() {
    let h = Harness::build();
    let table = format!("mph_{}", &H_UID[..10]);
    let listed = sh(&["nft", "list", "table", "inet", &table], None, true, None, 30.0).stdout;
    let relative = h.group.strip_prefix(harness_egress::CGROUP_FS).unwrap();
    let level = relative.components().count();
    assert!(listed.contains(&format!("socket cgroupv2 level {level} \"{}\"", relative.display())), "{listed}");
    let tables = sh(&["nft", "list", "tables"], None, true, None, 30.0).stdout;
    assert_eq!(tables.matches(&table).count(), 1);
    // A group outside the cgroup filesystem is no harness cgroup: nothing is installed.
    assert_eq!(h.apply(&std::env::temp_dir()), None);
    // The fleet's teardown deletes it, as the record names it.
    let installed = network::record::Installed { nft: vec![format!("inet {table}")], ..Default::default() };
    net::teardown(H_UID, &installed, &net::AddressMap::new(), None).unwrap();
    assert!(!sh(&["nft", "list", "tables"], None, true, None, 30.0).stdout.contains(&table));
}

#[test]
#[ignore]
fn local_a_harness_reaches_only_what_it_needs_that_is_not_public() {
    let h = Harness::build();
    assert!(reaches(PUBLIC, PORT, "tcp"));
    assert!(reaches(MODEL, PORT, "tcp"));
    assert!(reaches(RESOLVER, 53, "tcp"));
    assert!(reaches(RESOLVER, 53, "udp"));
    assert!(reaches(OWN_VM, 22, "tcp"));
    assert!(reaches(ALLOWED, PORT, "tcp")); // the fleet's endpoint port in the allowed network
    assert!(!reaches(MODEL, OTHER_PORT, "tcp")); // the model server's address, another port
    assert!(!reaches(ALLOWED, OTHER_PORT, "tcp"));
    assert!(!reaches(OWN_PUBLIC, PORT, "tcp")); // the host's own address, though public
    assert!(!reaches(OWN_PUBLIC, OTHER_PORT, "tcp"));
    assert!(!reaches(PRIVATE, PORT, "tcp"));
    assert!(!reaches(PRIVATE, 53, "udp"));
    assert!(!reaches(RESOLVER, PORT, "tcp")); // the resolver for DNS only
    assert!(!reaches("127.0.0.1", PORT, "tcp"));
    assert!(!reaches(OWN_VM, PORT, "tcp")); // its VMs for SSH only
    assert!(!reaches(OTHER_VM, 22, "tcp")); // never another fleet's
    if h.ipv6 {
        assert!(!reaches("::1", PORT, "tcp"));
    }
}

#[test]
#[ignore]
fn local_a_process_outside_the_harness_cgroup_is_unaffected() {
    let h = Harness::build();
    // The table for another cgroup at the root of the hierarchy, not this process's.
    let mine = h.group.strip_prefix(harness_egress::CGROUP_FS).unwrap().components().next().unwrap().as_os_str().to_owned();
    let other = std::fs::read_dir(harness_egress::CGROUP_FS).unwrap().flatten()
        .map(|e| e.path()).find(|p| p.is_dir() && p.file_name() != Some(&mine)).expect("another cgroup at the root");
    assert!(h.apply(&other).is_some());
    for (host, port) in [(PRIVATE, PORT), ("127.0.0.1", PORT), (OTHER_VM, 22), (OWN_VM, PORT), (PUBLIC, PORT), (MODEL, OTHER_PORT),
                         (OWN_PUBLIC, PORT), (ALLOWED, OTHER_PORT)] {
        assert!(reaches(host, port, "tcp"), "{host} {port}");
    }
    if h.ipv6 {
        assert!(reaches("::1", PORT, "tcp"));
    }
}

// --------------------------------------------------------------------------- Kernel teardown

#[test]
#[ignore]
fn local_teardown_leaves_nothing_behind_and_is_quick() {
    let _private = Private::enter();
    let (uid, n) = ("7e57000000000000", 300usize); // two /24s
    let (vms, _, network, _) = spec("kernel_300");
    assert_eq!(vms.len(), n);
    let mut addresses = common::object(&net::address_map(uid, 141, &common::decode::<Vec<_>>(&vms), None).unwrap());
    addresses = common::apply_network(&addresses, &network, false);
    let all: Vec<Value> = addresses.values().cloned().collect();
    net::setup(uid, 141, &common::decode::<Vec<_>>(&vms), &common::decode(&addresses), None, &|_, _| Ok(())).unwrap();
    net::taps(&common::decode::<Vec<_>>(&all)).unwrap();
    assert_eq!(net::routed_ips(&common::decode::<Vec<_>>(&all)).unwrap().len(), n);
    let begun = Instant::now();
    net::teardown(uid, &common::everything(uid, 141, &common::decode(&addresses)), &common::decode(&addresses), None).unwrap();
    let elapsed = begun.elapsed().as_secs_f64();
    let links = sh(&["ip", "-o", "link", "show"], None, true, None, 30.0).stdout;
    assert_eq!(links.matches(&net::fleet_taps(uid)).count(), 0);
    assert!(!links.contains(&net::gateway_device(uid)));
    assert!(!sh(&["nft", "list", "tables"], None, true, None, 30.0).stdout.contains(&net::guard_table(uid)));
    assert!(!sh(&["iptables", "-S"], None, true, None, 30.0).stdout.contains(&format!("MP{}", uid[..10].to_uppercase())));
    assert!(!sh(&["ip", "-4", "route"], None, true, None, 30.0).stdout.contains("10.141."));
    assert_eq!(sh(&["ip", "netns", "list"], None, true, None, 30.0).stdout, "");
    println!("\nteardown of {n} routed taps: {elapsed:.2} s");
}

#[test]
fn reach_failure_and_finally() {
    let mut child = Command::new("/bin/false");
    child.stdout(Stdio::piped());
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| checked_reach(child))).is_err());
    assert_eq!(REACH_TIMEOUT.as_secs(), 20);
    let steps = std::cell::RefCell::new(vec!["add"]);
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_cleanup(|| panic!("fixture"), || steps.borrow_mut().push("del"));
    }));
    assert!(err.is_err());
    assert_eq!(*steps.borrow(), ["add", "del"]);
    let child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
    let pid = child.id() as i32;
    assert!(std::panic::catch_unwind(|| {
        let _listener = Listener(child);
        panic!("fixture")
    })
    .is_err());
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
}
