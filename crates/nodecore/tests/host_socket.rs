use hostbase::doc::{DocMapExt as _, DocExt as _};
use nodecore::{
    deletion_fence,
    guest_files::{self, Action, Answer, PathItem},
    host_socket::{bind_socket, serve_connection},
    doc, Value,
};
use hostbase::filetree::Stat;
use std::{
    fs::{self, File},
    io::{Read, Write},
    net::Shutdown,
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::Path,
    process::Command,
};

fn object<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Object(doc::JsonMap::from_pairs(pairs.into_iter().collect()))
}

#[test]
fn host_socket_is_private_and_owned_at_bind() {
    const TEST: &str = "host_socket_is_private_and_owned_at_bind";
    const CHILD: &str = "MULTIPLET_HOST_SOCKET_UMASK_TEST";
    if std::env::var_os(CHILD).is_none() {
        // `umask` also affects filesystem setup in the other tests. Run the
        // startup test in its own process, as the host listener does.
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("host.sock");
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let server = bind_socket(&path, uid, gid).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!((metadata.uid(), metadata.gid()), (uid, gid));
    let _client = UnixStream::connect(&path).unwrap();
    server.accept().unwrap();
}

fn send(socket: &mut UnixStream, request: &Value) {
    let body = doc::try_dumps(request).unwrap();
    socket
        .write_all(&(body.len() as u32).to_be_bytes())
        .unwrap();
    socket.write_all(body.as_bytes()).unwrap();
}

#[test]
fn guest_connections_return_descriptors_and_accept_another_request() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("proof.txt");
    fs::write(&file, b"guest file").unwrap();
    let (mut client, server) = UnixStream::pair().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            serve_connection(
                server,
                tmp.path(),
                |request| {
                    if matches!(request.action, Action::Open { .. }) {
                        Ok((
                            Answer::Paths { paths: vec![PathItem::Opened { fd: 0 }] },
                            vec![File::open(&file).unwrap().into()],
                        ))
                    } else {
                        let stat = Stat { mode: 0o100644, size: 10, mtime_ns: 0, target: None };
                        Ok((Answer::Paths { paths: vec![PathItem::Stat(stat)] }, vec![]))
                    }
                },
                |_| panic!("guest operation sent to the driver"),
            )
            .unwrap()
        });
        send(
            &mut client,
            &object([("operation", "guest".into()), ("workspace", "w".into()), ("action", "open".into()), ("paths", doc::loads(r#"[["fleet", "a"]]"#).unwrap())]),
        );
        let (answer, mut descriptors) = guest_files::_read_answer(&client).unwrap();
        assert_eq!(answer, serde_json::json!({"paths": [{"fd": 0}]}));
        assert_eq!(descriptors.len(), 1);
        let mut contents = String::new();
        File::from(descriptors.pop().unwrap())
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "guest file");

        send(
            &mut client,
            &object([("operation", "guest".into()), ("workspace", "w".into()), ("action", "stat".into()), ("paths", doc::loads(r#"[["fleet", "a"]]"#).unwrap())]),
        );
        let (answer, descriptors) = guest_files::_read_answer(&client).unwrap();
        assert_eq!(answer["paths"][0]["size"], serde_json::json!(10));
        assert!(descriptors.is_empty());
        client.shutdown(Shutdown::Write).unwrap();
        worker.join().unwrap();
    });
}

fn call(root: &Path, operation: &str, action: &str, dispatched: bool) -> Value {
    let (mut client, server) = UnixStream::pair().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            serve_connection(
                server,
                root,
                |_| panic!("unexpected guest operation"),
                |_| {
                    assert!(
                        dispatched,
                        "request reached driver after its deletion fence closed"
                    );
                    Ok(object([("status", "accepted".into())]))
                },
            )
            .unwrap()
        });
        send(
            &mut client,
            &object([
                ("operation", operation.into()),
                ("action", action.into()),
                ("workspace", serde_json::json!(root.join("projects/fleet").as_path())),
            ]),
        );
        let (body, descriptors) = guest_files::_read_answer(&client).unwrap();
        worker.join().unwrap();
        assert!(descriptors.is_empty());
        assert_eq!(
            client.read(&mut [0; 1]).unwrap(),
            0,
            "driver connection must close after its reply"
        );
        body
    })
}

