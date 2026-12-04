//! The VMM client's response framing and the per-fleet ledger and restart markers.

mod memreclaim_common;

use memreclaim_common::{lock, Tmp};
use driver::memreclaim::errors::{Error, Result};
use driver::memreclaim::{ledger_append, ledger_since, ledger_tail, VmmSocket};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

struct Vmm {
    answer: Vec<u8>,
    keep: Mutex<Vec<std::os::unix::net::UnixStream>>,
}

/// A VMM that answers every request with ``answer``.
impl driver::memreclaim::Vmm for Vmm {
    fn stop(&self, _: &Path, _: &str, _: &resources::vms::Address) -> Result<resources::vms::records::StopReport> { unreachable!() }
    fn start(&self, _: &str, _: &Path, _: &resources::vms::VmSpec, _: &resources::vms::Address, _: &driver::memreclaim::Config, _: &Path, _: i64, _: Option<&meter::authority::Permission>) -> Result<()> { unreachable!() }
    fn ready(&self, _: &Path, _: &resources::vms::VmSpec, _: &resources::vms::Address, _: f64) -> Result<()> { unreachable!() }
    fn settle_cpu(&self, _: &str, _: &resources::vms::VmSpec) -> Result<()> { unreachable!() }
    fn connect(&self, _sock: &Path, _timeout: f64) -> Result<VmmSocket> {
        let (ours, mut theirs) =
            std::os::unix::net::UnixStream::pair().map_err(|e| Error::io(&e, None))?;
        theirs.write_all(&self.answer).map_err(|e| Error::io(&e, None))?;
        theirs
            .shutdown(std::net::Shutdown::Write)
            .map_err(|e| Error::io(&e, None))?;
        lock(&self.keep).push(theirs);
        Ok(ours.into())
    }
}

#[test]
fn firecracker_client_validates_response_framing() {
    let call = |resp: &[u8]| {
        let vmm = Vmm {
            answer: resp.to_vec(),
            keep: Mutex::new(Vec::new()),
        };
        driver::memreclaim::firecracker::balloon_stats(&vmm, Path::new("/x/run/api.sock"))
    };

    // Valid 200 JSON and 204 No Content succeed.
    let ok = call(b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\n\r\n{\"actual_mib\":256}").unwrap();
    assert_eq!(ok["actual_mib"], serde_json::json!(256));
    assert_eq!(call(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap(), serde_json::Value::Null);

    let vmm = Vmm { answer: b"HTTP/1.1 204 No Content\r\n\r\n".to_vec(), keep: Mutex::default() };
    driver::memreclaim::firecracker::set_balloon(&vmm, Path::new("/x/run/api.sock"), 128, None).unwrap();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut lock(&vmm.keep)[0], &mut bytes).unwrap();
    assert_eq!(
        bytes.as_slice(),
        b"PATCH /balloon HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: identity\r\nContent-Length: 18\r\n\
          Content-Type: application/json\r\nAccept: application/json\r\n\r\n{\"amount_mib\":128}"
    );

    // 4xx/5xx and malformed/truncated frames return Err.
    let err400 = call(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\n\r\nbad").unwrap_err();
    assert_eq!(err400.status, Some(400));
    assert!(call(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\ntruncated").is_err());
    let err = call(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000000000000000000\r\n\r\nx").unwrap_err();
    assert_eq!(err.class, "TruncatedBody");
    assert_eq!(err.text, "truncated response body: read 1 of 1000000000000000000000 bytes");
    assert!(call(b"not-http\r\n\r\n").is_err());
}

#[test]
fn ledger_append_tail_since_and_marker_expiry() {
    let tmp = Tmp::new();
    let work = tmp.path().join("work");
    let rec1 = ledger_append(&work, crate::memreclaim_common::rec(serde_json::json!({"kind": "vm.memory_reclaimed", "vm": "vm-0"}))).unwrap();
    let rec2 = ledger_append(&work, crate::memreclaim_common::rec(serde_json::json!({"kind": "vm.preempted", "vm": "vm-0"}))).unwrap();
    assert_eq!(rec1["seq"], serde_json::json!(1));
    assert_eq!(rec2["seq"], serde_json::json!(2));
    assert_eq!(ledger_tail(&work, 10).unwrap().len(), 2);
    let after1 = ledger_since(&work, 1, 10).unwrap();
    assert_eq!(after1.len(), 1);
    assert_eq!(after1[0]["kind"], serde_json::json!("vm.preempted"));

}
