use qwea_proc::{SIGKILL, kill_group};

/// Kills a process group when dropped, so a cancelled turn or a command that left background
/// processes behind cannot leak them.
#[derive(Debug)]
pub(crate) struct GroupGuard(pub(crate) u32);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        // ESRCH: the group is already empty.
        let _ = kill_group(self.0, SIGKILL);
    }
}
