//! `multiplet-nfs-sealed STATE CONF` (root): the sealed start of a fleet's file server.

use multiplet_disk::exports::sealed::Sealed;
use std::path::Path;

fn main() {
    let arguments: Vec<_> = std::env::args_os().collect();
    if arguments.len() < 3 {
        eprintln!("multiplet-nfs-sealed: usage: multiplet-nfs-sealed STATE CONF");
        std::process::exit(1);
    }
    if let Err(error) = Sealed::default().enter(Path::new(&arguments[1]), &arguments[2]) {
        eprintln!("multiplet-nfs-sealed: {error}");
    }
    std::process::exit(1);
}
