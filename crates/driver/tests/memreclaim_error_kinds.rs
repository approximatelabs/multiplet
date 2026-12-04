use hostbase::errors::{Error as HostError, KNOWN_CLASSES};
use driver::memreclaim::errors::{Error, ErrorKind as K};

#[test]
fn reclaim_recovery_guards_match_their_previous_families() {
    for &class in KNOWN_CLASSES.iter().chain(&["Unknown", "Deferred", "BurstHeld"]) {
        let host = HostError::new(class, "");
        let os = host.is_os();
        let control = !os && host.is_control();
        let value = host.is_value();
        let kind = Error::from(host).kind;
        assert_eq!(kind == K::Os, os, "{class}");
        assert_eq!(matches!(kind, K::Control | K::Deferred | K::BurstHeld), control, "{class}");
        assert_eq!(kind == K::Value, value, "{class}");
        for (errno, expected) in [(libc::ENOENT, "NotFound"), (libc::EAGAIN, "WouldBlock"),
            (libc::EALREADY, "WouldBlock"), (libc::EINPROGRESS, "WouldBlock")] {
            let syscall = Error::io(&std::io::Error::from_raw_os_error(errno), None);
            assert_eq!(class == expected, class == syscall.class);
            assert_eq!(syscall.errno, Some(errno));
        }
    }
}
