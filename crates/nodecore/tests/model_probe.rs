//! The model endpoint probe connects to the address it checked and never follows a redirect.

use nodecore::model_endpoints;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Duration;

#[test]
fn model_probe_pins_the_checked_ip_and_refuses_a_redirect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&socket);
        let mut request = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 || line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        assert!(request
            .to_ascii_lowercase()
            .contains(&format!("host: model.invalid:{port}")));
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: http://other.invalid/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(redirect).unwrap();
    });
    let url = format!("http://model.invalid:{port}/models");
    assert!(model_endpoints::probe(&url, 2.0, Some("127.0.0.1")).is_err());
    worker.join().unwrap();
}
