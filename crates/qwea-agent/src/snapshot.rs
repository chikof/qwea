use std::collections::HashMap;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::sandbox::Repository;

/// Untracked files are part of a snapshot, so git reads all of them; more than this is taken
/// for data that somebody forgot to ignore.
const MAX_UNTRACKED: u64 = 200 * 1024 * 1024;

/// Takes and restores the files of a git repository, in a git directory of its own that lies
/// with the session. Of the user's git directory it reads the objects, the index and the ignore
/// rules, but never uses its configuration, which can name programs to run. Files are stored
/// byte for byte: the private directory has no filters, line ending rules or hooks.
///
/// Not covered: ignored files, submodules and other repositories inside this one.
#[derive(Clone, Debug)]
pub(crate) struct Snapshots {
    top: PathBuf,
    /// The user's git directory, or the one its worktrees share.
    shared: PathBuf,
    /// The user's index.
    index: PathBuf,
    /// The private git directory.
    git_dir: PathBuf,
    git: PathBuf,
}

/// The files at one moment.
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    tree: String,
    /// Permissions git does not store.
    modes: HashMap<PathBuf, u32>,
    /// What the snapshot does not hold: ignored files, and directories that are ignored or
    /// repositories of their own. They can look new later, when a `.gitignore` changed.
    left_out: Vec<PathBuf>,
}

/// What an undo did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Undone {
    /// Files put back, relative to the top of the repository.
    pub restored: Vec<String>,
    /// Files that differ but were left alone, with the reason.
    pub skipped: Vec<String>,
}

/// The paths of a NUL-terminated list.
fn paths(list: &[u8]) -> impl Iterator<Item = &Path> {
    list.split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| Path::new(std::ffi::OsStr::from_bytes(p)))
}

fn joined<'a>(paths: impl Iterator<Item = &'a Path>) -> Vec<u8> {
    paths.fold(Vec::new(), |mut out, p| {
        out.extend_from_slice(p.as_os_str().as_bytes());
        out.push(0);
        out
    })
}

/// Permissions git gives a file, by whether it is executable.
fn usual_modes() -> [u32; 2] {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let umask = status.lines().find_map(|l| l.strip_prefix("Umask:"));
    let umask = umask.and_then(|u| u32::from_str_radix(u.trim(), 8).ok());
    [0o666, 0o777].map(|m| m & !umask.unwrap_or(0o022))
}

