use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::sandbox::Repository;
use crate::truncate::head_tail;

/// Bytes read of a file at most.
const READ_MAX: u64 = 1024 * 1024;
/// Longest single file; the rest is cut from its middle.
const FILE_MAX: usize = 32 * 1024;
/// Longest text of all of them. The system prompt goes to `claude` as one argument, which Linux
/// limits to 128 KiB.
const TOTAL_MAX: usize = 80 * 1024;
/// Names tried in each directory; the first that exists counts.
const NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// Where skills are looked for, below the home directory and the repository.
const SKILLS: [&str; 2] = [".agents/skills", ".claude/skills"];
/// Longest description of a skill in the list.
const DESCRIPTION_MAX: usize = 400;

/// What the user and the project tell the agent: instruction files and the list of skills.
#[derive(Clone, Debug, Default)]
pub struct Instructions {
    /// For the system prompt; empty when there is nothing.
    pub(crate) text: Box<str>,
    /// Instruction files read, most general first.
    pub files: Vec<PathBuf>,
    /// Skills listed.
    pub skills: usize,
}

/// The start of the text file at `path`. A file of a project must lie in it, also behind
/// symlinks: the text goes to the model, and the project chose the path.
fn read(path: &Path, project: Option<&Path>) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    if project.is_some_and(|p| !real.starts_with(p)) || !real.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let file = std::fs::File::open(real).ok()?;
    file.take(READ_MAX).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    // A NUL cannot be passed to `claude`; a byte order mark would hide front matter.
    Some(text.trim_start_matches('\u{feff}').replace('\0', ""))
}

/// `name` and `description` from the front matter of a `SKILL.md`. Folded and literal blocks
/// (`description: >`) are joined into one line.
fn front_matter(text: &str) -> Option<(String, String)> {
    let (head, _) = text.strip_prefix("---")?.split_once("\n---")?;
    let (mut name, mut description) = (String::new(), String::new());
    let mut field: Option<&mut String> = None;
    for line in head.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(f) = &mut field {
                if !f.is_empty() {
                    f.push(' ');
                }
                f.push_str(line.trim());
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        field = match key {
            "name" => Some(&mut name),
            "description" => Some(&mut description),
            _ => None,
        };
        let value = value.trim();
        if let Some(f) = &mut field
            && !value.starts_with(['>', '|'])
        {
            f.push_str(value.trim_matches(['"', '\'']));
        }
    }
    (!name.is_empty() && !description.is_empty()).then_some((name, description))
}

impl Instructions {
    /// Read the instruction files that apply to `cwd`: the one in `config_dir`, then those from
    /// the top of the repository down to `cwd`. And the skills of `home` and the repository; a
    /// project's skill replaces one of the same name.
    #[must_use]
    pub fn load(cwd: &Path, config_dir: &Path, home: Option<&Path>) -> Self {
        let cwd = &std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
        let top = &Repository::find(cwd).map_or_else(|| cwd.clone(), |r| r.top);
        let within = cwd.ancestors().take_while(|d| d.starts_with(top));
        let mut dirs: Vec<(&Path, Option<&Path>)> =
            within.map(|d| (d, Some(top.as_path()))).collect();
        dirs.push((config_dir, None));
        dirs.reverse();

        let mut out = Self::default();
        let mut text = String::new();
        for (dir, project) in dirs {
            let Some((path, body)) = NAMES.iter().find_map(|n| {
                let path = dir.join(n);
                read(&path, project).map(|b| (path, b))
            }) else {
                continue;
            };
            if body.trim().is_empty() {
                continue;
            }
            let _ = write!(
                text,
                "\n\n<instructions path=\"{}\">\n{}\n</instructions>",
                path.display(),
                head_tail(body.trim(), FILE_MAX)
            );
            out.files.push(path);
        }

        let mut skills: Vec<(String, String, PathBuf)> = Vec::new();
        let roots = home.map(|h| (h, None)).into_iter();
        let roots = roots.chain([(top.as_path(), Some(top.as_path()))]);
        let roots = roots.flat_map(|(r, p)| SKILLS.iter().map(move |s| (r.join(s), p)));
        for (dir, project) in roots {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path().join("SKILL.md");
                let Some((name, description)) = read(&path, project).and_then(|t| front_matter(&t))
                else {
                    continue;
                };
                skills.retain(|(n, ..)| *n != name);
                skills.push((name, description, path));
            }
        }
        skills.sort();
        out.skills = skills.len();
        if !skills.is_empty() {
            text.push_str(
                "\n\nSkills are instructions for certain tasks. When one fits, read its file first and follow it:",
            );
            for (name, description, path) in skills {
                let description: String = description.chars().take(DESCRIPTION_MAX).collect();
                let _ = write!(text, "\n- {name}: {description} ({})", path.display());
            }
        }
        out.text = head_tail(&text, TOTAL_MAX).into();
        out
    }
}

