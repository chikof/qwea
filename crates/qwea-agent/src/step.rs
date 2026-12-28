//! What a UI shows of a finished tool call. It comes from the call and its result alone, so a
//! resumed session looks as it did.

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::approval::visible;
use crate::tool::brief;

/// Most lines of detail per call.
const MAX_LINES: usize = 12;
/// Unchanged lines kept around a change.
const CONTEXT: usize = 1;
/// Characters of a command's last line or a page's title.
const NOTE: usize = 32;
/// Lines of an error.
const ERROR_LINES: usize = 3;
/// Longest line kept; a UI cuts at its width anyway.
const MAX_LINE: usize = 400;

/// What a line of detail is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailKind {
    /// Unchanged text next to a change.
    Context,
    /// Text that is gone.
    Removed,
    /// New text.
    Added,
    /// Why the call failed.
    Error,
    /// How much is left out.
    More,
}

/// One line below a finished tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detail {
    /// What it is.
    pub kind: DetailKind,
    /// The line.
    pub text: Box<str>,
}

#[derive(Deserialize)]
struct Edit {
    old_string: String,
    new_string: String,
}

#[derive(Deserialize)]
struct Write {
    content: String,
}

fn detail(kind: DetailKind, text: &str) -> Detail {
    Detail {
        kind,
        text: visible(&text.replace('\t', "    "))
            .chars()
            .take(MAX_LINE)
            .collect::<String>()
            .into(),
    }
}

/// The result in a few words, and lines that say more.
pub(crate) fn describe(
    name: &str,
    input: &RawValue,
    result: &str,
    is_error: bool,
) -> (String, Vec<Detail>) {
    if is_error {
        return failure(name, result);
    }
    let count = |one: &str, many: &str| {
        // Remarks of the tool.
        let remark = |l: &&str| l.starts_with('…') || l.starts_with("(offset");
        let more = if result.lines().any(|l| l.starts_with('…')) {
            "+"
        } else {
            ""
        };
        let found = result.lines().filter(|l| !l.is_empty() && !remark(l));
        match found.count() {
            _ if result.trim_end() == format!("no {many}") => result.trim_end().to_owned(),
            1 if more.is_empty() => format!("1 {one}"),
            n => format!("{n}{more} {many}"),
        }
    };
    match name {
        "read" => (count("line", "lines"), Vec::new()),
        "grep" => (count("match", "matches"), Vec::new()),
        "glob" => (count("file", "files"), Vec::new()),
        "bash" if result.starts_with("Background job ") => ("in the background".into(), Vec::new()),
        "bash" => {
            let last = output(result).last().copied().unwrap_or_default();
            (short(last), Vec::new())
        }
        "tasks" => (result.replace(" completed", ""), Vec::new()),
        "web_fetch" => {
            let title = result.lines().find_map(|l| l.strip_prefix("Title: "));
            (short(title.unwrap_or_default()), Vec::new())
        }
        "write" => match serde_json::from_str::<Write>(input.get()) {
            Ok(w) => (format!("+{}", w.content.lines().count()), Vec::new()),
            Err(_) => Default::default(),
        },
        "edit" => match serde_json::from_str::<Edit>(input.get()) {
            Ok(e) => {
                let (mut note, lines) = change(&e.old_string, &e.new_string);
                let times = result.strip_prefix("replaced ");
                let times = times.and_then(|r| r.split(' ').next()).unwrap_or("1");
                if times != "1" {
                    note.push_str(&format!(" ×{times}"));
                }
                (note, lines)
            }
            Err(_) => Default::default(),
        },
        _ => Default::default(),
    }
}

/// The beginning of one line.
fn short(line: &str) -> String {
    let mut note = brief(line.trim());
    if let Some((at, _)) = note.char_indices().nth(NOTE) {
        note.truncate(at);
        note.push('…');
    }
    note
}

/// Lines a command printed, without the headings of the result.
fn output(result: &str) -> Vec<&str> {
    let heading = |l: &str| {
        l.starts_with("exit: ") || matches!(l, "--- stdout ---" | "--- stderr ---") || l.is_empty()
    };
    result.lines().filter(|l| !heading(l.trim())).collect()
}

fn failure(name: &str, result: &str) -> (String, Vec<Detail>) {
    if result.starts_with("denied") {
        return (result.lines().next().unwrap_or_default().into(), Vec::new());
    }
    let first = result.lines().next().unwrap_or_default();
    let code = first.strip_prefix("exit: ").filter(|_| name == "bash");
    let (note, lines) = match code {
        Some(code) => {
            let lines = output(result);
            // The end of the output says what went wrong.
            let from = lines.len().saturating_sub(ERROR_LINES);
            (format!("exit {code}"), lines[from..].to_vec())
        }
        None => ("failed".into(), result.lines().take(ERROR_LINES).collect()),
    };
    let lines = lines.into_iter().map(|l| detail(DetailKind::Error, l));
    (note, lines.collect())
}

