use std::fmt;
use std::str::FromStr;

use crate::mode::Mode;

/// An output style: a fixed block the system prompt gains after the mode prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// Short answers: no filler, hedging or recap.
    Terse,
    /// Smallest complete change; code and orchestrate modes only.
    Minimal,
}

impl Style {
    /// Every style, in the order their blocks appear in the prompt.
    const ALL: [Self; 2] = [Self::Terse, Self::Minimal];

    const fn bit(self) -> u8 {
        1 << self as u8
    }

    fn block(self) -> &'static str {
        match self {
            Self::Terse => include_str!("../prompts/style_terse.md"),
            Self::Minimal => include_str!("../prompts/style_minimal.md"),
        }
    }

    fn applies_to(self, mode: Mode) -> bool {
        self != Self::Minimal || mode != Mode::Chat
    }
}

/// The text is not a [`Style`] name, or not a comma-separated list of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected terse, minimal or off")]
pub struct ParseStyleError;

impl FromStr for Style {
    type Err = ParseStyleError;

    fn from_str(s: &str) -> Result<Self, ParseStyleError> {
        match s {
            "terse" => Ok(Self::Terse),
            "minimal" => Ok(Self::Minimal),
            _ => Err(ParseStyleError),
        }
    }
}

impl fmt::Display for Style {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Terse => "terse",
            Self::Minimal => "minimal",
        })
    }
}

/// The set of enabled [`Style`]s. Empty by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Styles(u8);

impl Styles {
    /// Whether `s` is enabled.
    #[must_use]
    pub const fn contains(self, s: Style) -> bool {
        self.0 & s.bit() != 0
    }

    /// Whether no style is enabled.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The blocks that apply in `mode`, each preceded by a blank line.
    pub(crate) fn prompt(self, mode: Mode) -> String {
        Style::ALL
            .into_iter()
            .filter(|&s| self.contains(s) && s.applies_to(mode))
            .fold(String::new(), |mut out, s| {
                out.push_str("\n\n");
                out.push_str(s.block().trim_end());
                out
            })
    }
}

impl From<Style> for Styles {
    fn from(s: Style) -> Self {
        Self(s.bit())
    }
}

impl FromIterator<Style> for Styles {
    fn from_iter<I: IntoIterator<Item = Style>>(iter: I) -> Self {
        Self(iter.into_iter().fold(0, |bits, s| bits | s.bit()))
    }
}

/// A comma-separated list of style names, or `off` for none.
impl FromStr for Styles {
    type Err = ParseStyleError;

    fn from_str(s: &str) -> Result<Self, ParseStyleError> {
        if s == "off" {
            return Ok(Self::default());
        }
        s.split(',').map(str::parse).collect()
    }
}

impl fmt::Display for Styles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("off");
        }
        let mut names = Style::ALL.into_iter().filter(|&s| self.contains(s));
        if let Some(first) = names.next() {
            write!(f, "{first}")?;
        }
        names.try_for_each(|s| write!(f, ",{s}"))
    }
}

#[cfg(test)]
mod test {
    use super::{Style, Styles};
    use crate::mode::Mode;

    #[test]
    fn parse_display_and_blocks() {
        let both: Styles = "minimal,terse".parse().expect("list");
        assert_eq!(both.to_string(), "terse,minimal");
        assert_eq!(both.to_string().parse(), Ok(both));
        assert_eq!("off".parse(), Ok(Styles::default()));
        assert_eq!(Styles::default().to_string(), "off");
        for bad in ["", "terse,", "Terse", "off,terse", "terse minimal"] {
            assert!(bad.parse::<Styles>().is_err(), "{bad:?}");
        }
        assert!(both.contains(Style::Terse) && both.contains(Style::Minimal));
        let p = both.prompt(Mode::Code);
        assert!(p.find("Style: terse").expect("terse") < p.find("Style: minimal").expect("min"));
        assert!(!both.prompt(Mode::Chat).contains("Style: minimal"));
        assert!(Styles::default().prompt(Mode::Code).is_empty());
    }
}
