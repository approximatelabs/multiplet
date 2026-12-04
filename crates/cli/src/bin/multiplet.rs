use multiplet_cli::run_os;

extern "C" fn interrupted(_: libc::c_int) {
    // Streaming loops handle interrupts explicitly; an uncaught SIGINT either exits 130
    // or prints `SignalInterrupt` and re-raises SIGINT so pipe consumers see the signal.
    unsafe {
        if multiplet_cli::commands::catching_interrupt() {
            libc::_exit(130);
        }
        multiplet_cli::transfer::interrupt_pull();
        let message = b"SignalInterrupt\n";
        libc::write(libc::STDERR_FILENO, message.as_ptr().cast(), message.len());
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::raise(libc::SIGINT);
    }
}

fn main() -> std::process::ExitCode {
    let argv = std::env::args_os().skip(1).collect::<Vec<_>>();
    unsafe {
        let mut previous = std::mem::zeroed();
        if libc::sigaction(libc::SIGINT, std::ptr::null(), &mut previous) == 0
            && previous.sa_sigaction == libc::SIG_DFL
        {
            libc::signal(libc::SIGINT, interrupted as *const () as libc::sighandler_t);
        }
    }
    std::process::ExitCode::from(run_os(&argv) as u8)
}
