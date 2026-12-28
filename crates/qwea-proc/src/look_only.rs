//! Running a command that may look at files and nothing else.
//!
//! Landlock refuses changes and signals to processes outside. A seccomp filter knows the calls
//! that change nothing and hands every other one to a supervisor, which ends the command: at that
//! point it has done nothing that would have to be undone, so it can run again with more rights.
#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use landlock::{
    ABI, Access as _, AccessFs, CompatLevel, Compatible as _, Ruleset, RulesetAttr as _,
    RulesetCreatedAttr as _, RulesetStatus, Scope, path_beneath_rules,
};
use libc::{c_long, sock_filter};

/// Linux 6.12, the first that keeps signals inside.
const LEVEL: ABI = ABI::V6;

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xc000_00b7;

/// Offsets in `struct seccomp_data`, little-endian.
const DATA_NR: u32 = 0;
const DATA_ARCH: u32 = 4;
const DATA_ARGS: u32 = 16;

/// `open` flags that can change something.
const CHANGES: u32 = (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC).cast_unsigned();

/// How long processes may go on after the shell ended.
const GRACE: Duration = Duration::from_millis(300);

/// Devices whose reading takes nothing from anybody, unlike a terminal.
const DEVICES: [&str; 5] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
];

/// `fcntl` commands about the descriptor, and locks as far as reading a file gives them.
const FCNTLS: [u32; 14] = [
    libc::F_DUPFD as u32,
    libc::F_DUPFD_CLOEXEC as u32,
    libc::F_GETFD as u32,
    libc::F_SETFD as u32,
    libc::F_GETFL as u32,
    libc::F_SETFL as u32,
    libc::F_GETLK as u32,
    libc::F_SETLK as u32,
    libc::F_SETLKW as u32,
    libc::F_GETPIPE_SZ as u32,
    libc::F_SETPIPE_SZ as u32,
    libc::F_ADD_SEALS as u32,
    libc::F_GET_SEALS as u32,
    // F_DUPFD_QUERY
    1027,
];

const LOCAL: [u32; 1] = [libc::AF_UNIX.cast_unsigned()];

/// Requests that only ask, or concern the descriptor alone.
const IOCTLS: [u32; 8] = [
    libc::TCGETS as u32,
    libc::TIOCGWINSZ as u32,
    libc::TIOCGPGRP as u32,
    libc::FIONREAD as u32,
    libc::FIOCLEX as u32,
    libc::FIONCLEX as u32,
    libc::FIONBIO as u32,
    // TCGETS2
    0x802c_542a,
];

