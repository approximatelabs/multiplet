//! The egress launch joins its cgroup before dropping privileges.

use driver::seam::{Os, Recorder};
use driver::system::in_group;
use network::egress;
use std::ffi::OsStr;
use std::path::Path;

#[test]
fn test_the_proxy_drops_to_its_account_after_entering_its_cgroup() {
    let program = Path::new("/opt/multiplet/bin/multiplet-egress");
    let proxy = egress::proxy_argv(program, Path::new("/conf"), "0.0.0.0", 28130);
    let launcher = Recorder::new().launcher();
    let argv = in_group(&launcher, Some(Path::new("/sys/fs/cgroup/x")), &proxy);
    assert!(argv[1].as_encoded_bytes().ends_with(b"launcher"));
    assert_eq!(argv[2], "/sys/fs/cgroup/x");
    assert_eq!(argv[3..], proxy[..]);

    let separator = argv.iter().position(|arg| arg == "--").unwrap();
    let drop = &argv[3..separator + 2];
    assert_eq!(drop[0], "setpriv");
    for option in [
        format!("--reuid={}", egress::PROXY_USER),
        format!("--regid={}", egress::PROXY_USER),
        "--clear-groups".into(),
        "--inh-caps=-all".into(),
        "--bounding-set=-all".into(),
        "--no-new-privs".into(),
    ] {
        assert!(
            drop.iter().any(|arg| arg == OsStr::new(&option)),
            "{option}"
        );
    }
    assert_eq!(drop.last().unwrap(), program.as_os_str());
}
