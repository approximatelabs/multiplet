//! Enter a prepared cgroup and replace this process with the harness command.
use hostmisc::launcher;
use hostmisc::node::Node;

fn main() {
    let args = std::env::args_os().collect::<Vec<_>>();
    let handoff = std::env::var_os(launcher::HANDOFF_ENV);
    std::env::remove_var(launcher::HANDOFF_ENV);
    if let Err(stop) = launcher::run_os(&Node::from_env(), &args, handoff.as_deref()) {
        if let launcher::Stop::Failed(error) = &stop {
            eprintln!("{error}");
        }
        std::process::exit(stop.code());
    }
}