#[test]
fn deletion_fence_rejects_late_driver_work_but_allows_verification() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("projects/fleet");
    fs::create_dir_all(&work).unwrap();
    assert_eq!(
        call(tmp.path(), "start", "", true).item("status").unwrap(),
        &serde_json::Value::from("accepted")
    );
    deletion_fence::close(&work).unwrap();
    let refused = call(tmp.path(), "start", "", false);
    assert_eq!(
        refused.item("error").unwrap(),
        &serde_json::Value::from("fleet deletion fenced this writer")
    );
    let cleanup = call(tmp.path(), "storage", "verify-forget", true);
    assert_eq!(cleanup.item("status").unwrap(), &serde_json::Value::from("accepted"));
}

#[test]
fn host_socket_refuses_the_frame_limit_before_reading_a_body() {
    let (mut client, server) = UnixStream::pair().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            serve_connection(
                server,
                Path::new("/unused"),
                |_| panic!("oversized guest request"),
                |_| panic!("oversized driver request"),
            )
            .unwrap()
        });
        client
            .write_all(&(guest_files::LIMIT as u32).to_be_bytes())
            .unwrap();
        let (answer, descriptors) = guest_files::_read_answer(&client).unwrap();
        assert_eq!(
            answer.item("error").unwrap(),
            &serde_json::Value::from("invalid message size")
        );
        assert!(descriptors.is_empty());
        worker.join().unwrap();
    });
}

/// The guest protocol's bytes, both directions: the frames the client writes and the
/// answers the host writes keep the wire JSON formatting (separators and key order),
/// and those answers read back as the typed values.
mod guest_wire {
    use super::*;
    use hostbase::filetree::{Entry, Listing};
    use nodecore::guest_files::{Answer, Client, DirItem, Failure, FileTree, Files};
    use std::os::unix::{fs::{symlink, PermissionsExt as _}, net::UnixListener};