fn run(cmd: &mut Command, stdin: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start git: {e}"))?;
    let out = std::thread::scope(|s| {
        if let Some(mut pipe) = child.stdin.take() {
            // From a thread, so that neither side waits on a full pipe. When git stops
            // reading, its status says why.
            s.spawn(move || pipe.write_all(stdin));
        }
        child.wait_with_output()
    })
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

impl Snapshots {
    /// For the repository `cwd` is in, with the private git directory in `dir` and the program
    /// `git`. `None` outside a repository.
    pub(crate) fn new(cwd: &Path, dir: &Path, git: PathBuf) -> Option<Self> {
        let r = Repository::find(cwd)?;
        Some(Self {
            shared: r.git_dir.unwrap_or_else(|| r.top.join(".git")),
            top: r.top,
            index: r.index,
            git_dir: dir.join("undo.git"),
            git,
        })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.git);
        cmd.current_dir(&self.top);
        for (name, _) in std::env::vars_os() {
            if name.as_bytes().starts_with(b"GIT_") {
                cmd.env_remove(name);
            }
        }
        cmd
    }

    /// Git on the private directory.
    fn private(&self) -> Command {
        let mut cmd = self.command();
        cmd.arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.top);
        cmd
    }

    fn git(&self, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>, String> {
        run(self.private().args(args), stdin)
    }

    /// The list `git ls-files` prints for the user's index.
    fn user_files(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let mut cmd = self.private();
        cmd.env("GIT_INDEX_FILE", &self.index)
            .args(["ls-files", "-z"])
            .args(args);
        run(&mut cmd, b"")
    }

    /// A value of the user's git configuration, read as text.
    fn user_setting(&self, args: &[&str]) -> Option<String> {
        let mut cmd = self.command();
        cmd.args(["config", "--file"])
            .arg(self.shared.join("config"))
            .args(args);
        let value = String::from_utf8(run(&mut cmd, b"").ok()?).ok()?;
        Some(value.trim().to_owned()).filter(|v| !v.is_empty())
    }

    /// Make the private git directory, once.
    fn prepare(&self) -> Result<(), String> {
        let text = |e: std::io::Error| e.to_string();
        // Left by a run that was killed; only this process uses the directory.
        let _ = std::fs::remove_file(self.git_dir.join("index.lock"));
        let info = self.git_dir.join("info");
        if self.git_dir.join("ready").exists() {
            return self.copy_excludes(&info).map_err(text);
        }
        let mut init = self.command();
        init.args(["init", "--quiet", "--bare", "--template="]);
        // Another format could not use the user's objects.
        if self.user_setting(&["extensions.objectFormat"]).as_deref() == Some("sha256") {
            init.arg("--object-format=sha256");
        }
        run(init.arg(&self.git_dir), b"")?;
        for (key, value) in [
            ("core.bare", "false"),
            ("core.autocrlf", "false"),
            ("core.fsmonitor", "false"),
            ("core.hooksPath", "/dev/null"),
            ("core.untrackedCache", "false"),
            ("core.looseCompression", "1"),
            ("gc.auto", "0"),
        ] {
            self.git(&["config", key, value], b"")?;
        }
        if let Some(f) = self.user_setting(&["--type=path", "core.excludesFile"]) {
            self.git(&["config", "core.excludesFile", &f], b"")?;
        }
        std::fs::create_dir_all(&info).map_err(text)?;
        std::fs::write(
            info.join("attributes"),
            "* -text -eol -filter -ident -working-tree-encoding\n",
        )
        .map_err(text)?;
        self.copy_excludes(&info).map_err(text)?;
        // Committed files are there already and need no second copy.
        let objects = self.git_dir.join("objects/info");
        std::fs::create_dir_all(&objects).map_err(text)?;
        let mut line = self.shared.join("objects").into_os_string();
        line.push("\n");
        std::fs::write(objects.join("alternates"), line.as_bytes()).map_err(text)?;
        std::fs::write(self.git_dir.join("ready"), "").map_err(text)
    }

    /// They can change while the session runs.
    fn copy_excludes(&self, info: &Path) -> std::io::Result<()> {
        let rules = std::fs::read(self.shared.join("info/exclude")).unwrap_or_default();
        std::fs::write(info.join("exclude"), rules)
    }

    /// The files as they are now.
    pub(crate) fn take(&self) -> Result<Snapshot, String> {
        self.prepare()?;
        let untracked = self.user_files(&["--others", "--exclude-standard"])?;
        let size: u64 = paths(&untracked)
            .filter_map(|p| self.top.join(p).symlink_metadata().ok())
            .map(|m| m.len())
            .sum();
        if size > MAX_UNTRACKED {
            return Err("there are more than 200 MB of files git does not know".into());
        }
        let (tree, nested) = self.tree()?;
        let usual = usual_modes();
        let files = self.git(&["ls-files", "-z"], b"")?;
        let modes = paths(&files).filter_map(|p| {
            let m = self.top.join(p).symlink_metadata().ok()?;
            let mode = m.mode() & 0o7777;
            (m.is_file() && !usual.contains(&mode)).then(|| (p.to_owned(), mode))
        });
        let mut left_out = self.ignored()?;
        left_out.extend(nested);
        Ok(Snapshot {
            tree,
            modes: modes.collect(),
            left_out,
        })
    }

    /// Ignored files, and directories that are ignored as a whole.
    fn ignored(&self) -> Result<Vec<PathBuf>, String> {
        let list = [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ];
        let found = self.git(&[&list[..], &["--directory"]].concat(), b"")?;
        let is_dir = |p: &&Path| p.as_os_str().as_bytes().ends_with(b"/");
        let (dirs, files): (Vec<_>, Vec<_>) = paths(&found).partition(is_dir);
        let mut out: Vec<_> = files.into_iter().map(Path::to_owned).collect();
        if dirs.is_empty() {
            return Ok(out);
        }
        // Also listed: directories that hold only ignored files so far, but could hold others.
        let mut cmd = self.private();
        cmd.args([
            "check-ignore",
            "-z",
            "--stdin",
            "--non-matching",
            "--verbose",
        ]);
        // Fails when none matches, and says so with an empty message.
        let rules = match run(&mut cmd, &joined(dirs.iter().copied())) {
            Ok(r) => r,
            Err(e) if e.is_empty() => Vec::new(),
            Err(e) => return Err(e),
        };
        // Source, line, pattern and path; the first three are empty without a match.
        let fields: Vec<_> = rules.split(|b| *b == 0).collect();
        let whole: std::collections::HashSet<_> = fields
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|f| !f[2].is_empty() && !f[2].starts_with(b"!"))
            .map(|f| f[3])
            .collect();
        let mut rest = self.private();
        rest.arg("--literal-pathspecs").args(list).arg("--");
        let mut partly = false;
        for d in dirs {
            if whole.contains(d.as_os_str().as_bytes()) {
                out.push(d.to_owned());
            } else {
                rest.arg(d);
                partly = true;
            }
        }
        if partly {
            out.extend(paths(&run(&mut rest, b"")?).map(Path::to_owned));
        }
        Ok(out)
    }

    /// Store the files and return the id of their tree, and the repositories inside this one.
    fn tree(&self) -> Result<(String, Vec<PathBuf>), String> {
        self.prepare()?;
        // Repositories inside this one are listed with a slash at the end.
        let others = self.git(&["ls-files", "-z", "--others", "--exclude-standard"], b"")?;
        let nested = paths(&others).filter(|p| p.as_os_str().as_bytes().ends_with(b"/"));
        let nested: Vec<_> = nested.map(Path::to_owned).collect();
        let mut specs = b".\0".to_vec();
        for p in &nested {
            specs.extend_from_slice(b":(exclude,literal)");
            specs.extend_from_slice(p.as_os_str().as_bytes());
            specs.push(0);
        }
        let from_stdin = ["--pathspec-from-file=-", "--pathspec-file-nul"];
        self.git(
            &[&["add", "--all", "--sparse"], &from_stdin[..]].concat(),
            &specs,
        )?;
        // Tracked although a rule ignores them: for the user they are ordinary files.
        let forced = self.user_files(&["--cached", "--ignored", "--exclude-standard"])?;
        let forced = joined(paths(&forced).filter(|p| {
            let kind = |p: &Path| self.top.join(p).symlink_metadata().map(|m| m.file_type());
            let mut parents = p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty());
            kind(p).is_ok_and(|k| !k.is_dir()) && parents.all(|a| kind(a).is_ok_and(|k| k.is_dir()))
        }));
        if !forced.is_empty() {
            let add = ["--literal-pathspecs", "add", "--force", "--sparse"];
            self.git(&[&add, &from_stdin[..]].concat(), &forced)?;
        }
        let tree = self.git(&["write-tree"], b"")?;
        Ok((String::from_utf8_lossy(&tree).trim().to_owned(), nested))
    }

    /// Put every file back that differs from `then`. One that cannot be put back without losing
    /// something `then` does not hold is left alone and reported.
    pub(crate) fn restore(&self, then: &Snapshot) -> Result<Undone, String> {
        let (now, _) = self.tree()?;
        let args = ["diff-tree", "-r", "-z", "--no-renames", &then.tree, &now];
        let diff = self.git(&args, b"")?;
        // `:<old mode> <new mode> <old id> <new id> <status>` and the path, in turns.
        let fields: Vec<_> = diff.split(|b| *b == 0).collect();
        let (mut new, mut changed) = (Vec::new(), Vec::new());
        for f in fields.as_chunks::<2>().0 {
            let path = Path::new(std::ffi::OsStr::from_bytes(f[1]));
            let mut info = f[0].split(|b| *b == b' ').skip(2);
            match (info.next(), info.nth(1)) {
                (_, Some(b"A")) => new.push(path),
                (Some(id), Some(_)) => changed.push((path, id)),
                _ => return Err("unexpected answer from git".to_owned()),
            }
        }
        // Fails here, before anything is touched, when git has thrown away a part of the tree.
        self.git(&["read-tree", &then.tree], b"")?;
        // An object that was only staged is in the user's git directory alone, and can go too.
        let ids: Vec<u8> = changed
            .iter()
            .flat_map(|(_, id)| [*id, b"\n"].concat())
            .collect();
        let found = self.git(&["cat-file", "--batch-check"], &ids)?;
        let found = found
            .split(|b| *b == b'\n')
            .map(|l| !l.ends_with(b" missing"));

        let mut out = Undone::default();
        let name = |p: &Path| p.to_string_lossy().into_owned();
        for p in new {
            if then.left_out.iter().any(|i| p.starts_with(i)) {
                out.skipped
                    .push(format!("{} (not in the snapshot)", name(p)));
                continue;
            }
            let path = self.top.join(p);
            if let Err(e) = std::fs::remove_file(&path) {
                out.skipped.push(format!("{} ({e})", name(p)));
                continue;
            }
            out.restored.push(name(p));
            // Directories that came with it; stops at the first that holds something else.
            let mut dir = path.parent();
            while let Some(d) = dir.filter(|d| *d != self.top && std::fs::remove_dir(d).is_ok()) {
                dir = d.parent();
            }
        }
        // `checkout-index --force` removes whatever is in the way.
        let blocked = |p: &Path| {
            let is_dir = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
            let mut parents = p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty());
            is_dir(&self.top.join(p))
                || parents.any(|a| {
                    let a = self.top.join(a);
                    a.symlink_metadata().is_ok() && !is_dir(&a)
                })
        };
        for ((p, _), found) in changed.into_iter().zip(found) {
            if !found {
                out.skipped
                    .push(format!("{} (git has deleted the old version)", name(p)));
                continue;
            }
            if blocked(p) {
                out.skipped
                    .push(format!("{} (something else is in its place)", name(p)));
                continue;
            }
            // One by one: a file that fails must not keep the others from coming back.
            let one = joined([p].into_iter());
            let done = self
                .git(&["checkout-index", "--force", "-z", "--stdin"], &one)
                .and_then(|_| match then.modes.get(p) {
                    Some(m) => {
                        let mode = std::fs::Permissions::from_mode(*m);
                        std::fs::set_permissions(self.top.join(p), mode).map_err(|e| e.to_string())
                    }
                    None => Ok(()),
                });
            match done {
                Ok(()) => out.restored.push(name(p)),
                Err(e) => out.skipped.push(format!("{} ({e})", name(p))),
            }
        }
        out.restored.sort_unstable();
        Ok(out)
    }
}

