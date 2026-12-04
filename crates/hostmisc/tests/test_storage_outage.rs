//! The storage readiness probe: storage loss leaves control responsive and operations
//! retryable.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use hostmisc::storage_health;

fn serve(reply: impl FnOnce(&mut TcpStream, &[u8]) + Send + 'static) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut data = [0u8; 128];
        let read = conn.read(&mut data).unwrap_or(0);
        reply(&mut conn, &data[..read]);
    });
    port
}

#[test]
fn test_real_wire_success_and_rpc_rejection() {
    for (accept_status, expected) in [(0u32, true), (1, false)] {
        let port = serve(move |conn, request| {
            let mut body = request[4..8].to_vec(); // the xid
            for word in [1u32, 0, 0, 0, accept_status] {
                body.extend_from_slice(&word.to_be_bytes());
            }
            let mut message = (0x8000_0000u32 | body.len() as u32).to_be_bytes().to_vec();
            message.extend_from_slice(&body);
            conn.write_all(&message).unwrap();
        });
        let health = storage_health::probe("127.0.0.1", port, 0.5);
        assert_eq!(health.ready, expected, "{}", health.detail);
    }
}

#[test]
fn test_unresponsive_service_has_a_deadline() {
    let port = serve(|_conn, _request| std::thread::sleep(Duration::from_millis(150)));
    let start = Instant::now();
    assert!(!storage_health::probe("127.0.0.1", port, 0.03).ready);
    assert!(start.elapsed().as_secs_f64() < 0.12);
}

#[test]
fn status_is_cached_and_require_raises_unavailable() {
    let first = storage_health::status();
    assert_eq!(first, storage_health::status());
    let health = storage_health::installed_at("/nonexistent/ganesha.nfsd");
    let error = storage_health::require_of(&health).unwrap_err();
    assert_eq!(error.kind, multiplet_kernel::Kind::Unavailable);
    assert!(error.message.starts_with("/nonexistent/ganesha.nfsd is missing: install nfs-ganesha"));
}
