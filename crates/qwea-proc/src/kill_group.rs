//! Signalling a whole process group, which `std` and `tokio` do not offer.
#![allow(unsafe_code)]

use std::io;

/// Send `signal` to every process in group `pgid` (a child started with `process_group(0)`
/// leads the group whose id is its pid).
///
/// # Errors
/// `InvalidInput` for a group id of 0 or 1 (never signalled), else the OS error from `killpg`.
pub fn kill_group(pgid: u32, signal: libc::c_int) -> io::Result<()> {
    let pgid = libc::pid_t::try_from(pgid).map_err(io::Error::other)?;
    if pgid <= 1 {
        // 0 is our own group and 1 would mean init's: never signal either.
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // SAFETY: `killpg` takes two plain integers and touches no memory of ours.
    let rc = unsafe { libc::killpg(pgid, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
