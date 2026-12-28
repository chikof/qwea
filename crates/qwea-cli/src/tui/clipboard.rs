//! Images from the clipboard and from pasted or dropped file names.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use qwea_agent::Sandbox;
use tokio::process::Command;

/// Longest a clipboard tool may take.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The image in the clipboard, through `wl-paste` or `xclip`.
pub(super) async fn image(sandbox: Option<&Sandbox>) -> Result<Vec<u8>, String> {
    let tools: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
    ];
    let mut found = false;
    for (tool, args) in tools {
        let program = match sandbox {
            Some(s) => s.program(Path::new(tool)),
            None => Some(tool.into()),
        };
        let Some(program) = program else { continue };
        let run = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(TIMEOUT, run).await {
            Ok(Ok(o)) if o.status.success() && !o.stdout.is_empty() => return Ok(o.stdout),
            Ok(Err(_)) => {}
            _ => found = true,
        }
    }
    Err(if found {
        "no image in the clipboard".to_owned()
    } else {
        "pasting images needs wl-paste or xclip".to_owned()
    })
}

/// The image file `pasted` names, as terminals paste a dropped file: an absolute path or a
/// `file://` URL, maybe quoted or with escaped spaces.
pub(super) fn image_path(pasted: &str) -> Option<PathBuf> {
    let s = pasted.trim();
    let quoted = ['\'', '"']
        .into_iter()
        .find_map(|q| s.strip_prefix(q)?.strip_suffix(q));
    let s = quoted.map_or_else(|| unescape(s), str::to_owned);
    let path = match s.strip_prefix("file://") {
        Some(url) => PathBuf::from(OsString::from_vec(percent_decode(url))),
        None => PathBuf::from(s),
    };
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    (matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
        && path.is_absolute()
        && path.is_file())
    .then_some(path)
}

/// `s` without the backslashes a shell needs.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        out.extend(if c == '\\' { chars.next() } else { Some(c) });
    }
    out
}

/// `url` with every `%XX` as the byte it stands for.
fn percent_decode(url: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(url.len());
    let mut rest = url.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        let hex = tail.get(..2).filter(|_| b == b'%');
        let byte = hex
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(byte.unwrap_or(b));
        rest = if byte.is_some() { &tail[2..] } else { tail };
    }
    out
}

#[cfg(test)]
mod test {
    use super::image_path;

    #[test]
    fn dropped_files_are_recognized() {
        let dir = std::env::temp_dir().join(format!("qwea-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("ä b(1).PNG");
        std::fs::write(&file, "").expect("write");
        let p = file.to_str().expect("utf8");
        for s in [
            p.to_owned(),
            format!(" '{p}'\n"),
            p.replace(' ', "\\ ")
                .replace('(', "\\(")
                .replace(')', "\\)"),
            format!("file://{}", p.replace(' ', "%20").replace('ä', "%C3%A4")),
        ] {
            assert_eq!(image_path(&s).as_deref(), Some(&*file), "{s}");
        }
        assert_eq!(image_path("ä b(1).PNG"), None);
        assert_eq!(image_path("/nonexistent/x.png"), None);
        assert_eq!(image_path(&format!("look at {p}")), None);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
