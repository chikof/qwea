//! Web pages as Markdown.
//!
//! Written straight from the tokens, without a tree: a page of nothing but nested tags would
//! overflow the stack of whatever walks its tree, and that ends the process.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, StartTag, Tag, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};

/// A page or a main part with less text than this is taken for a wrong guess.
const FEW: usize = 200;
/// Longer link targets are left out; they are data more often than addresses.
const MAX_HREF: usize = 500;
const MAX_INDENT: usize = 8;
/// Bytes read between two looks at the clock.
const CHUNK: usize = 4096;
/// Real pages take milliseconds. The tokenizer needs quadratic time for a tag with very many
/// attributes, and what comes after this is left out.
const DEADLINE: Duration = Duration::from_secs(2);

/// What is worth reading of a page.
#[derive(Debug, Default)]
pub(crate) struct Page {
    pub(crate) title: String,
    pub(crate) text: String,
    /// It took too long, and the rest is missing.
    pub(crate) cut: bool,
    /// Something that is left out had no end.
    pub(crate) unclosed: bool,
}

pub(crate) fn page(html: &str) -> Page {
    let page = write(html, true);
    if page.cut || (page.text.len() >= FEW && !page.unclosed) {
        return page;
    }
    // Perhaps all of it is in something that is left out.
    let all = write(html, false);
    if all.text.len() > page.text.len() {
        all
    } else {
        page
    }
}

/// `narrow`: only the main part, without navigation.
fn write(html: &str, narrow: bool) -> Page {
    let writer = Writer {
        narrow,
        ..Writer::default()
    };
    let tokenizer = Tokenizer::new(Sink(RefCell::new(writer)), TokenizerOpts::default());
    let input = BufferQueue::default();
    let start = Instant::now();
    let mut rest = html;
    while !rest.is_empty() && start.elapsed() < DEADLINE {
        let (chunk, more) = rest.split_at(rest.floor_char_boundary(CHUNK));
        input.push_back(StrTendril::from(chunk));
        let _ = tokenizer.feed(&input);
        rest = more;
    }
    tokenizer.end();
    Page {
        cut: !rest.is_empty(),
        ..tokenizer.sink.0.into_inner().finish()
    }
}

struct Sink(RefCell<Writer>);

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut w = self.0.borrow_mut();
        match token {
            Token::CharacterTokens(text) => w.text(&text),
            Token::TagToken(tag) if tag.kind == StartTag => {
                w.start(&tag);
                return match &*tag.name {
                    // Its end would never come.
                    _ if tag.self_closing => TokenSinkResult::Continue,
                    "script" => TokenSinkResult::RawData(RawKind::ScriptData),
                    "style" | "iframe" | "noembed" | "noframes" => {
                        TokenSinkResult::RawData(RawKind::Rawtext)
                    }
                    "title" | "textarea" => TokenSinkResult::RawData(RawKind::Rcdata),
                    _ => TokenSinkResult::Continue,
                };
            }
            Token::TagToken(tag) => {
                w.end(&tag.name);
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

/// An open tag and how many more of its name are open inside.
#[derive(Debug)]
struct Open {
    name: Box<str>,
    inside: usize,
}

impl Open {
    fn new(name: &str) -> Option<Self> {
        Some(Self {
            name: name.into(),
            inside: 0,
        })
    }

    fn start(&mut self, name: &str) {
        self.inside += usize::from(*self.name == *name);
    }

    /// Whether `</name>` closes it.
    fn end(&mut self, name: &str) -> bool {
        if *self.name != *name {
            return false;
        }
        let closed = self.inside == 0;
        self.inside = self.inside.saturating_sub(1);
        closed
    }
}

#[derive(Debug, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about where in the page it is"
)]
struct Writer {
    narrow: bool,
    out: String,
    title: String,
    in_title: bool,
    /// Its content is left out.
    skipped: Option<Open>,
    /// The main part, until it ends.
    main: Option<Open>,
    main_start: Option<usize>,
    main_end: Option<usize>,
    /// Line breaks before the next text.
    breaks: usize,
    /// A space before the next text.
    space: bool,
    /// Goes before the next text: a list marker, `#` or cell borders.
    mark: String,
    /// Numbers of the next items; `None` for a list without numbers.
    lists: Vec<Option<u32>>,
    in_pre: bool,
    /// In a table cell, whose text began here.
    cell: Option<usize>,
    /// Target of the open link, and where its text begins once there is some.
    link: Option<(Box<str>, Option<usize>)>,
}

fn attr<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    let found = tag.attrs.iter().find(|a| *a.name.local == *name)?;
    Some(found.value.trim()).filter(|v| !v.is_empty())
}

impl Writer {
    fn block(&mut self, breaks: usize) {
        self.breaks = self.breaks.max(breaks);
        self.space = false;
    }

    /// Write what the next text waits for.
    fn begin(&mut self) {
        if !self.out.is_empty() {
            if self.in_pre {
                if self.breaks > 0 && !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
            } else if self.breaks > 0 {
                self.out.extend(std::iter::repeat_n('\n', self.breaks));
            } else if self.space && self.mark.is_empty() && !self.out.ends_with(['\n', ' ']) {
                self.out.push(' ');
            }
        }
        self.breaks = 0;
        self.space = false;
        self.out.push_str(&self.mark);
        self.mark.clear();
        if let Some((_, at @ None)) = &mut self.link {
            *at = Some(self.out.len());
        }
    }

