//! Process helpers shared by the router's claude-cli backend and the agent harness.

mod confine_writes;
mod die_by;
mod kill_group;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod look_only;
mod scrub_claude_env;
mod set_non_dumpable;
mod terminate_group;

pub use confine_writes::{can_confine_writes, confine_writes};
pub use die_by::die_by;
pub use kill_group::kill_group;
pub use libc::{SIGKILL, SIGTERM, SIGUSR2};
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use look_only::look_only;
pub use scrub_claude_env::scrub_claude_env;
pub use set_non_dumpable::set_non_dumpable;
pub use terminate_group::terminate_group;

/// Not known on this system.
///
/// # Errors
/// Always.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub fn look_only(_: std::process::Command) -> std::io::Result<Option<std::process::ExitStatus>> {
    Err(std::io::ErrorKind::Unsupported.into())
}