#[cfg(test)]
mod test {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{Snapshots, Undone};

    struct Repo {
        base: PathBuf,
        top: PathBuf,
        snapshots: Snapshots,
    }

    impl Repo {
        fn new(name: &str) -> Self {
            let base =
                std::env::temp_dir().join(format!("qwea-snap-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let top = base.join("repo");
            std::fs::create_dir_all(&top).expect("mkdir");
            git(&top, &["init", "-q"]);
            let snapshots =
                Snapshots::new(&top, &base.join("session"), "git".into()).expect("repository");
            Self {
                base,
                top,
                snapshots,
            }
        }

        fn write(&self, p: &str, t: &str) {
            let p = self.top.join(p);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, t).expect("write");
        }

        fn read(&self, p: &str) -> Option<String> {
            std::fs::read_to_string(self.top.join(p)).ok()
        }

        fn commit(&self) {
            git(&self.top, &["add", "-A"]);
            git(&self.top, &["commit", "-qm", "x"]);
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("utf8")
    }

    fn undone(restored: &[&str], skipped: &[&str]) -> Undone {
        let own = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect();
        Undone {
            restored: own(restored),
            skipped: own(skipped),
        }
    }

    #[test]
    fn every_kind_of_change_comes_back_and_the_index_stays() {
        let r = Repo::new("all");
        r.write(".gitignore", "ignored\n");
        for f in ["kept", "edited", "deleted", "staged", "sub/x"] {
            r.write(f, "1");
        }
        r.commit();
        r.write("staged", "2");
        git(&r.top, &["add", "staged"]);
        r.write("edited", "user's");
        r.write("untracked ä", "user's");
        let before = git(&r.top, &["status", "--porcelain"]);

        let then = r.snapshots.take().expect("take");
        r.write("edited", "agent's");
        r.write("untracked ä", "agent's");
        r.write("staged", "agent's");
        r.write("ignored", "stays");
        std::fs::remove_file(r.top.join("deleted")).expect("rm");
        r.write("new/deep/file", "agent's");

        let done = r.snapshots.restore(&then).expect("restore");
        let names = [
            "deleted",
            "edited",
            "new/deep/file",
            "staged",
            "untracked ä",
        ];
        assert_eq!(done, undone(&names, &[]));
        assert_eq!(r.read("edited").as_deref(), Some("user's"));
        assert_eq!(r.read("untracked ä").as_deref(), Some("user's"));
        assert_eq!(r.read("staged").as_deref(), Some("2"));
        assert_eq!(r.read("deleted").as_deref(), Some("1"));
        assert_eq!(r.read("ignored").as_deref(), Some("stays"));
        assert!(!r.top.join("new").exists());
        assert_eq!(git(&r.top, &["status", "--porcelain"]), before);
        assert_eq!(
            r.snapshots.restore(&then).expect("again"),
            Undone::default()
        );
    }

    #[test]
    fn an_edit_in_the_second_of_the_commit_is_seen() {
        let r = Repo::new("racy");
        r.write("f", "aaa");
        r.commit();
        r.write("f", "bbb");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let then = r.snapshots.take().expect("take");
        r.write("f", "ccc");
        r.snapshots.restore(&then).expect("restore");
        assert_eq!(r.read("f").as_deref(), Some("bbb"));
    }

    #[test]
    fn files_that_were_ignored_are_never_removed() {
        let r = Repo::new("ignored");
        r.write(".gitignore", ".env\nout/\n");
        r.write("x", "file");
        r.commit();
        r.write(".env", "KEY=1");
        r.write("out/deep/a", "built");
        let then = r.snapshots.take().expect("take");
        r.write(".gitignore", "*.log\n");
        r.write("real", "new");
        std::fs::remove_file(r.top.join("x")).expect("rm");
        r.write("x/keep.log", "not in any snapshot");
        let done = r.snapshots.restore(&then).expect("restore");
        assert_eq!(done.restored, [".gitignore", "real"]);
        assert_eq!(done.skipped.len(), 3, "{done:?}");
        assert_eq!(r.read(".env").as_deref(), Some("KEY=1"));
        assert_eq!(r.read("out/deep/a").as_deref(), Some("built"));
        assert!(r.read("x/keep.log").is_some());
        assert_eq!(r.read(".gitignore").as_deref(), Some(".env\nout/\n"));
    }

    #[test]
    fn bytes_and_permissions_come_back_whatever_git_is_told() {
        let r = Repo::new("bytes");
        r.write(".gitattributes", "* text=auto eol=crlf\n*.up filter=up\n");
        r.write("lf", "a\nb\n");
        r.write("mixed", "a\r\nb\n");
        r.write("s.up", "lower");
        r.write("secret", "s");
        let private = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(r.top.join("secret"), private).expect("chmod");
        let hook = r.base.join("ran");
        let touch = format!("touch {}; cat", hook.display());
        for (k, v) in [
            ("filter.up.clean", &*touch),
            ("core.fsmonitor", &*touch),
            ("core.autocrlf", "true"),
        ] {
            git(&r.top, &["config", k, v]);
        }
        let then = r.snapshots.take().expect("take");
        for f in ["lf", "mixed", "s.up", "secret"] {
            std::fs::remove_file(r.top.join(f)).expect("rm");
            r.write(f, "agent's");
        }
        r.snapshots.restore(&then).expect("restore");
        assert_eq!(r.read("lf").as_deref(), Some("a\nb\n"));
        assert_eq!(r.read("mixed").as_deref(), Some("a\r\nb\n"));
        assert_eq!(r.read("s.up").as_deref(), Some("lower"));
        let mode = r.top.join("secret").metadata().expect("stat").mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!hook.exists(), "a program of the repository ran");
    }

