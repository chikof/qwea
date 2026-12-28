//! Images in the transcript, as lines of text cells, so that they scroll, clip and hide behind
//! popups like text.
//!
//! In kitty and Ghostty the cells are Unicode placeholders: the image is sent once, and each
//! cell names the image (its colour) and its place in it (two combining marks). Elsewhere each
//! cell is a half block showing two pixels.

use std::hash::{BuildHasher as _, RandomState};
use std::io::Cursor;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};
use qwea_agent::Sandbox;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Largest picture in cells.
const MAX_COLS: u32 = 60;
const MAX_ROWS: u32 = 20;
/// Pixels sent per cell; about what a cell has on a high resolution screen.
const CELL: (u32, u32) = (16, 32);
/// Base64 bytes per escape sequence.
const CHUNK: usize = 4096;
const PLACEHOLDER: char = '\u{10eeee}';
/// Combining marks for the numbers 0 to 63, from kitty's `rowcolumn-diacritics.txt`.
const MARKS: [char; 64] = [
    '\u{305}', '\u{30d}', '\u{30e}', '\u{310}', '\u{312}', '\u{33d}', '\u{33e}', '\u{33f}',
    '\u{346}', '\u{34a}', '\u{34b}', '\u{34c}', '\u{350}', '\u{351}', '\u{352}', '\u{357}',
    '\u{35b}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}',
    '\u{36a}', '\u{36b}', '\u{36c}', '\u{36d}', '\u{36e}', '\u{36f}', '\u{483}', '\u{484}',
    '\u{485}', '\u{486}', '\u{487}', '\u{592}', '\u{593}', '\u{594}', '\u{595}', '\u{597}',
    '\u{598}', '\u{599}', '\u{59c}', '\u{59d}', '\u{59e}', '\u{59f}', '\u{5a0}', '\u{5a1}',
    '\u{5a8}', '\u{5a9}', '\u{5ab}', '\u{5ac}', '\u{5af}', '\u{5c4}', '\u{610}', '\u{611}',
    '\u{612}', '\u{613}', '\u{614}', '\u{615}', '\u{616}', '\u{617}', '\u{657}', '\u{658}',
];

/// What the terminal can draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Method {
    /// Kitty graphics, wrapped for tmux or not.
    Kitty { tmux: bool },
    /// Two pixels per cell.
    Blocks,
    /// Nothing: both ways need colours, and `NO_COLOR` is set.
    Off,
}

impl Method {
    /// Go by the environment: `QWEA_IMAGES` (`kitty` or `blocks`), else the terminal's own
    /// variables. Inside tmux those are of the terminal tmux was started in, and tmux must pass
    /// the images on (`allow-passthrough`).
    pub(super) fn detect(sandbox: Option<&Sandbox>) -> Self {
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        let tmux = set("TMUX");
        if set("NO_COLOR") {
            return Self::Off;
        }
        match std::env::var("QWEA_IMAGES").as_deref() {
            Ok("kitty") => return Self::Kitty { tmux },
            Ok("blocks") => return Self::Blocks,
            _ => {}
        }
        let term = std::env::var("TERM").unwrap_or_default();
        let graphics = set("KITTY_WINDOW_ID")
            || set("GHOSTTY_RESOURCES_DIR")
            || term.contains("kitty")
            || term.contains("ghostty");
        let passes = || {
            let program = match sandbox {
                Some(s) => s.program(Path::new("tmux")),
                None => Some("tmux".into()),
            };
            program.is_some_and(|p| {
                std::process::Command::new(p)
                    .args(["show", "-Apv", "allow-passthrough"])
                    .output()
                    .is_ok_and(|o| matches!(o.stdout.trim_ascii(), b"on" | b"all"))
            })
        };
        if graphics && (!tmux || passes()) {
            Self::Kitty { tmux }
        } else {
            Self::Blocks
        }
    }
}

/// Draws the pictures of one screen.
#[derive(Debug)]
pub(super) struct Pictures {
    method: Method,
    /// Id of the next picture. The top byte tells this process apart from another one in the
    /// same terminal; the bottom byte is the colour of the cells.
    next: u32,
    /// Escape sequences to write before the next draw.
    pub(super) pending: Vec<u8>,
    sent: Vec<u32>,
}

/// One picture. Only its size is read at first; it is decoded when it comes into view.
#[derive(Debug)]
pub(super) struct Picture {
    path: PathBuf,
    cols: u16,
    rows: u16,
    cells: Cells,
}

#[derive(Debug)]
enum Cells {
    /// Not decoded yet.
    Unread,
    /// Could not be decoded; the space stays empty.
    Broken,
    Kitty(u32),
    /// Two pixels per cell, upper row first.
    Blocks(Vec<[u8; 3]>),
}

