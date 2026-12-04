use hostbase::filetree::Listing;
use nodecore::{
    guest_files::{self as g, *},
    Result,
};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    fs::{self, File},
    path::Path,
};
fn parts(s: &str) -> Vec<String> {
    if s.is_empty() {
        return vec![];
    }
    s.split('/').map(String::from).collect()
}
fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}
fn ask(workspace: &str, action: Action) -> Request {
    Request { workspace: workspace.into(), action }
}
fn paths(list: &[&str]) -> Vec<Vec<String>> {
    list.iter().map(|s| parts(s)).collect()
}
/// Guest reads served in this process from a control root, as the host service serves them.
struct InProcess(std::path::PathBuf);
impl GuestCall for InProcess {
    fn call(&self, req: &Request) -> Result<Reply> {
        g::serve(req, &self.0, false)
    }
}
#[test]
fn test_guest_serve_rejects_escape_and_non_export_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("projects/w/fleet")).unwrap();
    fs::create_dir_all(root.join("projects/w/volumes/v")).unwrap();
    fs::write(root.join("projects/w/fleet/s"), "fleet output").unwrap();
    fs::create_dir_all(root.join("projects/w/keys")).unwrap();
    fs::write(root.join("projects/w/keys/id"), "PRIVATE KEY").unwrap();
    // A request names its workspace.
    assert!(serde_json::from_str::<Request>(r#"{"action":"stat","paths":[["fleet","s"]]}"#).is_err());
    let stat = Action::Stat { paths: paths(&["fleet/s"]) };
    assert!(g::serve(&ask("missing", stat), root, false).is_err());

    let open = Action::Open { paths: vec![parts("fleet/s"), parts("keys"), parts(".."), parts("volumes/.v"), parts("volumes/x.adopting")] };
    let (resp, fds) = g::serve(&ask("w", open), root, false).unwrap();
    assert_eq!(fds.len(), 1);
    let Answer::Paths { paths } = resp else { panic!("{resp:?}") };
    assert_eq!(paths[0], PathItem::Opened { fd: 0 });
    for bad in &paths[1..] {
        assert!(matches!(bad, PathItem::Failed(_)));
    }
}

use std::{
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::FileExt,
            net::{UnixListener, UnixStream},
        },
    },
};
fn request(stream: &mut UnixStream) -> Value {
    let mut len = [0; 4];
    stream.read_exact(&mut len).unwrap();
    let mut body = vec![0; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}
fn answer(stream: &mut UnixStream, body: &str, fds: &[&File]) {
    let frame = [&(body.len() as u32).to_be_bytes()[..], body.as_bytes()].concat();
    if fds.is_empty() {
        stream.write_all(&frame).unwrap();
        return;
    }
    let nbytes = std::mem::size_of_val(fds) / size_of::<&File>() * size_of::<i32>();
    let mut control = vec![
        0usize;
        unsafe { libc::CMSG_SPACE(nbytes as u32) as usize }
            .div_ceil(size_of::<usize>())
    ];
    let mut iov = libc::iovec {
        iov_base: frame.as_ptr().cast_mut().cast(),
        iov_len: frame.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len() * size_of::<usize>();
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(nbytes as _) as _;
        for (i, f) in fds.iter().enumerate() {
            libc::CMSG_DATA(c)
                .cast::<i32>()
                .add(i)
                .write_unaligned(f.as_raw_fd());
        }
        assert_eq!(
            libc::sendmsg(stream.as_raw_fd(), &msg, 0),
            frame.len() as isize
        );
    }
}
fn bytes(fd: &Opened) -> Vec<u8> {
    let file = File::from(fd.try_clone().unwrap());
    let mut data = vec![0; file.metadata().unwrap().len() as usize];
    file.read_exact_at(&mut data, 0).unwrap();
    data
}
fn fixture(data: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(data).unwrap();
    file
}
fn socket_case(server: impl FnOnce(UnixListener) + Send, check: impl FnOnce(&Files)) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("control.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::scope(|scope| {
        let server = scope.spawn(|| server(listener));
        let client = Client { socket_path: path };
        let files = Files::new(&client, Path::new("projects/w"));
        check(&files);
        server.join().unwrap();
    });
}
#[test]
fn test_descriptors_and_answers_cross_the_socket() {
    socket_case(
        |listener| {
            let (mut s, _) = listener.accept().unwrap();
            assert_eq!(request(&mut s)["action"], json!("open"));
            answer(
                &mut s,
                r#"{"paths":[{"fd":0},{"errno":1,"error":"Operation not permitted"},{"errno":22,"kind":"symlink"},{"fd":1}]}"#,
                &[&fixture(b"alpha"), &fixture(b"{}")],
            );
            assert_eq!(request(&mut s)["action"], json!("list"));
            answer(
                &mut s,
                r#"{"dirs":[{"entries":[["b.txt",33152,5,0],["deep",16877,0,0]],"mtime_ns":7,"more":false}]}"#,
                &[],
            );
            assert_eq!(request(&mut s)["action"], json!("stat"));
            answer(
                &mut s,
                r#"{"paths":[{"mode":33152,"size":5,"mtime_ns":7}]}"#,
                &[],
            );
        },
        |files| {
            let paths = paths(&["volumes/shared/a.txt", "keys/id", "volumes/shared/to-outside", "fleet/agents.json"]);
            let opened = files.open(&paths).unwrap();
            assert_eq!(bytes(opened[0].as_ref().unwrap()), b"alpha");
            assert_eq!(opened[1].as_ref().unwrap_err().errno, Some(libc::EPERM));
            assert_eq!(
                opened[2].as_ref().unwrap_err().not_regular_kind(),
                Some("symlink")
            );
            assert_eq!(bytes(opened[3].as_ref().unwrap()), b"{}");
            let listed = files.listing(&[(parts("volumes/shared/sub"), None)], None, None).unwrap();
            let names: Vec<_> = listed[0].as_ref().unwrap().as_ref().unwrap().entries.as_ref().unwrap().iter().map(|e| e.name.clone()).collect();
            assert_eq!(names, ["b.txt", "deep"]);
            assert_eq!(files.stat(&paths[0]).unwrap().size, 5);
        },
    );
}
#[test]
fn test_a_large_file_streams_from_its_descriptor() {
    let contents = (0..3 << 20).map(|n| (n * 37) as u8).collect::<Vec<_>>();
    socket_case(
        |listener| {
            let (mut s, _) = listener.accept().unwrap();
            request(&mut s);
            answer(&mut s, r#"{"paths":[{"fd":0}]}"#, &[&fixture(&contents)]);
        },
        |files| {
            let fd = files.open_file(&parts("volumes/shared/big.bin")).unwrap();
            assert_eq!(bytes(&fd), contents);
        },
    );
}
#[test]
fn test_a_connection_the_host_closed_is_made_again() {
    socket_case(
        |listener| {
            {
                let (mut s, _) = listener.accept().unwrap();
                request(&mut s);
                answer(
                    &mut s,
                    r#"{"paths":[{"mode":16877,"size":0,"mtime_ns":0}]}"#,
                    &[],
                );
                s.shutdown(std::net::Shutdown::Both).unwrap();
            }
            let (mut other, _) = listener.accept().unwrap();
            request(&mut other);
            answer(&mut other, r#"{"paths":[{"fd":0}]}"#, &[&fixture(b"alpha")]);
        },
        |files| {
            files.stat(&parts("volumes/shared")).unwrap();
            assert_eq!(bytes(&files.open_file(&parts("volumes/shared/a.txt")).unwrap()), b"alpha");
        },
    );
}

fn in_process(check: impl FnOnce(&Files, &Path)) {
    // The node's layout: <state>/control/projects/<fleet>, with the files a refused path names.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("control");
    let work = root.join("projects/w");
    for dir in ["volumes/shared/sub", "keys", "agents"] {
        fs::create_dir_all(work.join(dir)).unwrap();
    }
    fs::create_dir_all(root.join("projects/other/shared")).unwrap();
    fs::write(work.join("keys/id"), "PRIVATE KEY").unwrap();
    fs::write(work.join("agents/journal.jsonl"), "{}\n").unwrap();
    fs::write(work.join("volumes/shared/h.txt"), "shared").unwrap();
    fs::create_dir_all(work.join("volumes/.hidden")).unwrap();
    fs::write(work.join("volumes/.hidden/h.txt"), "hidden").unwrap();
    let client = InProcess(root);
    check(&Files::new(&client, &work), &work);
}
#[test]
fn test_dot_dot_and_absolute_components_are_refused() {
    in_process(|files, work| {
        for list in [
            &["volumes", "shared", "..", "keys", "id"][..],
            &["volumes", "shared", "sub", "..", "..", "keys", "id"],
            &["volumes", "shared", "/etc/passwd"],
            &["/", "etc", "passwd"],
            &["volumes", "shared", ""],
            &["volumes", "shared", "."],
            &["volumes", "shared", "a\0b"],
        ] {
            let error = files.open_file(&names(list)).unwrap_err();
            assert_eq!(error.errno, Some(libc::EINVAL));
        }
        assert!(files.stat(&names(&["volumes", "shared", "..", "keys"])).unwrap_err().is_os());
        let dirs = [
            (names(&["volumes", "shared", ".."]), None),
            (names(&["..", "other", "shared"]), None),
        ];
        for item in files.listing(&dirs, None, None).unwrap() {
            let e = item.unwrap_err();
            assert!(e.is_os());
            assert_eq!(e.errno, Some(libc::EINVAL));
        }
        // Each refused path names a file that exists: none was read.
        assert!(work.join("keys/id").is_file() && work.join("volumes/shared/sub").is_dir());
    });
}
#[test]
fn test_paths_outside_the_exports_are_refused() {
    in_process(|files, _| {
        for list in [
            &["keys", "id"][..],
            &["agents", "journal.jsonl"],
            &["volumes"],
            &["volumes", ".hidden", "h.txt"],
            &["shared.adopting"],
            &["volumes", "x.adopting", "f"],
            &[],
        ] {
            assert_eq!(files.open_file(&names(list)).unwrap_err().errno, Some(libc::EPERM));
        }
        for path in [vec![], parts("keys")] {
            let listed = files.listing(&[(path, None)], None, None).unwrap();
            assert_eq!(listed[0].as_ref().unwrap_err().errno, Some(libc::EPERM));
        }
    });
}
#[test]
fn test_a_request_the_host_refuses_and_a_host_that_is_gone() {
    socket_case(
        |listener| {
            let (mut s, _) = listener.accept().unwrap();
            assert_eq!(request(&mut s)["workspace"], json!("missing"));
            answer(&mut s, r#"{"error":"guest names a workspace of this node"}"#, &[]);
        },
        |files| {
            let missing = Files::new(files.client, Path::new("projects/missing"));
            let e = missing.stat(&parts("volumes/shared")).unwrap_err();
            assert!(e.is_control());
            assert!(e.to_string().contains("workspace of this node"));
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let client = Client { socket_path: dir.path().join("gone.sock") };
    let files = Files::new(&client, Path::new("projects/w"));
    let shared = parts("volumes/shared");
    for e in [
        files.stat(&shared).unwrap_err(),
        files.listing(&[(shared.clone(), None)], None, None).unwrap_err(),
        files.open(&[parts("volumes/shared/a.txt")]).unwrap_err(),
    ] {
        assert_eq!(e.kind, kernel::Kind::Unavailable);
        assert_eq!(e.errno, Some(libc::EIO));
        assert!(e.to_string().contains("did not answer"));
    }
}
#[test]
fn test_no_descriptor_is_left_open_and_the_connection_is_kept() {
    const CHILD: &str = "NODECORE_FD_COUNT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_no_descriptor_is_left_open_and_the_connection_is_kept",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let finished = hostbase::sync::Event::new();
    let closed = hostbase::sync::Event::new();
    let count = || {
        let mut fds = fs::read_dir("/proc/self/fd")
            .unwrap()
            .map(|p| p.unwrap().file_name())
            .collect::<Vec<_>>();
        fds.sort();
        fds
    };
    socket_case(
        |listener| {
            let data = fixture(b"alpha");
            let (mut s, _) = listener.accept().unwrap();
            request(&mut s);
            answer(
                &mut s,
                r#"{"paths":[{"mode":16877,"size":0,"mtime_ns":0}]}"#,
                &[],
            );
            for _ in 0..20 {
                request(&mut s);
                answer(
                    &mut s,
                    r#"{"paths":[{"fd":0},{"errno":2},{"errno":22,"kind":"other"}]}"#,
                    &[&data],
                );
            }
            finished.set();
            assert!(closed.wait(Some(10.)));
        },
        |files| {
            files.stat(&parts("volumes/shared")).unwrap();
            let before = count();
            for _ in 0..20 {
                drop(files.open(&paths(&["volumes/shared/a.txt", "volumes/shared/missing", "volumes/shared/pipe"])).unwrap());
            }
            assert!(finished.wait(Some(10.)));
            let after = count();
            closed.set();
            assert_eq!(after, before);
        },
    );
}

// Test implementation of the shared archive reader. Pin each directory and leaf
// before reading it, so the fixtures can exercise nodecore's actual request and
// descriptor paths, including FIFOs and links, with ordinary user permissions.

// Test implementation of the shared archive reader. Pin each directory and leaf
// before reading it, so the fixtures can exercise nodecore's actual request and
// descriptor paths, including FIFOs and links, with ordinary user permissions.
fn with_tree(f: impl FnOnce(&Files, &Path, &Path)) {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("control");
    let work = root.join("projects/w");
    for dir in [
        "volumes/shared/sub/deep",
        "fleet",
        "volumes/data",
        "volumes/.hidden",
        "keys",
        "agents",
    ] {
        fs::create_dir_all(work.join(dir)).unwrap();
    }
    for (path, data) in [
        ("volumes/shared/a.txt", "alpha"),
        ("volumes/shared/sub/b.txt", "bravo"),
        ("volumes/shared/sub/deep/c.txt", "charlie"),
        ("fleet/agents.json", "{}"),
        ("volumes/data/v.txt", "volume"),
        ("volumes/.hidden/h.txt", "hidden"),
        ("keys/id", "PRIVATE KEY"),
        ("agents/journal.jsonl", "{}\n"),
    ] {
        fs::write(work.join(path), data).unwrap();
    }
    let other = root.join("projects/other/volumes/shared");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("theirs.txt"), "other fleet").unwrap();
    let outside = tmp.path().join("outside.txt");
    fs::write(&outside, "host secret").unwrap();
    symlink(outside, work.join("volumes/shared/to-outside")).unwrap();
    symlink(&other, work.join("volumes/shared/to-other")).unwrap();
    symlink(work.join("keys"), work.join("volumes/shared/to-keys")).unwrap();
    symlink(other, work.join("volumes/linked")).unwrap();
    let pipe =
        std::ffi::CString::new(work.join("volumes/shared/pipe").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    let client = InProcess(root.clone());
    f(&Files::new(&client, &work), &root, &work);
}

#[test]
fn test_files_in_every_export_root_are_opened() {
    with_tree(|f, _, _| {
        for (path, data) in [
            ("volumes/shared/a.txt", "alpha"),
            ("volumes/shared/sub/deep/c.txt", "charlie"),
            ("fleet/agents.json", "{}"),
            ("volumes/data/v.txt", "volume"),
        ] {
            assert_eq!(bytes(&f.open_file(&parts(path)).unwrap()), data.as_bytes());
        }
    });
}
#[test]
fn test_another_fleet_is_reached_only_by_naming_it() {
    with_tree(|f, root, _| {
        for name in ["../w", "", ".", "..", "other/../w", "w/shared", "missing"] {
            let req = ask(name, Action::Stat { paths: vec![parts("volumes/shared")] });
            assert_eq!(g::serve(&req, root, false).unwrap_err().class, "ControlError");
        }
        // A workspace is named by text.
        for name in ["7", "null"] {
            let text = format!(r#"{{"action":"stat","workspace":{name},"paths":[["volumes","shared"]]}}"#);
            assert!(serde_json::from_str::<Request>(&text).is_err());
        }
        let other = Files::new(f.client, &root.join("projects/other"));
        assert_eq!(bytes(&other.open_file(&parts("volumes/shared/theirs.txt")).unwrap()), b"other fleet");
        std::os::unix::fs::symlink(root.parent().unwrap(), root.join("projects/link")).unwrap();
        let linked = Files::new(f.client, &root.join("projects/link"));
        assert!(linked.stat(&parts("volumes/shared")).unwrap_err().is_control());
    });
}
#[test]
fn test_many_files_open_in_batches() {
    with_tree(|f, root, work| {
        let n = MAX_OPEN * 2 + 3;
        let mut paths = Vec::new();
        for i in 0..n {
            let path = format!("volumes/shared/sub/f{i}");
            fs::write(work.join(&path), i.to_string()).unwrap();
            paths.push(parts(&path));
        }
        paths.push(parts("keys/id"));
        let mut opened = f.open(&paths).unwrap();
        assert_eq!(opened.pop().unwrap().unwrap_err().errno, Some(libc::EPERM));
        assert_eq!(opened.len(), n);
        for (i, fd) in opened.into_iter().enumerate() {
            assert_eq!(bytes(&fd.unwrap()), i.to_string().as_bytes());
        }
        let req = ask("w", Action::Open { paths });
        assert_eq!(g::serve(&req, root, false).unwrap_err().class, "ControlError");
    });
}
#[test]
fn test_stat_answers_a_links_text() {
    with_tree(|f, root, _| {
        let info = f.stat(&parts("volumes/shared/to-outside")).unwrap();
        assert_eq!(info.target.as_deref(), Some(root.parent().unwrap().join("outside.txt").to_str().unwrap()));
        assert_eq!(f.stat(&parts("volumes/shared/missing")).unwrap_err().errno, Some(libc::ENOENT));
    });
}
#[test]
fn test_a_fifo_is_refused_without_being_opened() {
    // Run in a child whose deadline can be enforced even if a broken open blocks.
    if std::env::var_os("NODECORE_FIFO_CASE").is_none() {
        use std::{process::Command, sync::mpsc, time::Duration};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "test_a_fifo_is_refused_without_being_opened"])
            .env("NODECORE_FIFO_CASE", "1")
            .spawn()
            .unwrap();
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        let wait = std::thread::spawn(move || tx.send(child.wait().unwrap()).ok());
        let result = rx.recv_timeout(Duration::from_secs(10));
        if result.is_err() {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
        wait.join().unwrap();
        assert!(result.expect("opening a FIFO blocked").success());
        return;
    }
    with_tree(|f, _, _| {
        let err = f.open_file(&parts("volumes/shared/pipe")).unwrap_err();
        assert_eq!(err.not_regular_kind(), Some("other"));
        let err = f.open_file(&parts("volumes/shared/sub")).unwrap_err();
        assert_eq!(err.errno, Some(libc::EINVAL));
        assert_eq!(err.not_regular_kind(), Some("dir"));
    });
}
#[test]
fn test_a_symlink_at_any_component_is_never_followed() {
    with_tree(|f, _, work| {
        let err = f
            .open_file(&parts("volumes/shared/to-outside"))
            .unwrap_err();
        assert_eq!(err.errno, Some(libc::EINVAL));
        assert_eq!(err.not_regular_kind(), Some("symlink"));
        let middle = |s| {
            assert!(matches!(
                f.open_file(&parts(s)).unwrap_err().errno,
                Some(libc::ELOOP | libc::ENOTDIR)
            ))
        };
        for p in [
            "volumes/shared/to-other/theirs.txt",
            "volumes/shared/to-keys/id",
            "volumes/linked/theirs.txt",
        ] {
            middle(p)
        }
        let listed = f
            .listing(&[(parts("volumes/shared/to-other"), None)], None, None)
            .unwrap();
        assert!(listed[0].as_ref().unwrap_err().is_os());
        fs::rename(
            work.join("volumes/shared"),
            work.join("volumes/shared.real"),
        )
        .unwrap();
        std::os::unix::fs::symlink(work.join("keys"), work.join("volumes/shared")).unwrap();
        middle("volumes/shared/id");
        assert_eq!(f.stat(&parts("volumes/shared")).unwrap().mode & libc::S_IFMT, libc::S_IFLNK);
    });
}
#[test]
fn test_the_host_refuses_an_export_root_that_is_not_its_own_filesystem() {
    with_tree(|f, root, work| {
        fs::write(
            work.join("volumes/data/export.img"),
            b"raw filesystem image",
        )
        .unwrap();
        let check = |action: &str, key: &str, args: &str, expected: &[i32]| {
            let args: Value = serde_json::from_str(args).unwrap();
            let req: Request = serde_json::from_value(json!({"workspace": "w", "action": action, key: args})).unwrap();
            let (answer, fds) = g::serve(&req, root, true).unwrap();
            assert!(fds.is_empty());
            let codes: Vec<i32> = match answer {
                Answer::Dirs { dirs } => dirs.into_iter().map(|d| match d { DirItem::Failed(f) => f.errno, d => panic!("{d:?}") }).collect(),
                Answer::Paths { paths } => paths.into_iter().map(|p| match p { PathItem::Failed(f) => f.errno, p => panic!("{p:?}") }).collect(),
                a => panic!("{a:?}"),
            };
            assert_eq!(codes, expected);
        };
        check(
            "open",
            "paths",
            r#"[["volumes","data","export.img"],["volumes","shared","a.txt"]]"#,
            &[libc::EIO, libc::EIO],
        );
        check("stat", "paths", r#"[["volumes","shared"]]"#, &[libc::EIO]);
        check(
            "list",
            "dirs",
            r#"[[["volumes","data"],null],[["fleet"],null],[["keys"],null]]"#,
            &[libc::EIO, libc::EIO, libc::EPERM],
        );
        check(
            "list",
            "dirs",
            r#"[[["volumes","missing"],null]]"#,
            &[libc::ENOENT],
        );
        assert_eq!(
            bytes(&f.open_file(&parts("volumes/data/export.img")).unwrap()),
            b"raw filesystem image"
        );
    });
}

fn names_of(listed: &Option<Listing>) -> Vec<String> {
    listed.as_ref().unwrap().entries.as_ref().unwrap().iter().map(|e| e.name.clone()).collect()
}
#[test]
fn test_a_run_folder_reads_its_exports_through_the_host_and_the_rest_directly() {
    struct Requests<'a>(&'a dyn GuestCall, RefCell<Vec<Request>>);
    impl GuestCall for Requests<'_> {
        fn call(&self, req: &Request) -> Result<Reply> {
            self.1.borrow_mut().push(req.clone());
            self.0.call(req)
        }
    }
    with_tree(|files, _, work| {
        let calls = Requests(files.client, Default::default());
        let guest = Files::new(&calls, work);
        let direct = hostbase::filetree::LocalTree { root: work.to_path_buf() };
        let run = RunFiles::new(&guest, &direct);
        assert_eq!(bytes(&run.open_file(&parts("agents/journal.jsonl")).unwrap()), b"{}\n");
        assert!(calls.1.borrow().is_empty());
        let listed = run
            .listing(
                &[(vec![], None), (parts("volumes/shared"), None), (parts("volumes"), None), (parts("volumes/data"), None)],
                None,
                None,
            )
            .unwrap();
        assert!(names_of(listed[0].as_ref().unwrap()).contains(&"keys".into()));
        assert_eq!(names_of(listed[2].as_ref().unwrap()), [".hidden", "data", "linked", "shared"]);
        let dirs: Vec<_> = calls
            .1
            .borrow()
            .iter()
            .map(|r| match &r.action {
                Action::List { dirs, .. } => dirs.clone(),
                a => panic!("{a:?}"),
            })
            .collect();
        assert_eq!(dirs, [vec![(parts("volumes/shared"), None), (parts("volumes/data"), None)]]);
        let opened = run.open(&[parts("volumes/shared/a.txt")]).unwrap();
        assert_eq!(bytes(opened[0].as_ref().unwrap().as_ref().unwrap()), b"alpha");
        let mode = run.stat(&parts("volumes/shared")).unwrap().mode;
        assert_eq!(mode & libc::S_IFMT, libc::S_IFDIR);
        assert_eq!(calls.1.borrow().len(), 3);
    });
}

#[test]
fn test_no_reader_in_the_console_opens_guest_files_itself() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for path in [
        "node/src/handlers/mod.rs",
        "node/src/handlers/builds.rs",
        "node/src/handlers/files.rs",
        "node/src/handlers/fleets.rs",
        "node/src/handlers/metrics_ops.rs",
        "node/src/handlers/node_ops.rs",
        "node/src/handlers/storage.rs",
        "nodecore/src/transfers.rs",
        "nodecore/src/viewing.rs",
        "controller/src/controller/mod.rs",
        "controller/src/controller/operations.rs",
        "controller/src/controller/revisions.rs",
        "controller/src/controller/upkeep.rs",
    ] {
        let source = fs::read_to_string(crates.join(path)).unwrap();
        for forbidden in [
            "dir_fd",
            "beneath",
            "pack_directory(",
            "openat(",
            "openat2(",
        ] {
            assert!(!source.contains(forbidden), "{path} contains {forbidden}");
        }
    }
    assert!(!crates.join("nodecore/src/beneath.rs").exists());
}

#[test]
fn test_received_fds_have_fd_cloexec_set() {
    let (mut server, client) = UnixStream::pair().unwrap();
    let f = fixture(b"hello");
    answer(&mut server, r#"{"ok":true}"#, &[&f]);
    let (_, fds) = g::_read_answer(&client).unwrap();
    assert_eq!(fds.len(), 1);
    let flags = unsafe { libc::fcntl(fds[0].as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0, "fcntl F_GETFD failed");
    assert_ne!(flags & libc::FD_CLOEXEC, 0, "received fd must have FD_CLOEXEC set");
}
