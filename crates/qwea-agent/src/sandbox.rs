use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::tool::ToolOutput;

/// Places build tools write to outside the project, below the home directory. Not the whole of
/// `~/.cargo` or `~/.local`: programs there run later, outside the sandbox.
const CACHES: [&str; 6] = [
    ".cache",
    ".npm",
    ".bun/install/cache",
    ".yarn/berry/cache",
    ".local/share/pnpm/store",
    "go/pkg",
];
/// What of cargo's directory is a cache.
const CARGO: [&str; 5] = [
    "registry",
    "git",
    ".package-cache",
    ".package-cache-mutate",
    ".global-cache",
];
/// Variables that move a cache, and where in them it is.
const MOVED: [(&str, &str); 4] = [
    ("XDG_CACHE_HOME", ""),
    ("npm_config_cache", ""),
    ("GOPATH", "pkg"),
    ("GOMODCACHE", ""),
];

/// Where the agent may change files. `bash` runs under it through `<exe> sandboxed`; `write` and
/// `edit` open files on a thread that has the same limits.
#[derive(Clone, Debug)]
pub struct Sandbox {
    /// The program that confines itself and becomes the shell: `qwea`.
    exe: PathBuf,
    /// Canonical, existing.
    writable: Vec<PathBuf>,
    /// Where earlier sandboxes of this process allowed changes: programs there are not trusted.
    before: Vec<PathBuf>,
}

impl Sandbox {
    /// Allow the working directory `cwd`, the git repository it belongs to, temporary files,
    /// devices, build caches and `extra`. `exe` runs `qwea`; it must name the running program
    /// (`/proc/self/exe`), because a file can be replaced by what runs inside the sandbox.
    ///
    /// # Errors
    /// When a directory of `extra` does not exist.
    pub fn new(exe: PathBuf, cwd: &Path, extra: &[PathBuf]) -> io::Result<Self> {
        let mut dirs = vec![
            cwd.to_owned(),
            std::env::temp_dir(),
            "/tmp".into(),
            "/var/tmp".into(),
            "/dev".into(),
        ];
        let home = std::env::var_os("HOME").and_then(|h| std::fs::canonicalize(h).ok());
        // Nothing the repository or the environment names may open the home directory.
        let narrow = |d: &PathBuf| {
            std::fs::canonicalize(d).is_ok_and(|d| home.as_ref().is_none_or(|h| !h.starts_with(&d)))
        };
        if let Some(r) = Repository::find(cwd) {
            // Build tools write at the top of the repository.
            dirs.extend(
                [Some(r.top), r.git_dir]
                    .into_iter()
                    .flatten()
                    .filter(narrow),
            );
        }
        let caches = home
            .iter()
            .flat_map(|h| CACHES.iter().map(move |c| h.join(c)));
        let named = |var: &str| {
            let dir = PathBuf::from(std::env::var_os(var)?);
            dir.is_absolute().then_some(dir)
        };
        let moved = MOVED
            .iter()
            .filter_map(|(var, sub)| Some(named(var)?.join(sub)));
        for dir in caches.chain(moved.filter(narrow)) {
            make(&dir);
            dirs.push(dir);
        }
        let cargo = home.iter().map(|h| h.join(".cargo"));
        for dir in cargo.chain(named("CARGO_HOME")) {
            dirs.extend(cargo_caches(&dir));
        }
        for e in extra {
            let dir = cwd.join(e);
            std::fs::canonicalize(&dir)
                .map_err(|e| io::Error::other(format!("{}: {e}", dir.display())))?;
            dirs.push(dir);
        }
        let mut writable: Vec<PathBuf> = dirs
            .iter()
            .filter_map(|d| std::fs::canonicalize(d).ok())
            .collect();
        writable.sort_unstable();
        writable.dedup();
        Ok(Self {
            exe,
            writable,
            before: Vec::new(),
        })
    }

