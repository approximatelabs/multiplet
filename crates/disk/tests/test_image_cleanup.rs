mod common;
use common::imagesys::*;
use multiplet_disk::errors::Error;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[test]
fn bare_destination_and_temporary_unlink_failures() {
    // This test binary owns its cwd and TMPDIR.
    let tmp = tempfile::tempdir().unwrap();
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(tmp.path()).unwrap();
    std::fs::write("source", "image").unwrap();
    let stale = std::fs::File::create(".root.ext4.old.partial").unwrap();
    stale.set_modified(std::time::UNIX_EPOCH).unwrap();

    let (images, sys) = images_over(FakeSys::default());
    let fifo = tmp.path().join("fifo");
    let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);
    assert!(images.copy_atomic(Path::new("source"), Path::new("root.ext4"), 600.0).unwrap());
    assert!(!images.copy_atomic(Path::new("source"), Path::new("root.ext4"), 600.0).unwrap());
    assert!(!Path::new(".root.ext4.old.partial").exists());
    assert_eq!(std::fs::read_to_string("root.ext4").unwrap(), "image");

    let scratch = tmp.path().join("partials");
    std::fs::create_dir(&scratch).unwrap();
    std::env::set_var("TMPDIR", "missing");
    std::env::set_var("TEMP", "partials");

    let fail = |path: &Path| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o500)).unwrap();
        Error::control("copy failed")
    };
    let dir = scratch.clone();
    let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
    let observation = observed.clone();
    set(
        &sys.image_tool,
        Box::new(move |tool, _, input, _| {
            if tool[0] == "debugfs" {
                let path = input
                    .unwrap()
                    .lines()
                    .find_map(|line| line.strip_prefix("write \""))
                    .unwrap()
                    .split('"')
                    .next()
                    .unwrap();
                let path = Path::new(path);
                *observation.lock().unwrap() = Some(path.is_absolute() && path.parent() == Some(&dir));
                Err(fail(&dir))
            } else {
                Ok((0, String::new(), String::new()))
            }
        }),
    );

    for name in ["partial", "key", "boot"] {
        let error = match name {
            "partial" => std::thread::scope(|s| {
                // cp reads the FIFO; once it does, the directory is made read-only under it.
                let feeder = s.spawn(|| {
                    let writer = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
                    fail(&scratch);
                    drop(writer);
                    wait_for_no_process_naming(&fifo);
                    drop(std::fs::OpenOptions::new().write(true).open(&fifo).unwrap()); // the cache drop's open
                });
                let error = images.copy_atomic(&fifo, &scratch.join("target"), 600.0).unwrap_err();
                feeder.join().unwrap();
                error
            }),
            "key" => images.authorize(Path::new("disk"), Path::new("source")).unwrap_err(),
            _ => images.renew_guest_boot(Path::new("disk"), &json!({"guestBoot": "source"})).unwrap_err(),
        };
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700)).unwrap();
        if name != "partial" {
            assert_eq!(observed.lock().unwrap().take(), Some(true), "{name}");
        }
        assert!(error.errno() == Some(libc::EACCES), "{name}: {error:?}");
    }
    std::env::set_current_dir(cwd).unwrap();
}
