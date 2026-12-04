use super::*;
use crate::support::{ok, status, Answer, Stub};
use std::time::{Duration, Instant};
fn refusal(code: u16, delay: Option<&str>) -> Answer {
    let mut a = status(code, json!({"error": {"code": "rate_limited"}}));
    a.headers.extend(delay.map(|t| ("Retry-After".to_owned(), t.to_owned())));
    a
}
#[test]
fn test_a_429_is_waited_out_and_sent_again() {
    let stub = Stub::new(vec![refusal(429, Some("1")), ok(json!({"ok": true}))]);
    let c = Client::new(&stub.url, "admin").unwrap();
    let start = Instant::now();
    let body = json!({"request_id": "r"});
    assert_eq!(c.send::<Value>("POST", "/fleets", Some(&body), &[]).unwrap(), json!({"ok": true}));
    assert!(start.elapsed() >= Duration::from_secs(1));
    let seen = stub.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|s| s.method == "POST" && s.json() == body));
}
#[test]
fn test_the_wait_is_retry_after_bounded_to_a_minute() {
    for (header, wait) in [
        (Some("7"), 7.),
        (Some("600"), 60.),
        (Some("0.2"), 1.),
        (Some("1_5"), 15.),
        (Some("_5"), 10.),
        (Some("\u{663}"), 3.),
        (Some("soon"), 10.),
        (None, 10.),
    ] {
        assert_eq!(client::retry_after(header), wait, "{header:?}");
    }
}
#[test]
fn test_it_gives_up_after_a_bounded_number_of_tries() {
    let stub = Stub::new((0..10).map(|_| refusal(429, Some("1"))).collect());
    let c = Client::new(&stub.url, "admin").unwrap();
    assert!(c.send::<Value>("GET", "/fleets", None, &[]).unwrap_err().message.contains("HTTP 429"));
    assert_eq!(stub.seen().len(), 5)
}
#[test]
fn test_other_errors_are_not_sent_again() {
    let stub = Stub::new(vec![refusal(503, Some("1")), ok(json!({}))]);
    let c = Client::new(&stub.url, "admin").unwrap();
    assert_eq!(c.send::<Value>("GET", "/fleets", None, &[]).unwrap_err().class, "ClientError");
    assert_eq!(stub.seen().len(), 1)
}
