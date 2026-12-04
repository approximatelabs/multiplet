use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, Stdio},
};

#[test]
fn connect_proxy_tls_failure_and_ignored_sigint() {
    for mode in ["connect", "tls", "ignored"] {
        let root = tempfile::tempdir().unwrap();
        let token = root.path().join("token");
        fs::write(&token, "admin").unwrap();
        let srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = srv.local_addr().unwrap().to_string();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_multiplet"));
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().to_lowercase().ends_with("_proxy") {
                cmd.env_remove(k);
            }
        }
        let endpoint = match mode {
            "connect" => {
                cmd.env("https_proxy", format!("http://{addr}"));
                "https://endpoint.invalid".to_owned()
            }
            "ignored" => format!("http://{addr}"),
            _ => format!("https://{addr}"),
        };
        cmd.args(["list", "--endpoint", &endpoint, "--token-file"])
            .arg(token)
            .env("MULTIPLET_CONFIG_DIR", root.path());
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                Ok(())
            });
        }
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut fd = libc::pollfd {
            fd: srv.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1);
        let mut io = BufReader::new(srv.accept().unwrap().0);
        if mode == "tls" {
            let mut h = [0; 5];
            io.read_exact(&mut h).unwrap();
            io.read_exact(&mut vec![0; u16::from_be_bytes([h[3], h[4]]) as usize])
                .unwrap();
            io.get_mut()
                .write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n")
                .unwrap();
        } else {
            let mut seen = String::new();
            loop {
                let mut line = String::new();
                if io.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                seen += &line;
            }
            if mode == "connect" {
                assert!(seen.starts_with("CONNECT endpoint.invalid:443 "), "{seen}");
                io.get_mut()
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
            } else {
                assert!(seen.starts_with("GET /cp/v1/fleets?order=desc&limit=100 "), "{seen}");
                assert!(seen.contains("Authorization: Bearer admin\r\n"), "{seen}");
                unsafe {
                    libc::kill(child.id() as i32, libc::SIGINT);
                }
                io.get_mut()
                    .write_all(b"HTTP/1.0 200 OK\r\n\r\n{}")
                    .unwrap();
            }
        }
        drop(io);
        let done = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&done.stderr);
        match mode {
            "connect" => {
                assert_eq!(done.status.code(), Some(1));
                assert!(stderr.contains("cannot reach") && stderr.contains("tunnel"), "{stderr}");
            }
            "tls" => {
                assert_eq!(done.status.code(), Some(1));
                assert!(stderr.contains("cannot reach"), "{stderr}");
            }
            _ => {
                assert_eq!(done.status.code(), Some(0));
                assert_eq!(done.stdout, b"{}\n");
                assert!(done.stderr.is_empty());
            }
        }
    }
}
