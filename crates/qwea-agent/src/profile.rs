use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::mode::Mode;
use crate::tool::Tool;

/// The parts of the harness that can be tuned for a model: prompts, tool descriptions and
/// limits. It holds nothing about approvals, the sandbox, keys or where data goes, and a file
/// that names such a thing is refused, so a tuned profile cannot loosen them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Profile {
    /// Mode prompts to use instead of the built-in ones, by mode name.
    pub prompts: BTreeMap<Box<str>, Box<str>>,
    /// Tool descriptions to use instead of the built-in ones, by tool name.
    pub tools: BTreeMap<Box<str>, Box<str>>,
    /// Limits of the `bash` tool.
    pub bash: BashLimits,
    /// The conversation is compacted when it fills this much of the context window, in percent.
    pub compact_at: u64,
}

/// How much of a command's output the model gets, in bytes. The rest is cut from the middle and
/// saved to a file.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct BashLimits {
    /// Of stdout.
    pub stdout: usize,
    /// Of stderr.
    pub stderr: usize,
    /// Of stdout when the command failed.
    pub failed_stdout: usize,
    /// Of stderr when the command failed.
    pub failed_stderr: usize,
}

impl Default for BashLimits {
    fn default() -> Self {
        Self {
            stdout: 16 * 1024,
            stderr: 8 * 1024,
            failed_stdout: 16 * 1024,
            failed_stderr: 8 * 1024,
        }
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            prompts: BTreeMap::new(),
            tools: BTreeMap::new(),
            bash: BashLimits::default(),
            compact_at: 75,
        }
    }
}

impl Profile {
    /// Read a TOML profile. What it leaves out keeps the built-in value.
    ///
    /// # Errors
    /// The reason, for text that is not a valid profile.
    pub fn parse(text: &str) -> Result<Self, String> {
        let p: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        if let Some(m) = p.prompts.keys().find(|m| m.parse::<Mode>().is_err()) {
            return Err(format!("no mode `{m}`"));
        }
        if let Some(t) = p.tools.keys().find(|t| Tool::by_name(t).is_none()) {
            return Err(format!("no tool `{t}`"));
        }
        if !(20..=90).contains(&p.compact_at) {
            return Err("compact_at must be from 20 to 90".to_owned());
        }
        let b = p.bash;
        if [b.stdout, b.stderr, b.failed_stdout, b.failed_stderr]
            .iter()
            .any(|n| !(256..=1024 * 1024).contains(n))
        {
            return Err("bash limits must be from 256 to 1048576".to_owned());
        }
        Ok(p)
    }
}

#[cfg(test)]
mod test {
    use super::Profile;

    #[test]
    fn missing_values_are_the_built_in_ones() {
        assert_eq!(Profile::parse(""), Ok(Profile::default()));
        let p = Profile::parse("[bash]\nfailed_stdout = 4096\n[tools]\nread = \"x\"").expect("ok");
        assert_eq!((p.bash.failed_stdout, p.bash.stdout), (4096, 16384));
        assert_eq!(p.tools.get("read").map(|t| &**t), Some("x"));
    }

    #[test]
    fn a_profile_cannot_name_anything_else() {
        for bad in [
            "approval = \"yes\"",
            "sandbox = false",
            "allow_write = [\"/\"]",
            "[bash]\nsandbox = false",
            "[tools]\nshell = \"x\"",
            "[prompts]\nroot = \"x\"",
            "compact_at = 99",
            "[bash]\nstdout = 1",
        ] {
            assert!(Profile::parse(bad).is_err(), "{bad}");
        }
    }
}
