//! Every unmount the node makes goes through unmounts: refused while an unmount is stuck
//! in the kernel (an unmount that waits in uninterruptible sleep makes every later unmount
//! on the machine wait too, until a reboot), run in a child with a deadline the caller
//! never waits past, never lazy for an image; the one scheduled release (idle released
//! fleets' images, hourly at most) goes through it too.
//!
//! No root, no mount: /proc is a fake one, and the unmount commands are stand-ins.

mod exports_common;

use exports_common::*;
use multiplet_disk::exports::errors::Error;
use multiplet_disk::exports::unmounts::{self, Look, Options, Unmounts};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const STACK: &str = "[<0>] __flush_workqueue+0x13c/0x3e0\n[<0>] cgroup_writeback_umount+0x4f/0x70\n\
[<0>] generic_shutdown_super+0x2c/0x150\n[<0>] kill_block_super+0x1a/0x40\n\
[<0>] deactivate_locked_super+0x30/0xb0\n[<0>] cleanup_mnt+0xba/0x150\n\
[<0>] task_work_run+0x5d/0xa0\n[<0>] syscall_exit_to_user_mode+0x1e8/0x1f0\n";
const DRAIN_STACK: &str = "[<0>] inode_switch_wbs_work_fn+0x5e/0x6a0\n[<0>] process_one_work+0x16f/0x350\n\
[<0>] worker_thread+0x306/0x440\n[<0>] kthread+0xf2/0x120\n";
const CLEANUP_STACK: &str = "[<0>] cleanup_offline_cgwbs_workfn+0x84/0x1f0\n[<0>] process_one_work+0x16f/0x350\n\
[<0>] worker_thread+0x306/0x440\n";
/// The guard's stuck_s: Unmounts::new reads volumes.unmount_stuck_s.
fn s() -> f64 {
    multiplet_config::get().volumes.unmount_stuck_s
}

fn pids(tasks: &[unmounts::Task]) -> Vec<i64> {
    tasks.iter().map(|t| t.pid).collect()
}

fn marker(guard: &Unmounts, pid: i64, start: i64, target: &str, at: f64) {
    std::fs::create_dir_all(&guard.markers).unwrap();
    let record = serde_json::json!({"pid": pid, "start": start, "target": target, "at": at});
    std::fs::write(guard.markers.join(format!("{pid}.json")), record.to_string()).unwrap();
}

mod stuck {
    use super::*;

    #[test]
    fn test_a_look_that_found_nothing_holds_a_moment_and_the_markers_are_read_each_time() {
        let (scratch, mut guard) = Scratch::new();
        guard.clean_s = 60.0;
        assert_eq!(guard.stuck(None).unwrap(), vec![]);
        scratch.proc.task(4242, "umount", "D", 3600.0, STACK, 0);
        assert_eq!(guard.stuck(None).unwrap(), vec![]); // within clean_s of a clean look
        scratch.proc.task(7000, "umount", "D", 90.0, "", 0);
        marker(&guard, 7000, FakeProc::start_of(90.0), "/w/f/volumes/shared", now() - 90.0);
        assert_eq!(pids(&guard.stuck(None).unwrap()), vec![7000]);
        guard.clean_s = 0.0;
        let at = now();
        assert_eq!(pids(&guard.stuck(Some(at)).unwrap()), vec![7000]); // past it: every task again, 4242 first seen
        assert_eq!(pids(&guard.stuck(Some(at + s() + 1.0)).unwrap()), vec![4242, 7000]);
    }

