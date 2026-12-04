fn main() -> std::process::ExitCode {
    if std::env::args_os().skip(1).collect::<Vec<_>>() != ["--worker"] {
        eprintln!("usage: image_validation_worker --worker (an image on stdin; run by the node, not by hand)");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::from(nodecore::image_validation::worker(
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
    ) as u8)
}
