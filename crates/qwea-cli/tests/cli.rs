//! Black-box tests of the `qwea` binary against a temp config file.
#![allow(clippy::unwrap_used, missing_docs)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use sha2::{Digest as _, Sha256};

struct Env {
    dir: PathBuf,
    config: PathBuf,
}

impl Env {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("qwea-cli-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            config: dir.join("router.toml"),
            dir,
        }
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_qwea"))
            .args(args)
            .env("QWEA_CONFIG", &self.config)
            .env("XDG_DATA_HOME", self.dir.join("data"))
            .env_remove("QWEA_ADMIN_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn key_create_stores_only_a_hash_with_mode_0600() {
    let e = Env::new("key");
    let out = e.run(&["key", "create", "laptop", "--admin"], "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let plain = text(&out.stdout).trim().to_owned();
    assert!(
        plain.starts_with("qwea-sk-") && plain.len() == 72,
        "{plain}"
    );
    assert!(text(&out.stderr).contains("only time it is shown"));

    let file = std::fs::read_to_string(&e.config).unwrap();
    let cfg: toml::Value = toml::from_str(&file).unwrap();
    let stored = cfg["client_key"][0]["sha256"].as_str().unwrap();
    let want: String = Sha256::digest(plain.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        stored, want,
        "stored hash must be SHA-256 of the printed key"
    );
    assert!(
        !file.contains(&plain),
        "plaintext key must never be written"
    );
    let mode = std::fs::metadata(&e.config).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let list = e.run(&["key", "list"], "");
    assert_eq!(text(&list.stdout).trim(), "laptop\tadmin");
    let dup = e.run(&["key", "create", "laptop"], "");
    assert_eq!(dup.status.code(), Some(1));
    assert!(text(&dup.stderr).contains("already exists"));
    assert!(e.run(&["key", "remove", "laptop"], "").status.success());
    assert_eq!(
        e.run(&["key", "remove", "laptop"], "").status.code(),
        Some(1)
    );
}

#[test]
fn account_add_reads_key_from_stdin_and_lists_only_its_tail() {
    let e = Env::new("acct");
    let out = e.run(
        &["account", "add", "work-1"],
        "sk-ant-api03-SECRETSECRET1234\n",
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let list = text(&e.run(&["account", "list"], "").stdout);
    assert_eq!(list.trim(), "work-1\tanthropic\t****1234");
    assert!(!list.contains("SECRETSECRET"));
    let mode = std::fs::metadata(&e.config).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(
        e.run(&["account", "add", "work-1"], "x\n").status.code(),
        Some(1)
    );
    assert!(e.run(&["account", "remove", "work-1"], "").status.success());
    assert_eq!(text(&e.run(&["account", "list"], "").stdout), "");
}

#[test]
fn account_import_hides_static_oauth_and_rejects_api_keys() {
    let e = Env::new("oauth-import");
    let args = ["account", "import", "work"];
    let bad = e.run(&args, "sk-ant-api03-not-oauth\n");
    assert!(!bad.status.success());
    assert!(!e.config.exists());
    let token = "sk-ant-oat01-test-secret";
    let out = e.run(&args, token);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains(token));
    assert!(!text(&out.stdout).contains(token));
    let list = e.run(&["account", "list"], "");
    assert_eq!(text(&list.stdout).trim(), "work\tanthropic\toauth");
    assert!(!e.run(&args, token).status.success());
    assert!(e.run(&["account", "remove", "work"], "").status.success());
    assert!(!std::fs::read_to_string(&e.config).unwrap().contains(token));
}

#[test]
fn account_login_rejects_wrong_state_before_exchange() {
    let e = Env::new("oauth-login");
    let out = e.run(
        &["account", "login", "work", "--org", "--manual"],
        "code#wrong\n",
    );
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("OAuth callback state does not match"));
    let url = reqwest::Url::parse(text(&out.stdout).trim()).unwrap();
    assert_eq!(url.host_str(), Some("claude.com"));
    assert_eq!(url.path(), "/oauth/authorize");
    assert!(
        url.query_pairs()
            .any(|(k, v)| k == "scope" && v.contains("org:create_api_key"))
    );
    assert!(!e.config.exists());
}

#[test]
fn agent_uses_ambient_tokens_only_for_direct_anthropic() {
    let e = Env::new("oauth-agent");
    let agent = |args: &[&str], anthropic: &str, claude: &str| {
        Command::new(env!("CARGO_BIN_EXE_qwea"))
            .args([
                "agent",
                "--model",
                "claude-sonnet-5",
                "--no-sandbox",
                "--no-instructions",
            ])
            .args(args)
            .current_dir(&e.dir)
            .env("QWEA_CONFIG", &e.config)
            .env("XDG_CONFIG_HOME", &e.dir)
            .env("XDG_DATA_HOME", &e.dir)
            .env_remove("QWEA_KEY")
            .env("ANTHROPIC_OAUTH_TOKEN", anthropic)
            .env("CLAUDE_CODE_OAUTH_TOKEN", claude)
            .output()
            .unwrap()
    };
    // EOF without a prompt exercises connection selection without sending an API request.
    let direct = ["--url", "https://api.anthropic.com"];
    let invalid = "invalid\nheader";
    for out in [
        agent(&direct, "first", invalid),
        agent(&direct, " ", "second"),
        agent(&["--url", "http://localhost:8080"], invalid, invalid),
        agent(&["--url", direct[1], "--key", "explicit"], invalid, invalid),
    ] {
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    for url in [
        None,
        Some("https://api.anthropic.com.example"),
        Some("http://api.anthropic.com"),
    ] {
        let args = url.map(|url| ["--url", url]);
        let out = agent(args.as_ref().map_or(&[], |a| &a[..]), "first", "second");
        assert!(!out.status.success());
        assert!(
            text(&out.stderr).contains("no client key"),
            "{}",
            text(&out.stderr)
        );
    }
}

#[test]
fn account_add_provider_flag_is_listed_and_validated() {
    let e = Env::new("prov");
    let out = e.run(
        &["account", "add", "oa", "--provider", "openai"],
        "sk-proj-OPENAIKEY5678\n",
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let list = text(&e.run(&["account", "list"], "").stdout);
    assert_eq!(list.trim(), "oa\topenai\t****5678");
    let bad = e.run(&["account", "add", "g", "--provider", "gemini"], "k\n");
    assert_eq!(bad.status.code(), Some(2));
    assert!(text(&bad.stderr).contains("gemini"));
}

#[test]
fn account_add_rejects_empty_and_malformed_stdin_without_touching_config() {
    let e = Env::new("empty");
    for bad in [
        "",
        "\n",
        "two words\n",
        "sk-first\nsk-second\n",
        "sk-a\u{7}b\n",
        "\u{feff}sk-bom\n",
        &"k".repeat(5000),
    ] {
        let out = e.run(&["account", "add", "x"], bad);
        assert_eq!(out.status.code(), Some(1), "{bad:?}");
        assert!(!e.config.exists(), "config must not be created on failure");
    }
    assert!(text(&e.run(&["account", "add", "x"], "").stderr).contains("no API key"));
}

#[test]
fn account_add_trims_crlf_and_trailing_blank_lines() {
    let e = Env::new("crlf");
    let out = e.run(&["account", "add", "w"], "sk-ant-api03-CRLFKEY9876\r\n\r\n");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let file = std::fs::read_to_string(&e.config).unwrap();
    assert!(file.contains("\"sk-ant-api03-CRLFKEY9876\""), "{file}");
}

#[test]
fn usage_without_admin_key_fails_and_bad_args_exit_2() {
    let e = Env::new("usage");
    let out = e.run(&["usage"], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("QWEA_ADMIN_KEY"));
    assert_eq!(
        e.run(&["usage", "--group-by", "planet"], "").status.code(),
        Some(2)
    );
    let since = e.run(&["usage", "--since", "3w"], "");
    assert_eq!(since.status.code(), Some(2));
    assert!(text(&since.stderr).contains("<n>h or <n>d"));
}

#[test]
fn bad_url_is_reported_as_such() {
    let e = Env::new("badurl");
    let out = e.run(&["status", "--url", "not a url", "--key", "k"], "");
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("bad router URL"), "{err}");
    assert!(err.contains("warning: --key"), "{err}");
}

/// Serve on an ephemeral port, query `usage` and `status`, then stop it with SIGTERM.
#[test]
fn serve_answers_usage_and_status_and_exits_on_sigterm() {
    let e = Env::new("serve");
    let created = e.run(&["key", "create", "ops", "--admin"], "");
    assert!(created.status.success(), "{}", text(&created.stderr));
    let admin = text(&created.stdout).trim().to_owned();
    assert!(
        e.run(&["account", "add", "a"], "sk-ant-api03-LIVE0001\n")
            .status
            .success()
    );
    let mut cfg = std::fs::read_to_string(&e.config).unwrap();
    cfg = cfg.replace("127.0.0.1:7878", "127.0.0.1:0");
    std::fs::write(&e.config, cfg).unwrap();

    let mut server = Command::new(env!("CARGO_BIN_EXE_qwea"))
        .args(["router", "serve", "--json-logs"])
        .env("QWEA_CONFIG", &e.config)
        .env("XDG_DATA_HOME", e.dir.join("data"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stderr.take().unwrap()).lines();
    let addr = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|l| {
            l.contains("qwea router listening")
                .then(|| {
                    l.split("\"addr\":\"")
                        .nth(1)?
                        .split('"')
                        .next()
                        .map(str::to_owned)
                })
                .flatten()
        })
        .expect("listening line on stderr");
    // Keep draining stderr so the server never blocks on a full pipe.
    let drain = std::thread::spawn(move || lines.map_while(Result::ok).count());
    let url = format!("http://{addr}");
    let remote = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_qwea"))
            .args(args)
            .args(["--url", &url])
            .env("QWEA_CONFIG", &e.config)
            .env("QWEA_ADMIN_KEY", &admin)
            .output()
            .unwrap()
    };

    let status = remote(&["status"]);
    assert!(status.status.success(), "{}", text(&status.stderr));
    assert_eq!(
        text(&status.stdout).trim(),
        "a  anthropic  active  in-flight 0"
    );
    assert!(status.stderr.is_empty(), "{}", text(&status.stderr));
    let usage = remote(&["usage", "--since", "1h"]);
    assert!(usage.status.success(), "{}", text(&usage.stderr));
    assert!(
        text(&usage.stdout).starts_with("group"),
        "{}",
        text(&usage.stdout)
    );

    let term = Command::new("kill")
        .args(["-TERM", &server.id().to_string()])
        .status()
        .unwrap();
    assert!(term.success());
    let exit = server.wait().unwrap();
    assert!(exit.success(), "{exit:?}");
    drain.join().unwrap();
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut server.stdout.take().unwrap(), &mut stdout).unwrap();
    assert_eq!(stdout, "", "logs belong on stderr");
    assert!(e.dir.join("data/qwea/ledger.db").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn sandboxed_commands_change_only_what_they_may() {
    if !qwea_proc::can_confine_writes() {
        eprintln!("skipped: no Landlock");
        return;
    }
    let e = Env::new("sandbox");
    let (inside, outside) = (e.dir.join("in"), e.dir.join("out"));
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let kept = outside.join("kept");
    std::fs::write(&kept, "kept").unwrap();
    let run = |command: &str| {
        let command = command
            .replace("OUT", outside.to_str().unwrap())
            .replace("IN", inside.to_str().unwrap());
        e.run(
            &[
                "sandboxed",
                "--write",
                inside.to_str().unwrap(),
                "--write",
                "/dev",
                "--write",
                "/nonexistent",
                "--",
                &command,
            ],
            "",
        )
    };
    let out = run(
        "cat OUT/kept && echo a > IN/f && mkdir IN/d && mv IN/f IN/d/g && rm -r IN/d && echo x > /dev/null",
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "kept");
    for bad in [
        "echo x > OUT/new",
        "echo x >> OUT/kept",
        ": > OUT/kept",
        "rm OUT/kept",
        "mv OUT/kept IN/stolen",
        "mkdir OUT/d",
        "ln -s OUT/kept IN/l && echo x > IN/l",
        "sh -c 'echo x > OUT/new'",
        "truncate -s 0 OUT/kept",
    ] {
        let out = run(bad);
        assert!(!out.status.success(), "{bad}");
    }
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    assert_eq!(run("exit 7").status.code(), Some(7));
}

#[cfg(target_os = "linux")]
#[test]
fn a_look_is_stopped_before_it_does_more() {
    use std::os::unix::process::ExitStatusExt as _;
    let e = Env::new("look");
    let kept = e.dir.join("kept");
    std::fs::write(&kept, "kept\n").unwrap();
    let listener = std::os::unix::net::UnixListener::bind(e.dir.join("socket")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let probe = e.run(&["sandboxed", "--look", "--", "true"], "");
    if text(&probe.stderr).contains("sandbox: ") {
        eprintln!("skipped: {}", text(&probe.stderr));
        return;
    }
    assert!(probe.status.success(), "{probe:?}");
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let run = |command: &str| {
        let command = command
            .replace("DIR", e.dir.to_str().unwrap())
            .replace("OTHER", &other.id().to_string());
        e.run(&["sandboxed", "--look", "--", &command], "")
    };
    for (command, want) in [
        ("cat DIR/kept | sort | head -1", "kept\n"),
        ("ls -l DIR/kept 2>/dev/null | wc -l | tr -d ' '", "1\n"),
        ("cat DIR/none 2>/dev/null; echo $?", "1\n"),
        ("find DIR -name kept -exec cat {} +", "kept\n"),
        ("timeout 9 sh -c 'echo a; (echo b)'; echo c >&2", "a\nb\n"),
        // It stays in the group.
        (
            "timeout 9 sh -c 'cut -d\" \" -f5 /proc/$$/stat /proc/$PPID/stat | uniq | wc -l'",
            "1\n",
        ),
        (
            "cat <(sleep 0.1; echo sub) 2>/dev/null || echo sub",
            "sub\n",
        ),
        ("git -C DIR rev-parse 2>/dev/null || echo no", "no\n"),
    ] {
        let out = run(command);
        assert_eq!(text(&out.stdout), want, "{command}: {}", text(&out.stderr));
        assert!(out.status.success(), "{command}");
    }
    assert_eq!(run("exit 7").status.code(), Some(7));
    // What somebody types elsewhere.
    let out = run("for t in /dev/pts/* /dev/ptmx; do (: < $t) 2>/dev/null && echo open; done");
    assert_eq!(text(&out.stdout), "");
    for more in [
        "echo x > DIR/new",
        "echo x >> DIR/kept || true",
        ": <> DIR/new",
        "rm -f DIR/kept",
        "mv DIR/kept DIR/moved",
        "mkdir DIR/d; true",
        "ln -s x DIR/l",
        "chmod 777 DIR/kept",
        "touch DIR/kept",
        "truncate -s 0 DIR/kept",
        "kill OTHER; true",
        "sh -c 'sh -c \"echo x > DIR/new\"' 2>/dev/null | cat; echo fine",
        "bash -c 'echo x > /dev/tcp/127.0.0.1/9' 2>/dev/null; true",
        "echo x > /dev/shm/qwea-look",
        "curl -s --unix-socket DIR/socket http://x/; true",
        "touch DIR/new & true",
        "(mkdir DIR/d) >/dev/null 2>&1 &",
        "setsid -f touch DIR/new",
        "sleep 30 & echo started",
        "timeout 20 sh -c 'touch DIR/new; sleep 41.5'; echo end",
        "flock DIR/kept true; true",
        "exec rm DIR/kept",
    ] {
        let out = run(more);
        let signal = out.status.signal();
        assert_eq!(signal, Some(qwea_proc::SIGUSR2), "{more}: {out:?}");
    }
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept\n");
    assert!(!e.dir.join("new").exists() && !e.dir.join("d").exists());
    assert!(listener.accept().is_err(), "nobody reached the socket");
    assert!(other.try_wait().unwrap().is_none(), "still alive");
    other.kill().unwrap();
    other.wait().unwrap();
}