    /// Also distrust programs in places that `earlier` let the agent change.
    pub fn follow(&mut self, earlier: &Self) {
        self.before.extend_from_slice(&earlier.writable);
        self.before.extend_from_slice(&earlier.before);
        self.before.sort_unstable();
        self.before.dedup();
    }

    /// The agent could have put something there.
    fn tainted(&self, real: &Path) -> bool {
        self.contains(real) || self.before.iter().any(|w| real.starts_with(w))
    }

    fn contains(&self, real: &Path) -> bool {
        self.writable.iter().any(|w| real.starts_with(w))
    }

    /// Whether the agent can and could not change the file `path` (absolute), which may be missing.
    #[must_use]
    pub fn protects(&self, path: &Path) -> bool {
        resolve(path).is_some_and(|r| !self.tainted(&r))
    }

    /// The project `cwd` belongs to: the top of its git repository, else `cwd` itself. A
    /// repository that is the home directory or a directory for temporary files does not count:
    /// what is below it has nothing in common, and anyone can make one in `/tmp`.
    #[must_use]
    pub fn project(cwd: &Path) -> Option<PathBuf> {
        let cwd = std::fs::canonicalize(cwd).ok()?;
        let real = |p: PathBuf| std::fs::canonicalize(p).ok();
        let shared = [
            std::env::temp_dir(),
            "/tmp".into(),
            "/var/tmp".into(),
            std::env::home_dir().unwrap_or_default(),
        ];
        let shared: Vec<_> = shared.into_iter().filter_map(real).collect();
        let top = Repository::find(&cwd).map(|r| r.top);
        let own = top.filter(|t| !shared.iter().any(|s| s.starts_with(t)));
        Some(own.unwrap_or(cwd))
    }

    /// `command` for `sh -c`, able to change files only where the sandbox allows it.
    pub(crate) fn shell(&self, command: &str) -> Command {
        self.confined(&self.writable, command)
    }

    /// `command` for `sh -c`, unable to change files. For programs qwea starts by itself in the
    /// repository: its git configuration can name others to run.
    #[must_use]
    pub fn read_only(&self, command: &str) -> Command {
        self.confined(&["/dev".into()], command)
    }

    /// `command` for `sh -c`, able to look at files and nothing else. It ends by `SIGUSR2` when it
    /// tries more.
    pub(crate) fn look_only(&self, command: &str) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args(["sandboxed", "--look", "--", command])
            // They would write only to save time later.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1");
        for (name, value) in std::env::vars_os() {
            if is_secret(&name.to_string_lossy(), &value.to_string_lossy()) {
                cmd.env(name, "[hidden]");
            }
        }
        cmd
    }

    fn confined(&self, writable: &[PathBuf], command: &str) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.arg("sandboxed");
        for dir in writable {
            cmd.arg("--write").arg(dir);
        }
        cmd.arg("--").arg(command);
        cmd
    }

    /// Where the program `name` is, leaving out places the agent can change: `PATH` often names
    /// directories of the repository.
    #[must_use]
    pub fn program(&self, name: &Path) -> Option<PathBuf> {
        let outside = |p: &Path| {
            let dir = std::fs::canonicalize(p.parent()?).ok()?;
            let real = std::fs::canonicalize(p).ok()?;
            (real.is_file() && !self.tainted(&dir) && !self.tainted(&real)).then(|| p.to_owned())
        };
        if name.components().count() > 1 {
            return outside(&std::path::absolute(name).ok()?);
        }
        std::env::split_paths(&std::env::var_os("PATH")?)
            .filter(|d| d.is_absolute())
            .find_map(|d| outside(&d.join(name)))
    }

    /// `PATH` without the places the agent can change, for programs that look up others.
    pub(crate) fn path(&self) -> OsString {
        self.safe_path(&std::env::var_os("PATH").unwrap_or_default())
    }

    fn safe_path(&self, all: &OsStr) -> OsString {
        // Where they really are: a link could be changed later, and a directory that is missing
        // now could be made.
        let safe = std::env::split_paths(all)
            .filter(|d| d.is_absolute())
            .filter_map(|d| resolve(&d))
            .filter(|d| !self.tainted(d));
        // Fails for names with a colon, which cannot come out of `split_paths`.
        std::env::join_paths(safe).unwrap_or_default()
    }

    /// Open the file at `path` (absolute) for changing. With `create` it is made when missing,
    /// with its directories. The kernel checks where it really is, so a symlink that changes
    /// after [`Sandbox::refusal`] leads nowhere.
    pub(crate) async fn open(&self, path: PathBuf, create: bool) -> io::Result<File> {
        let writable = self.writable.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Not a pool thread: the limits stay with the thread for good.
        std::thread::Builder::new().spawn(move || {
            let file = qwea_proc::confine_writes(&writable).and_then(|()| open(&path, create));
            let _ = tx.send(file);
        })?;
        rx.await.map_err(io::Error::other)?
    }

    /// The refusal for a `path` (absolute) outside, else `None`.
    pub(crate) fn refusal(&self, path: &Path) -> Option<ToolOutput> {
        if resolve(path).is_some_and(|r| self.contains(&r)) {
            return None;
        }
        Some(ToolOutput::err(format!(
            "outside the sandbox: files can only be changed in this repository or directory, /tmp and build caches ({})",
            path.display()
        )))
    }
}

