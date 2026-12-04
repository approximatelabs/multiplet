use multiplet_spec::hosted;
use std::io::{self, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [mode] if mode == "typescript" => io::stdout().lock().write_all(hosted::typescript().as_bytes())?,
        _ => {
            eprintln!("usage: export-spec typescript");
            std::process::exit(2);
        }
    }
    Ok(())
}