    /// By the time it has slept there, never by its age: a long-lived process passes
    /// through an unmount path for a moment.
    #[test]
    fn test_only_a_task_asleep_in_an_unmount_path_for_over_a_minute_without_a_break_is_stuck() {
        let (scratch, guard) = Scratch::new();
        let proc = &scratch.proc;
        let path_umount = STACK.replace("cleanup_mnt", "path_umount");
        proc.task(4242, "umount", "D", 30.0, STACK, 0); // young: its age does not matter
        proc.task(1, "systemd", "D", UPTIME - 1.0, &path_umount, 500); // long-lived
        proc.task(501, "cp", "D", 3600.0, "[<0>] nfs_wait_bit_killable+0x1/0x2\n", 0); // another wait: not an unmount
        proc.task(502, "umount", "S", 3600.0, STACK, 0); // not in uninterruptible sleep
        proc.task(503, "sd-mkdcreds", "D", 600.0, "", 0); // its stack unreadable (not root): unknown, not counted
        assert_eq!(guard.stuck(Some(1000.0)).unwrap(), vec![]); // first seen now: nobody is stuck by age
        proc.task(1, "systemd", "D", UPTIME - 1.0, &path_umount, 507); // it ran in between, asleep again
        let found = guard.stuck(Some(1000.0 + s() + 1.0)).unwrap();
        let rows: Vec<_> = found.iter().map(|t| (t.pid, t.command.as_str(), t.function.as_str(), t.seconds.as_i64().unwrap())).collect();
        assert_eq!(rows, vec![(4242, "umount", "cgroup_writeback_umount", s() as i64 + 1)]);
        assert_eq!(found[0].target, None);
        assert!(serde_json::to_value(&found[0]).unwrap().get("target").is_none());
        let found = guard.stuck(Some(1000.0 + 2.0 * s() + 2.0)).unwrap(); // systemd asleep a minute since
        let rows: Vec<_> = found.iter().map(|t| (t.pid, t.seconds.as_i64().unwrap())).collect();
        assert_eq!(rows, vec![(1, s() as i64 + 1), (4242, 2 * s() as i64 + 2)]);
        proc.gone(4242);
        proc.task(1, "systemd", "S", UPTIME - 1.0, "", 508);
        assert_eq!(guard.stuck(Some(1000.0 + 3.0 * s())).unwrap(), vec![]);
        assert!(!guard.waits.exists()); // forgotten once none is seen
    }

    #[test]
    fn test_a_task_that_leaves_the_path_or_wakes_between_the_two_looks_is_not_counted() {
        let (scratch, mut guard) = Scratch::new();
        let proc = scratch.proc.clone();
        proc.task(4242, "umount", "D", 3600.0, STACK, 0);
        guard.look(Some(1000.0)).unwrap(); // first seen
        guard.confirm_s = 1.0;
        let between = proc.clone();
        let woke = proc.after_read(4242, "stat", move || between.stat(4242, "umount", "R", FakeProc::start_of(3600.0)));
        assert_eq!(guard.stuck(Some(1100.0)).unwrap(), vec![]);
        woke.join().unwrap();
        guard.confirm_s = 0.0;
        proc.task(4242, "umount", "D", 3600.0, STACK, 0);
        guard.look(Some(1200.0)).unwrap();
        guard.confirm_s = 1.0;
        let between = proc.clone();
        let woke = proc.after_read(4242, "status", move || between.switches(4242, "umount", 1));
        assert_eq!(guard.stuck(Some(1300.0)).unwrap(), vec![]); // woke and slept again between the looks
        woke.join().unwrap();
        assert_eq!(guard.stuck(Some(1400.0)).unwrap(), vec![]); // asleep since this look only
        assert_eq!(pids(&guard.stuck(Some(1500.0)).unwrap()), vec![4242]);
    }

    #[test]
    fn test_an_unmount_the_node_started_over_a_minute_ago_is_stuck_until_it_ends() {
        let (scratch, guard) = Scratch::new();
        let proc = &scratch.proc;
        proc.task(7000, "umount", "D", 90.0, "[<0>] xfs_log_force+0x1/0x2\n", 0); // stuck elsewhere than the scan looks
        proc.task(7001, "umount", "R", 5.0, "", 0);
        for (pid, at, start) in [
            (7000, now() - 90.0, FakeProc::start_of(90.0)),
            (7001, now() - 5.0, FakeProc::start_of(5.0)),
            (7002, now() - 900.0, 1),
        ] {
            marker(&guard, pid, start, &format!("/w/{pid}/volumes/shared"), at);
        }
        let found = guard.stuck(None).unwrap();
        let rows: Vec<_> = found.iter().map(|t| (t.pid, t.target.clone().unwrap(), t.function.clone())).collect();
        assert_eq!(rows, vec![(7000, "/w/7000/volumes/shared".to_string(), "xfs_log_force".to_string())]);
        assert!(!guard.markers.join("7002.json").exists()); // its process is gone: it ended
        assert!(guard.markers.join("7001.json").exists()); // in progress, under a minute
        proc.gone(7000);
        assert_eq!(guard.stuck(None).unwrap(), vec![]);
        assert!(!guard.markers.join("7000.json").exists());
    }