/// Whether a variable seems to hold a password or key, which the model gets only with approval.
fn is_secret(name: &str, value: &str) -> bool {
    const WORDS: [&str; 9] = [
        "WEBHOOK",
        "DSN",
        "KEY",
        "TOKEN",
        "SECRET",
        "PASS",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
    ];
    let name = name.to_ascii_uppercase();
    // `https://user:password@host`
    let login = |v: &str| {
        let host = v.split_once("://").map(|(_, rest)| rest);
        host.is_some_and(|h| h.split('/').next().is_some_and(|h| h.contains('@')))
    };
    // git stops at a setting whose name it does not know.
    let plain = ["GIT_CONFIG_KEY_", "GIT_AUTHOR_"];
    !plain.iter().any(|p| name.starts_with(p))
        && (WORDS.iter().any(|w| name.contains(w))
            || ["_PWD", "_PAT"].iter().any(|e| name.ends_with(e))
            || name.starts_with("GIT_CONFIG_VALUE_")
            || value.to_ascii_lowercase().contains("password=")
            || login(value))
}

/// Make the cache directory `dir` when the tool it belongs to is in use: the sandbox can only
/// allow what exists, and the tool could not make it.
fn make(dir: &Path) {
    if dir.parent().is_some_and(Path::is_dir) {
        let _ = std::fs::create_dir(dir);
    }
}

/// Open `path` for changing; with `create` make it and its directories when missing.
pub(crate) fn open(path: &Path, create: bool) -> io::Result<File> {
    if let Some(dir) = path.parent().filter(|_| create) {
        std::fs::create_dir_all(dir)?;
    }
    File::options()
        .read(!create)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path)
}

/// `path` without symlinks; what does not exist yet is kept as written. `None` for a `..` in
/// that part and for a dangling link, whose target would be created.
fn resolve(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(at) {
            return Some(missing.iter().rev().fold(real, |p, c| p.join(c)));
        }
        if at.symlink_metadata().is_ok() {
            return None;
        }
        match at.components().next_back()? {
            Component::Normal(c) => missing.push(c),
            _ => return None,
        }
        at = at.parent()?;
    }
}

/// What may be changed in cargo's directory `dir`, made where cargo expects a directory.
fn cargo_caches(dir: &Path) -> impl Iterator<Item = PathBuf> {
    for d in ["registry", "git"] {
        make(&dir.join(d));
    }
    CARGO.iter().map(move |c| dir.join(c))
}

