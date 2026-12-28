//! The branch and the changes of the working directory, for the status line.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use qwea_agent::Sandbox;
use tokio::process::Command;

use super::look::clean;

/// Longest one `git` lookup may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(2);

/// What `git` says about the working directory, for the status line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GitInfo {
    /// Current branch (`HEAD` when detached).
    pub(super) branch: String,
    /// Untracked files.
    pub(super) untracked: usize,
    /// Changed tracked files.
    pub(super) modified: usize,
}

/// Branch and change counts from `git status --porcelain -b`; `None` without a `## ` header.
/// Other lines count as untracked (`??`) or modified.
fn parse_status(out: &str) -> Option<GitInfo> {
    let mut lines = out.lines();
    let head = lines.next()?.strip_prefix("## ")?;
    let branch = head
        .strip_prefix("No commits yet on ")
        .or_else(|| head.strip_prefix("Initial commit on "))
        .unwrap_or(head);
    // `main...origin/main [ahead 1]`: the branch ends at the upstream marker.
    let branch = branch.split("...").next().unwrap_or(branch);
    let branch = if branch == "HEAD (no branch)" {
        "HEAD"
    } else {
        branch
    };
    let (untracked, modified) = lines.filter(|l| !l.is_empty()).fold((0, 0), |(u, m), l| {
        if l.starts_with("??") {
            (u + 1, m)
        } else {
            (u, m + 1)
        }
    });
    Some(GitInfo {
        branch: clean(branch, false),
        untracked,
        modified,
    })
}

/// Branch and change counts of `cwd`; `None` when it is no repository, `git` fails or takes
/// longer than [`GIT_TIMEOUT`].
pub(super) async fn git_info(cwd: &Path, sandbox: Option<&Sandbox>) -> Option<GitInfo> {
    const STATUS: &str = "exec git --no-optional-locks status --porcelain -b";
    tokio::time::timeout(GIT_TIMEOUT, async {
        // Git runs programs that the configuration of the repository names (`core.fsmonitor`,
        // filters), and the agent can change that.
        let mut cmd = match sandbox {
            Some(s) => Command::from(s.read_only(STATUS)),
            None => {
                let mut cmd = Command::new("sh");
                cmd.arg("-c").arg(STATUS);
                cmd
            }
        };
        let out = cmd
            .current_dir(cwd)
            .env_remove("QWEA_KEY")
            .env_remove("QWEA_ADMIN_KEY")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_status(&String::from_utf8_lossy(&out.stdout))
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn status_parses_branch_and_counts() {
        let git = |b: &str, u, m| {
            Some(GitInfo {
                branch: b.to_owned(),
                untracked: u,
                modified: m,
            })
        };
        assert_eq!(parse_status(""), None);
        assert_eq!(parse_status("fatal"), None);
        assert_eq!(parse_status("## main\n"), git("main", 0, 0));
        assert_eq!(
            parse_status("## main...origin/main [ahead 1]\n?? a\n M b\nA  c\n?? d\n"),
            git("main", 2, 2)
        );
        assert_eq!(parse_status("## main...origin/main\n"), git("main", 0, 0));
        assert_eq!(
            parse_status("## No commits yet on main\n?? a\n"),
            git("main", 1, 0)
        );
        assert_eq!(
            parse_status("## HEAD (no branch)\n M a\n"),
            git("HEAD", 0, 1)
        );
    }
}
