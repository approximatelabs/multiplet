use hostbase::errors::KNOWN_CLASSES;
use network::{error::network_class, Error};

#[test]
fn network_recovery_guards_agree_with_native_variants_for_every_class() {
    let mut errors = vec![
        Error::Control("".into()), Error::Capacity("".into()), Error::Gai("".into()),
        Error::ControlWithCause("".into(), Box::new(Error::Runtime("".into()))),
        Error::CapacityWithCause("".into(), Box::new(Error::Runtime("".into()))),
        Error::Runtime("".into()), Error::Type("".into()), Error::Key("".into()),
        Error::Value("".into()), Error::Index("".into()), Error::UnicodeEncode("".into()),
        Error::UnicodeDecode("".into()), Error::Timeout { message: "".into(), output: None, stderr: None },
        Error::TimeoutText { message: "".into(), output: "".into(), stderr: "".into() },
    ];
    errors.extend((0..=255).map(|errno| Error::Os { errno, strerror: String::new(), filename: None, filename2: None }));
    errors.extend(errors.clone().into_iter().map(|error| Error::Cleanup { error: Box::new(error), during: Box::new(Error::Runtime("".into())) }));
    for &class in KNOWN_CLASSES.iter().chain(&["DnsLookup", "Unknown"]) {
        for error in errors.iter().filter(|e| network_class(e) == class) {
            let underlying = error.underlying();
            let io = matches!(underlying, Error::Os { .. } | Error::Gai(_));
            let control = matches!(underlying, Error::Control(_) | Error::ControlWithCause(..) | Error::Capacity(_) | Error::CapacityWithCause(..));
            let os_class = class == "DnsLookup" || (0..=255).any(|n| hostbase::errors::os_class(n) == class);
            let control_class = matches!(class, "ControlError" | "Capacity");
            assert_eq!(io, os_class, "{class}");
            assert_eq!(control, control_class, "{class}");
            assert_eq!(io || control, os_class || control_class, "{class}");
            assert_eq!(io || matches!(underlying, Error::UnicodeEncode(_) | Error::UnicodeDecode(_)),
                os_class || class == "InvalidUtf8", "{class}");
            // Only the byte-output timeout on the outer error was swallowed by the addon.
            assert_eq!(io || matches!(error, Error::Timeout { .. }),
                os_class || matches!(error, Error::Timeout { .. }), "{class}");
        }
    }
}
