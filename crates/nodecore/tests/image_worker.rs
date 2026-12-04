use kernel::{clock::Clock, Kind};
use nodecore::image_validation as iv;
use nodecore::vm_exec::Outcome;
use std::{path::PathBuf, sync::{Mutex, RwLock}};

// `decoder_slot` intentionally opens slot locks without O_CLOEXEC so an orphaned worker keeps
// holding its slot. Serialize the slot-release test against any test that forks a child process
// so a concurrent fork cannot inherit and pin those lock fds past `drop((a, b))`.
static FORK_GUARD: RwLock<()> = RwLock::new(());

const PNG_8X8: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAFElEQVR4nGNkYPjPgA0wYRUdtBIAy0MBD1YkjLoAAAAASUVORK5CYII=";
const WEBP_8X8: &str = "UklGRjoAAABXRUJQVlA4IC4AAACQAQCdASoIAAgAAUAmJaACdLoAA5gA/vtV4/+lwf/S4P/pcH/pcH8bss4bpAAA";
const PNG_SHORT_SCANLINE: &str = "iVBORw0KGgoAAAANSUhEUgAAAoAAAAFoCAIAAABIUN0GAAAA1UlEQVR4nO3BgQAAAADDoPlTX+EAVQEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADwGf84AAHhIQNtAAAAAElFTkSuQmCC";
const PNG_LARGE_DIMS: &str = "iVBORw0KGgoAAAANSUhEUgABhqAAAYagCAIAAAAnMJyfAAAACUlEQVR4nGMAAAABAAFe/335AAAAAElFTkSuQmCC";

fn worker() -> iv::NativeWorker {
    iv::NativeWorker { executable: PathBuf::from(env!("CARGO_BIN_EXE_image_validation_worker")) }
}

fn packet(fmt: &str, w: &str, h: &str, b64: &str, truncated: bool) -> Outcome {
    let output = format!("@@view_image OK {fmt} {w} {h} {} \n{b64}\n", b64.len());
    Outcome { output, truncated, ..Default::default() }
}

fn assert_refused(v: &Outcome) {
    let output = &v.output;
    assert!(output.starts_with("@@view_image ERR "), "{output}");
    assert!(!output.contains("@@view_image OK "));
    assert_eq!(v.image_validation.as_ref().unwrap()["status"], "error");
}

/// A clock that moves only when slept on.
struct Manual(Mutex<f64>);
impl Clock for Manual {
    fn monotonic(&self) -> f64 {
        *self.0.lock().unwrap()
    }
    fn sleep(&self, seconds: f64) {
        *self.0.lock().unwrap() += seconds;
    }
}

#[test]
fn valid_images_decode_with_receipt_and_bounded_rss() {
    let _g = FORK_GUARD.read().unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (fmt, b64) in [("png", PNG_8X8), ("webp", WEBP_8X8)] {
        let res = worker().validate_result(packet(fmt, "8", "8", b64, false), dir.path()).unwrap();
        let rec = &res.image_validation.as_ref().unwrap();
        assert_eq!((rec["status"].as_str(), rec["format"].as_str()), (Some("ok"), Some(fmt)));
        assert_eq!((rec["width"].as_u64(), rec["height"].as_u64()), (Some(8), Some(8)));
        let rss = rec["peak_rss_kib"].as_u64().unwrap();
        assert!(rss > 0 && rss * 1024 < 192 << 20);
    }
}

#[test]
fn malformed_mismatched_and_truncated_captures_are_refused() {
    let _g = FORK_GUARD.read().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        packet("png", "8", "8", "!!!!", false),
        packet("jpeg", "8", "8", PNG_8X8, false),
        packet("png", "?", "?", PNG_8X8, true),
        packet("png", "640", "360", PNG_SHORT_SCANLINE, false),
        Outcome { output: "shell text".into(), ..Default::default() },
    ];
    for input in cases {
        assert_refused(&worker().validate_result(input, dir.path()).unwrap());
    }
}

#[test]
fn pixel_and_byte_bombs_are_bounded() {
    let _g = FORK_GUARD.read().unwrap();
    let dir = tempfile::tempdir().unwrap();
    assert_refused(&worker().validate_result(packet("png", "?", "?", PNG_LARGE_DIMS, false), dir.path()).unwrap());
    let err = iv::decode(&worker(), &kernel::clock::SystemClock, &iv::POLICY, &vec![b'x'; (5 << 20) + 1], dir.path()).unwrap_err();
    assert_eq!((err.kind, err.message.as_str()), (Kind::Invalid, "captured image exceeds node input byte limit"));
}

#[test]
fn shared_slots_busy_and_released() {
    let _exclusive = FORK_GUARD.write().unwrap();
    let d = tempfile::tempdir().unwrap();
    let clock = Manual(Mutex::new(0.0));
    let policy = iv::Policy { queue_seconds: 0.03, ..iv::POLICY };
    let a = iv::decoder_slot(d.path(), &clock, &policy).unwrap();
    let b = iv::decoder_slot(d.path(), &clock, &policy).unwrap();
    let err = iv::decoder_slot(d.path(), &clock, &policy).unwrap_err();
    assert!(err.kind == Kind::Invalid && err.message.contains("busy"));
    drop((a, b));
    iv::decoder_slot(d.path(), &clock, &policy).unwrap();
}