/// The git repository a directory is in. Found without git, whose answer the repository can
/// choose: `core.worktree` moves the top, and `.git` can be a file that names any directory.
pub(crate) struct Repository {
    /// Where `.git` is.
    pub(crate) top: PathBuf,
    /// The git directory, when it is not below `top`: of a worktree (then the one all worktrees
    /// share) or of a submodule.
    pub(crate) git_dir: Option<PathBuf>,
    /// The index of this directory's files.
    pub(crate) index: PathBuf,
}

impl Repository {
    pub(crate) fn find(cwd: &Path) -> Option<Self> {
        let cwd = std::fs::canonicalize(cwd).ok()?;
        let top = cwd.ancestors().find(|d| d.join(".git").exists())?;
        let dot_git = top.join(".git");
        let linked = dot_git.is_file().then(|| linked(top, &dot_git)).flatten();
        let (own, git_dir) = match linked {
            Some((own, shared)) => (own, Some(shared)),
            None => (dot_git, None),
        };
        Some(Self {
            top: top.to_owned(),
            git_dir,
            index: own.join("index"),
        })
    }
}

/// The git directory the file `dot_git` of `top` names, if that directory agrees, and the one it
/// shares with other worktrees.
fn linked(top: &Path, dot_git: &Path) -> Option<(PathBuf, PathBuf)> {
    let read = |p: &Path| std::fs::read_to_string(p).ok();
    let text = read(dot_git)?;
    let dir = std::fs::canonicalize(top.join(text.strip_prefix("gitdir:")?.trim())).ok()?;
    // A worktree: <shared>/worktrees/<name>, and its `gitdir` file names `dot_git`.
    if dir.parent().is_some_and(|p| p.ends_with("worktrees")) {
        // Relative to its own place, when it is relative.
        let back = dir.join(read(&dir.join("gitdir"))?.trim());
        let agrees = std::fs::canonicalize(back).is_ok_and(|b| b == dot_git);
        let shared = dir.ancestors().nth(2)?.to_owned();
        // A directory named `worktrees` that is no part of a git directory proves nothing: the
        // agent could have written both files.
        let is_git = shared.join("HEAD").is_file() && shared.join("objects").is_dir();
        return (agrees && is_git).then_some((dir, shared));
    }
    // A submodule: below `.git/modules` of a repository that contains it.
    top.ancestors()
        .skip(1)
        .any(|a| dir.starts_with(a.join(".git/modules")))
        .then(|| (dir.clone(), dir))
}

#[cfg(test)]
mod test {
    use std::os::unix::fs::symlink;

    use std::path::Path;
    use std::process::Command;

    use super::{Repository, Sandbox, cargo_caches};

    #[test]
    fn variables_with_secrets_are_known() {
        for (name, value) in [
            ("GITHUB_TOKEN", "x"),
            ("aws_secret_access_key", "x"),
            ("DATABASE_URL", "postgres://me:pw@host/db"),
            ("GIT_CONFIG_VALUE_0", "x"),
            ("MYSQL_PWD", "x"),
            ("GITHUB_PAT", "x"),
            ("DB", "Server=a;Password=b"),
        ] {
            assert!(super::is_secret(name, value), "{name}");
        }
        for (name, value) in [
            ("PATH", "/bin"),
            ("HOMEPAGE", "https://a.b/@c"),
            ("GIT_CONFIG_KEY_0", "x"),
            ("GIT_AUTHOR_NAME", "x"),
            ("OLDPWD", "/a"),
        ] {
            assert!(!super::is_secret(name, value), "{name}");
        }
    }

