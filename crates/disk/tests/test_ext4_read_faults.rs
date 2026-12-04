use std::path::Path;
#[test]
fn ext4_read_and_cache_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    if std::env::var_os("CLOSE_TEST_CHILD").is_none() {
        let lib = temp.path().join("close.so");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/disk_fault.c");
        assert!(std::process::Command::new("cc").args(["-shared","-fPIC","-o"]).arg(&lib).arg(source).arg("-ldl").status().unwrap().success());
        assert!(std::process::Command::new(std::env::current_exe().unwrap()).env("LD_PRELOAD",lib).env("CLOSE_TEST_CHILD","1").status().unwrap().success());
        return;
    }
    use multiplet_disk::ext4::read_file;
    let scratch=tempfile::tempdir().unwrap();
    let path=scratch.path().join("disk");
    let read = |name: &str| read_file(&path, name, 1 << 20);
    for name in ["indirect", "unwritten", "indexed"] {
        let image = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/data/{name}.ext4.gz"));
        assert!(std::process::Command::new("gzip").arg("-dc").arg(image)
            .stdout(std::fs::File::create(&path).unwrap()).status().unwrap().success());
        match name {
            "indirect" => assert_eq!(read("/data").unwrap().len(), 25_600),
            "unwritten" => assert_eq!(read("/data").unwrap(), vec![0; 4096]),
            _ => assert_eq!(read("/file-100").unwrap_err().errno(), Some(libc::EBADMSG)),
        }
    }
    std::env::set_var("DISK_SHORT_SUPERBLOCK","1");
    assert_eq!(read("/data").unwrap_err().errno(), Some(libc::EIO));
    std::env::remove_var("DISK_SHORT_SUPERBLOCK");
    std::fs::write(&path,b"short").unwrap();
    let trace=scratch.path().join("advice");
    std::env::set_var("DISK_CACHE_ADVICE",&trace);
    let result=read("/data");
    std::env::remove_var("DISK_CACHE_ADVICE");
    assert_eq!(result.unwrap_err().errno(), Some(libc::EUCLEAN));
    assert_eq!(std::fs::read(trace).unwrap().len(), 1);
}
