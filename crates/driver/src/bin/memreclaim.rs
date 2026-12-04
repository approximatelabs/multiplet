//! The memory reclaimer daemon: `memreclaim <platform.json>`.
use driver::memreclaim::{run_forever, Env, Error};
use std::io::Write;
use std::path::PathBuf;

fn main() {
    let result = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| Error::value("usage: memreclaim <platform.json>"))
        .and_then(|config| run_forever(&config, Env::default()));
    if let Err(error) = result {
        let printed = writeln!(std::io::stderr(), "{}: {}", error.class, error.text);
        std::process::exit(if printed.is_ok() { 1 } else { 120 });
    }
}