    #[test]
    fn a_repository_of_everything_is_no_project() {
        let base = std::env::temp_dir().join(format!("qwea-project-{}", std::process::id()));
        let sub = base.join("a/b");
        std::fs::create_dir_all(&sub).expect("create");
        let sub = std::fs::canonicalize(&sub).expect("real");
        // Whatever stands in the temporary directory.
        assert_eq!(Sandbox::project(&sub), Some(sub.clone()));
        std::fs::create_dir(base.join("a/.git")).expect("git");
        assert_eq!(Sandbox::project(&sub).as_deref(), sub.parent());
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn programs_of_an_earlier_sandbox_stay_untrusted() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = std::env::temp_dir().join(format!("qwea-sandbox-follow-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        for d in [&a, &b] {
            std::fs::create_dir_all(d).expect("create");
        }
        let planted = a.join("git");
        std::fs::write(&planted, "#!/bin/sh\n").expect("write");
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        // By hand: every real one can also change the temporary directory and `~/.cache`.
        let new = |d: &Path| Sandbox {
            before: Vec::new(),
            exe: "qwea".into(),
            writable: vec![std::fs::canonicalize(d).expect("real")],
        };
        let first = new(&a);
        assert_eq!(first.program(&planted), None);
        let mut second = new(&b);
        assert!(second.program(&planted).is_some(), "not known to it");
        second.follow(&first);
        assert_eq!(second.program(&planted), None);
        let mut third = new(&b);
        third.follow(&second);
        assert_eq!(third.program(&planted), None);
        assert!(third.refusal(&planted).is_some(), "nor writable");
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn paths_are_judged_by_where_they_really_are() {
        let base = std::env::temp_dir().join(format!("qwea-sandbox-{}", std::process::id()));
        let (inside, outside) = (base.join("in"), base.join("out"));
        std::fs::create_dir_all(inside.join("sub")).expect("mkdir");
        std::fs::create_dir_all(&outside).expect("mkdir");
        std::fs::write(outside.join("f"), "").expect("write");
        symlink(&outside, inside.join("link")).expect("symlink");
        symlink(outside.join("f"), inside.join("file")).expect("symlink");
        symlink(outside.join("new"), inside.join("dangling")).expect("symlink");
        symlink(inside.join("sub"), outside.join("back")).expect("symlink");
        // Without the temporary directory, which holds both.
        let s = Sandbox {
            before: Vec::new(),
            exe: "qwea".into(),
            writable: vec![std::fs::canonicalize(&inside).expect("real")],
        };
        for ok in ["in/a", "in/sub/new/deep/a", "in/sub/../a", "out/back/a"] {
            assert!(s.refusal(&base.join(ok)).is_none(), "{ok}");
        }
        for bad in [
            "out/a",
            "in/../out/a",
            "in/link/a",
            "in/file",
            "in/dangling",
            "in/none/../../out/a",
            "in2",
        ] {
            assert!(s.refusal(&base.join(bad)).is_some(), "{bad}");
        }
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    #[test]
    fn a_repository_cannot_choose_what_is_open() {
        let base = std::env::temp_dir().join(format!("qwea-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/sub")).expect("mkdir");
        std::fs::create_dir_all(base.join("victim")).expect("mkdir");
        let base = std::fs::canonicalize(&base).expect("real");
        let (a, victim) = (base.join("a"), base.join("victim"));
        git(&a, &["init", "-q"]);
        git(&a, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&victim, &["init", "-q"]);
        let find = |d: &Path| Repository::find(d).map(|r| (r.top, r.git_dir));

        git(&a, &["config", "core.worktree", "/"]);
        assert_eq!(find(&a.join("sub")), Some((a.clone(), None)));
        git(&a, &["config", "--unset", "core.worktree"]);

        git(&a, &["worktree", "add", "-q", "../tree"]);
        let tree = base.join("tree");
        assert_eq!(find(&tree), Some((tree.clone(), Some(a.join(".git")))));

        assert_eq!(
            Repository::find(&tree).map(|r| r.index),
            Some(a.join(".git/worktrees/tree/index"))
        );
        let back = a.join(".git/worktrees/tree/gitdir");
        std::fs::write(back, "../../../../tree/.git\n").expect("write");
        assert_eq!(find(&tree), Some((tree.clone(), Some(a.join(".git")))));

        // Both files written by whoever owns only the inner directory.
        let fake = base.join("plain/worktrees/mine");
        std::fs::create_dir_all(&fake).expect("mkdir");
        let dot_git = fake.join(".git");
        std::fs::write(&dot_git, format!("gitdir: {}\n", fake.display())).expect("write");
        std::fs::write(fake.join("gitdir"), dot_git.as_os_str().as_encoded_bytes()).expect("write");
        assert_eq!(find(&fake), Some((fake.clone(), None)));

        // The plain directory of the victim, and a worktree of it that is somebody else's.
        git(&victim, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&victim, &["worktree", "add", "-q", "../theirs"]);
        for link in ["victim/.git", "victim/.git/worktrees/theirs"] {
            let text = format!("gitdir: {}\n", base.join(link).display());
            std::fs::write(tree.join(".git"), text).expect("write");
            assert_eq!(find(&tree), Some((tree.clone(), None)), "{link}");
        }
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn programs_and_settings_of_cargo_stay_closed() {
        let home = std::env::temp_dir().join(format!("qwea-cargo-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("mkdir");
        let open: Vec<_> = cargo_caches(&home).collect();
        assert!(open.contains(&home.join("registry")));
        for closed in ["", "bin", "config.toml", "env"] {
            let p = home.join(closed);
            assert!(!open.iter().any(|o| p.starts_with(o)), "{closed}");
        }
        std::fs::remove_dir_all(&home).expect("cleanup");
    }

    #[tokio::test]
    async fn files_open_only_where_they_really_are_allowed() {
        if !qwea_proc::can_confine_writes() {
            return;
        }
        let base = std::env::temp_dir().join(format!("qwea-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (inside, outside) = (base.join("in"), base.join("out"));
        std::fs::create_dir_all(&inside).expect("mkdir");
        std::fs::create_dir_all(&outside).expect("mkdir");
        std::fs::write(outside.join("f"), "kept").expect("write");
        symlink(outside.join("f"), inside.join("link")).expect("symlink");
        let s = Sandbox {
            before: Vec::new(),
            exe: "qwea".into(),
            writable: vec![std::fs::canonicalize(&inside).expect("real")],
        };
        s.open(inside.join("new/deep"), true).await.expect("inside");
        s.open(inside.join("new/deep"), false).await.expect("again");
        s.open(inside.join("link"), true).await.expect_err("link");
        s.open(outside.join("g/h"), true)
            .await
            .expect_err("outside");
        assert!(!outside.join("g").exists());
        // The limits stay with that thread.
        std::fs::write(outside.join("f"), "free").expect("write");
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn the_path_for_others_names_no_place_inside() {
        let base = std::env::temp_dir().join(format!("qwea-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("in")).expect("mkdir");
        std::fs::create_dir_all(base.join("out")).expect("mkdir");
        let base = std::fs::canonicalize(&base).expect("real");
        symlink(base.join("out"), base.join("in/link")).expect("symlink");
        let s = Sandbox {
            before: Vec::new(),
            exe: "qwea".into(),
            writable: vec![base.join("in")],
        };
        let list = ["in", "in/later/bin", "in/link", "out"].map(|d| base.join(d));
        let path = s.safe_path(&std::env::join_paths(list).expect("join"));
        let left: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(left, [base.join("out"), base.join("out")]);
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn programs_inside_are_passed_over() {
        let sh = |writable: &str| {
            let s = Sandbox {
                before: Vec::new(),
                exe: "qwea".into(),
                writable: vec![writable.into()],
            };
            s.program(Path::new("sh"))
        };
        assert!(sh("/nonexistent").is_some_and(|p| p.is_absolute()));
        assert_eq!(sh("/"), None);
    }
}