/// Calls that change nothing outside the process, given that Landlock guards what it opens.
/// Signals are among them where only threads can be named (`tgkill`): Landlock keeps those inside.
#[rustfmt::skip]
const HARMLESS: &[c_long] = &[
    // Descriptors
    libc::SYS_read, libc::SYS_readv, libc::SYS_pread64, libc::SYS_preadv, libc::SYS_preadv2,
    libc::SYS_write, libc::SYS_writev, libc::SYS_pwrite64, libc::SYS_pwritev, libc::SYS_pwritev2,
    libc::SYS_close, libc::SYS_close_range, libc::SYS_lseek, libc::SYS_dup, libc::SYS_dup3,
    libc::SYS_pipe2, libc::SYS_fsync, libc::SYS_fdatasync,
    libc::SYS_ftruncate, libc::SYS_sendfile, libc::SYS_splice, libc::SYS_tee, libc::SYS_vmsplice,
    libc::SYS_copy_file_range, libc::SYS_readahead, libc::SYS_fadvise64,
    libc::SYS_epoll_create1, libc::SYS_epoll_ctl, libc::SYS_epoll_pwait, libc::SYS_epoll_pwait2,
    libc::SYS_ppoll, libc::SYS_pselect6, libc::SYS_eventfd2, libc::SYS_signalfd4,
    libc::SYS_inotify_init1, libc::SYS_inotify_add_watch, libc::SYS_inotify_rm_watch,
    libc::SYS_timerfd_create, libc::SYS_timerfd_settime, libc::SYS_timerfd_gettime,
    // Files
    libc::SYS_fstat, libc::SYS_newfstatat, libc::SYS_statx, libc::SYS_statfs, libc::SYS_fstatfs,
    libc::SYS_getdents64, libc::SYS_readlinkat, libc::SYS_faccessat, libc::SYS_faccessat2,
    libc::SYS_getcwd, libc::SYS_chdir, libc::SYS_fchdir, libc::SYS_umask,
    libc::SYS_getxattr, libc::SYS_lgetxattr, libc::SYS_fgetxattr,
    libc::SYS_listxattr, libc::SYS_llistxattr, libc::SYS_flistxattr,
    // Sockets, which cannot reach anything: see `connect`
    libc::SYS_socketpair, libc::SYS_shutdown, libc::SYS_getsockopt, libc::SYS_setsockopt,
    libc::SYS_getsockname, libc::SYS_getpeername, libc::SYS_recvfrom, libc::SYS_recvmsg,
    // Memory
    libc::SYS_mmap, libc::SYS_munmap, libc::SYS_mprotect, libc::SYS_mremap, libc::SYS_madvise,
    libc::SYS_msync, libc::SYS_mincore, libc::SYS_mlock, libc::SYS_mlock2, libc::SYS_munlock,
    libc::SYS_membarrier, libc::SYS_memfd_create, libc::SYS_brk,
    libc::SYS_pkey_alloc, libc::SYS_pkey_free, libc::SYS_pkey_mprotect,
    // Processes and threads
    libc::SYS_clone, libc::SYS_clone3, libc::SYS_execve, libc::SYS_execveat, libc::SYS_exit,
    libc::SYS_exit_group, libc::SYS_wait4, libc::SYS_waitid, libc::SYS_pidfd_open,
    libc::SYS_futex, libc::SYS_futex_waitv, libc::SYS_get_robust_list, libc::SYS_set_robust_list,
    libc::SYS_rseq, libc::SYS_set_tid_address, libc::SYS_prctl,
    libc::SYS_getpid, libc::SYS_getppid, libc::SYS_gettid, libc::SYS_getpgid, libc::SYS_getsid,
    libc::SYS_getuid, libc::SYS_geteuid, libc::SYS_getgid, libc::SYS_getegid,
    libc::SYS_getresuid, libc::SYS_getresgid, libc::SYS_getgroups, libc::SYS_capget,
    libc::SYS_getrlimit, libc::SYS_setrlimit, libc::SYS_getrusage, libc::SYS_getpriority,
    libc::SYS_sched_yield, libc::SYS_sched_getaffinity, libc::SYS_sched_getscheduler,
    libc::SYS_sched_getparam, libc::SYS_sched_getattr, libc::SYS_sched_get_priority_max,
    libc::SYS_sched_get_priority_min,
    libc::SYS_rt_sigaction, libc::SYS_rt_sigprocmask, libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigsuspend, libc::SYS_rt_sigpending, libc::SYS_rt_sigtimedwait,
    libc::SYS_sigaltstack, libc::SYS_tkill, libc::SYS_tgkill, libc::SYS_restart_syscall,
    // Limits of its own, which only add to these
    libc::SYS_seccomp, libc::SYS_landlock_create_ruleset, libc::SYS_landlock_add_rule,
    libc::SYS_landlock_restrict_self,
    // System and time
    libc::SYS_uname, libc::SYS_sysinfo, libc::SYS_getrandom, libc::SYS_getcpu, libc::SYS_times,
    libc::SYS_clock_gettime, libc::SYS_clock_getres, libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep, libc::SYS_gettimeofday, libc::SYS_getitimer, libc::SYS_setitimer,
    libc::SYS_timer_create, libc::SYS_timer_settime, libc::SYS_timer_gettime,
    libc::SYS_timer_getoverrun, libc::SYS_timer_delete,
];

/// Older forms of the same.
#[cfg(target_arch = "x86_64")]
#[rustfmt::skip]
const HARMLESS_OLD: &[c_long] = &[
    libc::SYS_stat, libc::SYS_lstat, libc::SYS_access, libc::SYS_readlink, libc::SYS_getdents,
    libc::SYS_pipe, libc::SYS_dup2, libc::SYS_poll, libc::SYS_select, libc::SYS_epoll_create,
    libc::SYS_epoll_wait, libc::SYS_eventfd, libc::SYS_signalfd, libc::SYS_inotify_init,
    libc::SYS_fork, libc::SYS_vfork, libc::SYS_getpgrp, libc::SYS_arch_prctl, libc::SYS_time,
    libc::SYS_alarm, libc::SYS_pause,
];
#[cfg(not(target_arch = "x86_64"))]
const HARMLESS_OLD: &[c_long] = &[];

