//! Hiding the process's own `/proc/<pid>` files from its children.
#![allow(unsafe_code)]

use std::io;

/// Mark this process non-dumpable (Linux `PR_SET_DUMPABLE` 0; a no-op elsewhere).
///
/// `/proc/<pid>/environ` and friends of a non-dumpable process belong to root, so other
/// processes of the same user, such as a shell the process started, cannot read them. The cost:
/// no core dumps and no same-user debugger attach. The mark is inherited by `fork` and reset by
/// `exec`, so children start dumpable but cannot reach this process.
///
/// # Errors
/// The OS error from `prctl`.
#[cfg(target_os = "linux")]
pub fn set_non_dumpable() -> io::Result<()> {
    // SAFETY: `prctl(PR_SET_DUMPABLE, 0, ..)` takes plain integers (all `unsigned long`, as the variadic ABI reads them) and touches no memory of ours.
    let rc = unsafe {
        libc::prctl(
            libc::PR_SET_DUMPABLE,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Mark this process non-dumpable (Linux `PR_SET_DUMPABLE` 0; a no-op elsewhere).
///
/// # Errors
/// Never fails off Linux.
#[cfg(not(target_os = "linux"))]
pub fn set_non_dumpable() -> io::Result<()> {
    Ok(())
}