    fn text(&mut self, text: &str) {
        if self.in_title {
            self.title.push_str(text);
        } else if self.skipped.is_some() {
        } else if self.in_pre {
            self.begin();
            self.out.push_str(text);
        } else {
            for (i, word) in text.split(char::is_whitespace).enumerate() {
                self.space |= i > 0;
                if !word.is_empty() {
                    self.begin();
                    self.out.push_str(word);
                }
            }
        }
    }

    fn start(&mut self, tag: &Tag) {
        let name = &*tag.name;
        if let Some(s) = &mut self.skipped {
            s.start(name);
            return;
        }
        if let Some(m) = &mut self.main {
            m.start(name);
        } else if self.main_start.is_none() && (name == "main" || attr(tag, "role") == Some("main"))
        {
            self.close_link();
            self.main = Open::new(name);
            self.main_start = Some(self.out.len());
        }
        match name {
            "title" if self.title.is_empty() && !tag.self_closing => self.in_title = true,
            "script" | "style" | "template" | "svg" | "iframe" | "noembed" | "noframes"
            | "object" | "canvas"
                if !tag.self_closing =>
            {
                self.skipped = Open::new(name);
            }
            "nav" | "footer" | "button" | "select" | "dialog" if self.narrow => {
                self.skipped = Open::new(name);
            }
            // The same page in another language; some have a hundred of them at the top.
            "a" if self.narrow && !self.lists.is_empty() && attr(tag, "hreflang").is_some() => {
                self.skipped = Open::new(name);
            }
            "br" if self.in_pre => {
                self.begin();
                self.out.push('\n');
            }
            "br" => self.block(1),
            _ if self.in_pre => {
                if matches!(name, "div" | "p" | "li") {
                    self.block(1);
                }
            }
            "pre" => {
                self.close_link();
                self.block(2);
                self.begin();
                self.out.push_str("```\n");
                self.in_pre = true;
            }
            "code" => {
                self.begin();
                self.out.push('`');
            }
            "a" => {
                self.close_link();
                let href = attr(tag, "href").filter(|h| {
                    let scheme = h.split(':').next().unwrap_or_default();
                    let is_code = ["javascript", "data"]
                        .iter()
                        .any(|s| scheme.eq_ignore_ascii_case(s));
                    !h.starts_with('#') && !is_code && h.len() <= MAX_HREF
                });
                self.link = href.map(|h| (h.into(), None));
            }
            "img" => {
                if let Some(alt) = attr(tag, "alt") {
                    self.begin();
                    self.out.push_str("![");
                    self.text(alt);
                    self.out.push(']');
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block(2);
                let level = usize::from(name.as_bytes()[1] - b'0');
                self.mark = "#".repeat(level) + " ";
            }
            "ul" | "ol" => {
                self.block(if self.lists.is_empty() { 2 } else { 1 });
                self.lists.push((name == "ol").then_some(1));
            }
            "li" => {
                self.block(1);
                let depth = self.lists.len().saturating_sub(1).min(MAX_INDENT);
                let bullet = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n = n.saturating_add(1);
                        format!("{}. ", *n - 1)
                    }
                    _ => "- ".to_owned(),
                };
                self.mark = "  ".repeat(depth) + &bullet;
            }
            "tr" => {
                self.block(1);
                self.cell = None;
                self.mark.clear();
            }
            "td" | "th" => {
                if self.cell.is_some() {
                    self.space = false;
                    self.mark.push_str(" | ");
                }
                self.cell = Some(self.out.len());
            }
            _ => self.boundary(name),
        }
    }

    /// `name` begins or ends.
    fn boundary(&mut self, name: &str) {
        match name {
            // A row stays on one line, unless a cell has several paragraphs.
            "p" if self.cell.is_some_and(|at| at == self.out.len()) => {}
            "p" | "blockquote" | "table" | "dl" | "figure" | "hr" => self.block(2),
            "div" if self.cell.is_some() => self.space = true,
            "div" | "section" | "article" | "header" | "aside" | "main" | "dt" | "dd"
            | "summary" | "details" | "figcaption" | "caption" | "form" | "option" => self.block(1),
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        if let Some(s) = &mut self.skipped {
            if s.end(name) {
                self.skipped = None;
            }
            return;
        }
        match name {
            "title" => self.in_title = false,
            "pre" => self.close_pre(),
            _ if self.in_pre => {
                if matches!(name, "div" | "p" | "li") {
                    self.block(1);
                }
            }
            "code" => self.out.push('`'),
            "a" => self.close_link(),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block(2);
                self.mark.clear();
            }
            "ul" | "ol" => {
                self.lists.pop();
                self.mark.clear();
                self.block(if self.lists.is_empty() { 2 } else { 1 });
            }
            "li" | "tr" => {
                self.block(1);
                self.cell = None;
                self.mark.clear();
            }
            "table" => {
                self.cell = None;
                self.block(2);
            }
            "p" if self.cell.is_some() => self.space = true,
            _ => self.boundary(name),
        }
        if self.main.as_mut().is_some_and(|m| m.end(name)) {
            self.close_link();
            self.main = None;
            self.main_end = Some(self.out.len());
        }
    }

    fn close_link(&mut self) {
        if let Some((href, Some(at))) = self.link.take()
            && !self.out[at..].contains('\n')
        {
            self.out.insert(at, '[');
            self.out.push_str("](");
            self.out.push_str(&href);
            self.out.push(')');
        }
    }

    fn close_pre(&mut self) {
        if std::mem::take(&mut self.in_pre) {
            if !self.out.ends_with('\n') {
                self.out.push('\n');
            }
            self.out.push_str("```");
            self.breaks = 0;
            self.block(2);
        }
    }

    fn finish(mut self) -> Page {
        self.close_link();
        self.close_pre();
        let end = self.main_end.unwrap_or(self.out.len());
        let main = self.main_start.map(|start| self.out[start..end].trim());
        let text = main.filter(|m| self.narrow && m.len() >= FEW);
        Page {
            title: self.title.split_whitespace().collect::<Vec<_>>().join(" "),
            text: text.unwrap_or(self.out.trim()).to_owned(),
            cut: false,
            unclosed: self.skipped.is_some(),
        }
    }
}