/// The size in cells of an image of `w` by `h` pixels; a cell is twice as high as wide.
fn cells(w: u32, h: u32) -> (u32, u32) {
    let (w, h) = (w.max(1), h.max(1));
    // Small images keep their size at 8 by 16 pixels per cell.
    let cols = w.div_ceil(8).min(MAX_COLS);
    let rows = (cols * h).div_ceil(w * 2).max(1);
    if rows <= MAX_ROWS {
        return (cols, rows);
    }
    ((MAX_ROWS * 2 * w / h).clamp(1, MAX_COLS), MAX_ROWS)
}

/// `cmd` for the terminal, through tmux when needed.
fn escape(out: &mut Vec<u8>, cmd: &str, tmux: bool) {
    if tmux {
        out.extend_from_slice(b"\x1bPtmux;\x1b\x1b_G");
        out.extend_from_slice(cmd.as_bytes());
        out.extend_from_slice(b"\x1b\x1b\\\x1b\\");
    } else {
        out.extend_from_slice(b"\x1b_G");
        out.extend_from_slice(cmd.as_bytes());
        out.extend_from_slice(b"\x1b\\");
    }
}

impl Pictures {
    pub(super) fn new(method: Method) -> Self {
        Self {
            method,
            // Random, so that two processes in one terminal rarely meet.
            next: ((RandomState::new().hash_one(0) as u32 % 63 + 1) << 24) | 1,
            pending: Vec::new(),
            sent: Vec::new(),
        }
    }

    /// The picture of the image at `path`; `None` when images are off.
    pub(super) fn open(&self, path: &Path) -> Result<Option<Picture>, image::ImageError> {
        if self.method == Method::Off {
            return Ok(None);
        }
        let reader = ImageReader::open(path)?.with_guessed_format()?;
        let (w, h) = reader.into_dimensions()?;
        let (cols, rows) = cells(w, h);
        Ok(Some(Picture {
            path: path.to_owned(),
            // At most 60 and 20.
            cols: cols as u16,
            rows: rows as u16,
            cells: Cells::Unread,
        }))
    }

    /// Decode `p` unless that was done. What the terminal needs for it is in `pending` then.
    pub(super) fn show(&mut self, p: &mut Picture) {
        if matches!(p.cells, Cells::Unread) {
            p.cells = self.decode(p).unwrap_or(Cells::Broken);
        }
    }

    fn decode(&mut self, p: &Picture) -> Result<Cells, image::ImageError> {
        let img = ImageReader::open(&p.path)?
            .with_guessed_format()?
            .decode()?;
        let (cols, rows) = (u32::from(p.cols), u32::from(p.rows));
        Ok(match self.method {
            Method::Off => Cells::Broken,
            Method::Kitty { tmux } => Cells::Kitty(self.send(&img, cols, rows, tmux)?),
            Method::Blocks => {
                let small = img.resize_exact(cols, rows * 2, FilterType::Triangle);
                let small = small.to_rgba8();
                let over_black = |p: &image::Rgba<u8>| {
                    let [r, g, b, a] = p.0;
                    [r, g, b].map(|c| (u16::from(c) * u16::from(a) / 255) as u8)
                };
                Cells::Blocks(small.pixels().map(over_black).collect())
            }
        })
    }

    /// Queue the image for the terminal and return its id.
    fn send(
        &mut self,
        img: &DynamicImage,
        cols: u32,
        rows: u32,
        tmux: bool,
    ) -> Result<u32, image::ImageError> {
        let id = self.next;
        // The colour of the cells holds only 255 ids; go on under the next top byte.
        self.next = match id & 0xff {
            255 => (((id >> 24) % 63 + 1) << 24) | 1,
            _ => id + 1,
        };
        let (w, h) = (cols * CELL.0, rows * CELL.1);
        let scaled =
            (img.width() > w || img.height() > h).then(|| img.resize(w, h, FilterType::Triangle));
        let mut png = Vec::new();
        scaled
            .as_ref()
            .unwrap_or(img)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
        let data = STANDARD.encode(png);
        let mut chunks = data.as_bytes().chunks(CHUNK).peekable();
        let mut head = format!("a=T,U=1,f=100,i={id},c={cols},r={rows},");
        while let Some(c) = chunks.next() {
            let more = u8::from(chunks.peek().is_some());
            // Base64 is ASCII.
            let c = std::str::from_utf8(c).unwrap_or_default();
            escape(&mut self.pending, &format!("{head}q=2,m={more};{c}"), tmux);
            head.clear();
        }
        self.sent.push(id);
        Ok(id)
    }

    /// Free the images in the terminal: escape sequences to write at the end.
    pub(super) fn clear(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Method::Kitty { tmux } = self.method {
            for id in &self.sent {
                escape(&mut out, &format!("a=d,d=I,i={id},q=2"), tmux);
            }
        }
        out
    }
}

impl Picture {
    pub(super) fn rows(&self) -> u16 {
        self.rows
    }

