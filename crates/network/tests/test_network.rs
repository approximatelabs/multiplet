//! A VM's tap and namespace as the network code describes them: the batches that build and
//! wire them, and how a command enters the namespace. Building them in a kernel is
//! test_fleet_kernel's (as root, in private namespaces).

mod common;

use network::network as net;
use serde_json::json;

#[test]
fn the_inside_of_a_vms_namespace_is_a_wire_with_no_policy_of_its_own() {
    // The VMM's tap0 in the VM's namespace, joined to the veth's inner end both ways.
    assert!(net::inside_lines().contains("tuntap add dev tap0 mode tap\n"));
    assert_eq!(net::mirror_lines().matches("action mirred egress redirect dev").count(), 2);
    assert!(!net::inside_lines().contains("address")); // no addresses, routes or ARP of its own
    // Both ends come up only after their ingress qdiscs: a qdisc grafted onto an up device
    // waits for an RCU grace period under RTNL.
    assert!(!net::inside_lines().contains(" up\n"));
    assert_eq!(net::up_lines(), "link set dev tap0 up\nlink set dev eth0 up\n");
}

#[test]
fn a_tap_is_a_routed_point_to_point_link() {
    let address: net::Address = common::decode(&json!({"tap": "mtabcdef00000", "ip": "10.140.1.2", "gateway": "10.140.1.1"}));
    assert_eq!(net::tap_lines(&address).unwrap(), "link set mtabcdef00000 up\nroute replace 10.140.1.2/32 dev mtabcdef00000 src 10.140.1.1\n");
    assert_eq!(net::tap_sysctls("mtabcdef00000").iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(), [
        "net/ipv4/conf/mtabcdef00000/proxy_arp=1",
        "net/ipv4/neigh/mtabcdef00000/proxy_delay=0",
        "net/ipv6/conf/mtabcdef00000/disable_ipv6=1",
    ]);
}

#[test]
fn wiring_enters_only_the_network_namespace() {
    // `ip -n`/`tc -n` unshare a mount namespace and remount /sys per call: a copy of every
    // host mount (two per /run/netns entry) under the kernel's global namespace lock, so
    // per-VM cost grew with the namespaces on the host (21-27 s a batch of 128). The inside
    // is configured by entering its network namespace only.
    let address: net::Address = common::decode(&json!({"tap": "mtabcdef00000"}));
    assert_eq!(net::in_netns(&address, &["ip", "-batch", "-"]).unwrap(),
               common::sv(&["nsenter", "--net=/run/netns/mtabcdef00000", "ip", "-batch", "-"]));
}

#[test]
fn fleet_api_nat_rules_admit_only_authorized_vm_ips() {
    let vms: Vec<network::policy::Vm> = common::decode(&json!([
        {"id": "app", "fleetApi": ["events", "messages", "status"]},
        {"id": "worker-0000"}
    ]));
    let addresses = net::address_map("1234567890", 130, &vms, None).unwrap();
    let app_ip = addresses["app"].ip().unwrap().to_string();
    let worker_ip = addresses["worker-0000"].ip().unwrap().to_string();
    let rules = net::fleet_api_nat_rules("1234567890", 130, &vms, &addresses)
        .unwrap()
        .expect("nat rules expected when at least one VM has fleetApi");
    assert!(rules.contains(&app_ip), "{rules}");
    assert!(!rules.contains(&worker_ip), "unauthorized VM must not appear in nat rules: {rules}");
    assert!(rules.contains("ip daddr 10.130.0.1 tcp dport 80 dnat to 10.130.0.1:8119"), "{rules}");

    // When no VM declares fleetApi, no dstnat chain is generated.
    let plain: Vec<network::policy::Vm> = common::decode(&json!([{"id": "worker-0000"}]));
    let plain_addrs = net::address_map("1234567890", 130, &plain, None).unwrap();
    assert_eq!(net::fleet_api_nat_rules("1234567890", 130, &plain, &plain_addrs).unwrap(), None);
}

#[test]
fn fleet_api_port_is_guarded_from_non_guests_and_reserved() {
    let args = net::fleet_api_guard_args();
    assert_eq!(
        args,
        common::sv(&[
            "!", "-i", "mt+", "-p", "tcp", "--dport", "8119",
            "-m", "addrtype", "--dst-type", "LOCAL",
            "-m", "conntrack", "--ctstate", "NEW", "-j", "DROP",
        ])
    );
    assert!(network::ports::Reserved::default().contains_port(i64::from(net::FLEET_API_PORT)));
}
