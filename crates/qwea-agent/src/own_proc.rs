//! Keeping the model out of `/proc/<pid>` files that hold secrets (environment, command line,
//! memory, file descriptors) of any process, the agent's own above all: they hold the client
//! key, and a process always passes the ptrace check on itself, so `set_non_dumpable` does not
//! cover in-process tools.
//!
//! The rule is textual, so it needs no pid or thread bookkeeping: a path is refused when it names
//! one of [`SECRET`] under any `/proc/<n>` or `/proc/<n>/task/<t>`, or anything under
//! `/proc/self` or `/proc/thread-self`. It is applied to the spelled path, the lexically
//! normalized path and the canonical path before opening, and to the opened file itself
//! afterwards ([`opened_refused`]), which closes races with a swapped symlink and a procfs
//! mounted somewhere else.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::RawFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use ignore::WalkBuilder;
use tokio::fs::OpenOptions;

use crate::sandbox::Sandbox;
use crate::tool::ToolOutput;

/// Entries of `/proc/<n>` and `/proc/<n>/task/<t>` the tools never touch.
const SECRET: [&str; 11] = [
    "environ",
    "cmdline",
    "mem",
    "auxv",
    "fd",
    "fdinfo",
    "map_files",
    "maps",
    "smaps",
    "stack",
    "syscall",
];

fn is_id(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_secret_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|n| SECRET.contains(&n))
}

/// Whether `path` (absolute) is a secret `/proc` file as spelled.
fn secret(path: &Path) -> bool {
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir)
        || parts.next() != Some(Component::Normal(OsStr::new("proc")))
    {
        return false;
    }
    let Some(Component::Normal(who)) = parts.next() else {
        return false;
    };
    if who == "self" || who == "thread-self" {
        return true;
    }
    if !is_id(who) {
        return false;
    }
    match parts.next() {
        Some(Component::Normal(n)) if is_secret_name(n) => true,
        Some(Component::Normal(n)) if n == "task" => {
            matches!(parts.next(), Some(Component::Normal(t)) if is_id(t))
                && matches!(parts.next(), Some(Component::Normal(n)) if is_secret_name(n))
        }
        _ => false,
    }
}

/// `path` with `.` and `..` folded away, without touching the file system.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Whether a tool must not open `path` (absolute): as spelled, normalized or canonical it is a
/// secret `/proc` file. `/proc/self/fd/3` does not canonicalize, hence the textual checks.
fn refuses(path: &Path) -> bool {
    secret(path) || secret(&lexical(path)) || std::fs::canonicalize(path).is_ok_and(|c| secret(&c))
}

/// The `st_dev` of procfs, as mounted at `/proc`. Any mount of the same procfs shares it.
fn proc_dev() -> Option<u64> {
    static DEV: OnceLock<Option<u64>> = OnceLock::new();
    *DEV.get_or_init(|| std::fs::metadata("/proc").ok().map(|m| m.dev()))
}

/// Whether the open `fd` is a secret procfs file. The link text of an open procfs file is
/// the real `/proc/<tid>/..` path, whatever path or symlink led there; a procfs bind-mounted
/// elsewhere (`unshare -Urm`, then `/proc/<p>/root/<mnt>/..`) shows its own mount path instead,
/// and is recognized by its device: on procfs, a path outside `/proc` or a secret file name
/// (or parent directory name, for `fdinfo/N` and `map_files/X`) is refused.
fn fd_refused(fd: RawFd) -> bool {
    let link = format!("/proc/self/fd/{fd}");
    let Ok(target) = std::fs::read_link(&link) else {
        return false;
    };
    if secret(&target) {
        return true;
    }
    let on_procfs = std::fs::metadata(&link)
        .ok()
        .zip(proc_dev())
        .is_some_and(|(m, dev)| m.dev() == dev);
    on_procfs
        && (!target.starts_with("/proc")
            || [Some(&*target), target.parent()]
                .into_iter()
                .flatten()
                .any(|p| p.file_name().is_some_and(is_secret_name)))
}