#[test]
fn worker_deadline_failure_is_a_text_error() {
    // A worker that outlives the decoding budget.
    let _g = FORK_GUARD.read().unwrap();
    let d = tempfile::tempdir().unwrap();
    let slow = d.path().join("slow-worker");
    std::fs::write(&slow, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let worker = iv::NativeWorker { executable: slow };
    let policy = iv::Policy { wall_seconds: 0.3, ..iv::POLICY };
    let slots = d.path().join("slots");
    std::fs::create_dir(&slots).unwrap();
    let result = iv::validate_result(packet("png", "8", "8", PNG_8X8, false), &slots, &policy, |b, p| {
        iv::decode(&worker, &kernel::clock::SystemClock, &policy, b, p)
    })
    .unwrap();
    assert_refused(&result);
    assert!(result.output.contains("exceeded its wall-time budget"));
}

#[test]
fn decoder_peak_excludes_the_fork_parents_previous_address_space() {
    let _g = FORK_GUARD.read().unwrap();
    let d = tempfile::tempdir().unwrap();
    let hold = vec![b'x'; 256 << 20];
    std::hint::black_box(&hold);
    let mut usage = std::mem::MaybeUninit::uninit();
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) }, 0);
    assert!(unsafe { usage.assume_init() }.ru_maxrss * 1024 > 192 << 20);
    let v = worker().validate_result(packet("png", "8", "8", PNG_8X8, false), d.path()).unwrap();
    let decoder = &v.image_validation.as_ref().unwrap();
    assert!(decoder["peak_rss_kib"].as_u64().unwrap() * 1024 < 192 << 20);
    assert_eq!(decoder["address_limit"].as_u64(), Some(192 << 20));
}

#[test]
fn slot_stays_with_worker_after_parent_death() {
    let _g = FORK_GUARD.read().unwrap();
    use std::{
        env, fs,
        os::unix::{fs::PermissionsExt, net::UnixDatagram},
        process::{Command, Stdio},
        time::Duration,
    };
    let test = "slot_stays_with_worker_after_parent_death";
    let this = env::current_exe().unwrap();
    let helper = |role: &str, root: &std::path::Path| {
        let mut cmd = Command::new(&this);
        cmd.arg("--exact")
            .arg(test)
            .env("NODECORE_SLOT_TEST_ROLE", role)
            .env("NODECORE_SLOT_TEST_ROOT", root);
        cmd
    };
    let role = env::var("NODECORE_SLOT_TEST_ROLE").unwrap_or_default();
    if role.is_empty() {
        let d = tempfile::tempdir().unwrap();
        let result = helper("supervisor", d.path()).output().unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let root = PathBuf::from(env::var_os("NODECORE_SLOT_TEST_ROOT").unwrap());
    let slots = root.join("slots");
    let worker_socket = root.join("worker.sock");
    let supervisor_socket = root.join("supervisor.sock");
    let policy = iv::Policy { concurrency: 1, queue_seconds: 0.03, ..iv::POLICY };
    if role == "owner" {
        let child = iv::NativeWorker {
            executable: root.join("run-worker"),
        };
        iv::decode(&child, &kernel::clock::SystemClock, &policy, b"x", &slots).unwrap();
        return;
    }
    if role == "worker" {
        let socket = UnixDatagram::bind(worker_socket).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .send_to(&std::process::id().to_le_bytes(), supervisor_socket)
            .unwrap();
        let mut release = [0u8; 1];
        assert_eq!(socket.recv(&mut release).unwrap(), 1);
        return;
    }
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    let socket = UnixDatagram::bind(supervisor_socket).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let script = root.join("run-worker");
    fs::write(&script,format!("#!/bin/sh\nexport NODECORE_SLOT_TEST_ROLE=worker\nexec \"$NODECORE_SLOT_TEST_BIN\" --exact {test}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut owner = helper("owner", &root)
        .env("NODECORE_SLOT_TEST_BIN", this.as_os_str())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut pid = [0; 4];
    assert_eq!(socket.recv(&mut pid).unwrap(), 4);
    let pid = u32::from_le_bytes(pid) as libc::pid_t;
    owner.kill().unwrap();
    assert!(!owner.wait().unwrap().success());
    let held = iv::decoder_slot(&slots, &Manual(Mutex::new(0.0)), &policy);
    socket.send_to(b"x", worker_socket).unwrap();
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status));
    let err = held.unwrap_err();
    assert!(err.kind == Kind::Invalid && err.message.contains("busy"));
    iv::decoder_slot(&slots, &Manual(Mutex::new(0.0)), &policy).unwrap();
}
