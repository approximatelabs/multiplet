use super::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use crate::executables::write_executable;

#[test]
fn needrestart_without_a_platform_or_service_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path();
    let source = app.join("ops/needrestart.conf");
    fs::create_dir(source.parent().unwrap()).unwrap();
    let policy = include_bytes!("../../../../node/ops/needrestart.conf");
    fs::write(&source, policy).unwrap();
    let target = app.join("etc/needrestart/conf.d/policy");
    let opts = InstallServicesOpts::parse(&[
        "--restart-policy-only".into(),
        "--platform".into(),
        app.join("missing-platform").display().to_string(),
    ])
    .unwrap()
    .unwrap();
    install_services(app, opts, &target).unwrap();
    assert_eq!(fs::read(&target).unwrap(), policy);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let opts = InstallServicesOpts::parse(&["--restart-policy-only".into()])
        .unwrap()
        .unwrap();
    install_services(app, opts, &target).unwrap();
    assert_eq!(
        fs::metadata(target).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn the_slice_cap_uses_the_nodes_host_reserve_not_the_default() {
    let tmp = tempfile::tempdir().unwrap();
    let control = tmp.path().join("control");
    let raw = json!({
        "service": {"user": "multiplet", "port": 8118},
        "controlRoot": control,
        "hostRoot": tmp.path().join("host"),
        "capacity": {"cpu": 4, "memoryMiB": 35840, "vms": 8},
        "hostReserveMiB": 12288,
    });
    let config: PlatformConfig = serde_json::from_value(raw.clone()).unwrap();
    // Before the first import: the value the file will import (pool + reserve), not 16384.
    assert!(render_slice(&config, &raw)
        .unwrap()
        .slice_body
        .contains("MemoryMax=48128M\n"));
    // After it, the store wins over a stale file value, and nothing was written by rendering.
    let store = multiplet_config::store::Store::of_node(&control);
    store.import(&raw, "platform.json", false).unwrap();
    store.set(&[("resources.host_reserve_mib", json!(8192))], "test", "").unwrap();
    assert!(render_slice(&config, &raw).unwrap().slice_body.contains("MemoryMax=44032M\n"));
    assert_eq!(store.snapshot().unwrap().version, 2);
}

#[test]
fn rendered_units_quote_exec_start_paths_and_follow_dependency_order() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("app dir");
    let control = tmp.path().join("control dir");
    let host = tmp.path().join("host dir");
    let platform = tmp.path().join("platform config.json");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&control).unwrap();
    fs::create_dir_all(&host).unwrap();
    let raw = json!({
        "service": {"user": "multiplet", "port": 8118},
        "controlRoot": control,
        "hostRoot": host,
    });
    let config: PlatformConfig = serde_json::from_value(raw.clone()).unwrap();
    let rendered = render_units(
        &config,
        &raw,
        &app,
        &platform,
        "multiplet",
        8118,
        Path::new("/nonexistent/key"),
        Path::new("/nonexistent/access"),
    )
    .unwrap();
    let names: Vec<_> = rendered.entries.iter().map(|(n, _)| *n).collect();
    assert_eq!(
        names,
        [
            "multiplet-host",
            "multiplet-memreclaim",
            "multiplet-console",
        ]
    );
    let expected_wd = format!("WorkingDirectory={}", app.display());
    for (name, body) in &rendered.entries {
        let wd = body
            .lines()
            .find(|l| l.starts_with("WorkingDirectory="))
            .expect("WorkingDirectory line");
        assert_eq!(
            wd, expected_wd,
            "{name}: WorkingDirectory must be unquoted for systemd: {wd}"
        );
        let exec = body
            .lines()
            .find(|l| l.starts_with("ExecStart="))
            .expect("ExecStart line");
        assert!(
            exec.contains(&format!("\"{}/bin/", app.display())),
            "ExecStart must quote binary path: {exec}"
        );
    }
    let host_unit = &rendered.entries[0].1;
    assert!(host_unit.contains(&format!(
        "RequiresMountsFor=\"{}\" \"{}\" \"{}\"",
        app.display(),
        platform.display(),
        control.join("projects").display()
    )));
    let console = &rendered.entries[2].1;
    assert!(console.contains(&format!("--state \"{}\"", control.display())));
    assert!(console.contains(&format!("ReadWritePaths=\"{}\"", control.display())));
    assert!(console.contains(&format!(
        "RequiresMountsFor=\"{}\"",
        control.join("projects").display()
    )));
    assert!(!console.contains("fleetctl/"));
}

