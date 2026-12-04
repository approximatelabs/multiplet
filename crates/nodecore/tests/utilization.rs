use nodecore::utilization::*;
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, io::Write};

fn rows(v: Value) -> BTreeMap<String, Row> {
    serde_json::from_value(v).unwrap()
}
fn reserved(v: Value) -> Reserved {
    serde_json::from_value(v).unwrap()
}
fn view<T: serde::Serialize>(v: T) -> Value {
    serde_json::to_value(v).unwrap()
}

#[test]
fn test_oversized_cpu_quota_gets_the_oversubscription_hint() {
    let d = tempfile::tempdir().unwrap();
    let work = d.path();
    let ids = ["w-0", "w-1", "w-2", "w-3"];
    let r = reserved(json!({"vcpu":1,"cpu_quota":1.0,"cpu_limit":1,"memory_mib":1024,"memory_limit_mib":1024}));
    let vms: Vec<_> = ids.iter().map(|id| (id.to_string(), r.clone())).collect();

    let mut cpu_us = 0i64;
    for i in 0..=20 {
        let t = 1_000_000.0 + 15.0 * i as f64;
        if i > 0 {
            cpu_us += if i >= 19 { 1_799_999 } else { 750_000 };
        }
        let mem = if i >= 19 { 220 } else { 200 };
        let snap: BTreeMap<_, _> = ids.iter().map(|id| (id.to_string(), json!([cpu_us, 0, i * 150, 0, mem, null]))).collect();
        append(work, t, &rows(json!(snap))).unwrap();
    }

    let s = read(work, 300.);
    let now = 1_000_300.0;
    let summary = view(fleet_utilization(&vms, &s, 300., now).unwrap().unwrap());
    let later = view(fleet_utilization(&vms, &s, 300., now + 3600.).unwrap().unwrap());

    assert_eq!(summary["vms_measured"], 4);
    assert_eq!(summary["window_s"], 300);
    assert_eq!(summary["cpu"]["quota"], 4.0);
    assert_eq!(summary["cpu"]["per_vm_p95"]["max"], 0.12);
    assert_eq!(summary["cpu"]["vms_under_20pct"], 4);
    assert_eq!(summary["memory"]["vms_under_20pct"], 0);
    let texts: Vec<&str> = summary["hints"].as_array().unwrap().iter().map(|v| v["text"].as_str().unwrap()).collect();
    assert!(texts.contains(&"cpuQuota 1.0, p95 0.12: consider 0.25"));
    assert!(texts.contains(&"memoryMiB 1024, peak resident 220 MiB: consider 512"));
    assert_eq!(summary["stale"], false);
    assert_eq!(later["stale"], true);
}

#[test]
fn utilization_json_keeps_the_spec_number_types() {
    let ids: Vec<_> = (0..64).map(|vm| format!("vm-{vm}")).collect();
    let samples: Vec<_> = (0..=20)
        .map(|i| {
            let resident = if i == 19 { 1490 } else { 640 };
            let v = ids.iter().map(|id| (id.clone(), json!([i * 1_800_000, 0, i * 150, 0, resident, null]))).collect::<BTreeMap<_, _>>();
            Sample { at: 1000.0 + 15.0 * f64::from(i), v: rows(json!(v)) }
        })
        .collect();
    let r = reserved(json!({"vcpu":1,"cpu_quota":1.0,"cpu_limit":1.0,"memory_mib":4096,"memory_limit_mib":4096}));
    let vms: Vec<_> = ids.iter().map(|id| (id.clone(), r.clone())).collect();
    let fleet = serde_json::to_string(&fleet_utilization(&vms, &samples, 300., 1300.).unwrap()).unwrap();
    let vm = serde_json::to_string(&vm_utilization("vm-0", &samples, 300., &r)).unwrap();
    for part in [r#""window_s":300"#, r#""vcpu":64"#, r#""quota":64.0"#, r#""guarantee_mib":262144"#,
                 r#""limit_mib":262144"#, r#""resident_mib":40960.0"#, r#""current":1.0"#, r#""suggested":0.25"#,
                 r#""current":4096"#, r#""suggested":2048"#] {
        assert!(fleet.contains(part), "{part} in {fleet}");
    }
    for part in [r#""window_s":300"#, r#""vcpu":1,"#, r#""guarantee_mib":4096"#, r#""limit_mib":4096"#] {
        assert!(vm.contains(part), "{part} in {vm}");
    }
}

