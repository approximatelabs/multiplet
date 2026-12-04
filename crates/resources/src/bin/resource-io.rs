//! Standalone processes started by the resource manager.
use multiplet_kernel::fs as kfs;
use resources::{reclaim_worker, system, Error, Result};
use std::{fs::OpenOptions, io::Write, path::Path};

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let missing = || Error::invalid("missing resource-io argument");
    let utf8 = |text: &std::ffi::OsString| text.to_str().ok_or_else(|| Error::invalid("path is not UTF-8")).map(str::to_owned);
    match args.first().and_then(|s| s.to_str()) {
        Some("reload-admission") => {
            let usage = || Error::invalid("usage: resource-io reload-admission PLATFORM [--apply [--worker EXECUTABLE]]");
            let [_, platform, flags @ ..] = args.as_slice() else { return Err(usage()); };
            let (apply, worker) = match flags {
                [] => (false, system::resource_worker()),
                [flag] if flag == "--apply" => (true, system::resource_worker()),
                [flag, option, worker] if flag == "--apply" && option == "--worker" => (true, worker.into()),
                _ => return Err(usage()),
            };
            resources::admission_reload::run(Path::new(platform), &worker, apply)
        }
        Some("admission") => {
            resources::admission::main(Path::new(args.get(1).ok_or_else(missing)?),
            )
        }
        Some("retire") if args.get(1).is_some_and(|s| s == "--drain") => {
            reclaim_worker::drain(&args[2..], reclaim_worker::DRAIN_TIMEOUT_S).map(drop)
        }
        Some("retire") => reclaim_worker::reclaim(&args[1..]),
        Some("write") => {
            let path = kfs::normalize(Path::new(args.get(1).ok_or_else(missing)?));
            let value = args.get(2).ok_or_else(missing)?;
            std::fs::write(&path, utf8(value)?).map_err(|e| multiplet_kernel::Error::os(&e, Some(&path)))?;
            Ok(())
        }
        Some("reclaim") => {
            let path = Path::new(args.get(1).ok_or_else(missing)?);
            let value = args.get(2).ok_or_else(missing)?;
            OpenOptions::new()
                .write(true)
                .open(path)?
                .write(utf8(value)?.as_bytes())?;
            Ok(())
        }
        _ => Err(missing()),
    }
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