    #[test]
    fn test_while_one_is_stuck_no_unmount_starts_and_the_error_names_it() {
        let (scratch, guard) = Scratch::new();
        scratch.proc.task(4242, "umount", "D", 3600.0, STACK, 0);
        guard.look(Some(now() - 3600.0)).unwrap(); // first seen asleep there an hour ago
        let caught = guard.unmount(Path::new("/w/f/volumes/shared"), &Options::default()).unwrap_err();
        assert!(caught.is_unavailable());
        let message = caught.to_string();
        for part in ["pid 4242 (umount)", "3600 s", "cgroup_writeback_umount", unmounts::ADVICE] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert!(caught.is_control()); // callers handle it as an unmount failure
    }

    #[test]
    fn test_an_unreadable_marker_is_kept_and_blocks_every_unmount() {
        let (_scratch, guard) = Scratch::new();
        std::fs::create_dir_all(&guard.markers).unwrap();
        let path = guard.markers.join("999.json");
        std::fs::write(&path, b"{").unwrap();
        let caught = guard.unmount(Path::new("/w/f/volumes/shared"), &Options::default()).unwrap_err();
        assert!(caught.is_unavailable(), "{caught}");
        assert!(path.exists(), "a marker that cannot be read must stay");
        assert!(caught.to_string().contains("unreadable marker"), "{caught}");
    }

    #[test]
    fn test_a_marker_written_with_whole_floats_still_guards_the_live_unmount() {
        let (scratch, guard) = Scratch::new();
        scratch.proc.task(7000, "umount", "D", 90.0, "", 0);
        std::fs::create_dir_all(&guard.markers).unwrap();
        let start = FakeProc::start_of(90.0) as f64;
        let record = serde_json::json!({
            "pid": 7000.0, "start": start, "target": "/w/f/volumes/shared", "at": now() - 90.0
        });
        std::fs::write(guard.markers.join("7000.json"), record.to_string()).unwrap();
        assert_eq!(pids(&guard.stuck(None).unwrap()), vec![7000]);
        assert!(guard.markers.join("7000.json").exists());
    }

    #[test]
    fn test_a_switch_count_stored_as_a_whole_float_keeps_the_sleep_age() {
        let (scratch, mut guard) = Scratch::new();
        guard.confirm_s = 0.0;
        scratch.proc.task(4242, "umount", "D", 3600.0, STACK, 5);
        let start = FakeProc::start_of(3600.0);
        let switches = 5 + 3;
        std::fs::create_dir_all(guard.waits.parent().unwrap()).unwrap();
        let body = serde_json::json!({
            format!("4242:{start}"): {"first": 1000.0, "switches": switches as f64}
        });
        std::fs::write(&guard.waits, body.to_string()).unwrap();
        let found = guard.stuck(Some(1000.0 + s() + 5.0)).unwrap();
        assert_eq!(pids(&found), vec![4242]);
        assert_eq!(found[0].seconds.as_i64().unwrap(), (s() + 5.0) as i64);
    }
}

/// A removed memory cgroup's inodes moving to its parent (cleanup_offline_cgwb): every
/// unmount on the machine waits for it, so none starts while one runs.
mod drain {
    use super::*;