/// Whether `file`, just opened, is a secret procfs file.
pub(crate) fn opened_refused(file: &impl std::os::fd::AsRawFd) -> bool {
    fd_refused(file.as_raw_fd())
}

fn refused() -> ToolOutput {
    ToolOutput::err("refused: agent process files")
}

/// The refusal for a path that must not be opened, else `None`.
pub(crate) fn refusal(path: &Path) -> Option<ToolOutput> {
    refuses(path).then(refused)
}

/// Like [`open`], for changing the file and inside the sandbox when there is one. With `create`
/// the file and its directories are made when missing. It is not truncated: a secret file is
/// refused before anything is written.
pub(crate) async fn open_to_change(
    path: PathBuf,
    create: bool,
    sandbox: Option<&Sandbox>,
) -> Result<tokio::fs::File, ToolOutput> {
    if let Some(r) = refusal(&path) {
        return Err(r);
    }
    let file = match sandbox {
        Some(s) => s.open(path, create).await,
        None => crate::sandbox::open(&path, create),
    };
    let file = file.map_err(|e| ToolOutput::err(e.to_string()))?;
    if opened_refused(&file) {
        return Err(refused());
    }
    Ok(tokio::fs::File::from_std(file))
}

/// Open `path` after the path check and check the opened file again.
pub(crate) async fn open(path: &Path, opts: &OpenOptions) -> Result<tokio::fs::File, ToolOutput> {
    if let Some(r) = refusal(path) {
        return Err(r);
    }
    let file = opts
        .open(path)
        .await
        .map_err(|e| ToolOutput::err(e.to_string()))?;
    if opened_refused(&file) {
        return Err(refused());
    }
    Ok(file)
}

/// Read a whole file as text; `None` when it turns out to be a secret `/proc` file.
pub(crate) fn read_to_string(path: &Path) -> io::Result<Option<String>> {
    let mut file = File::open(path)?;
    if opened_refused(&file) {
        return Ok(None);
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(text))
}

/// A walk of `root` that skips secret `/proc` entries instead of failing on a `root` of `/` or
/// `/proc`. The caller has already passed `root` through [`refusal`].
pub(crate) fn walker(root: &Path) -> WalkBuilder {
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut walk = WalkBuilder::new(root);
    // Only a root that is, contains or lies in `/proc` can reach such entries.
    if canon == Path::new("/") || canon.starts_with("/proc") {
        let root = root.to_path_buf();
        walk.filter_entry(move |e| {
            !secret(&canon.join(e.path().strip_prefix(&root).unwrap_or(e.path())))
        });
    }
    walk
}

#[cfg(test)]
mod test {
    use std::path::Path;

    use super::{opened_refused, refuses, secret, walker};