/// When a call goes through without the supervisor.
enum Rule {
    Always,
    /// The low half of the argument has none of these bits.
    Without(u32, u32),
    /// The argument is a null pointer.
    Null(u32),
    /// The low half of the argument is one of these.
    OneOf(u32, &'static [u32]),
    /// Never: it fails as if the system did not know it, and programs do without.
    Unknown,
}

fn rules() -> Vec<(c_long, Rule)> {
    let mut rules = vec![
        (libc::SYS_openat, Rule::Without(2, CHANGES)),
        // It takes its flags from memory, where a filter cannot see them.
        (libc::SYS_openat2, Rule::Unknown),
        // `timeout` would leave the group by which the whole command can be ended.
        (libc::SYS_setpgid, Rule::Unknown),
        // Does the work of other calls out of sight.
        (libc::SYS_io_uring_setup, Rule::Unknown),
        (libc::SYS_fcntl, Rule::OneOf(1, &FCNTLS)),
        (libc::SYS_ioctl, Rule::OneOf(1, &IOCTLS)),
        // Its own limits only.
        (libc::SYS_prlimit64, Rule::Without(0, u32::MAX)),
        (libc::SYS_socket, Rule::OneOf(0, &LOCAL)),
        // To whom it is connected, which can only be itself.
        (libc::SYS_sendto, Rule::Null(4)),
    ];
    #[cfg(target_arch = "x86_64")]
    rules.push((libc::SYS_open, Rule::Without(1, CHANGES)));
    let harmless = HARMLESS.iter().chain(HARMLESS_OLD);
    rules.extend(harmless.map(|nr| (*nr, Rule::Always)));
    rules
}

fn load(offset: u32) -> sock_filter {
    op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0, 0)
}

fn give(what: u32) -> sock_filter {
    op(libc::BPF_RET | libc::BPF_K, what, 0, 0)
}