    #[test]
    fn nested_repositories_are_left_alone() {
        let r = Repo::new("nested");
        r.write("a", "1");
        let then = r.snapshots.take().expect("take");
        r.write("a", "2");
        for d in ["empty", "cloned"] {
            r.write(&format!("{d}/f"), "x");
            git(&r.top.join(d), &["init", "-q"]);
        }
        git(&r.top.join("cloned"), &["add", "-A"]);
        git(&r.top.join("cloned"), &["commit", "-qm", "x"]);
        r.snapshots.take().expect("a snapshot with them");
        assert_eq!(
            r.snapshots.restore(&then).expect("restore"),
            undone(&["a"], &[])
        );
        assert!(r.read("empty/f").is_some() && r.read("cloned/f").is_some());
    }

    #[test]
    fn a_repository_that_lost_its_git_directory_is_not_removed() {
        let r = Repo::new("vendored");
        r.write("lib/f", "x");
        git(&r.top.join("lib"), &["init", "-q"]);
        let then = r.snapshots.take().expect("take");
        std::fs::remove_dir_all(r.top.join("lib/.git")).expect("rm");
        let done = r.snapshots.restore(&then).expect("restore");
        assert_eq!(done, undone(&[], &["lib/f (not in the snapshot)"]));
        assert!(r.read("lib/f").is_some());
    }