    /// The first `width` columns of every row.
    pub(super) fn lines(&self, width: u16) -> Vec<Line<'static>> {
        let cols = self.cols.min(width);
        (0..self.rows)
            .map(|y| match &self.cells {
                Cells::Unread | Cells::Broken => Line::default(),
                Cells::Kitty(id) => {
                    let mark = |n: u32| MARKS[n as usize % MARKS.len()];
                    let row = (0..cols).flat_map(|x| {
                        [
                            PLACEHOLDER,
                            mark(u32::from(y)),
                            mark(u32::from(x)),
                            mark(id >> 24),
                        ]
                    });
                    let color = Color::Indexed((id & 0xff) as u8);
                    Line::styled(row.collect::<String>(), Style::new().fg(color))
                }
                Cells::Blocks(px) => {
                    let at = |x: u16, y: u16| {
                        let [r, g, b] =
                            px[usize::from(y) * usize::from(self.cols) + usize::from(x)];
                        Color::Rgb(r, g, b)
                    };
                    let row = (0..cols).map(|x| {
                        let style = Style::new().fg(at(x, y * 2)).bg(at(x, y * 2 + 1));
                        Span::styled("▀", style)
                    });
                    Line::from(row.collect::<Vec<_>>())
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod test {
    use std::path::PathBuf;

    use image::{Rgb, RgbImage};
    use ratatui::style::Color;

    use super::{Method, Picture, Pictures, cells};

    /// A file with the upper half red and the lower half blue.
    fn png(w: u32, h: u32) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("qwea-pic-{w}-{h}-{}.png", std::process::id()));
        RgbImage::from_fn(w, h, |_, y| {
            Rgb(if y < h / 2 { [255, 0, 0] } else { [0, 0, 255] })
        })
        .save(&path)
        .expect("save");
        path
    }

    fn load(p: &mut Pictures, w: u32, h: u32) -> Picture {
        let path = png(w, h);
        let mut pic = p.open(&path).expect("open").expect("drawn");
        assert!(p.pending.is_empty(), "nothing is sent before it is in view");
        p.show(&mut pic);
        std::fs::remove_file(path).expect("cleanup");
        pic
    }

    #[test]
    fn sizes_keep_the_aspect_and_the_limits() {
        assert_eq!(cells(8, 16), (1, 1));
        assert_eq!(cells(1, 1), (1, 1));
        assert_eq!(cells(1600, 900), (60, 17));
        assert_eq!(cells(1000, 1000), (40, 20));
        assert_eq!(cells(10, 5000), (1, 20));
        assert_eq!(cells(5000, 10), (60, 1));
    }

    #[test]
    fn blocks_show_two_pixels_per_cell() {
        let mut p = Pictures::new(Method::Blocks);
        let pic = load(&mut p, 8, 16);
        let lines = pic.lines(80);
        assert_eq!((lines.len(), lines[0].spans.len()), (1, 1));
        // Scaling blends a little at the edge.
        let style = lines[0].spans[0].style;
        assert!(matches!(style.fg, Some(Color::Rgb(200.., 0, ..50))));
        assert!(matches!(style.bg, Some(Color::Rgb(..50, 0, 200..))));
        assert!(p.pending.is_empty() && p.clear().is_empty());
        p.open("/dev/null".as_ref()).expect_err("not an image");
    }

    #[test]
    fn kitty_cells_name_image_row_and_column() {
        let mut p = Pictures::new(Method::Kitty { tmux: true });
        let pic = load(&mut p, 16, 64);
        let sent = String::from_utf8(p.pending.clone()).expect("ascii");
        let id = p.next - 1;
        assert!(
            sent.starts_with(&format!(
                "\x1bPtmux;\x1b\x1b_Ga=T,U=1,f=100,i={id},c=2,r=4,q=2,m=0;"
            )),
            "{sent}"
        );
        assert!(sent.ends_with("\x1b\x1b\\\x1b\\"));
        let lines = pic.lines(80);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[2].width(), 2, "a cell is one column wide");
        let text: Vec<char> = lines[2].spans[0].content.chars().collect();
        assert_eq!(text[..3], ['\u{10eeee}', '\u{30e}', '\u{305}']);
        assert_eq!(text[4..7], ['\u{10eeee}', '\u{30e}', '\u{30d}']);
        assert_eq!(pic.lines(1)[0].width(), 1);
        assert_eq!(lines[0].style.fg, Some(Color::Indexed(1)));
    }

    #[test]
    fn ids_never_use_colour_zero() {
        let mut p = Pictures::new(Method::Kitty { tmux: false });
        for _ in 0..600 {
            load(&mut p, 8, 17);
            p.pending.clear();
        }
        assert!(p.sent.iter().all(|id| id & 0xff != 0 && id >> 24 < 64));
        let mut ids = p.sent.clone();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 600);
    }
}
