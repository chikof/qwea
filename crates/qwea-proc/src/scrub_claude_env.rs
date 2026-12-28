//! Keeping the `claude` binary on the operator's own subscription login.

/// Removed from the child's environment, so the CLI uses the operator's own subscription login
/// and cannot be pointed back at this router or at another provider. Prefixes end in `_`.
/// `CLAUDE_CODE_OAUTH_TOKEN` is the operator's own credential and is kept.
const SCRUBBED_ENV: &[&str] = &[
    "ANTHROPIC_",
    "CLAUDE_CODE_API_BASE_URL",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
    "CLAUDE_CODE_GATEWAY_",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
];

fn scrubbed(name: &[u8]) -> bool {
    SCRUBBED_ENV.iter().any(|s| {
        let s = s.as_bytes();
        if s.ends_with(b"_") {
            name.starts_with(s)
        } else {
            name == s
        }
    })
}

/// Remove every `SCRUBBED_ENV` variable of this process from `cmd`'s environment.
pub fn scrub_claude_env(cmd: &mut tokio::process::Command) {
    for (k, _) in std::env::vars_os() {
        if scrubbed(k.as_encoded_bytes()) {
            cmd.env_remove(k);
        }
    }
}

#[cfg(test)]
mod test {
    use super::scrubbed;

    #[test]
    fn env_scrub_keeps_harmless_and_own_credential() {
        for drop in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_API_BASE_URL",
            "CLAUDE_CODE_CUSTOM_OAUTH_URL",
            "CLAUDE_CODE_GATEWAY_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
        ] {
            assert!(scrubbed(drop.as_bytes()), "{drop}");
        }
        for keep in [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_POWERSHELL_TOOL",
            "CLAUDE_CODE_USE_BEDROCKX",
            "PATH",
        ] {
            assert!(!scrubbed(keep.as_bytes()), "{keep}");
        }
    }
}