    /// A path's modification time, in nanoseconds since the epoch, not following a link.
    fn set_mtime(path: &Path, ns: i64) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let t = libc::timespec { tv_sec: ns.div_euclid(1_000_000_000), tv_nsec: ns.rem_euclid(1_000_000_000) };
        assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) }, 0);
    }
    /// A node's control root with workspace `w` (`<root>/projects/w`) whose files carry the
    /// modes, sizes and times the answers below name.
    fn host_tree(root: &Path) {
        let work = root.join("projects/w");
        for dir in ["volumes/shared", "volumes/.hidden", "fleet/d", "fleet/dir", "fleet/same", "fleet/uni", "keys"] {
            fs::create_dir_all(work.join(dir)).unwrap();
        }
        for (path, data) in [("volumes/shared/a.txt", "alpha"), ("volumes/shared/zz", ""), ("fleet/a", "fleet output"),
                             ("fleet/uni/\u{e9}\u{1F600}\u{7f}\"\\\n", ""), ("keys/id", "PRIVATE KEY")] {
            fs::write(work.join(path), data).unwrap();
            fs::set_permissions(work.join(path), fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::set_permissions(work.join("fleet/d"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("../out", work.join("volumes/shared/link")).unwrap();
        symlink("../out", work.join("fleet/link")).unwrap();
        for (path, ns) in [("volumes/shared/a.txt", 7), ("volumes/shared/link", 9), ("fleet/d", 11), ("fleet/uni/\u{e9}\u{1F600}\u{7f}\"\\\n", -1),
                           ("fleet/uni", 6), ("fleet/same", 5), ("volumes/shared", 1700000000123456789)] {
            set_mtime(&work.join(path), ns);
        }
    }

    fn listing() -> Listing {
        let entry = Entry { name: "a.txt".into(), mode: Some(0o100644), size: Some(5), mtime_ns: Some(7) };
        let gone = Entry { name: "gone".into(), mode: None, size: None, mtime_ns: None };
        Listing { mtime_ns: 1700000000123456789, more: true, entries: Some(vec![entry, gone]) }
    }
    fn stat() -> Stat {
        Stat { mode: 0o40755, size: 4096, mtime_ns: 11, target: None }
    }
    fn parts(s: &str) -> Vec<String> {
        s.split('/').map(String::from).collect()
    }

    const LIST_REQUEST: &str = r#"{"operation": "guest", "workspace": "w", "action": "list", "after": null, "limit": null, "dirs": [[["volumes", "shared"], null], [["fleet"], 42], [["keys"], null], [["fleet", "gone"], null]]}"#;
    const LIST_ANSWER: &str = r#"{"dirs": [{"mtime_ns": 1700000000123456789, "more": true, "entries": [["a.txt", 33188, 5, 7], ["gone", null, null, null]]}, {"again": true}, {"errno": 1, "error": "Operation not permitted"}, {"errno": 2, "error": "No such file or directory"}]}"#;
    const PAGE_REQUEST: &str = r#"{"operation": "guest", "workspace": "w", "action": "list", "after": "a.txt", "limit": 2, "dirs": [[["fleet"], null]]}"#;
    const STAT_REQUEST: &str = r#"{"operation": "guest", "workspace": "w", "action": "stat", "paths": [["volumes", "shared", "link"]]}"#;
    const STAT_ANSWER: &str = r#"{"paths": [{"mode": 41471, "size": 6, "mtime_ns": 9, "target": "../out"}]}"#;
    const OPEN_REQUEST: &str = r#"{"operation": "guest", "workspace": "w", "action": "open", "paths": [["fleet", "a"], ["keys", "id"]]}"#;
    const OPEN_ANSWER: &str = r#"{"paths": [{"fd": 0}, {"errno": 1, "error": "Operation not permitted"}]}"#;
    const RETRY_REQUEST: &str = r#"{"operation": "guest", "workspace": "w", "action": "list", "after": null, "limit": null, "dirs": [[["fleet"], 42]]}"#;
    const ONE_LISTING: &str = r#"{"dirs": [{"mtime_ns": 1700000000123456789, "more": true, "entries": [["a.txt", 33188, 5, 7], ["gone", null, null, null]]}]}"#;
    const OPEN_LINK: &str = r#"{"operation": "guest", "workspace": "w", "action": "open", "paths": [["fleet", "link"]]}"#;
    const NOT_REGULAR: &str = r#"{"paths": [{"errno": 22, "error": "Invalid argument", "kind": "symlink"}]}"#;
    const STAT_NAMES: &str = r#"{"operation": "guest", "workspace": "w", "action": "stat", "paths": [["fleet", "\u00e9\ud83d\ude00\"\\"]]}"#;
    const DIR_STAT: &str = r#"{"paths": [{"mode": 16877, "size": 4096, "mtime_ns": 11, "target": null}]}"#;
    const LIST_KNOWN: &str = r#"{"operation": "guest", "workspace": "w", "action": "list", "after": null, "limit": null, "dirs": [[["fleet", "\u00fc"], 5]]}"#;
    const UNCHANGED: &str = r#"{"dirs": [{"mtime_ns": 5, "more": false, "entries": null}]}"#;
    const BUDGET_ANSWER: &str = r#"{"dirs": [{"mtime_ns": 1700000000123456789, "more": true, "entries": [["a.txt", 33188, 5, 7], ["link", 41471, 6, 9]]}, {"again": true}, {"errno": 1, "error": "Operation not permitted"}, {"again": true}]}"#;
    const MISSING_DIR: &str = r#"{"operation": "guest", "workspace": "w", "action": "list", "after": null, "limit": null, "dirs": [[["fleet", "gone"], null]]}"#;
    const NO_SUCH_DIR: &str = r#"{"dirs": [{"errno": 2, "error": "No such file or directory"}]}"#;

    /// The host's answers as written before the protocol was typed (each checked against
    /// that code's own frames): request, answer, descriptors passed.
    const HOST: &[(&str, &str, usize)] = &[
        (STAT_REQUEST, STAT_ANSWER, 0),
        (OPEN_REQUEST, OPEN_ANSWER, 1),
        (
            r#"{"operation": "guest", "workspace": "w", "action": "list", "after": "a", "limit": 3, "dirs": [[["fleet", "same"], 5], [["fleet", "uni"], null], [["fleet", ".."], null], [["volumes", ".hidden"], null]]}"#,
            r#"{"dirs": [{"mtime_ns": 5, "more": false, "entries": null}, {"mtime_ns": 6, "more": false, "entries": [["\u00e9\ud83d\ude00\u007f\"\\\n", 33188, 0, -1]]}, {"errno": 22, "error": "Invalid argument"}, {"errno": 1, "error": "Operation not permitted"}]}"#,
            0,
        ),
        (
            r#"{"operation": "guest", "workspace": "w", "action": "stat", "paths": [["fleet", "d"], ["keys", "id"], ["fleet", ""]]}"#,
            r#"{"paths": [{"mode": 16877, "size": 4096, "mtime_ns": 11, "target": null}, {"errno": 1, "error": "Operation not permitted"}, {"errno": 22, "error": "Invalid argument"}]}"#,
            0,
        ),
        (
            r#"{"operation": "guest", "workspace": "w", "action": "open", "paths": [["fleet", "link"], ["fleet", "a"], ["fleet", "dir"]]}"#,
            r#"{"paths": [{"errno": 22, "error": "Invalid argument", "kind": "symlink"}, {"fd": 0}, {"errno": 22, "error": "Invalid argument", "kind": "dir"}]}"#,
            1,
        ),
        (r#"{"operation": "guest", "workspace": "w", "action": "delete", "paths": [["fleet", "a"]]}"#, r#"{"error": "guest action must be list, stat or open"}"#, 0),
        (r#"{"operation": "guest", "workspace": 5}"#, r#"{"error": "guest action must be list, stat or open"}"#, 0),
        (r#"{"operation": "guest", "action": "stat", "paths": [["fleet", "a"]]}"#, r#"{"error": "guest needs the workspace's name"}"#, 0),
        (r#"{"operation": "guest", "workspace": 5, "action": "stat", "paths": [["fleet", "a"]]}"#, r#"{"error": "guest needs the workspace's name"}"#, 0),
        (r#"{"operation": "guest", "workspace": "nope", "action": "stat", "paths": [["fleet", "a"]]}"#, r#"{"error": "guest names a workspace of this node"}"#, 0),
        (r#"{"operation": "guest", "workspace": "..", "action": "stat", "paths": [["fleet", "a"]]}"#, r#"{"error": "guest names a workspace of this node"}"#, 0),
        (r#"{"operation": "guest", "workspace": "w", "action": "stat", "paths": []}"#, r#"{"error": "guest stat needs 1 to 64 paths"}"#, 0),
        (r#"{"operation": "guest", "workspace": "w", "action": "list", "after": null, "limit": 0, "dirs": []}"#, r#"{"error": "limit is a positive number"}"#, 0),
    ];

    /// The host's answer frame exactly as written on the socket, and its descriptor count.
    fn host_frame(root: &Path, guest: impl Fn(&guest_files::Request) -> nodecore::Result<guest_files::Reply> + Sync, request: &str) -> (String, usize) {
        let (mut client, server) = UnixStream::pair().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                serve_connection(server, root, &guest,
                                 |_| panic!("guest operation sent to the driver")).unwrap()
            });
            client.write_all(&(request.len() as u32).to_be_bytes()).unwrap();
            client.write_all(request.as_bytes()).unwrap();
            // The length, then the body, as many reads as they take; the descriptors come
            // with whichever message carries them.
            use std::os::fd::AsRawFd;
            let (mut frame, mut fds) = (Vec::new(), 0);
            while frame.len() < 4 || frame.len() < 4 + u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize {
                let mut chunk = vec![0u8; 1 << 16];
                let space = unsafe { libc::CMSG_SPACE(4 * guest_files::MAX_OPEN as u32) } as usize;
                let mut control = vec![0usize; space.div_ceil(size_of::<usize>())];
                let mut iov = libc::iovec { iov_base: chunk.as_mut_ptr().cast(), iov_len: chunk.len() };
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = space;
                let n = unsafe { libc::recvmsg(client.as_raw_fd(), &mut msg, 0) };
                assert!(n > 0, "the host closed before its whole answer");
                if let Some(c) = unsafe { libc::CMSG_FIRSTHDR(&msg).as_ref() } {
                    fds += (c.cmsg_len as usize - unsafe { libc::CMSG_LEN(0) } as usize) / size_of::<i32>();
                }
                frame.extend_from_slice(&chunk[..n as usize]);
            }
            let length = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
            assert_eq!(frame.len(), 4 + length, "one frame, nothing after it");
            client.shutdown(Shutdown::Write).unwrap();
            (String::from_utf8(frame[4..].to_vec()).unwrap(), fds)
        })
    }

    #[test]
    fn the_host_writes_the_answers_it_wrote_before() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("control");
        host_tree(&root);
        let real = |budget| { let root = root.clone(); move |request: &_| guest_files::serve_with_budget(request, &root, false, budget) };
        let dir_size = fs::metadata(root.join("projects/w/fleet/d")).unwrap().len().to_string();
        for (request, answer, fds) in HOST {
            // A directory's size is its filesystem's.
            let answer = answer.replace("\"size\": 4096", &format!("\"size\": {dir_size}"));
            assert_eq!(host_frame(&root, real(guest_files::ANSWER_BYTES), request), (answer, *fds), "{request}");
        }
        // A page cut by the answer's bytes: more follow in that directory, and the
        // directories after it are asked again.
        assert_eq!(host_frame(&root, real(253), LIST_REQUEST).0, BUDGET_ANSWER);
        assert_eq!(host_frame(&root, real(guest_files::ANSWER_BYTES), MISSING_DIR).0, NO_SUCH_DIR);
        // An entry removed between the listing and its look (a race no fixture can hold
        // still) is written with its name alone.
        let removed = |_: &_| {
            let failed = |errno, error: &str| DirItem::Failed(Failure { errno, error: Some(error.into()), kind: None });
            let dirs = vec![DirItem::Listed(listing()), DirItem::Again { again: true }, failed(libc::EPERM, "Operation not permitted"), failed(libc::ENOENT, "No such file or directory")];
            Ok((Answer::Dirs { dirs }, vec![]))
        };
        assert_eq!(host_frame(&root, removed, LIST_REQUEST).0, LIST_ANSWER);
    }


    #[test]
    fn the_client_writes_the_requests_it_wrote_before_and_reads_the_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let exchanges = [
            (LIST_REQUEST, LIST_ANSWER),
            (RETRY_REQUEST, ONE_LISTING),
            (PAGE_REQUEST, ONE_LISTING),
            (STAT_REQUEST, STAT_ANSWER),
            (OPEN_REQUEST, OPEN_ANSWER),
            (OPEN_LINK, NOT_REGULAR),
            (STAT_NAMES, DIR_STAT),
            (LIST_KNOWN, UNCHANGED),
        ];
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (mut s, _) = listener.accept().unwrap();
                for (request, answer) in exchanges {
                    let mut len = [0; 4];
                    s.read_exact(&mut len).unwrap();
                    let mut body = vec![0; u32::from_be_bytes(len) as usize];
                    s.read_exact(&mut body).unwrap();
                    assert_eq!(String::from_utf8(body).unwrap(), request);
                    let frame = [&(answer.len() as u32).to_be_bytes()[..], answer.as_bytes()].concat();
                    if answer == OPEN_ANSWER {
                        send_with_fd(&s, &frame, &File::open("/dev/null").unwrap());
                    } else {
                        s.write_all(&frame).unwrap();
                    }
                }
            });
            let client = Client { socket_path: path.clone() };
            let files = Files::new(&client, Path::new("projects/w"));
            let dirs = [(parts("volumes/shared"), None), (parts("fleet"), Some(42)), (parts("keys"), None), (parts("fleet/gone"), None)];
            // The second directory is answered `again`: asked once more, as a page of its own.
            let listed = files.listing(&dirs, None, None).unwrap();
            assert_eq!(listed[0].as_ref().unwrap(), &Some(listing()));
            assert_eq!(listed[1].as_ref().unwrap(), &Some(listing()));
            assert_eq!(listed[2].as_ref().unwrap_err().errno, Some(libc::EPERM));
            assert_eq!(listed[3].as_ref().unwrap_err().errno, Some(libc::ENOENT));
            let page = files.listing(&[(parts("fleet"), None)], Some("a.txt"), Some(2)).unwrap();
            assert_eq!(page[0].as_ref().unwrap(), &Some(listing()));
            let link = files.stat(&parts("volumes/shared/link")).unwrap();
            assert_eq!(link.target.as_deref(), Some("../out"));
            let opened = files.open(&[parts("fleet/a"), parts("keys/id")]).unwrap();
            assert!(opened[0].is_ok());
            assert_eq!(opened[1].as_ref().unwrap_err().errno, Some(libc::EPERM));
            let link = files.open_file(&parts("fleet/link")).unwrap_err();
            assert_eq!((link.class(), link.errno), ("NotRegular", Some(libc::EINVAL)));
            assert_eq!(link.not_regular_kind(), Some("symlink"));
            assert_eq!(files.stat(&parts("fleet/\u{e9}\u{1F600}\"\\")).unwrap(), stat());
            let unchanged = files.listing(&[(parts("fleet/\u{fc}"), Some(5))], None, None).unwrap();
            assert_eq!(unchanged[0].as_ref().unwrap(), &Some(Listing { mtime_ns: 5, more: false, entries: None }));
        });
    }

    fn send_with_fd(socket: &UnixStream, frame: &[u8], file: &File) {
        use std::os::fd::AsRawFd;
        let space = unsafe { libc::CMSG_SPACE(size_of::<i32>() as u32) } as usize;
        let mut control = vec![0usize; space.div_ceil(size_of::<usize>())];
        let mut iov = libc::iovec { iov_base: frame.as_ptr().cast_mut().cast(), iov_len: frame.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(size_of::<i32>() as u32) as usize;
            libc::CMSG_DATA(c).cast::<i32>().write_unaligned(file.as_raw_fd());
            assert_eq!(libc::sendmsg(socket.as_raw_fd(), &msg, 0), frame.len() as isize);
        }
    }
}
