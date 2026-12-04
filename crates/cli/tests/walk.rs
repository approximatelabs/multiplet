use multiplet_cli::*;
use std::{
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, PermissionsExt},
    },
};

#[test]
fn test_symlinks_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    fs::write(p.join("regular.txt"), b"ok").unwrap();
    symlink("/etc/passwd", p.join("escape")).unwrap();
    let err = dataset::walk(p).unwrap_err();
    assert_eq!((err.class.as_str(), err.code), ("ClientError", 2));
    assert!(err.message.contains("symlink"), "{}", err.message);

    // A symlink inside a subdirectory is refused too.
    fs::remove_file(p.join("escape")).unwrap();
    fs::create_dir(p.join("sub")).unwrap();
    symlink("../regular.txt", p.join("sub/link")).unwrap();
    let err = dataset::walk(p).unwrap_err();
    assert_eq!((err.class.as_str(), err.code), ("ClientError", 2));
    assert!(err.message.contains("symlink"), "{}", err.message);
}

#[test]
fn walk_skips_unreadable_subdirs_and_handles_raw_bytes() {
    // An unreadable subdirectory does not keep its regular siblings out.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    fs::write(p.join("file"), b"x").unwrap();
    fs::create_dir(p.join("locked")).unwrap();
    fs::set_permissions(p.join("locked"), fs::Permissions::from_mode(0)).unwrap();
    let files = dataset::walk(p).unwrap();
    fs::set_permissions(p.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, std::path::Path::new("file"));

    // A file name that is not UTF-8 is walked and its bytes read back.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(std::ffi::OsStr::from_bytes(b"raw-\xff")), b"x").unwrap();
    let files = dataset::walk(dir.path()).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name.as_os_str().as_bytes(), b"raw-\xff");
    let segments = [multiplet_spec::datasets::Segment { source: files[0].source.clone(), offset: 0, length: files[0].size }];
    let mut read = |p: &std::path::Path, o, l| multiplet_spec::datasets::read_file(p, o, l);
    assert_eq!(multiplet_spec::datasets::read_segments(&segments, 0, 1, &mut read).unwrap(), b"x");
}