#[test]
fn test_per_vm_view_rates_percentiles_and_throttling() {
    let d = tempfile::tempdir().unwrap();
    let work = d.path();
    let r = reserved(json!({"vcpu":2,"cpu_quota":0.5,"cpu_limit":1.0,"memory_mib":1024,"memory_limit_mib":1024}));

    let (mut cpu_us, mut thr_us, mut thr_nr) = (0i64, 0i64, 0i64);
    for i in 0..=20 {
        let t = 1_000_000.0 + 15.0 * i as f64;
        if i > 0 {
            if i >= 17 {
                cpu_us += 15_000_000;
                thr_us += 750_000;
                thr_nr += 75;
            } else {
                cpu_us += 3_000_000;
            }
        }
        let mem = if i >= 17 { 900 } else { 400 };
        append(work, t, &rows(json!({"w-0": [cpu_us, thr_us, i * 150, thr_nr, mem, null]}))).unwrap();
    }

    let s = read(work, 300.);
    let v = view(vm_utilization("w-0", &s, 300., &r).unwrap());
    let summary = view(fleet_utilization(&[("w-0".into(), r)], &s, 300., 1_000_300.0).unwrap().unwrap());
    for (k, x) in [
        ("quota", 0.5),
        ("limit", 1.),
        ("vcpu", 2.),
        ("used_1m", 1.),
        ("mean", 0.36),
        ("p50", 0.2),
        ("p95", 1.),
        ("max", 1.),
        ("p95_pct_of_quota", 200.),
        ("throttled_pct", 10.),
    ] {
        assert_eq!(v["cpu"][k].as_f64(), Some(x), "{k}");
    }
    assert_eq!(v["intervals"], 20);
    assert!(v["cpu"]["throttled_s"].as_f64().unwrap() > 0.);
    for (k, x) in [("resident_mib", 900.), ("max", 900.), ("p50", 400.)] {
        assert_eq!(v["memory"][k].as_f64(), Some(x), "{k}");
    }
    assert_eq!(v["under_20pct"], json!({"cpu":false,"memory":false}));
    let fields: Vec<(&str, &str)> = summary["hints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["field"].as_str().unwrap(), h["text"].as_str().unwrap()))
        .collect();
    assert!(fields.contains(&("cpuQuota", "cpuQuota 0.5, p95 1.00: consider 1.0")));
    assert!(fields.contains(&("cpuLimit", "cpuLimit 1.0, throttled in 10% of CPU periods: consider a higher cpuLimit")));
    assert_eq!(summary["cpu"]["vms_throttled"], 1);
}

#[test]
fn test_counter_reset_and_gaps_are_not_rates() {
    let d = tempfile::tempdir().unwrap();
    for (t, n) in [(100., 50000000), (115., 1000000), (130., 2500000), (400., 90000000)] {
        append(d.path(), t, &rows(json!({"v": [n, 0, 0, 0, 100, null]}))).unwrap();
    }
    let series = vm_series(&read(d.path(), 3600.), "v", f64::NEG_INFINITY);
    assert_eq!(series.rates.iter().map(|r| r.cores).collect::<Vec<_>>(), vec![0.1]);
    assert_eq!(series.resident.len(), 4);
}

#[test]
fn test_read_window_includes_one_baseline_and_skips_a_torn_line() {
    let d = tempfile::tempdir().unwrap();
    for i in 0..10 {
        append(d.path(), 1000. + 15. * i as f64, &rows(json!({"v": [i * 1000000, 0, 0, 0, 1, null]}))).unwrap();
    }
    fs::OpenOptions::new()
        .append(true)
        .open(folder(d.path()).join("current.jsonl"))
        .unwrap()
        .write_all(br#"{"at": 2000, "v": {"v""#)
        .unwrap();
    let s = read(d.path(), 60.);
    assert_eq!(s.iter().map(|s| s.at).collect::<Vec<_>>(), vec![1075., 1090., 1105., 1120., 1135.]);
    let r = reserved(json!({"vcpu":1,"cpu_quota":1,"cpu_limit":1,"memory_mib":128,"memory_limit_mib":128}));
    let v = view(vm_utilization("v", &s, 60., &r).unwrap());
    assert_eq!((v["window_s"].as_i64(), v["intervals"].as_i64()), (Some(60), Some(4)));
}

#[test]
fn test_no_samples_is_null() {
    assert!(read(tempfile::tempdir().unwrap().path(), 300.).is_empty());
    assert!(fleet_utilization(&[("w-0".into(), Reserved::default())], &[], 300., 0.).unwrap().is_none());
    assert!(vm_utilization("w-0", &[], 300., &Reserved::default()).is_none());
}

#[test]
fn two_segments_keep_strict_time_order_and_due_uses_the_sample_mtime() {
    let d = tempfile::tempdir().unwrap();
    let w = d.path();
    let sample = rows(json!({"vm-0": [0, 0, 0, 0, 4.0, null]}));
    for i in 0..300 {
        let t = 1_000_000. + i as f64 * 15.;
        assert!(due(w, t, 15.));
        append(w, t, &sample).unwrap();
        assert!(!due(w, t + 5., 15.));
        assert!(due(w, t - 1., 15.));
    }
    let files = folder(w);
    let mut names = fs::read_dir(&files).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["current.jsonl", "previous.jsonl"]);
    let lines = |name| fs::read_to_string(files.join(name)).unwrap().lines().count();
    let (current, previous) = (lines("current.jsonl"), lines("previous.jsonl"));
    assert!(current <= 120);
    assert_eq!(previous, 120);
    let s = read(w, 3600.);
    assert_eq!(s.len(), current + previous);
    assert!(s.windows(2).all(|p| p[0].at < p[1].at));
}
