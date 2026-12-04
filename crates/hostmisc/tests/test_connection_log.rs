//! A fleet's connection log names the node's own addresses `node`: conntrack's resegments(&log, 3).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()ly half
//! of every connection to the internet carries the address the node sent it from, and the
//! log is packed and shown to the fleet's owner.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use common::*;
use hostmisc::log_bounds::{segments, SegmentedLog};
use hostmisc::connection_log;
use nodecore::exposure;
use std::os::fd::{FromRawFd, OwnedFd};

const LAN: &str = "192.168.1.8";
const ULA: &str = "fd00:1:2::8";

fn event(address: &str) -> String {
    format!(
        "[1793926785.617055]\t    [NEW] ipv4     2 udp      17 30 src=10.128.1.8 dst=1.1.1.1 sport=49391 dport=53 [UNREPLIED] src=1.1.1.1 dst={address} sport=53 dport=49391\n"
    )
}

fn pipe_with(data: &[u8]) -> OwnedFd {
    let mut ends = [0; 2];
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
    assert_eq!(unsafe { libc::write(ends[1], data.as_ptr().cast(), data.len()) }, data.len() as isize);
    unsafe { libc::close(ends[1]) };
    unsafe { OwnedFd::from_raw_fd(ends[0]) }
}

#[test]
fn test_the_nodes_addresses_read_node_and_nothing_else_changes() {
    let rewrite = connection_log::rewriter(&[LAN.to_string(), ULA.to_string()]);
    assert_eq!(rewrite(event(LAN).as_bytes()), event("node").as_bytes());
    assert_eq!(rewrite(format!("src=2606:4700::1111 dst={ULA} sport=53\n").as_bytes()), b"src=2606:4700::1111 dst=node sport=53\n");
    // Whole addresses only: a VM's or a peer's address that contains one is kept.
    for other in ["192.168.1.80", "1192.168.1.8", "192.168.1.8.1", "fd00:1:2::80", "10.128.1.8"] {
        let line = event(other);
        assert_eq!(rewrite(line.as_bytes()), line.as_bytes(), "{other}");
    }
}

#[test]
fn test_a_node_without_private_addresses_keeps_the_log_as_it_is() {
    let line = event(LAN);
    assert_eq!(connection_log::rewriter(&[])(line.as_bytes()), line.as_bytes());
}

#[test]
fn test_lines_are_copied_as_they_arrive_until_the_source_ends() {
    let temp = Temp::new();
    let log = temp.join("connections.log");
    let source = pipe_with(format!("{}{}", event(LAN), event("203.0.113.9")).as_bytes());
    connection_log::copy(source, &SegmentedLog::new(&log, connection_log::dropped), &[LAN.to_string()]).unwrap();
    assert_eq!(fs::read_to_string(&log).unwrap(), format!("{}{}", event("node"), event("203.0.113.9")));
}

#[test]
fn test_a_vm_cannot_grow_the_log_past_its_segments() {
    // A VM decides how many events it causes; the log keeps its newest segments,
    // and the first line after a dropped one says what was dropped.
    let line = event("203.0.113.9");
    let temp = Temp::new();
    let log = temp.join("connections.log");
    let source = pipe_with(line.repeat(10).as_bytes());
    let bounded = SegmentedLog::with(&log, connection_log::dropped, 3 * line.len() as i128, 3);
    connection_log::copy(source, &bounded, &[LAN.to_string()]).unwrap();
    let names: Vec<String> = segments(&log, 3).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["connections.log.2", "connections.log.1", "connections.log"]);
    let text = fs::read_to_string(&log).unwrap();
    let newest: Vec<&str> = text.split_inclusive('\n').collect();
    let first = newest[0];
    let digits = first.strip_prefix("[multiplet] ").expect(first);
    let count = digits.chars().take_while(char::is_ascii_digit).count();
    assert!(count > 0 && digits[count..].starts_with(" bytes of older events were dropped"), "{first}");
    assert_eq!(newest[1..], [line.as_str()]);
    assert_eq!(fs::read_to_string(temp.join("connections.log.2")).unwrap(), line.repeat(3));
    assert!(!temp.join("connections.log.3").exists());
}

// The program as the driver starts it, with a stand-in conntrack that
// prints one event naming each of this machine's own addresses and exits.

#[test]
fn test_the_log_holds_conntracks_events_without_the_nodes_addresses() {
    let own = exposure::own_addresses();
    let temp = Temp::new();
    let fake = temp.join("conntrack");
    let mut addresses: Vec<String> = own.clone();
    addresses.push("203.0.113.9".to_string());
    let events: String = addresses.iter().map(|a| event(a)).collect();
    fs::write(&fake, format!("#!/bin/sh\necho \"$@\" >&2\ncat <<'EOF'\n{events}EOF\n")).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let log = temp.join("connections.log");
    let done = Command::new("timeout").args(["30",env!("CARGO_BIN_EXE_connection_log")])
        .arg("10.7.0.0/16").arg(&log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .env("PATH", format!("{}:{}", temp.1.display(), std::env::var("PATH").unwrap()))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&done.stderr);
    assert_eq!(done.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("-E -o timestamp,extended --orig-src 10.7.0.0/16"), "{stderr}");
    let expected = format!("{}{}", event("node").repeat(own.len()), event("203.0.113.9"));
    // The rewriting child ends just after conntrack: wait for its last line.
    for _ in 0..100 {
        if fs::read_to_string(&log).is_ok_and(|text| text == expected) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(fs::read_to_string(&log).unwrap(), expected);
}
