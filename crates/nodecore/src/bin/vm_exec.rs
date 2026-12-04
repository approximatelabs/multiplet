use nodecore::{
    authority::NodeHost,
    image_validation::NativeWorker,
    vm_exec::{self, Bounds, NodeExecutor},
};
use std::path::Path;

fn run() -> kernel::Result<()> {
    let bindings = std::env::args_os().nth(1).ok_or_else(|| kernel::Error::invalid("usage: vm_exec BINDINGS"))?;
    vm_exec::scope_meter(Path::new(&bindings));
    let executable = std::env::current_exe()?;
    let host = NodeExecutor { authority: Box::new(NodeHost), image_worker: NativeWorker::beside(&executable)? };
    // The harness's log bounds (drivers/host/log_bounds).
    let bounds = Bounds { execution_tail_bytes: 64 * 1024, executions_kept_whole: 64 };
    vm_exec::main(&host, Path::new(&bindings), &mut std::io::stdin().lock(), &mut std::io::stdout().lock(), &bounds)
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}
