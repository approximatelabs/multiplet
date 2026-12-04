use multiplet_cli::archive_pull::{BlobLocation, UrlFile};
use std::{
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    net::{TcpListener, TcpStream},
    thread,
};

#[test]
fn truncated_range_body_retries_and_reports_resumable_error() {
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = server.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let mut ranges = vec![];
        for stream in server.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).unwrap() == 0 {
                    return ranges;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Range: ") {
                    ranges.push(value.trim().to_owned());
                }
            }
            stream
                .get_mut()
                .write_all(b"HTTP/1.0 206 Partial Content\r\nContent-Length: 10\r\n\r\nab")
                .unwrap();
        }
        ranges
    });
    let mut file = UrlFile::new(BlobLocation { url: format!("http://{addr}/"), size: 10 },
        Default::default(),
    );
    let err = file.read_bytes(None).unwrap_err();
    drop(TcpStream::connect(addr).unwrap());
    assert_eq!(peer.join().unwrap(), vec!["bytes=0-9"; 4]);
    assert_eq!(err.class, "ClientError");
    assert!(err.message.contains("download interrupted"), "{}", err.message);
    assert!(err.message.contains("resume"), "{}", err.message);
}

#[test]
fn seek_past_end_returns_empty_read() {
    let mut file = UrlFile::new(BlobLocation { url: "unused".into(), size: 10 }, Default::default());
    assert_eq!(file.seek(SeekFrom::Start(100)).unwrap(), 100);
    assert_eq!(file.seek(SeekFrom::Current(5)).unwrap(), 105);
    assert_eq!(file.stream_position().unwrap(), 105);
    assert!(file.read_bytes(None).unwrap().is_empty());
}