    #[test]
    fn test_a_worker_running_inode_switches_in_both_looks_defers_every_unmount() {
        let (scratch, guard) = Scratch::new();
        scratch.proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 9000.0, "", 0);
        let caught = guard.unmount(Path::new("/w/f/volumes/shared"), &Options::default()).unwrap_err();
        assert!(caught.is_unavailable());
        let message = caught.to_string();
        for part in [unmounts::DRAIN_REASON, "pid 311 (kworker/u64:3+inode_switch_wbs)", "deferred"] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert!(caught.is_control());
        let found = guard.look(None).unwrap();
        assert_eq!(found.stuck, vec![]);
        let workers: Vec<_> = found.drain.unwrap().workers.iter().map(|w| (w.pid, w.function.clone())).collect();
        assert_eq!(workers, vec![(311, "inode_switch_wbs, running".to_string())]);
    }

    #[test]
    fn test_what_is_and_is_not_a_drain() {
        let (scratch, guard) = Scratch::new();
        let proc = &scratch.proc;
        proc.task(312, "kworker/u64:4-inode_switch_wbs", "R", 10.0, "", 0); // ran one before, runs another now
        proc.task(313, "kworker/u64:5+inode_switch_wbs", "S", 10.0, "", 0); // waits: not working through inodes
        proc.task(314, "kworker/u64:6+events_unbound", "R", 10.0, "", 0); // another unbound work, stack unseen
        proc.task(315, "kworker/5:1+events", "R", 10.0, "[<0>] vmstat_update+0x1/0x2\n", 0);
        proc.task(316, "inode_switch_wbs+x", "R", 10.0, DRAIN_STACK, 0); // not a kernel worker
        assert_eq!(guard.look(None).unwrap().drain, None);
        proc.task(317, "kworker/u64:7+events_unbound", "R", 10.0, CLEANUP_STACK, 0); // its stack names the drain
        proc.task(318, "kworker/u64:8+inode_switch_wbs", "D", 10.0, DRAIN_STACK, 0);
        let workers: Vec<_> = guard.look(None).unwrap().drain.unwrap().workers.iter().map(|w| (w.pid, w.function.clone())).collect();
        assert_eq!(workers, vec![(317, "cleanup_offline_cgwbs_workfn".to_string()), (318, "inode_switch_wbs_work_fn".to_string())]);
    }

    #[test]
    fn test_a_worker_gone_at_the_second_look_is_no_drain() {
        let (scratch, mut guard) = Scratch::new();
        let proc = scratch.proc.clone();
        proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 10.0, "", 0);
        guard.confirm_s = 1.0;
        let between = proc.clone();
        let idle = proc.after_read(311, "stat", move || between.stat(311, "kworker/u64:3-inode_switch_wbs", "I", FakeProc::start_of(10.0)));
        assert_eq!(guard.look(None).unwrap().drain, None);
        idle.join().unwrap();
        proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 10.0, "", 0);
        let began = std::time::Instant::now();
        assert!(guard.look(None).unwrap().drain.is_some());
        assert!(began.elapsed().as_secs_f64() >= 1.0); // it looked again after confirm_s
    }

    #[test]
    fn test_its_age_counts_from_the_first_look_that_saw_it_and_is_forgotten_when_it_ends() {
        let (scratch, guard) = Scratch::new();
        scratch.proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 10.0, "", 0);
        assert_eq!(guard.look(Some(1000.0)).unwrap().drain.unwrap().seconds.as_i64().unwrap(), 0);
        assert_eq!(guard.look(Some(1700.0)).unwrap().drain.unwrap().seconds.as_i64().unwrap(), 700); // another process's look agrees
        scratch.proc.gone(311);
        assert_eq!(guard.look(Some(1800.0)).unwrap().drain, None);
        assert!(!guard.drain_since.exists());
        scratch.proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 10.0, "", 0);
        assert_eq!(guard.look(Some(1900.0)).unwrap().drain.unwrap().seconds.as_i64().unwrap(), 0);
    }

    #[test]
    fn test_a_stuck_unmount_is_named_before_a_drain() {
        let (scratch, guard) = Scratch::new();
        scratch.proc.task(4242, "umount", "D", 3600.0, "[<0>] rwsem_down_write_slowpath+0x1/0x2\n[<0>] path_umount+0x1/0x2\n", 0);
        scratch.proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 10.0, "", 0);
        guard.look(Some(now() - 600.0)).unwrap();
        let caught = guard.check().unwrap_err();
        assert!(caught.is_unavailable());
        assert!(caught.to_string().contains("an unmount is stuck in the kernel: pid 4242"), "{caught}");
    }

    /// During a drain every unmount waits in cgroup_writeback_umount (the node's own,
    /// started before the drain, included): they end with it, so no reboot advice.
    #[test]
    fn test_an_unmount_waiting_for_a_drain_is_named_with_it_not_stuck_and_counts_from_its_end() {
        let (scratch, guard) = Scratch::new();
        let t0 = now() - 600.0; // the guard's own check looks at the real time, just after the last look
        let proc = &scratch.proc;
        proc.task(4242, "sd-mkdcreds", "D", 3600.0, STACK, 0);
        proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 10.0, "", 0);
        proc.task(7000, "umount", "D", 300.0, STACK, 0);
        marker(&guard, 7000, FakeProc::start_of(300.0), "/w/f/volumes/shared", t0 - 300.0);
        let mut found = Look::default();
        for at in [t0, t0 + 600.0] {
            found = guard.look(Some(at)).unwrap();
            assert_eq!(found.stuck, vec![]);
            assert_eq!(pids(&found.drain.as_ref().unwrap().waiting), vec![4242, 7000]);
        }
        let message = unmounts::describe_drain(found.drain.as_ref().unwrap());
        for part in ["pid 4242 (sd-mkdcreds)", "pid 7000 (umount), unmounting /w/f/volumes/shared", "will end when it does"] {
            assert!(message.contains(part), "{part}: {message}");
        }
        let caught = guard.check().unwrap_err();
        assert!(caught.is_unavailable() && caught.to_string().contains("draining"), "{caught}");
        proc.task(311, "kworker/u64:3-inode_switch_wbs", "I", 10.0, "", 0); // it ended
        assert_eq!(guard.stuck(Some(t0 + 610.0)).unwrap(), vec![]); // finishing after it: a moment, not stuck
        let found = guard.stuck(Some(t0 + 600.0 + s() + 1.0)).unwrap(); // still asleep a minute after its end
        let rows: Vec<_> = found.iter().map(|t| (t.pid, t.seconds.as_i64().unwrap(), t.target.clone())).collect();
        assert_eq!(rows, vec![(4242, s() as i64 + 1, None), (7000, s() as i64 + 1, Some("/w/f/volumes/shared".to_string()))]);
    }

    #[test]
    fn test_with_neither_the_unmount_runs() {
        let (scratch, guard) = Scratch::new();
        scratch.proc.task(312, "kworker/u64:4-inode_switch_wbs", "I", 10.0, "", 0);
        assert_eq!(guard.unmount(Path::new("/x"), &Options::command(strings(&["true"]))).unwrap(), "");
    }
}

