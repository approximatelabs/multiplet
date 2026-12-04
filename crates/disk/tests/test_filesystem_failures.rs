mod common;
use common::Node;
use multiplet_disk::{disk_quota::{self, Backend}, system};
use serde_json::json;


#[test]
fn copy_and_directory_failures_preserve_data_integrity() {
    let temp = tempfile::tempdir().unwrap();
    if std::env::var_os("DISK_FAULT_CHILD").is_none() {
        let library = temp.path().join("fault.so");
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/disk_fault.c");
        assert!(std::process::Command::new("cc").args(["-shared","-fPIC","-o"]).arg(&library).arg(source).arg("-ldl").status().unwrap().success());
        assert!(std::process::Command::new(std::env::current_exe().unwrap()).env("LD_PRELOAD",library).env("DISK_FAULT_CHILD","1").status().unwrap().success());
        return;
    }
    std::env::set_var("DISK_MKDIR_DOT","1");
    let error=system::mkdir_p(std::path::Path::new(".")).unwrap_err();
    std::env::remove_var("DISK_MKDIR_DOT");
    assert_eq!(error.errno(), Some(libc::ENOENT));
    let root = temp.path();
    let src = root.join("source");
    let dst = root.join("target");
    std::fs::write(&src,"complete").unwrap();
    let images = multiplet_disk::images::Images::default();
    let trace = root.join("trace");
    std::env::set_var("DISK_COPY_TRACE",&trace);
    for (fault, completed, published) in [
        ("file", &["file"][..], false),
        ("directory", &["file", "rename", "directory"][..], true),
        ("rename", &["file", "rename"][..], false),
    ] {
        std::env::set_var("DISK_COPY_FAULT",fault);
        let err = images.copy_atomic(&src,&dst,10.).unwrap_err();
        std::env::remove_var("DISK_COPY_FAULT");
        assert_eq!(err.errno(), Some(libc::EIO));
        assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().collect::<Vec<_>>(), completed);
        assert_eq!(dst.exists(), published);
        assert!(!std::fs::read_dir(root).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "partial")));
        std::fs::remove_file(&trace).unwrap();
        if dst.exists() {std::fs::remove_file(&dst).unwrap();}
    }
    // Two copies to one target at once: each cp reads a FIFO, so both are held with their
    // own temporaries open until this test writes them.
    let fifos = ["one", "two"].map(|name| root.join(format!("{name}.fifo")));
    for fifo in &fifos {
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }
    let partials = || std::fs::read_dir(root).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "partial")).count();
    let answers = std::thread::scope(|s| {
        let copies = fifos.clone().map(|fifo| { let (images, dst) = (&images, &dst); s.spawn(move || images.copy_atomic(&fifo, dst, 10.).unwrap()) });
        let writers = fifos.clone().map(|fifo| std::fs::OpenOptions::new().write(true).open(fifo).unwrap()); // both cp are reading
        assert_eq!(partials(), 2);
        for mut writer in writers { std::io::Write::write_all(&mut writer, b"complete").unwrap(); }
        // Each copy then opens its source once more (to drop its cache): let it, once its cp
        // (whose arguments name the FIFO) is gone.
        for fifo in &fifos {
            common::imagesys::wait_for_no_process_naming(fifo);
            drop(std::fs::OpenOptions::new().write(true).open(fifo).unwrap());
        }
        copies.map(|copy| copy.join().unwrap())
    });
    assert_eq!(answers, [true, true]);
    assert_eq!(std::fs::read(&dst).unwrap(),b"complete");
    let walk=root.join("walk");let nested=walk.join("requests");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("only"),vec![120;8192]).unwrap();
    std::env::set_var("DISK_SCAN_FAULT",&walk);
    let mut fd = None;
    let err = disk_quota::label_tree(&walk,1,&[],Some(&mut |top,_,_| {fd.get_or_insert(top); Ok(false)})).unwrap_err();
    assert_eq!(err.errno(), Some(libc::EIO));
    std::env::set_var("DISK_SCAN_FAULT", &nested);
    let expected = {
        use std::os::unix::fs::MetadataExt;
        (std::fs::symlink_metadata(&nested).unwrap().blocks()
            + std::fs::symlink_metadata(nested.join("only")).unwrap().blocks())
            * 512
    };
    assert_eq!(serde_json::to_value(disk_quota::growth_parts(&walk).unwrap()).unwrap()["captures"].as_u64(), Some(expected));
    std::env::remove_var("DISK_SCAN_FAULT");
    let node=Node::new();
    let fleet = node.work("f");
    let spec = common::spec(1, json!({}));
    node.quotas.admit("f",&fleet,&spec,&[]).unwrap();
    node.xfs.state.lock().unwrap().assigned.insert(fleet.join("vms/vm-0").to_string_lossy().into_owned(),0.into());
    node.xfs.take_calls();
    std::env::set_var("DISK_SCAN_FAULT",fleet.join("vms"));
    let error = node.quotas.admit("f",&fleet,&spec,&[]).unwrap_err();
    std::env::remove_var("DISK_SCAN_FAULT");
    assert_eq!(error.errno(), Some(libc::EIO));
    assert!(!node.xfs.take_calls().iter().any(|call| call[0] == "assign"));
    // A pass whose fleet passed a growth step walks it, then waits for the quota lock held
    // here: a second start meanwhile is refused.
    let registry = node.quotas.registry().unwrap();
    let overhead = common::id(&registry.fleets["f"], "overhead");
    node.xfs.set_usage(overhead, 10i128.pow(15), 10);
    let usage = node.xfs.report().unwrap();
    let held = common::hold(&node.quotas.root.join("lock"));
    let first=disk_quota::start_growth_pass(&node.quotas,registry.clone(),usage.clone()).unwrap();
    let second=disk_quota::start_growth_pass(&node.quotas,registry,usage).unwrap();
    assert!(first.as_ref().unwrap().is_alive());
    drop(held);
    disk_quota::join_growth_pass();
    assert!(first.is_some());
    assert!(second.is_none());
}