#[test]
fn rendered_units_pass_systemd_analyze_verify() {
    let current_user = User::from_uid(Uid::current())
        .unwrap()
        .expect("current user")
        .name;
    for suffix in ["normal", "with spaces"] {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join(suffix);
        let app = base.join("app");
        let control = base.join("control");
        let host = base.join("host");
        let projects = control.join("projects");
        let platform = base.join("platform.json");
        let units_dir = base.join("units");
        for dir in [&app.join("bin"), &projects, &host, &units_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        for svc in SERVICES {
            fs::copy("/bin/true", app.join("bin").join(svc.binary)).unwrap();
        }
        let raw = json!({
            "service": {"user": current_user, "port": 8118},
            "controlRoot": control,
            "hostRoot": host,
            "capacity": {"memoryMiB": 2048},
            "hostReserveMiB": 1024,
        });
        fs::write(&platform, raw.to_string()).unwrap();
        let config: PlatformConfig = serde_json::from_value(raw.clone()).unwrap();
        let slice = render_slice(&config, &raw).unwrap();
        let rendered = render_units(
            &config,
            &raw,
            &app,
            &platform,
            &current_user,
            8118,
            Path::new("/nonexistent/key"),
            Path::new("/nonexistent/access"),
        )
        .unwrap();

        let mut unit_paths = Vec::new();
        let slice_path = units_dir.join(SLICE_UNIT);
        fs::write(&slice_path, &slice.slice_body).unwrap();
        unit_paths.push(slice_path);
        for (name, body) in &rendered.entries {
            let path = units_dir.join(format!("{name}.service"));
            fs::write(&path, body).unwrap();
            unit_paths.push(path);
        }
        let escaped = Command::new("systemd-escape")
            .args(["--path", "--suffix=mount"])
            .arg(&projects)
            .output()
            .unwrap();
        assert!(escaped.status.success());
        let mount_name = String::from_utf8(escaped.stdout).unwrap().trim().to_owned();
        let mount_body = render_projects_mount(&projects);
        let mount_path = units_dir.join(&mount_name);
        fs::write(&mount_path, mount_body).unwrap();
        unit_paths.push(mount_path);

        let verify = Command::new("systemd-analyze")
            .args(["verify", "--man=no"])
            .args(&unit_paths)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&verify.stderr);
        let stdout = String::from_utf8_lossy(&verify.stdout);
        assert!(
            verify.status.success(),
            "systemd-analyze verify failed for {suffix}:\nstdout: {stdout}\nstderr: {stderr}"
        );
        assert!(
            stderr.trim().is_empty(),
            "systemd-analyze verify reported warnings/errors for {suffix}:\n{stderr}"
        );
    }
}

#[test]
fn unit_snapshot_restores_original_units_and_policy_on_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let systemd = tmp.path().join("systemd");
    let policy = tmp.path().join("needrestart.conf");
    fs::create_dir_all(&systemd).unwrap();
    fs::write(systemd.join("multiplet.slice"), "old-slice").unwrap();
    fs::write(systemd.join("multiplet-host.service"), "old-host").unwrap();
    fs::write(&policy, "old-policy").unwrap();

    let snap = UnitSnapshot {
        files: [
            systemd.join("multiplet.slice"),
            systemd.join("multiplet-host.service"),
            systemd.join("multiplet-console.service"),
            policy.clone(),
        ]
        .into_iter()
        .map(|path| {
            let file = UnitFile::read(&path).unwrap();
            (path, file)
        })
        .collect(),
    };
    fs::write(systemd.join("multiplet.slice"), "new-slice").unwrap();
    fs::write(systemd.join("multiplet-host.service"), "new-host").unwrap();
    fs::write(systemd.join("multiplet-console.service"), "created-console").unwrap();
    fs::write(&policy, "new-policy").unwrap();

    let systemctl = tmp.path().join("systemctl");
    let calls = tmp.path().join("calls");
    write_executable(&systemctl, &format!("#!/bin/sh\necho \"$*\" >> '{}'\n", calls.display()));

    snap.restore(&systemctl).unwrap();
    assert_eq!(fs::read_to_string(systemd.join("multiplet.slice")).unwrap(), "old-slice");
    assert_eq!(fs::read_to_string(systemd.join("multiplet-host.service")).unwrap(), "old-host");
    assert!(!systemd.join("multiplet-console.service").exists());
    assert_eq!(fs::read_to_string(&policy).unwrap(), "old-policy");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "daemon-reload\n");

    // Partial failure: even if one target is a directory (so restore fails on it),
    // remaining files and daemon-reload still run and all errors are reported.
    fs::remove_file(&policy).unwrap();
    fs::create_dir(&policy).unwrap();
    fs::write(systemd.join("multiplet-host.service"), "broken-host").unwrap();
    fs::write(&calls, "").unwrap();
    let err = snap.restore(&systemctl).unwrap_err().to_string();
    assert!(err.contains(&policy.display().to_string()), "error: {err}");
    assert_eq!(fs::read_to_string(systemd.join("multiplet-host.service")).unwrap(), "old-host");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "daemon-reload\n");
}

#[test]
fn proxy_uses_an_unprivileged_system_account() {
    ensure_proxy_account(true, |_| panic!("account already exists")).unwrap();
    let mut created = false;
    ensure_proxy_account(false, |command| {
        assert_eq!(command.get_program(), "useradd");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--system",
                "--user-group",
                "--no-create-home",
                "--home-dir",
                "/nonexistent",
                "--shell",
                "/usr/sbin/nologin",
                PROXY_USER
            ]
        );
        created = true;
        Ok(())
    })
    .unwrap();
    assert!(created);
}

