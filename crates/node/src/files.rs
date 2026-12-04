//! Reader adapters for node commands and the privileged guest-file socket.
pub use driver::filetree::{walk_entries, LocalTree};

#[cfg(test)]
mod tests {
    use nodecore::transcript_media::open_file;
    use std::fs::File;
    use serde_json::json;
    use nodecore::{guest_files, host_socket};
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::os::unix::{ffi::OsStringExt, net::UnixStream};

    #[test]
    fn a_regular_file_opens_and_a_link_or_bad_name_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("agents")).unwrap();
        std::fs::write(tmp.path().join("agents/trace.jsonl"), b"{}\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", tmp.path().join("agents/link")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("agents"), tmp.path().join("dirlink")).unwrap();
        let errno = |parts: &[&str]| open_file(tmp.path(), parts).unwrap_err().errno;
        assert!(open_file(tmp.path(), &["agents", "trace.jsonl"]).is_ok());
        // A symlink is never followed: last, it is not a regular file; on the way, not a directory.
        assert_eq!(errno(&["agents", "link"]), Some(libc::EINVAL));
        assert_eq!(errno(&["dirlink", "trace.jsonl"]), Some(libc::ENOTDIR));
        assert_eq!(errno(&["..", "x"]), Some(libc::EINVAL));
        assert_eq!(errno(&["agents"]), Some(libc::EINVAL));
    }

    #[test]
    fn host_guest_reads_use_confined_descriptors_and_a_shared_listing_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("projects/fleet");
        let export = work.join("fleet");
        std::fs::create_dir_all(&export).unwrap();
        let bytes = "file-\u{e9}".as_bytes();
        std::fs::write(export.join(OsString::from_vec(bytes.to_vec())), b"fleet output").unwrap();
        std::os::unix::fs::symlink(tmp.path(), export.join("outside")).unwrap();
        let name = String::from_utf8_lossy(bytes).into_owned();
        let list = json!({"operation": "guest", "workspace": "fleet", "action": "list",
                          "dirs": [[["fleet"], null], [["fleet"], null]], "after": null, "limit": null});
        let open = json!({"operation": "guest", "workspace": "fleet", "action": "open",
                          "paths": [["fleet", name], ["fleet", "outside"], ["config.json"]]});
        let (mut client, server) = UnixStream::pair().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| host_socket::serve_connection(server, tmp.path(), |request| {
                // This fixture has no mounted volume. The production path must pass images=true.
                guest_files::serve_with_budget(request, tmp.path(), false, 90)
            }, |_| panic!("guest read reached driver")).unwrap());
            let mut exchange = |request: &serde_json::Value| {
                let body = driver::doc::try_dumps(request).unwrap();
                client.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
                client.write_all(body.as_bytes()).unwrap();
                guest_files::_read_answer(&client).unwrap()
            };
            let (answer, descriptors) = exchange(&list);
            assert!(descriptors.is_empty());
            let dirs = &answer["dirs"];
            assert_eq!(dirs[0]["entries"].as_array().unwrap().len(), 1);
            assert_eq!(dirs[0]["entries"][0][0], json!(name));
            assert_eq!(dirs[0]["more"], json!(true));
            assert_eq!(dirs[1]["again"], json!(true));

            let (answer, mut descriptors) = exchange(&open);
            let paths = &answer["paths"];
            assert_eq!(paths[0]["fd"], json!(0));
            assert_eq!(paths[1]["kind"], json!("symlink"));
            assert_eq!(paths[2]["errno"], json!(libc::EPERM));
            assert_eq!(descriptors.len(), 1);
            let mut contents = Vec::new();
            File::from(descriptors.remove(0)).read_to_end(&mut contents).unwrap();
            assert_eq!(contents, b"fleet output");
            drop(client);
        });
    }
}
