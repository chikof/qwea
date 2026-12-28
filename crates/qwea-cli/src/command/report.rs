//! `qwea report`.

use std::path::Path;
use std::time::{Duration, SystemTime};

use qwea_agent::{Report, span};
use qwea_router::RouterConfig;

use crate::cli::ReportArgs;
use crate::cli_error::CliError;
use crate::cost;
use crate::table::{self, ago, escape};

/// `0`, `850 ms`, `12.3 s`, then as [`span`].
fn took(d: Duration) -> String {
    match d.as_millis() {
        0 => "0".to_owned(),
        1..1000 => format!("{} ms", d.as_millis()),
        1000..90_000 => format!("{:.1} s", d.as_secs_f64()),
        _ => span(d),
    }
}

fn kib(bytes: u64) -> String {
    format!("{}", bytes.div_ceil(1024))
}

fn render(r: &Report, since: &str, now: i64) -> String {
    let mut parts = vec![format!(
        "last {since}: {} sessions, {} turns ({} failed, {} stopped or running), {} summaries",
        r.sessions, r.turns, r.failed, r.stopped, r.summaries
    )];
    let times = [
        ("model", r.model_time()),
        ("your answers to questions", r.waited()),
        ("tools", r.tool_time()),
    ];
    let all: Duration = times.iter().map(|(_, t)| *t).sum();
    if !all.is_zero() {
        let rows = times.map(|(what, t)| {
            let share = t.as_secs_f64() / all.as_secs_f64() * 100.0;
            vec![what.to_owned(), took(t), format!("{share:.0}%")]
        });
        parts.push(table::render(&["time went to", "", ""], &rows));
    }

    let mut models: Vec<_> = r.models.iter().collect();
    models.sort_by_key(|(_, m)| std::cmp::Reverse(m.time));
    let rows: Vec<_> = models
        .into_iter()
        .map(|(name, m)| {
            let t = &m.tokens;
            vec![
                name.to_string(),
                m.calls.to_string(),
                took(m.time),
                t.input.to_string(),
                t.cache_read.to_string(),
                (t.cache_write_5m + t.cache_write_1h).to_string(),
                t.output.to_string(),
                cost::short(&m.cost).unwrap_or_else(|| "-".to_owned()),
            ]
        })
        .collect();
    let head = [
        "model",
        "calls",
        "time",
        "input",
        "cache-read",
        "cache-write",
        "output",
        "API price",
    ];
    if !rows.is_empty() {
        parts.push(table::render(&head, &rows));
    }

    let mut tools: Vec<_> = r.tools.iter().filter(|(_, t)| t.calls > 0).collect();
    tools.sort_by_key(|(_, t)| std::cmp::Reverse(t.time + t.waited));
    let rows: Vec<_> = tools
        .into_iter()
        .map(|(name, t)| {
            vec![
                name.to_string(),
                t.calls.to_string(),
                t.failed.to_string(),
                t.denied.to_string(),
                took(t.time),
                took(t.waited),
                kib(t.bytes),
            ]
        })
        .collect();
    let head = [
        "tool", "calls", "failed", "denied", "ran", "waited", "KiB read",
    ];
    if !rows.is_empty() {
        parts.push(table::render(&head, &rows));
    }

    let mut again: Vec<_> = r.tools.iter().filter(|(_, t)| t.repeated > 0).collect();
    again.sort_by_key(|(_, t)| std::cmp::Reverse(t.repeated_bytes));
    let rows: Vec<_> = again
        .into_iter()
        .map(|(name, t)| {
            vec![
                name.to_string(),
                t.repeated.to_string(),
                t.after_summary.to_string(),
                kib(t.repeated_bytes),
            ]
        })
        .collect();
    let head = ["same call, same result", "times", "after a summary", "KiB"];
    if !rows.is_empty() {
        parts.push(table::render(&head, &rows));
    }

    if !r.feedback.is_empty() {
        let notes = r.feedback.iter().map(|f| {
            let age = Duration::from_millis(now.saturating_sub(f.ts).try_into().unwrap_or(0));
            let text = f.text.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{}  {}  {}", f.session, ago(age), escape(&text))
        });
        let notes: Vec<_> = notes.collect();
        parts.push(format!("your feedback\n{}", notes.join("\n")));
    }
    if r.unreadable > 0 {
        parts.push(format!("{} lines or files are unreadable", r.unreadable));
    }
    parts.join("\n\n")
}

pub(crate) fn run(config: &Path, args: &ReportArgs) -> Result<(), CliError> {
    let (meter, warning) = cost::meter(config);
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    let now = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
    let now = i64::try_from(now.as_millis()).unwrap_or(i64::MAX);
    // The argument parser checked it.
    let from = now.saturating_sub(qwea_router::parse_since(&args.since).unwrap_or(now));
    let dir = RouterConfig::data_dir().join("sessions");
    let report = Report::read(&dir, from, &meter).map_err(|e| CliError::Sessions(dir, e))?;
    println!("{}", render(&report, &args.since, now));
    Ok(())
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use qwea_agent::{Feedback, ModelUse, Report, ToolUse};

    use super::render;

    #[test]
    fn shows_only_what_there_is_and_no_control_characters() {
        let mut r = Report::default();
        let empty = "last 7d: 0 sessions, 0 turns (0 failed, 0 stopped or running), 0 summaries";
        assert_eq!(render(&r, "7d", 0), empty);
        r.models.insert(
            "qwen4".into(),
            ModelUse {
                calls: 2,
                time: Duration::from_secs(30),
                ..ModelUse::default()
            },
        );
        r.tools.insert(
            "bash".into(),
            ToolUse {
                calls: 1,
                time: Duration::from_millis(500),
                waited: Duration::from_millis(89_500),
                ..ToolUse::default()
            },
        );
        r.feedback.push(Feedback {
            ts: 0,
            session: "00000000000000aa".into(),
            text: "two\nlines\u{1b}[2J".into(),
        });
        let text = render(&r, "7d", 3 * 60 * 60 * 1000);
        let row = |start: &str| {
            let line = text.lines().find(|l| l.starts_with(start)).expect(start);
            line.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        assert_eq!(row("your answers"), "your answers to questions 89.5 s 75%");
        assert_eq!(row("qwen4"), "qwen4 2 30.0 s 0 0 0 0 -");
        assert_eq!(row("bash"), "bash 1 0 0 500 ms 89.5 s 0");
        assert_eq!(row("0000"), "00000000000000aa 3 h ago two lines\\u{1b}[2J");
        assert!(!text.contains("same call"));
    }
}
