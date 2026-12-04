//! The copy that moves a directory into its image. In a test program of its own: both
//! tests count this process's open descriptors, which no other test may change meanwhile.

mod exports_common;

use exports_common::tree::*;
use exports_common::*;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn open(path: &std::path::Path) -> i32 {
    let fd = unsafe { libc::open(c(path).as_ptr(), libc::O_RDONLY) };
    assert!(fd >= 0);
    fd
}

mod copy_tree {
    use super::*;

    #[test]
    fn test_everything_a_guest_left_is_copied_as_it_was() {
        let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let base = Base::new(None, "mp-copy-tree-");
        let (old, new) = (base.path().join("old"), base.path().join("new"));
        std::fs::create_dir(&old).unwrap();
        chmod(&old, 0o751);
        std::fs::create_dir(&new).unwrap();
        let xattr = populate(&old);
        utime(&old, 1_200_000_000_000_000_000, 1_100_000_000_000_000_002);
        let x = real_exportfs(&base.path().join("locks"));
        let (source, target) = (open(&old), open(&new));
        let before = open_descriptors();
        let copied = x.copy_tree(source, target);
        let after = open_descriptors();
        unsafe {
            libc::close(source);
            libc::close(target);
        }
        copied.unwrap();
        assert_eq!(after, before); // every descriptor it opened is closed
        check(&new, xattr);
        let top = std::fs::metadata(&new).unwrap();
        assert_eq!((top.mode() & 0o7777, mtime_ns(&top)), (0o751, 1_100_000_000_000_000_002));
        let names = |path: &std::path::Path| {
            let mut names = multiplet_disk::exports::exportfs::listdir(path).unwrap();
            names.sort();
            names
        };
        assert_eq!(names(&new), names(&old));
    }

    #[test]
    fn test_a_failed_copy_leaks_no_descriptor() {
        let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let base = Base::new(None, "mp-copy-tree-");
        std::fs::create_dir_all(base.path().join("old/a/b")).unwrap();
        std::fs::create_dir(base.path().join("new")).unwrap();
        std::fs::write(base.path().join("old/a/b/file"), "x").unwrap();
        std::fs::hard_link(base.path().join("old/a/b/file"), base.path().join("old/a/other")).unwrap();
        let x = real_exportfs(&base.path().join("locks"));
        chmod(&base.path().join("new"), 0o555); // the copy fails part way: nothing can be made in it
        let (source, target) = (open(&base.path().join("old")), open(&base.path().join("new")));
        let before = open_descriptors();
        let copied = x.copy_tree(source, target);
        let after = open_descriptors();
        unsafe {
            libc::close(source);
            libc::close(target);
        }
        chmod(&base.path().join("new"), 0o755);
        assert!(copied.unwrap_err().is_os());
        assert_eq!(after, before);
    }
}