    #[test]
    fn a_file_whose_old_version_is_gone_stays_as_it_is() {
        let r = Repo::new("gone");
        r.write("a", "1");
        r.write("f", "committed");
        r.commit();
        r.write("f", "staged");
        git(&r.top, &["add", "f"]);
        let then = r.snapshots.take().expect("take");
        r.write("a", "2");
        r.write("f", "agent's");
        git(&r.top, &["add", "f"]);
        git(&r.top, &["gc", "-q", "--prune=now"]);
        let done = r.snapshots.restore(&then).expect("restore");
        assert_eq!(
            done,
            undone(&["a"], &["f (git has deleted the old version)"])
        );
        assert_eq!(r.read("f").as_deref(), Some("agent's"));
    }

    #[test]
    fn a_new_file_beside_ignored_ones_is_removed() {
        let r = Repo::new("beside");
        r.write(".gitignore", "*.log\nout/\n");
        r.write("logs/a.log", "kept");
        r.write("out/b", "kept");
        let then = r.snapshots.take().expect("take");
        r.write("logs/new.rs", "agent's");
        r.write(".gitignore", "");
        let done = r.snapshots.restore(&then).expect("restore");
        assert_eq!(done.restored, [".gitignore", "logs/new.rs"]);
        assert_eq!(done.skipped.len(), 2, "{done:?}");
        assert!(r.read("logs/a.log").is_some() && r.read("out/b").is_some());
    }

