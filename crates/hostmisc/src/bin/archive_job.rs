//! `archive_job pack <job>`: the packer a pack's supervisor starts (archive_job::main_os).

fn main() {
    let argv: Vec<_> = std::env::args_os().skip(1).collect();
    std::process::exit(hostmisc::archive_job::main_os(&argv));
}