#[test]
fn service_user_port_binding_and_stable_paths() {
    let state = tempfile::tempdir().unwrap();
    let owner = User::from_uid(Uid::from_raw(fs::metadata(state.path()).unwrap().uid()))
        .unwrap()
        .unwrap()
        .name;
    let mut raw = json!({"controlRoot": state.path(), "hostRoot": state.path()});
    let cfg: PlatformConfig = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(resolve_settings(&cfg, None, None).unwrap(), (owner, 8118));

    raw["service"] = json!({"user": "configured", "port": "8199"});
    let cfg: PlatformConfig = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(
        resolve_settings(&cfg, None, None).unwrap(),
        ("configured".into(), 8199)
    );
    assert_eq!(
        resolve_settings(&cfg, Some("explicit"), Some(8223)).unwrap(),
        ("explicit".into(), 8223)
    );

    raw["service"]["bind"] = json!("192.0.2.10");
    let cfg: PlatformConfig = serde_json::from_value(raw).unwrap();
    assert!(resolve_settings(&cfg, None, None)
        .unwrap_err()
        .to_string()
        .contains("service.bind is gone"));
    assert_eq!(
        stable_app(Path::new("/data/multiplet/releases/abc")),
        Path::new("/data/multiplet/app")
    );
    assert_eq!(
        stable_app(Path::new("/srv/node/app")),
        Path::new("/srv/node/app")
    );
}

#[test]
fn bootstrap_starts_host_before_init() -> Result<()> {
    use std::ffi::OsString;
    use std::os::unix::net::UnixListener;
    let tmp = tempfile::tempdir()?;
    let host = tmp.path().join("host dir");
    let control = tmp.path().join("control dir");
    let app = tmp.path().join("app path");
    let platform = tmp.path().join("platform config.json");
    fs::create_dir(&host)?;
    fs::create_dir(&control)?;
    let socket = host.join("control.sock");
    let _listener = UnixListener::bind(&socket)?;
    let ctl = Path::new("systemctl");
    let config: PlatformConfig = serde_json::from_value(json!({
        "controlRoot": control,
        "hostRoot": host,
    }))?;
    let mut calls = Vec::new();
    initialize_controller(&app, &platform, &config, "service-user", ctl, |cmd| {
        calls.push(
            std::iter::once(cmd.get_program())
                .chain(cmd.get_args())
                .map(OsString::from)
                .collect::<Vec<_>>(),
        );
        Ok(())
    })?;
    let mut expected: Vec<Vec<OsString>> = vec![vec![
        "systemctl".into(),
        "start".into(),
        "multiplet-host".into(),
    ]];
    let mut init: Vec<OsString> = ["sudo", "-n", "-u", "service-user", "--"]
        .map(Into::into)
        .to_vec();
    init.push(app.join("bin/multiplet-node").into());
    init.extend([
        "--state".into(),
        control.clone().into(),
        "init".into(),
        "--platform".into(),
        platform.clone().into(),
        "--if-needed".into(),
    ]);
    expected.push(init);
    assert_eq!(calls, expected);
    Ok(())
}

/// Leave a socket file at `path` that nobody listens on, as a host that died leaves it: a
/// stream socket bound there and closed without ever listening. A listener bound and dropped
/// here (as this did) could still be open in a child another test thread is spawning (a fork
/// copies descriptors until its exec), and a connect was then queued, not refused.
fn abandoned_socket(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let name = path.as_os_str().as_bytes();
    assert!(name.len() < addr.sun_path.len(), "socket path too long: {}", path.display());
    for (to, from) in addr.sun_path.iter_mut().zip(name) {
        *to = *from as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let bound = unsafe { libc::bind(fd, &addr as *const libc::sockaddr_un as *const libc::sockaddr, len) };
    let error = std::io::Error::last_os_error();
    unsafe { libc::close(fd) };
    if bound < 0 { Err(error) } else { Ok(()) }
}

#[test]
fn socket_readiness_rejects_an_ordinary_file_and_an_abandoned_socket() -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let tmp = tempfile::tempdir()?;
    let socket = tmp.path().join("control.sock");
    fs::write(&socket, "")?;
    assert!(wait_socket(&socket, Duration::ZERO)
        .unwrap_err()
        .to_string()
        .contains("not a host socket"));
    fs::remove_file(&socket)?;
    abandoned_socket(&socket)?;
    assert!(fs::metadata(&socket)?.file_type().is_socket());
    let refused = wait_socket(&socket, Duration::ZERO).unwrap_err().to_string();
    assert!(refused.contains("did not become ready"), "{refused}");
    fs::remove_file(&socket)?;
    assert!(wait_socket(&socket, Duration::ZERO).is_err());
    Ok(())
}
