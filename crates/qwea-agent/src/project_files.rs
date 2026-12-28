use std::path::Path;
use std::time::{Duration, Instant};

use crate::own_proc;

/// Most entries listed, and the longest it may take: the root can be a home directory.
const MAX: usize = 100_000;
const TIME: Duration = Duration::from_secs(3);

/// The files and directories (with a `/` at the end) below `root`, relative to it and sorted.
/// Skips what `.gitignore` names, hidden ones, and names with control characters. Blocks.
#[must_use]
pub fn project_files(root: &Path) -> Vec<String> {
    let end = Instant::now() + TIME;
    let entries = own_proc::walker(root).require_git(false).build().skip(1);
    let mut found: Vec<_> = entries
        .take_while(|_| Instant::now() < end)
        .filter_map(|e| {
            let e = e.ok()?;
            let path = e.path().strip_prefix(root).ok()?.to_str()?;
            let dir = e.file_type().is_some_and(|t| t.is_dir());
            let shown = !path.contains(char::is_control);
            shown.then(|| format!("{path}{}", if dir { "/" } else { "" }))
        })
        .take(MAX)
        .collect();
    found.sort_unstable();
    found
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn lists_what_the_project_does_not_ignore() {
        let root = std::env::temp_dir().join(format!("qwea-files-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src/deep")).expect("mkdir");
        for f in ["src/deep/a b.rs", "out.log", ".env", "bad\nname"] {
            std::fs::write(root.join(f), "").expect("write");
        }
        std::fs::write(root.join(".gitignore"), "*.log").expect("write");
        assert_eq!(
            project_files(&root),
            ["src/", "src/deep/", "src/deep/a b.rs"]
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }
}