    #[test]
    fn secret_files_of_every_process_are_recognized() {
        for p in [
            "/proc/self",
            "/proc/self/environ",
            "/proc/self/status",
            "/proc/thread-self/environ",
            "/proc/1/environ",
            "/proc/1/cmdline",
            "/proc/1/mem",
            "/proc/1/fd",
            "/proc/1/fd/0",
            "/proc/1/maps",
            "/proc/1/task/7/environ",
            "/proc/1/task/7/fd/3",
            "/proc/1/environ/",
        ] {
            assert!(secret(Path::new(p)), "{p}");
        }
        for p in [
            "/proc",
            "/proc/1",
            "/proc/1/status",
            "/proc/1/task",
            "/proc/1/task/7/status",
            "/proc/1/task/x/environ",
            "/proc/cpuinfo",
            "/proc/selfish",
            "/proc/x/environ",
            "/tmp/proc/1/environ",
            "environ",
        ] {
            assert!(!secret(Path::new(p)), "{p}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_every_spelling_and_symlink() {
        let pid = std::process::id();
        for p in [
            "/proc/self/task/../environ".to_owned(),
            "/proc/1/../self/environ".to_owned(),
            "/proc/../proc/1/environ".to_owned(),
            "/proc/self/./cmdline".to_owned(),
            "/proc/self/root/proc/1/environ".to_owned(),
            "/dev/fd".to_owned(),
            format!("/proc/{pid}/task/{pid}/environ"),
        ] {
            assert!(refuses(Path::new(&p)), "{p}");
        }
        let dir = std::env::temp_dir().join(format!("qwea-own-proc-{pid}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let dir_link = dir.join("me");
        std::os::unix::fs::symlink("/proc/self", &dir_link).expect("symlink");
        let file_link = dir.join("env");
        std::os::unix::fs::symlink("/proc/self/environ", &file_link).expect("symlink");
        assert!(refuses(&dir_link.join("environ")));
        assert!(refuses(&file_link));
        // What the path check cannot see, the opened file shows.
        let file = std::fs::File::open(&file_link).expect("open");
        assert!(opened_refused(&file));
        let plain = std::fs::File::open(dir.join("../")).expect("open dir");
        assert!(!opened_refused(&plain));
        std::fs::remove_dir_all(&dir).expect("rm");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn walk_of_proc_skips_secret_entries() {
        let mut saw_other = false;
        for e in walker(Path::new("/proc")).max_depth(Some(3)).build() {
            // Unreadable directories (`/proc/tty/driver`) are fine; leaks are not.
            let Ok(e) = e else { continue };
            assert!(!secret(e.path()), "{}", e.path().display());
            saw_other |= e.file_name() == "cpuinfo";
        }
        assert!(saw_other);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tool_test {
    use std::path::Path;

    use serde_json::value::RawValue;

    use crate::approval::Approval;
    use crate::tool::{Tool, ToolCtx};

    async fn call(tool: Tool, input: &str) -> (bool, String) {
        let ctx = ToolCtx {
            cwd: Path::new("/tmp"),
            approval: Approval::Yes,
            sink: &crate::sink::Sink::Null,
            workers: None,
            asked: std::sync::OnceLock::new(),
            outputs: None,
            wake: None,
            sandbox: None,
            budget: usize::MAX,
            vision: true,
            bash: crate::profile::BashLimits::default(),
        };
        let raw = RawValue::from_string(input.to_owned()).expect("json");
        let out = tool.run(&raw, &ctx).await;
        (out.is_error, out.content.into_string())
    }

    #[tokio::test]
    async fn tools_refuse_secret_proc_files() {
        let pid = std::process::id();
        let ppid = std::os::unix::process::parent_id();
        for path in [
            "/proc/self/environ".to_owned(),
            "/proc/thread-self/environ".to_owned(),
            format!("/proc/{pid}/environ"),
            format!("/proc/{ppid}/environ"),
            "/proc/1/cmdline".to_owned(),
        ] {
            let inputs = [
                (Tool::Read, format!(r#"{{"path":"{path}"}}"#)),
                (Tool::Grep, format!(r#"{{"pattern":".","path":"{path}"}}"#)),
                (Tool::Glob, format!(r#"{{"pattern":"*","path":"{path}"}}"#)),
                (
                    Tool::Edit,
                    format!(r#"{{"path":"{path}","old_string":"a","new_string":"b"}}"#),
                ),
                (Tool::Write, format!(r#"{{"path":"{path}","content":"x"}}"#)),
            ];
            for (tool, input) in inputs {
                let (err, text) = call(tool, &input).await;
                assert!(
                    err && text == "refused: agent process files",
                    "{tool:?} {path}: {text}"
                );
            }
        }
        let (err, text) = call(Tool::Grep, r#"{"pattern":"PATH","path":"/proc/self"}"#).await;
        assert!(err && text == "refused: agent process files", "{text}");
    }

    #[tokio::test]
    async fn tools_refuse_a_symlink_to_a_secret_file() {
        let dir = std::env::temp_dir().join(format!("qwea-own-proc-tool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let link = dir.join("env");
        std::os::unix::fs::symlink("/proc/self/environ", &link).expect("symlink");
        let input = format!(r#"{{"path":"{}"}}"#, link.display());
        let (err, text) = call(Tool::Read, &input).await;
        assert!(err && text == "refused: agent process files", "{text}");
        std::fs::remove_dir_all(&dir).expect("rm");
    }

    /// procfs bind-mounted in a user namespace is reached through `/proc/<p>/root/<mnt>/..`:
    /// no path check sees `/proc`, so only the opened file shows it.
    #[tokio::test]
    async fn tools_refuse_procfs_mounted_elsewhere() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mnt = std::env::temp_dir().join(format!("qwea-own-proc-mnt-{}", std::process::id()));
        std::fs::create_dir_all(&mnt).expect("mkdir");
        let script = format!("mount --rbind /proc {} && exec sleep 10", mnt.display());
        let Ok(mut child) = Command::new("unshare")
            .args(["-Urm", "sh", "-c", &script])
            .stderr(Stdio::null())
            .spawn()
        else {
            return; // no unshare
        };
        let spelled = format!(
            "/proc/{}/root{}/{}/environ",
            child.id(),
            mnt.display(),
            std::process::id()
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while std::fs::metadata(&spelled).is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        // Skip where user namespaces or the mount are not allowed.
        if std::fs::metadata(&spelled).is_ok() {
            for tool in [Tool::Read, Tool::Grep, Tool::Edit] {
                let input = match tool {
                    Tool::Grep => format!(r#"{{"pattern":".","path":"{spelled}"}}"#),
                    Tool::Edit => {
                        format!(r#"{{"path":"{spelled}","old_string":"a","new_string":"b"}}"#)
                    }
                    _ => format!(r#"{{"path":"{spelled}"}}"#),
                };
                let (err, text) = call(tool, &input).await;
                // `grep` skips a file refused after the open instead of failing the walk.
                let skipped = tool == Tool::Grep && !err && text == "no matches";
                // `edit` opens for writing too: procfs says no before anything is read.
                let denied = tool == Tool::Edit && err && text.contains("Permission denied");
                assert!(
                    skipped || denied || (err && text == "refused: agent process files"),
                    "{tool:?}: {text}"
                );
            }
        }
        child.kill().expect("kill");
        child.wait().expect("wait");
        std::fs::remove_dir(&mnt).ok();
    }

    #[tokio::test]
    async fn write_to_a_device_still_works() {
        let (err, text) = call(Tool::Write, r#"{"path":"/dev/null","content":"x"}"#).await;
        assert!(!err, "{text}");
    }

    #[tokio::test]
    async fn edit_rewrites_through_the_checked_handle() {
        let dir = std::env::temp_dir().join(format!("qwea-own-proc-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("f");
        std::fs::write(&file, "hello world\nbye").expect("write");
        let input = format!(
            r#"{{"path":"{}","old_string":"world","new_string":"you"}}"#,
            file.display()
        );
        let (err, text) = call(Tool::Edit, &input).await;
        assert!(!err, "{text}");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "hello you\nbye"
        );
        std::fs::remove_dir_all(&dir).expect("rm");
    }

    #[tokio::test]
    async fn walks_over_proc_skip_secret_entries_without_failing() {
        let (err, text) = call(Tool::Glob, r#"{"pattern":"**/environ","path":"/proc"}"#).await;
        assert!(!err && text.starts_with("no files"), "{text}");
        let (err, text) = call(
            Tool::Grep,
            r#"{"pattern":".","path":"/proc","glob":"**/environ"}"#,
        )
        .await;
        assert!(!err && !text.contains("environ:"), "{text}");
    }
}