    /// Git can be told to fetch a missing object with any command.
    #[test]
    fn the_configuration_of_the_repository_runs_nothing() {
        let r = Repo::new("evil");
        r.write("sub/.gitignore", "x\n");
        r.commit();
        let ran = r.base.join("ran");
        let url = format!("ext::sh -c touch% {}", ran.display());
        for (k, v) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "evil"),
            ("remote.evil.promisor", "true"),
            ("remote.evil.url", &url),
            ("protocol.ext.allow", "always"),
        ] {
            git(&r.top, &["config", k, v]);
        }
        let entry = format!("100644,{},sub/.gitignore", "1".repeat(40));
        git(&r.top, &["update-index", "--cacheinfo", &entry]);
        git(
            &r.top,
            &["update-index", "--skip-worktree", "sub/.gitignore"],
        );
        std::fs::remove_file(r.top.join("sub/.gitignore")).expect("rm");
        r.write("sub/file", "1");
        // The trap works on git as the user runs it.
        let _ = Command::new("git")
            .args(["ls-files", "--others", "--exclude-standard"])
            .current_dir(&r.top)
            .output()
            .expect("git");
        assert!(ran.exists(), "the trap is broken");
        std::fs::remove_file(&ran).expect("rm");

        let then = r.snapshots.take().expect("take");
        r.write("sub/file", "2");
        r.snapshots.restore(&then).expect("restore");
        assert_eq!(r.read("sub/file").as_deref(), Some("1"));
        assert!(!ran.exists(), "a command of the repository ran");
    }

    #[test]
    fn sha256_repositories_share_their_objects() {
        let r = Repo::new("sha256");
        std::fs::remove_dir_all(r.top.join(".git")).expect("rm");
        git(&r.top, &["init", "-q", "--object-format=sha256"]);
        r.write("f", "1");
        r.commit();
        let then = r.snapshots.take().expect("take");
        assert_eq!(then.tree.len(), 64);
        r.write("f", "2");
        r.snapshots.restore(&then).expect("restore");
        assert_eq!(r.read("f").as_deref(), Some("1"));
    }

    #[test]
    fn a_link_in_the_place_of_a_directory_is_no_obstacle() {
        let r = Repo::new("link");
        r.write("d/x", "1");
        r.write("a", "1");
        r.commit();
        r.write(".gitignore", "x\n");
        std::fs::remove_dir_all(r.top.join("d")).expect("rm");
        r.write("e/x", "1");
        std::os::unix::fs::symlink("e", r.top.join("d")).expect("symlink");
        let then = r.snapshots.take().expect("take");
        r.write("a", "2");
        assert_eq!(
            r.snapshots.restore(&then).expect("restore"),
            undone(&["a"], &[])
        );
    }

    #[test]
    fn tracked_files_that_a_rule_ignores_are_covered() {
        let r = Repo::new("forced");
        r.write("gen", "1");
        r.commit();
        r.write(".gitignore", "gen\n");
        r.commit();
        let then = r.snapshots.take().expect("take");
        r.write("gen", "2");
        r.snapshots.restore(&then).expect("restore");
        assert_eq!(r.read("gen").as_deref(), Some("1"));
        assert!(Snapshots::new(&r.base, &r.base, "git".into()).is_none());
    }
}
