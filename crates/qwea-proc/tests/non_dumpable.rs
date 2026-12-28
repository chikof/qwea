//! Own binary: the test marks the whole test process non-dumpable.
#![cfg(target_os = "linux")]
#![allow(unsafe_code)]

use std::process::Command;

/// Whether a child shell can read this process's environment.
fn child_reads_parent_environ() -> bool {
    Command::new("sh")
        .args(["-c", "cat /proc/$PPID/environ >/dev/null"])
        .status()
        .expect("sh runs")
        .success()
}

#[test]
fn child_cannot_read_environ_after_set_non_dumpable() {
    // root reads every /proc file; there is nothing to prove.
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    assert!(child_reads_parent_environ(), "control: readable before");
    qwea_proc::set_non_dumpable().expect("prctl");
    // SAFETY: `prctl(PR_GET_DUMPABLE)` takes no pointers.
    assert_eq!(unsafe { libc::prctl(libc::PR_GET_DUMPABLE) }, 0);
    assert!(!child_reads_parent_environ(), "refused after");
}