#[cfg(test)]
mod test {
    use std::path::Path;

    use super::{Instructions, front_matter};

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn files_go_from_general_to_specific_and_stop_at_the_repository() {
        let base = std::env::temp_dir().join(format!("qwea-instr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let cwd = repo.join("a/b");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status();
        assert!(init.is_ok_and(|s| s.success()));
        write(&base.join("AGENTS.md"), "outside");
        write(&base.join("cfg/AGENTS.md"), "from user");
        write(&repo.join("AGENTS.md"), "from top");
        write(&repo.join("CLAUDE.md"), "shadowed");
        write(&repo.join("a/CLAUDE.md"), "from a");
        write(&cwd.join("AGENTS.md"), " \n");
        let skill = |d: &str| format!("---\nname: deploy\ndescription: {d}\n---\nbody");
        write(
            &base.join("home/.claude/skills/deploy/SKILL.md"),
            &skill("old"),
        );
        write(&repo.join(".agents/skills/deploy/SKILL.md"), &skill("new"));
        write(
            &repo.join(".agents/skills/broken/SKILL.md"),
            "no front matter",
        );
        // A project must not get other files into the prompt, or hang the start.
        write(&base.join("secret"), "KEY=1");
        std::fs::create_dir_all(repo.join("trap")).expect("mkdir");
        for (to, name) in [("../../secret", "AGENTS.md"), ("/dev/zero", "CLAUDE.md")] {
            std::os::unix::fs::symlink(to, repo.join("trap").join(name)).expect("symlink");
        }
        assert!(repo.join("trap/AGENTS.md").exists(), "the link resolves");
        let trap = Instructions::load(&repo.join("trap"), &base.join("cfg"), None);
        assert!(!trap.text.contains("KEY=1"));
        assert!(trap.files.iter().all(|f| !f.starts_with(repo.join("trap"))));

        let real = std::fs::canonicalize(&cwd).expect("real");
        let i = Instructions::load(&real, &base.join("cfg"), Some(&base.join("home")));
        let at = |s: &str| {
            i.text
                .find(s)
                .unwrap_or_else(|| panic!("{s} in {}", i.text))
        };
        assert!(at("from user") < at("from top") && at("from top") < at("from a"));
        assert!(!i.text.contains("outside") && !i.text.contains("shadowed"));
        assert_eq!((i.files.len(), i.skills), (3, 1));
        assert!(i.text.contains("- deploy: new (") && !i.text.contains("body"));
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn front_matter_takes_quoted_and_folded_values() {
        let t = "---\nname: \"x\"\ndescription: >\n  one\n  two\nother: y\n---\ntext";
        assert_eq!(front_matter(t), Some(("x".into(), "one two".into())));
        assert_eq!(front_matter("name: x\ndescription: y"), None);
        assert_eq!(front_matter("---\nname: x\n---\n"), None);
        assert_eq!(front_matter("---\nname: x\ndescription: y\nno end"), None);
    }
}
