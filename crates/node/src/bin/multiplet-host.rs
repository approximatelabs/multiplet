fn main() {
    if let Err(err) = node::host_service::main(&std::env::args_os().collect::<Vec<_>>()) {
        eprintln!("multiplet-host: {}: {err}", err.class);
        std::process::exit(1);
    }
}
