use std::fmt;
use std::path::Path;
use std::str::FromStr;

use crate::profile::Profile;
use crate::style::Styles;
use crate::tool::Tool;

/// What the agent is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// One to one conversation without tools.
    Chat,
    /// Coding agent with file and shell tools.
    Code,
    /// Coordinator that delegates to sub-agents.
    Orchestrate,
}

/// The text is not a [`Mode`] name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected chat, code or orchestrate")]
pub struct ParseModeError;

impl FromStr for Mode {
    type Err = ParseModeError;

    fn from_str(s: &str) -> Result<Self, ParseModeError> {
        match s {
            "chat" => Ok(Self::Chat),
            "code" => Ok(Self::Code),
            "orchestrate" => Ok(Self::Orchestrate),
            _ => Err(ParseModeError),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Chat => "chat",
            Self::Code => "code",
            Self::Orchestrate => "orchestrate",
        })
    }
}

impl Mode {
    /// The tools this mode offers the model.
    #[must_use]
    pub fn tools(self) -> &'static [Tool] {
        match self {
            Self::Chat => &[],
            Self::Code => &[
                Tool::Read,
                Tool::Write,
                Tool::Edit,
                Tool::Bash,
                Tool::Grep,
                Tool::Glob,
                Tool::WebFetch,
                Tool::Tasks,
            ],
            Self::Orchestrate => &[
                Tool::Read,
                Tool::Bash,
                Tool::Grep,
                Tool::Glob,
                Tool::WebFetch,
                Tool::Tasks,
                Tool::SpawnAgent,
            ],
        }
    }

    /// The part of the system prompt that is the same in every directory and on every day.
    pub(crate) fn prompt(self, styles: Styles, profile: &Profile) -> String {
        let base = match self {
            Self::Chat => include_str!("../prompts/chat.md"),
            Self::Code => include_str!("../prompts/code.md"),
            Self::Orchestrate => include_str!("../prompts/orchestrate.md"),
        };
        let base = profile.prompts.get(&*self.to_string()).map_or(base, |p| p);
        format!("{}{}", base.trim_end(), styles.prompt(self))
    }

    /// System prompt: the mode prompt, the blocks of `styles` that apply, then, in code and
    /// orchestrate modes, the `instructions`, the directory and the date. The date changes
    /// daily, so it comes last and keeps the rest a stable prefix for caching.
    #[must_use]
    pub fn system_prompt(
        self,
        styles: Styles,
        profile: &Profile,
        instructions: &str,
        cwd: &Path,
        today: jiff::civil::Date,
    ) -> String {
        let prompt = self.prompt(styles, profile);
        match self {
            Self::Chat => prompt,
            Self::Code | Self::Orchestrate => format!(
                "{prompt}{instructions}\n\nWorking directory: {}\nToday: {today}",
                cwd.display()
            ),
        }
    }
}

#[cfg(test)]
mod test {
    use std::path::Path;

    use super::Mode;
    use crate::profile::Profile;
    use crate::style::Styles;

    #[test]
    fn parse_display_and_prompt() {
        for m in [Mode::Chat, Mode::Code, Mode::Orchestrate] {
            assert_eq!(m.to_string().parse(), Ok(m));
        }
        assert!("Chat".parse::<Mode>().is_err());
        let today = jiff::civil::date(2026, 11, 1);
        let mut p = Profile::default();
        let chat = Mode::Chat.system_prompt(Styles::default(), &p, "RULES", Path::new("/w"), today);
        assert!(!chat.contains("Working directory") && !chat.contains("RULES"));
        let code = Mode::Code.system_prompt(Styles::default(), &p, "RULES", Path::new("/w"), today);
        p.prompts.insert("code".into(), "TUNED\n".into());
        assert_eq!(Mode::Code.prompt(Styles::default(), &p), "TUNED");
        assert!(code.contains("RULES"));
        assert!(code.ends_with("Working directory: /w\nToday: 2026-11-01"));
        assert!(Mode::Chat.tools().is_empty());
        assert_eq!(Mode::Code.tools().len(), 8);
        assert!(!Mode::Orchestrate.tools().contains(&crate::Tool::Edit));
    }
}
