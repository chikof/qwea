//! Ending like a child did.
#![allow(unsafe_code)]

/// End this process by `signal`, so that whoever waits for it sees that signal. One that does not
/// end a process gives the exit code a shell would.
pub fn die_by(signal: libc::c_int) -> ! {
    // SAFETY: both take plain integers, and no handler of ours is involved.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
    std::process::exit(128 + signal)
}
