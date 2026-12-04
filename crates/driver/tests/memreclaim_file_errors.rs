//! Fail individual syscalls in this integration executable while the durable writer is active.
mod memreclaim_common;
use memreclaim_common::Tmp;
use driver::memreclaim::{ledger_append, ledger_since};
use std::cell::Cell;
use std::path::Path;

#[derive(Copy, Clone, PartialEq)]
#[allow(dead_code)]
enum Fault {
    None,
    Write,
    Sync,
    DirectorySync,
    Cleanup,
    AtomicClose,
    StagingClose,
    CursorClose,
    NewlineClose,
}

thread_local! {
    static FAULT: Cell<Fault> = const { Cell::new(Fault::None) };
    static CLOSE_FD: Cell<i32> = const { Cell::new(-1) };
    static SYNCS: Cell<usize> = const { Cell::new(0) };
}

unsafe fn fail(errno: libc::c_int) -> libc::c_int {
    *libc::__errno_location() = errno;
    -1
}

#[no_mangle]
unsafe extern "C" fn write(fd: i32, buf: *const libc::c_void, n: usize) -> isize {
    if FAULT.get() == Fault::StagingClose {
        CLOSE_FD.set(fd);
    }
    if FAULT.get() == Fault::Write {
        return fail(libc::ENOSPC) as isize;
    }
    libc::syscall(libc::SYS_write, fd, buf, n) as isize
}

#[no_mangle]
unsafe extern "C" fn fsync(fd: i32) -> i32 {
    SYNCS.set(SYNCS.get() + 1);
    if FAULT.get() == Fault::AtomicClose && SYNCS.get() == 1 {
        CLOSE_FD.set(fd);
    }
    if matches!(
        (FAULT.get(), SYNCS.get()),
        (Fault::Sync | Fault::Cleanup, 1) | (Fault::DirectorySync, 2)
    ) {
        return fail(libc::EIO);
    }
    libc::syscall(libc::SYS_fsync, fd) as i32
}

#[no_mangle]
unsafe extern "C" fn unlink(path: *const libc::c_char) -> i32 {
    if FAULT.get() == Fault::Cleanup {
        return fail(libc::EACCES);
    }
    libc::syscall(libc::SYS_unlinkat, libc::AT_FDCWD, path, 0) as i32
}

#[no_mangle]
unsafe extern "C" fn close(fd: i32) -> i32 {
    let rc = libc::syscall(libc::SYS_close, fd) as i32;
    if CLOSE_FD
        .try_with(|slot| slot.get() == fd && slot.replace(-1) == fd)
        .unwrap_or(false)
    {
        return fail(libc::EIO);
    }
    rc
}

#[no_mangle]
unsafe extern "C" fn read(fd: i32, buf: *mut libc::c_void, n: usize) -> isize {
    if FAULT
        .try_with(|f| f.get() == Fault::CursorClose || (f.get() == Fault::NewlineClose && n == 1))
        .unwrap_or(false)
    {
        CLOSE_FD.set(fd);
    }
    libc::syscall(libc::SYS_read, fd, buf, n) as isize
}

fn read_opt(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[test]
fn third_02_staging_write_and_close_before_replace() {
    use driver::memreclaim::system::replace_json;
    let value = serde_json::json!({"v": 1});
    for fault in [Fault::StagingClose, Fault::Write] {
        let root = Tmp::new();
        let path = root.path().join("state.json");
        std::fs::write(&path, "old").unwrap();
        FAULT.set(fault);
        let res = replace_json(&path, &value);
        FAULT.set(Fault::None);
        assert!(res.is_err());
        assert_eq!(read_opt(&path).as_deref(), Some("old"));
    }
    assert!(replace_json(Path::new("/"), &value).is_err());
}

#[test]
fn third_10_ledger_reader_close_errors() {
    // Cursor read treats close EIO as an unreadable ledger (empty slice, never corrupt records).
    let tmp = Tmp::new();
    let ledger = tmp.path().join("runtime/memory/ledger.jsonl");
    memreclaim_common::write(&ledger, "{\"seq\":7}\n");
    FAULT.set(Fault::CursorClose);
    let rows = ledger_since(tmp.path(), 0, 500).unwrap();
    FAULT.set(Fault::None);
    assert!(rows.is_empty());
    assert_eq!(read_opt(&ledger).as_deref(), Some("{\"seq\":7}\n"));

    // Append propagates close EIO without mutating the ledger or writing seq.json.
    let tmp = Tmp::new();
    let ledger = tmp.path().join("runtime/memory/ledger.jsonl");
    memreclaim_common::write(&ledger, "{\"seq\":7}\n");
    FAULT.set(Fault::NewlineClose);
    let res = ledger_append(tmp.path(), Default::default());
    FAULT.set(Fault::None);
    assert!(res.is_err(), "append must propagate close EIO");
    assert_eq!(read_opt(&ledger).as_deref(), Some("{\"seq\":7}\n"));
    assert!(!ledger.with_file_name("seq.json").exists());
}

