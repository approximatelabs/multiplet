use std::{ffi::OsString, io, path::Path};

fn run(args: &[OsString]) -> io::Result<()> {
    let [confdir, listen, port] = args else {
        return Err(io::Error::other(
            "usage: multiplet-egress CONFDIR LISTEN_HOST PORT",
        ));
    };
    let listen = listen
        .to_str()
        .ok_or_else(|| io::Error::other("invalid listen address"))?;
    let port = port
        .to_str()
        .and_then(|text| text.parse::<u16>().ok())
        .ok_or_else(|| io::Error::other("invalid listen port"))?;
    network::native_proxy::run(Path::new(confdir), listen, port)
}

fn main() {
    if let Err(error) = run(&std::env::args_os().skip(1).collect::<Vec<_>>()) {
        eprintln!("multiplet-egress: {error}");
        std::process::exit(1);
    }
}
