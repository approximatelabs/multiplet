//! One outbox call. The runtime writes `{client, call, args}` as JSON on stdin and passes
//! the outbox directory, then the guest paths of the writable volumes.
use harness::errors::{io, Error, Result};
use harness::outbox;
use std::io::{Read, Write};
use std::path::Path;

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes).map_err(|error| io(&error, Path::new("stdin")))?;
    let text = String::from_utf8(bytes).map_err(|error| Error::invalid(error.to_string()))?;
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let root = args.next().ok_or_else(|| Error::invalid("outbox_post: missing the outbox directory"))?;
    let mounts: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    let reply = outbox::accept(Path::new(&root), &text, &mounts)?;
    writeln!(std::io::stdout().lock(), "{}", serde_json::to_string(&reply)?).map_err(|error| io(&error, Path::new("stdout")))
}

fn main() -> std::process::ExitCode {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}
