//! Enter a prepared cgroup and exec under the node authority gate.
use hostmisc::launcher;
use hostmisc::node::Node;

fn main() {
    let argv: Vec<_> = std::env::args_os().collect();
    let handoff = std::env::var_os(launcher::HANDOFF_ENV);
    std::env::remove_var(launcher::HANDOFF_ENV);
    if let Err(stop) = launcher::run_os(&Node::from_env(), &argv, handoff.as_deref()) {
        if let launcher::Stop::Failed(error) = &stop {
            eprintln!("launcher: {error}");
        }
        std::process::exit(stop.code());
    }
}
