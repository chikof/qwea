//! Ending a child and everything it started.

use std::time::Duration;

use crate::kill_group;

/// End the run: SIGTERM the group, give the leader `grace` to exit, then SIGKILL
/// the group so nothing it started (tool shells, MCP servers) outlives the request.
/// A group id is not reused while any member lives; ESRCH means the group is empty.
/// shortcut: if the group is already empty and the pid was recycled into a new group
/// in the instant since the leader was reaped, this would signal that group; it needs a
/// full pid-counter wrap in milliseconds. Upgrade to `waitid(WNOWAIT)` if that matters.
pub async fn terminate_group(child: &mut tokio::process::Child, pgid: u32, grace: Duration) {
    if child.id().is_some() {
        if let Err(e) = kill_group(pgid, libc::SIGTERM) {
            tracing::debug!(error = %e, "SIGTERM claude process group");
        }
        let _ = tokio::time::timeout(grace, child.wait()).await;
    }
    if let Err(e) = kill_group(pgid, libc::SIGKILL)
        && e.raw_os_error() != Some(libc::ESRCH)
    {
        tracing::debug!(error = %e, "SIGKILL claude process group");
    }
    let _ = child.wait().await;
}
