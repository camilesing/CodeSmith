fn main() -> std::process::ExitCode {
    // Rust ignores SIGPIPE, so a write into a closed pipe (`codesmith
    // completion bash | head -1`) surfaces as EPIPE and `println!` panics —
    // exit 101 and a crash log for the Unix-normal way to be cancelled (IT
    // round 1, BUG-NFR-01). Restore the default: the process ends quietly
    // on SIGPIPE, like every other filter in a pipeline.
    #[cfg(unix)]
    // SAFETY: `signal(2)` is async-signal-safe, and nothing else runs yet.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    codesmith_cli::run_cli()
}