mod child {
    use super::*;

    fn scratch() -> (Scratch, Unmounts) {
        let (scratch, mut guard) = Scratch::new();
        guard.proc = PathBuf::from("/proc");
        (scratch, guard)
    }

    fn markers(guard: &Unmounts) -> Vec<String> {
        std::fs::read_dir(&guard.markers).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn test_an_unmount_runs_in_a_child_and_says_why_it_failed() {
        let (_scratch, guard) = scratch();
        assert_eq!(guard.unmount(Path::new("/x"), &Options::command(strings(&["true"]))).unwrap(), "");
        let failed = guard
            .unmount(Path::new("/x"), &Options::command(strings(&["sh", "-c", "echo 'umount: /x: target is busy.' >&2; exit 32"])))
            .unwrap_err();
        assert!(matches!(failed, Error::Control(_)));
        let message = failed.to_string();
        assert!(message.split_once("failed (32)").is_some_and(|(_, after)| after.lines().next().unwrap_or("").contains("target is busy")), "{message}");
        assert_eq!(markers(&guard), Vec::<String>::new()); // each marker went with its unmount
    }

    #[test]
    fn test_the_command_is_umount_and_lazy_only_when_asked() {
        let argv = |target: &str, options: &Options| Unmounts::argv(Path::new(target), options).iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(argv("/w/conf", &Options::default()), strings(&["umount", "/w/conf"]));
        assert_eq!(argv("/w/var", &Options::lazy()), strings(&["umount", "--lazy", "/w/var"]));
    }

}

/// Each place the node unmounts goes through `Unmounts::unmount`, and never lazily for an
/// image.
mod callers {
    use super::*;