/// Lines removed and added, with the common lines around them shortened.
fn change(old: &str, new: &str) -> (String, Vec<Detail>) {
    let (old, new): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
    let same = |(a, b): &(&&str, &&str)| a == b;
    let head = old.iter().zip(&new).take_while(same).count();
    let (old_rest, new_rest) = (&old[head..], &new[head..]);
    let pairs = old_rest.iter().rev().zip(new_rest.iter().rev());
    let tail = pairs.take_while(same).count();
    let removed = &old_rest[..old_rest.len() - tail];
    let added = &new_rest[..new_rest.len() - tail];
    let after = &old_rest[old_rest.len() - tail..];

    let context = |l: &&str| detail(DetailKind::Context, l);
    let mut lines: Vec<_> = old[head.saturating_sub(CONTEXT)..head]
        .iter()
        .map(context)
        .collect();
    lines.extend(removed.iter().map(|l| detail(DetailKind::Removed, l)));
    lines.extend(added.iter().map(|l| detail(DetailKind::Added, l)));
    lines.extend(after.iter().take(CONTEXT).map(context));
    if lines.len() > MAX_LINES {
        let more = lines.len() - (MAX_LINES - 1);
        lines.truncate(MAX_LINES - 1);
        lines.push(detail(DetailKind::More, &format!("… {more} more lines")));
    }
    (format!("+{} -{}", added.len(), removed.len()), lines)
}

#[cfg(test)]
mod test {
    use serde_json::value::RawValue;

    use super::{DetailKind, describe};

    fn seen(name: &str, input: &str, result: &str, is_error: bool) -> (String, Vec<String>) {
        let input = RawValue::from_string(input.to_owned()).expect("json");
        let (note, lines) = describe(name, &input, result, is_error);
        let mark = |k| match k {
            DetailKind::Context => ' ',
            DetailKind::Removed => '-',
            DetailKind::Added => '+',
            DetailKind::Error => '!',
            DetailKind::More => '…',
        };
        let lines = lines.iter().map(|d| format!("{}{}", mark(d.kind), d.text));
        (note, lines.collect())
    }

    #[test]
    fn edits_show_what_changed() {
        let input = r#"{"old_string":"a\nb\nc\nd\ne","new_string":"a\nb\nX\nY\nd\ne"}"#;
        let (note, lines) = seen("edit", input, "replaced 1 occurrence(s)", false);
        assert_eq!(note, "+2 -1");
        assert_eq!(lines, [" b", "-c", "+X", "+Y", " d"]);
        let input = r#"{"old_string":"a\na","new_string":"a\na\na"}"#;
        assert_eq!(seen("edit", input, "", false).0, "+1 -0");
        let input = r#"{"old_string":"a","new_string":"b\u202e"}"#;
        let (note, lines) = seen("edit", input, "replaced 40 occurrence(s)", false);
        assert_eq!((note.as_str(), &*lines[1]), ("+1 -1 ×40", "+b\\u{202e}"));
        let long = "x\\n".repeat(50);
        let input = format!(r#"{{"old_string":"y","new_string":"{long}"}}"#);
        let (note, lines) = seen("edit", &input, "", false);
        assert_eq!((note.as_str(), lines.len()), ("+50 -1", 12));
        assert_eq!(lines[11], "…… 40 more lines");
    }

    #[test]
    fn failures_say_why() {
        let out = "exit: 101\n--- stdout ---\n1\n2\n--- stderr ---\n3\nerror: no\n\n";
        let (note, lines) = seen("bash", "{}", out, true);
        assert_eq!(note, "exit 101");
        assert_eq!(lines, ["!2", "!3", "!error: no"]);
        let (note, lines) = seen("edit", "{}", "old_string not found", true);
        assert_eq!(
            (note.as_str(), &*lines[0]),
            ("failed", "!old_string not found")
        );
        let denied = seen("bash", "{}", "denied by user", true);
        assert_eq!(denied, ("denied by user".to_owned(), Vec::new()));
    }

    #[test]
    fn successes_are_short() {
        let note = |name, result| seen(name, r#"{"content":"a\nb"}"#, result, false).0;
        assert_eq!(note("read", "1\ta\n2\tb\n"), "2 lines");
        assert_eq!(note("grep", "no matches"), "no matches");
        assert_eq!(
            note("grep", "a:1:x\n… more matches omitted\n"),
            "1+ matches"
        );
        assert_eq!(note("glob", "a\nb\n\n"), "2 files");
        assert_eq!(note("write", "wrote 3 bytes"), "+2");
        let out = "exit: 0\n--- stdout ---\nok\n14 passed\n";
        assert_eq!(note("bash", out), "14 passed");
        assert_eq!(note("bash", "exit: 0\n"), "");
        assert_eq!(note("my_tool", "x"), "");
    }
}