#[cfg(test)]
mod test {
    use super::page;

    #[test]
    fn a_page_becomes_markdown() {
        let html = r##"<!doctype html><title> The
            page </title><script>if (a < b) "<p>no</p>"</script><style>p{}</style>
            <h1>Head <a href="#x">er</a></h1><p>Some <b>bold</b>&nbsp;text &amp; a
            <a href="/next?a=1&amp;b=2">link <i>here</i></a>, <code>x &lt; y</code>.
            <a href="javascript:x()">run</a><ul><li>one<li>two<ol><li>a</li><li>b</ol></ul>
            <pre><code>fn main() {
    <span>go</span>();
}</code></pre><table><tr><th>A<th>B<th>C<tr><td>1<td><td><div>3</div><tr><td><p>4</p><td><p>5</p><p>6</p></table>
            <a href="/card"><div>x</div><div>y</div></a><img src=a.png alt="A cat"><br>end"##;
        let p = page(html);
        assert_eq!(p.title, "The page");
        assert_eq!(
            p.text,
            "# Head er\n\nSome bold text & a [link here](/next?a=1&b=2), `x < y`. run\n\n\
             - one\n- two\n  1. a\n  2. b\n\n```\nfn main() {\n    go();\n}\n```\n\n\
             A | B | C\n1 |  | 3\n4 | 5\n\n6\n\nx\ny\n![A cat]\nend"
        );
    }

    #[test]
    fn only_the_main_part_is_kept() {
        let body = "word ".repeat(60);
        for (open, close) in [("<main>", "</main>"), ("<div role=main>", "</div>")] {
            let html = format!(
                "<nav>menu</nav><div>top</div>{open}<div><nav>toc</nav><ul><li><a hreflang=de href=x>Deutsch</a></ul>{body}</div>{close}<p>end"
            );
            assert_eq!(page(&html).text, body.trim());
        }
        // Too little of it, or all in something that is left out.
        assert_eq!(page("<p>top<main>x</main>").text, "top\nx");
        assert_eq!(page("<nav>only this").text, "only this");
    }

    #[test]
    fn nothing_is_lost_to_a_missing_end() {
        let long = "word ".repeat(60);
        for html in [
            format!("{long}<svg><style/></svg><p>end"),
            format!("<script src=a.js /><title/>{long}<p>end"),
            format!("{long}<div><button>Menu</div><p>end"),
            format!("{long}<a hreflang=fr href=/x>French</a> end"),
        ] {
            let text = page(&html).text;
            assert!(
                text.contains("word word") && text.ends_with("end"),
                "{html}: {text}"
            );
        }
        assert!(
            page(&format!("{long}<a hreflang=fr href=/x>French</a>"))
                .text
                .contains("French")
        );
    }

    #[test]
    fn a_tag_of_a_million_attributes_does_not_hold_it_up() {
        let mut html = "<p>first</p><p ".to_owned();
        (0..1_000_000).for_each(|i| html += &format!("a{i} "));
        let start = std::time::Instant::now();
        let p = page(&(html + ">last"));
        assert!(p.cut && p.text.starts_with("first"));
        assert!(start.elapsed() < super::DEADLINE * 3);
    }

    #[test]
    fn hostile_pages_are_only_long() {
        for tag in [
            "<div>",
            "<ul><li>",
            "<b>",
            "<a href=x>",
            "<table><tr><td>",
            "<pre>",
            "<nav>",
        ] {
            let html = tag.repeat(200_000) + "x";
            assert!(page(&html).text.contains('x'), "{tag}");
        }
        for odd in [
            "",
            "<",
            "</",
            "<a href=x",
            "</pre></li></ul></a></title>",
            "<pre>",
            "\0<p>\0",
        ] {
            page(odd);
        }
    }
}
