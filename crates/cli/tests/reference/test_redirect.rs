use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    thread,
};
#[test]
fn test_the_token_is_never_sent_where_a_redirect_points() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let dest = target.local_addr().unwrap();
    let redirect = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = redirect.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = redirect.accept().unwrap();
        let mut r = BufReader::new(&socket);
        let mut line = String::new();
        while r.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
            line.clear()
        }
        write!(
            socket,
            "HTTP/1.1 302 Found\r\nLocation: http://{dest}/elsewhere\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap()
    });
    let c = Client::new(&format!("http://{addr}"), "admin").unwrap();
    let err = c
        .send::<Value>("GET", "/fleets", None, &[])
        .unwrap_err();
    assert_eq!(err.class, "ClientError");
    assert!(err.message.contains("302"));
    server.join().unwrap();
    target.set_nonblocking(true).unwrap();
    assert_eq!(
        target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    )
}