/// Skip `yes` or `no` instructions, depending on the loaded value.
fn jump(test: u32, k: u32, yes: u8, no: u8) -> sock_filter {
    op(libc::BPF_JMP | test | libc::BPF_K, k, yes, no)
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "instruction codes fit in 16 bits"
)]
fn op(code: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

fn program() -> Vec<sock_filter> {
    const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
    const ASK: u32 = libc::SECCOMP_RET_USER_NOTIF;
    const UNKNOWN: u32 = libc::SECCOMP_RET_ERRNO | libc::ENOSYS.cast_unsigned();
    let equal = libc::BPF_JEQ;
    let mut p = vec![
        // Calls of another architecture have other numbers.
        load(DATA_ARCH),
        jump(equal, ARCH, 1, 0),
        give(ASK),
        load(DATA_NR),
    ];
    for (nr, rule) in rules() {
        let nr = u32::try_from(nr).expect("a call number is small");
        let then = match rule {
            Rule::Always => vec![give(ALLOW)],
            Rule::Unknown => vec![give(UNKNOWN)],
            Rule::Without(arg, bits) => vec![
                load(DATA_ARGS + 8 * arg),
                jump(libc::BPF_JSET, bits, 0, 1),
                give(ASK),
                give(ALLOW),
            ],
            Rule::Null(arg) => vec![
                load(DATA_ARGS + 8 * arg),
                jump(equal, 0, 0, 2),
                load(DATA_ARGS + 8 * arg + 4),
                jump(equal, 0, 1, 0),
                give(ASK),
                give(ALLOW),
            ],
            Rule::OneOf(arg, values) => {
                let mut then = vec![load(DATA_ARGS + 8 * arg)];
                for v in values {
                    then.extend([jump(equal, *v, 0, 1), give(ALLOW)]);
                }
                then.push(give(ASK));
                then
            }
        };
        let skip = u8::try_from(then.len()).expect("a rule is short");
        p.push(jump(equal, nr, 0, skip));
        p.extend(then);
    }
    p.push(give(ASK));
    p
}

/// Confine this thread and what it starts. What the filter does not let through waits on the
/// returned descriptor.
fn confine() -> io::Result<OwnedFd> {
    let mut readable: Vec<_> = DEVICES.iter().map(PathBuf::from).collect();
    for entry in std::fs::read_dir("/")? {
        let entry = entry?;
        // What a link points to is below another entry, or is /dev.
        if entry.file_name() != "dev" && !entry.file_type()?.is_symlink() {
            readable.push(entry.path());
        }
    }
    let status = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_write(LEVEL) | AccessFs::ReadFile)
        .and_then(|r| r.scope(Scope::from_all(LEVEL)))
        .and_then(Ruleset::create)
        // What files cannot have is left out.
        .map(|r| r.set_compatibility(CompatLevel::BestEffort))
        .and_then(|r| {
            r.add_rules(path_beneath_rules(
                ["/dev/null"],
                AccessFs::from_write(LEVEL),
            ))
        })
        .and_then(|r| r.add_rules(path_beneath_rules(&readable, AccessFs::ReadFile)))
        .and_then(landlock::RulesetCreated::restrict_self)
        .map_err(io::Error::other)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err(io::Error::other("Landlock is not enforced"));
    }
    let mut filter = program();
    let program = libc::sock_fprog {
        len: u16::try_from(filter.len()).map_err(io::Error::other)?,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: `program` points to `filter`, both live during the call, which only reads them.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &raw const program,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = i32::try_from(fd).map_err(io::Error::other)?;
    // SAFETY: the call returned a new descriptor that nobody else has.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What to do about a call.
enum Verdict {
    /// Let it go on. Landlock still guards it: memory can change after it was read here.
    Go,
    Fail(i32),
    /// It wants more than looking.
    More,
}

/// Up to `buf.len()` bytes at `at` in the memory of `pid`.
fn peek(pid: u32, at: u64, buf: &mut [u8]) -> &[u8] {
    let n = File::open(format!("/proc/{pid}/mem")).and_then(|f| f.read_at(buf, at));
    &buf[..n.unwrap_or(0)]
}

fn until_nul(bytes: &[u8]) -> Option<&[u8]> {
    bytes.iter().position(|b| *b == 0).map(|n| &bytes[..n])
}

fn judge(call: &libc::seccomp_notif) -> Verdict {
    if call.data.arch != ARCH {
        return Verdict::More;
    }
    let mut buf = [0; 64];
    let nr = c_long::from(call.data.nr);
    let path = match nr {
        libc::SYS_openat => call.data.args[1],
        #[cfg(target_arch = "x86_64")]
        libc::SYS_open => call.data.args[0],
        libc::SYS_connect => {
            let address = peek(call.pid, call.data.args[1], &mut buf);
            // The family comes first, in two bytes.
            return match address.get(2..).and_then(until_nul) {
                // Every look at a user's name tries these, and reads /etc/passwd without them.
                Some(b"/var/run/nscd/socket" | b"/run/nscd/socket") => Verdict::Fail(libc::ENOENT),
                Some(p) if p.starts_with(b"/run/systemd/userdb/") => Verdict::Fail(libc::ENOENT),
                _ => Verdict::More,
            };
        }
        _ => return Verdict::More,
    };
    match until_nul(peek(call.pid, path, &mut buf)) {
        Some(b"/dev/null" | b"/dev/stdout" | b"/dev/stderr") => Verdict::Go,
        // As without a terminal. Programs try it and go on.
        Some(b"/dev/tty") => Verdict::Fail(libc::ENXIO),
        _ => Verdict::More,
    }
}

/// Answer the calls that wait on `listener`. `true` when one wants more: it keeps waiting.
fn supervise(listener: &OwnedFd) -> bool {
    let fd = listener.as_raw_fd();
    loop {
        // SAFETY: plain numbers, for which all zeros is a value; the kernel wants them zero.
        let mut call: libc::seccomp_notif = unsafe { std::mem::zeroed() };
        // SAFETY: `call` is what this request writes to.
        if unsafe { libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_RECV as _, &raw mut call) } != 0 {
            match io::Error::last_os_error().raw_os_error() {
                // Interrupted, or the caller is gone.
                Some(libc::EINTR | libc::ENOENT) => continue,
                _ => return false,
            }
        }
        let (error, flags) = match judge(&call) {
            Verdict::Go => (0, libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32),
            Verdict::Fail(e) => (-e, 0),
            Verdict::More => return true,
        };
        let answer = libc::seccomp_notif_resp {
            id: call.id,
            val: 0,
            error,
            flags,
        };
        // It fails when the caller is gone, which is as well.
        // SAFETY: `answer` is what this request reads.
        unsafe { libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_SEND as _, &raw const answer) };
    }
}

