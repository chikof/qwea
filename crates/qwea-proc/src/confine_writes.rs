use std::io;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux {
    use landlock::{
        ABI, AccessFs, CompatLevel, Compatible as _, Ruleset, RulesetAttr as _, RulesetCreated,
        RulesetCreatedAttr as _, RulesetError, RulesetStatus, path_beneath_rules,
    };

    use super::{PathBuf, io};

    /// Linux 6.2, the first that also covers `truncate`.
    const LEVEL: ABI = ABI::V3;

    fn ruleset() -> Result<RulesetCreated, RulesetError> {
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_write(LEVEL))?
            .create()
    }

    pub(super) fn supported() -> bool {
        ruleset().is_ok()
    }

    pub(super) fn confine(writable: &[PathBuf]) -> io::Result<()> {
        let status = ruleset()
            // A directory that does not exist is left out; so is what files cannot have.
            .map(|r| r.set_compatibility(CompatLevel::BestEffort))
            .and_then(|r| r.add_rules(path_beneath_rules(writable, AccessFs::from_write(LEVEL))))
            .and_then(RulesetCreated::restrict_self)
            .map_err(io::Error::other)?;
        if status.ruleset == RulesetStatus::NotEnforced {
            return Err(io::Error::other("Landlock is not enforced"));
        }
        Ok(())
    }
}

/// Whether [`confine_writes`] works on this system: Linux 6.2 or later with Landlock enabled.
#[must_use]
pub fn can_confine_writes() -> bool {
    #[cfg(target_os = "linux")]
    return linux::supported();
    #[cfg(not(target_os = "linux"))]
    false
}

/// From now on the calling thread, and what it executes, can change files only in `writable`:
/// create, write, truncate, rename, link and delete. Reading, running programs and the network
/// stay as they are. It cannot be undone, and set-user-ID programs lose their privileges.
///
/// # Errors
/// When the system does not support it; nothing is confined then.
pub fn confine_writes(writable: &[PathBuf]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return linux::confine(writable);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = writable;
        Err(io::Error::other("only supported on Linux"))
    }
}
