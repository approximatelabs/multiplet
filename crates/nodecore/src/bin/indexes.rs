fn main() -> std::process::ExitCode {
    let result = std::env::args_os()
        .nth(1)
        .ok_or_else(|| nodecore::Error::index("missing store root argument"))
        .and_then(|root| nodecore::indexes::build(std::path::Path::new(&root)));
    match result {
        Ok(held) => {
            println!("control.sqlite: lookup indexes in place (writer lock held {held:.2}s)");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}: {e}", e.class);
            std::process::ExitCode::FAILURE
        }
    }
}