/// Close every descriptor but the standard ones in programs started from now on: one that is
/// open for writing would pass by the limits.
fn keep_descriptors() -> io::Result<()> {
    // SAFETY: takes plain integers and changes a flag of descriptors.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Children of this process, which gets those of children that have ended.
fn children() -> Vec<libc::pid_t> {
    let threads = std::fs::read_dir("/proc/self/task").into_iter().flatten();
    threads
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("children")).ok())
        .flat_map(|all| {
            let pids = all.split_whitespace().filter_map(|p| p.parse().ok());
            pids.collect::<Vec<_>>()
        })
        .collect()
}

/// End the children. Those they leave become children, so it takes several rounds.
fn end_children() {
    for pid in children() {
        // SAFETY: `kill` takes two plain integers. A child keeps its number until it is waited
        // for; at worst it was just now, and then nobody has the number yet.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    std::thread::sleep(Duration::from_millis(1));
}

/// The next child that ended and how. With `block` it waits for one. `None` when there is none
/// left, `Some(None)` when none has ended yet.
fn reap(block: bool) -> Option<Option<(libc::pid_t, ExitStatus)>> {
    let mut status = 0;
    loop {
        let flags = if block { 0 } else { libc::WNOHANG };
        // SAFETY: `status` is what the call writes to.
        match unsafe { libc::waitpid(-1, &raw mut status, flags) } {
            0 => return Some(None),
            pid if pid > 0 => return Some(Some((pid, ExitStatus::from_raw(status)))),
            _ if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) => {}
            _ => return None,
        }
    }
}

/// Run `command` to its end, able to look at files and nothing else: no changes, no network, no
/// services, no signals to others. `None` when it tried more or left something running, which has
/// ended by then. For a process that exists for this alone and has no other children.
///
/// # Errors
/// When the system cannot confine it (it takes Linux 6.12 with Landlock and seccomp), or the
/// program cannot be started.
pub fn look_only(mut command: Command) -> io::Result<Option<ExitStatus>> {
    keep_descriptors()?;
    // SAFETY: takes plain integers.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Without this list, nothing could be ended.
    std::fs::metadata("/proc/thread-self/children")?;
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // A service may store the memory of a crashed program.
    // SAFETY: `none` is what the call reads.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const none) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let more = Arc::new(AtomicBool::new(false));
    let (hand, listener) = channel::<OwnedFd>();
    // Started first, so that it is not confined itself.
    std::thread::Builder::new().spawn({
        let more = Arc::clone(&more);
        move || {
            if let Ok(l) = listener.recv()
                && supervise(&l)
            {
                more.store(true, Ordering::Release);
                loop {
                    end_children();
                }
            }
        }
    })?;
    // This thread is confined for good. It ends at once: the command could send it signals.
    let started = std::thread::Builder::new().spawn(move || {
        let l = confine()?;
        let _ = hand.send(l);
        command.spawn()
    })?;
    let started = started.join();
    let shell = started.map_err(|_| io::Error::other("cannot start"))??;
    let mut ended: Option<(ExitStatus, Instant)> = None;
    while let Some(child) = reap(ended.is_none()) {
        match (child, ended) {
            (Some((pid, status)), _) if pid.cast_unsigned() == shell.id() => {
                ended = Some((status, Instant::now()));
            }
            // It would go on without anybody to answer its calls.
            (None, Some((_, at))) if at.elapsed() > GRACE => {
                more.store(true, Ordering::Release);
                end_children();
            }
            // What is about to end by itself, such as the source of a `<(...)`, gets a moment.
            (None, _) => std::thread::sleep(Duration::from_millis(2)),
            (Some(_), _) => {}
        }
    }
    let ended = ended.filter(|_| !more.load(Ordering::Acquire));
    Ok(ended.map(|(status, _)| status))
}
