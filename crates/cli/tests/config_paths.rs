use multiplet_cli::config;
use std::process::Command;

#[test]
fn config_directory_resolves_tilde_xdg_and_home_fallbacks() {
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap();
    let uid = unsafe { libc::getuid() }.to_string();
    let home = passwd.lines().map(|line| line.split(':').collect::<Vec<_>>()).find(|row| row[2] == uid).unwrap()[5];
    let set = |v: &str| Some(v.to_owned());
    for (config_dir, xdg, home_var, want) in [
        (set("~root/.config/multiplet"), None, None, "/root/.config/multiplet".to_owned()),
        (None, None, None, format!("{home}/.config/multiplet")),
        (None, None, set(""), "/.config/multiplet".to_owned()),
        (None, set("/tmp/xdg-test"), set("/home/x"), "/tmp/xdg-test/multiplet".to_owned()),
        (None, set("~/xdg"), set("/home/x"), "/home/x/xdg/multiplet".to_owned()),
        (set("/etc/m"), set("/tmp/xdg-test"), None, "/etc/m".to_owned()),
    ] {
        assert_eq!(config::directory_in(config_dir, xdg, home_var).unwrap().to_string_lossy(), want);
    }
}

#[test]
fn validate_local_rejects_unreadable_non_directory_path() {
    let got = Command::new(env!("CARGO_BIN_EXE_multiplet"))
        .args(["validate", "--local", "/dev/null/something"])
        .output()
        .unwrap();
    assert_eq!(got.status.code(), Some(2));
    assert!(got.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&got.stderr);
    assert!(stderr.contains("cannot read /dev/null/something"), "{stderr}");
}