    /// No umount, umount2, lazy unmount or MNT_DETACH outside unmounts, but the sealed
    /// server's detach of its own namespace's copy of the host's tree (sealed) and the
    /// snapshot's command, which exportfs passes to the guard. Over the node's
    /// sources.
    #[test]
    fn test_every_unmount_in_the_node_and_the_archive_goes_through_the_guard() {
        fn direct_command(source: &str) -> bool {
            let compact: String = source.lines().filter(|line| !line.trim_start().starts_with("//"))
                .flat_map(str::chars).filter(|c| !c.is_whitespace()).collect();
            compact.contains(r#"Command::new("umount")"#) || compact.contains(r#"["umount""#)
        }
        assert!(direct_command(r#"std::process::Command::new("umount")"#));
        assert!(direct_command("[\n    \"umount\", target]"));
        let allowed = ["pub const MNT_DETACH: i32 = 2;", "fn umount2(target: &str, flags: i32)", "libc::umount2(target.as_ptr(), flags)", "umount2(\".\", MNT_DETACH)"];
        let mut found = Vec::new();
        let files = production_sources();
        let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/exports").canonicalize().unwrap();
        for path in files {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path == own.join("unmounts.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            if direct_command(&source) { found.push(name.clone()); }
            for line in source.lines() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                let hit = code.contains("umount2") || code.contains("MNT_DETACH") || code.contains("--lazy") || code.split('[').skip(1).any(|tail| tail.trim_start().starts_with("\"umount\""));
                if hit && !(path == own.join("sealed.rs") && allowed.iter().any(|a| code.contains(a))) {
                    found.push(format!("{name}: {code}"));
                }
            }
        }
        assert_eq!(found, Vec::<String>::new());
    }
}

/// A holder that lets go of a stopped fleet's images asks the host service, which
/// unmounts them when nobody else holds them (run_storage, exportfs::let_go).
mod health {
    use super::*;

    /// Dispatch the host request against the synthetic kernel tree and check the backend deadline.
    #[test]
    fn test_the_host_operation_reads_the_kernel_and_the_backend_asks_with_a_short_deadline() {
        let (scratch, guard) = Scratch::new();
        let base = &scratch.base;
        scratch.proc.task(4242, "umount", "D", 3600.0, STACK, 0);
        let other = STACK.replace("cleanup_mnt", "path_umount").replace("[<0>] __flush_workqueue+0x13c/0x3e0\n[<0>] cgroup_writeback_umount+0x4f/0x70\n", "");
        scratch.proc.task(4243, "umount", "D", 3600.0, &other, 0);
        scratch.proc.task(311, "kworker/u64:3+inode_switch_wbs", "R", 10.0, "", 0);
        let info = base.join("mountinfo");
        let rows = [
            (format!("{}/projects/f/volumes/shared", p(base)), "xfs", "/dev/loop3"),
            (format!("{}/datasets/{}", p(base), "a".repeat(64)), "xfs", "/dev/loop4"),
            (format!("{}/projects/f/network/nfs/var", p(base)), "tmpfs", "tmpfs"),
            ("/data".to_string(), "xfs", "/dev/md0"),
            ("/elsewhere/img".to_string(), "xfs", "/dev/loop5"),
        ];
        let table: String = rows.iter().enumerate().map(|(n, (point, kind, source))| format!("{n} 1 7:{n} / {point} rw - {kind} {source} rw\n")).collect();
        std::fs::write(&info, table).unwrap();
        guard.look(Some(now() - 120.0)).unwrap();
        let mut x = real_exportfs(&base.join("locks"));
        x.mountinfo = info;
        let calls = driver::seam::Recorder::new();
        let mut deps = driver::seam::Deps::recorded(&calls);
        deps.unmounts = Arc::new(guard);
        calls.on("exportfs.mounted_images", move |call| Ok(x.mounted_images(&call.path("root")).unwrap().into()));
        let answer = dispatch(&deps, base, serde_json::json!({"operation":"unmounts"})).unwrap();
        let ids = |rows: &serde_json::Value| rows.as_array().unwrap().iter().map(|v|v["pid"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(ids(&answer["stuck"]), [4243]);
        assert_eq!(ids(&answer["drain"]["workers"]), [311]);
        assert_eq!(ids(&answer["drain"]["waiting"]), [4242]);
        assert_eq!(answer["image_mounts"], 2);
    }

}

fn dispatch(deps: &driver::seam::Deps, base: &Path, mut request: serde_json::Value) -> driver::Result<serde_json::Value> {
    let config = base.join("platform.json");
    std::fs::write(&config,serde_json::json!({"controlRoot":base,"hostRoot":base.join("host")}).to_string()).unwrap();
    request["protocol"] = driver::driver::PROTOCOL.into();
    driver::dispatch::dispatch(&request, &config, Path::new("launcher"), deps)
}
