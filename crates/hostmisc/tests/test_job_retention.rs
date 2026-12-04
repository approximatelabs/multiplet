//! Finished host jobs (`<hostRoot>/jobs/<operation>`) are collected after a fixed age;
//! running ones, recent ones and ones a call holds are never.

mod common;

use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use common::*;
use hostmisc::job_retention;
use multiplet_kernel::process::Identity;
use serde_json::{json, Value};

struct Jobs {
    temp: Temp,
    now: f64,
}

impl Jobs {
    fn new() -> Jobs {
        Jobs { temp: Temp::new(), now: multiplet_kernel::clock::wall_time() }
    }
    fn job(&self, n: u32, age_s: f64, process: Option<Value>, result: bool) -> PathBuf {
        let job = self.temp.join(format!("jobs/{n:032x}"));
        fs::create_dir_all(&job).unwrap();
        fs::write(job.join("request.json"), r#"{"operation": "start"}"#).unwrap();
        fs::write(job.join("launch.lock"), "").unwrap();
        fs::write(job.join("worker.log"), "log\n").unwrap();
        let process = process.unwrap_or(json!({"pid": 999999999, "start_ticks": 1}));
        fs::write(job.join("process.json"), process.to_string()).unwrap();
        if result {
            fs::write(job.join("result.json"), "{}").unwrap();
        }
        let old = self.now - age_s;
        for entry in fs::read_dir(&job).unwrap() {
            set_times(&entry.unwrap().path(), old);
        }
        set_times(&job, old);
        job
    }
    fn collect(&self, now: Option<f64>) -> (u64, u64) {
        job_retention::collect(&self.temp.1, now, multiplet_config::get().storage.host_job_keep_s, &|line| eprintln!("{line}")).unwrap()
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

#[test]
fn test_only_finished_jobs_past_the_age_are_collected() {
    let jobs = Jobs::new();
    let keep = multiplet_config::get().storage.host_job_keep_s;
    let old = jobs.job(1, keep + 60.0, None, true);
    let failed = jobs.job(2, keep + 60.0, None, false); // a worker that died: nothing to answer from
    let recent = jobs.job(3, keep - 3600.0, None, true);
    let mut worker = Command::new("sleep").arg("30").spawn().unwrap();
    let running = jobs.job(4, keep + 60.0, Some(json!(Identity::of(worker.id().into()).unwrap())), false);
    let held = jobs.job(5, keep + 60.0, None, true);
    let other = jobs.temp.join("jobs/not-an-operation");
    fs::create_dir(&other).unwrap();
    set_times(&other, 0.0);
    let (removed, freed) = {
        // a call for this operation is in flight
        let lock = fs::OpenOptions::new().append(true).open(held.join("launch.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        jobs.collect(Some(jobs.now))
    };
    assert_eq!(removed, 2);
    assert!(freed > 0);
    assert!(!old.exists());
    assert!(!failed.exists());
    let kept = [&recent, &running, &held, &other];
    let mut expected: Vec<String> = kept.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    expected.sort();
    assert_eq!(names(&jobs.temp.join("jobs")), expected);
    // Released, the held one goes at the next pass; the running one never while it runs.
    assert_eq!(jobs.collect(Some(jobs.now)).0, 1);
    assert!(running.exists());
    worker.kill().unwrap();
    worker.wait().unwrap();
}

#[test]
fn test_a_pass_that_stopped_part_way_is_finished() {
    let jobs = Jobs::new();
    let left = jobs.temp.join(format!("jobs/.collect-{:032x}", 1));
    fs::create_dir_all(&left).unwrap();
    fs::write(left.join("request.json"), "{}").unwrap();
    jobs.collect(Some(jobs.now));
    assert!(!left.exists());
}

#[test]
fn test_no_jobs_directory_is_nothing_to_do() {
    let jobs = Jobs::new();
    assert_eq!(jobs.collect(None), (0, 0));
}

#[test]
fn a_damaged_process_record_ends_the_pass() {
    let jobs = Jobs::new();
    let job = jobs.job(1, multiplet_config::get().storage.host_job_keep_s + 60.0, None, true);
    fs::write(job.join("process.json"), "not json").unwrap();
    let old = jobs.now - multiplet_config::get().storage.host_job_keep_s - 60.0;
    set_times(&job.join("process.json"), old);
    set_times(&job, old);
    assert!(job_retention::collect(&jobs.temp.1, Some(jobs.now), multiplet_config::get().storage.host_job_keep_s, &|_| ()).is_err());
    assert!(job.exists());
}

fn first_line(root: Option<std::path::PathBuf>) -> String {
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let stopped = job_retention::start_with(root, 3600.0, Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_string()))).unwrap();
    for _ in 0..400 {
        if !lines.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    stopped.set();
    assert!(stopped.is_set());
    let found = lines.lock().unwrap().clone();
    assert_eq!(found.len(), 1, "{found:?}");
    found[0].clone()
}

#[test]
fn the_collection_thread_passes_at_once_reports_and_is_never_ended_by_a_failed_pass() {
    let jobs = Jobs::new();
    jobs.job(1, multiplet_config::get().storage.host_job_keep_s + 60.0, None, true);
    assert_eq!(first_line(Some(jobs.temp.1.clone())), "job retention: removed 1 finished jobs (0 MiB)");
    let failed = first_line(None);
    assert!(failed.starts_with("job retention: pass failed") && failed.contains("hostRoot"), "{failed}");
}
