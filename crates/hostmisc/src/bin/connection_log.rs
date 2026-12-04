//! `connection_log <source network> <log>` (connection_log::main_os).

fn main() {
    let argv: Vec<_> = std::env::args_os().collect();
    if let Err(error) = hostmisc::connection_log::main_os(&argv, &nodecore::exposure::own_addresses()) {
        eprintln!("connection_log: {error}");
        std::process::exit(1);
    }
}
