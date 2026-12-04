use hostbase::errors::{Error, KNOWN_CLASSES};
use kernel::Kind;

#[test]
fn transient_classes_and_syscall_errnos_agree_with_the_old_guards() {
    let extra = ["Busy", "NotAuthority", "ResumeNotAuthority", "VerificationPending", "CorruptLog", "Unknown"];
    for &class in KNOWN_CLASSES.iter().chain(&extra) {
        let error = Error::new(class, "");
        assert_eq!(
            matches!(class, "Unavailable" | "FleetFailures" | "HostTimeout" | "WritePending" | "HostReadError" | "Timeout" | "CommandTimeout"),
            matches!(error.kind(), Kind::Unavailable | Kind::Timeout),
            "{class}"
        );
        for (code, wanted) in [(libc::ENOENT, "NotFound"), (libc::ESRCH, "NoSuchProcess")] {
            assert_eq!(error.class == wanted, class == hostbase::errors::os_class(code), "{class}");
        }
    }
    for code in 1..=4095 {
        let class = hostbase::errors::os_class(code);
        assert_eq!(class == "NotFound", code == libc::ENOENT);
        assert_eq!(class == "NoSuchProcess", code == libc::ESRCH);
    }
}
