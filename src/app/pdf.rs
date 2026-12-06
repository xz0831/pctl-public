//! A PDF drawn in its card cell, a page at a time. The pages are rendered by `hayro` (pure Rust,
//! permissive licence), never in the app's own process: `pctl __pdf-render` is a child that reads
//! one file, draws one page and writes it to its stdout, under a CPU limit and a memory limit, and the
//! parent kills and reaps it at its own time limit. A broken or hostile file can fail its page, not
//! the app. No network is used for a PDF.
//!
//! The page comes back as a PNG for a terminal with kitty graphics (the picture path of `gfx`
//! places it and scrolls it by rows) or as raw pixels that `blocks` turns into Braille cells with two
//! truecolor colours each, for a terminal that has no graphics (MATE Terminal draws no sixel either).
//!
//! Test seams: `PCTL_PDF=off` makes the renderer unavailable (the card keeps its reason).
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::Stdio,
    sync::OnceLock,
    time::{Duration, Instant},
};

/// A file bigger than this is not drawn.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// One page's pixels and the width of its picture (the child refuses more).
const MAX_PIXELS: u64 = 24_000_000;
const MAX_SIDE: u32 = 8192;
/// The most a page's PNG may be, as for a page of HTML.
const MAX_PNG: usize = 16 * 1024 * 1024;
/// How long one page may take, and the CPU seconds and memory the child is given.
const LIMIT: Duration = Duration::from_secs(20);
const CPU_SECS: u64 = 30;
const MEMORY: u64 = 3 << 30;
/// The zoom steps, in percent of the width of the cell.
pub const ZOOMS: [u32; 8] = [50, 75, 100, 125, 150, 200, 300, 400];
/// A Braille cell is two pixels wide and four tall.
pub const BLOCK: (u32, u32) = (2, 4);
const MAGIC: &str = "PCTLPDF1";
const TEXT_MAGIC: &str = "PCTLTXT1";
/// The most text a PDF gives, and its pages are separated by this (form feed).
const MAX_TEXT: usize = 4 * 1024 * 1024;
pub const PAGE_BREAK: char = '\x0c';

/// How a PDF is shown on this terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Draw {
    /// The terminal draws pictures: the page is a kitty image.
    Pictures,
    /// No graphics: Braille cells.
    Blocks,
    /// No renderer here: the card says so.
    None,
}
/// Whether the renderer is part of this build and not switched off.
pub fn available() -> bool {
    cfg!(feature = "pdf") && std::env::var_os("PCTL_PDF").is_none_or(|v| v != "off")
}
/// Whether a converter that reads a PDF's text exists here: the one `pctl view` runs (`MDV_CONVERTER`,
/// else `unpress` or `docconv` on PATH). Without it the key `t` has nothing to open.
pub fn text_available() -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let on_path = |name: &str| {
        std::env::var_os("PATH")
            .is_some_and(|v| std::env::split_paths(&v).any(|d| runs(&d.join(name))))
    };
    std::env::var_os("MDV_CONVERTER").is_some_and(|c| runs(Path::new(&c)))
        || on_path("unpress")
        || on_path("docconv")
}
pub fn choose(kitty: bool, available: bool) -> Draw {
    match (available, kitty) {
        (false, _) => Draw::None,
        (true, true) => Draw::Pictures,
        (true, false) => Draw::Blocks,
    }
}

/// Where a person is in a PDF: the page (0-based), how it is scrolled (rows of the cell) and panned
/// (columns), the zoom in percent, and that the page is to be shown from its bottom (the person
/// scrolled back into it from the page after).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub page: u32,
    pub pages: u32,
    pub zoom: u32,
    pub scroll: u32,
    pub pan: u32,
    pub bottom: bool,
}
impl Default for View {
    fn default() -> Self {
        Self {
            page: 0,
            pages: 1,
            zoom: 100,
            scroll: 0,
            pan: 0,
            bottom: false,
        }
    }
}
impl View {
    /// Another page; the scroll starts again at its top. Whether it moved.
    pub fn go(&mut self, page: u32) -> bool {
        let page = page.min(self.pages.saturating_sub(1));
        let moved = page != self.page;
        if moved {
            *self = Self {
                page,
                scroll: 0,
                bottom: false,
                ..*self
            };
        }
        moved
    }
    pub fn turn(&mut self, by: i64) -> bool {
        let to = (i64::from(self.page) + by).clamp(0, i64::from(self.pages.saturating_sub(1)));
        self.go(to as u32)
    }
    /// Scroll by `rows` within a page that can scroll to `max`; past an end it carries over to the
    /// next page's top or the previous page's bottom. Whether the page changed (a render is needed).
    pub fn scroll_by(&mut self, rows: i64, max: u32) -> bool {
        let to = i64::from(self.scroll) + rows;
        if to > i64::from(max) && self.page + 1 < self.pages {
            return self.go(self.page + 1);
        }
        if to < 0 && self.page > 0 {
            let before = self.page;
            self.go(self.page - 1);
            self.bottom = true;
            return self.page != before;
        }
        self.scroll = to.clamp(0, i64::from(max)) as u32;
        false
    }
    /// A zoom step in or out; the pan starts again at the left. Whether the zoom changed.
    pub fn zoom_by(&mut self, up: bool) -> bool {
        let to = zoom_step(self.zoom, up);
        let changed = to != self.zoom;
        self.zoom = to;
        self.pan = 0;
        changed
    }
}
/// The zoom after a step, from the nearest listed step.
pub fn zoom_step(zoom: u32, up: bool) -> u32 {
    let i = ZOOMS
        .iter()
        .enumerate()
        .min_by_key(|(_, z)| z.abs_diff(zoom))
        .map_or(2, |(i, _)| i);
    ZOOMS[if up {
        (i + 1).min(ZOOMS.len() - 1)
    } else {
        i.saturating_sub(1)
    }]
}
/// The width in pixels of a page at `zoom` percent in `cols` columns of `unit` pixels: a whole
/// number of columns, so a picture is placed without scaling. None when no picture can be that wide.
pub fn page_px(cols: u16, unit: u32, zoom: u32) -> Option<u32> {
    let c = (u32::from(cols) * zoom / 100).max(1);
    let px = c * unit.max(1);
    (cols > 0 && px <= MAX_SIDE).then_some(px)
}
/// How far a page `page_w` pixels wide can be panned in `cols` columns of `unit` pixels, in columns.
pub fn max_pan(page_w: u32, cols: u16, unit: u32) -> u32 {
    (page_w / unit.max(1)).saturating_sub(u32::from(cols))
}

/// A page the child drew: how many pages the file has, which one this is, its size and its bytes
/// (a PNG or raw RGBA, as asked).
pub struct Rendered {
    pub pages: u32,
    pub page: u32,
    pub px: (u32, u32),
    pub data: Vec<u8>,
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Out {
    Png,
    Rgba,
}

fn exe() -> &'static std::path::PathBuf {
    // The program as it was when the app started: an update may replace the file later.
    static EXE: OnceLock<std::path::PathBuf> = OnceLock::new();
    EXE.get_or_init(|| std::env::current_exe().unwrap_or_else(|_| "pctl".into()))
}

/// Draw page `page` of `file` `width` pixels wide, its height a whole number of `row` pixels, in a
/// child process. An unreadable file, a page that takes too long or a child that dies is an error
/// with the reason in words.
pub fn render(file: &Path, page: u32, width: u32, row: u32, out: Out) -> Result<Rendered> {
    render_with(exe(), file, page, width, row, out, LIMIT)
}
fn render_with(
    exe: &Path,
    file: &Path,
    page: u32,
    width: u32,
    row: u32,
    out: Out,
    limit: Duration,
) -> Result<Rendered> {
    let cap = match out {
        Out::Png => MAX_PNG,
        Out::Rgba => (MAX_PIXELS * 4) as usize,
    } + 256;
    let args = [
        "__pdf-render".into(),
        file.into(),
        page.to_string().into(),
        width.to_string().into(),
        row.to_string().into(),
        if out == Out::Png { "png" } else { "rgba" }.into(),
    ];
    parse(&run_child(exe, &args, cap, limit)?, out)
}
/// Run the child with its limits and return what it wrote to stdout (at most `cap` bytes plus one,
/// which the caller's checks refuse). The child is killed and reaped at `limit`.
fn run_child(
    exe: &Path,
    args: &[std::ffi::OsString],
    cap: usize,
    limit: Duration,
) -> Result<Vec<u8>> {
    let mut cmd = crate::child_command(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: only setrlimit calls in the child before exec; they take no locks.
    unsafe {
        cmd.pre_exec(|| {
            limit_resources();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("could not start the PDF renderer")?;
    let mut stdout = child.stdout.take().context("no pipe to the renderer")?;
    let reader = std::thread::spawn(move || {
        let mut buf = vec![];
        let _ = (&mut stdout).take(cap as u64 + 1).read_to_end(&mut buf);
        buf
    });
    let end = Instant::now() + limit;
    let status = loop {
        match child.try_wait()? {
            Some(s) => break Some(s),
            None if Instant::now() >= end => break None,
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader.join();
        bail!("the PDF took more than {} s to read", limit.as_secs());
    };
    let bytes = reader.join().unwrap_or_default();
    ensure!(
        status.success(),
        "{}",
        match status.code() {
            Some(2) => "this PDF cannot be read (damaged, encrypted or not a PDF)",
            Some(3) => "this build of pctl has no PDF renderer",
            Some(4) => "this page is too big to draw",
            _ => "the PDF renderer stopped (too much time or memory for this page)",
        }
    );
    Ok(bytes)
}
/// The child's answer: a header line and the page's bytes.
fn parse(bytes: &[u8], out: Out) -> Result<Rendered> {
    let nl = bytes
        .iter()
        .take(128)
        .position(|b| *b == b'\n')
        .context("the renderer sent no header")?;
    let head = std::str::from_utf8(&bytes[..nl]).context("the renderer's header is not text")?;
    let f: Vec<&str> = head.split(' ').collect();
    ensure!(
        f.len() == 6 && f[0] == MAGIC,
        "the renderer's header is wrong"
    );
    let n = |i: usize| {
        f[i].parse::<u32>()
            .context("the renderer's header is wrong")
    };
    let (pages, page, w, h) = (n(1)?, n(2)?, n(3)?, n(4)?);
    let len = f[5]
        .parse::<usize>()
        .context("the renderer's header is wrong")?;
    let data = &bytes[nl + 1..];
    ensure!(
        w > 0
            && h > 0
            && w <= MAX_SIDE
            && u64::from(w) * u64::from(h) <= MAX_PIXELS
            && pages > 0
            && page < pages,
        "the page is not a size that can be drawn"
    );
    ensure!(data.len() == len, "the page came back cut");
    match out {
        Out::Png => {
            ensure!(len <= MAX_PNG, "the page picture is too big");
            ensure!(
                super::gfx::png_size(data) == Some((w, h)),
                "the page picture is not whole ({w}x{h}, {len} bytes)"
            );
        }
        Out::Rgba => ensure!(
            len as u64 == u64::from(w) * u64::from(h) * 4,
            "the page came back cut"
        ),
    }
    Ok(Rendered {
        pages,
        page,
        px: (w, h),
        data: data.to_vec(),
    })
}

/// The text of a PDF as the renderer reads it: how many pages, and the text with a form feed
/// between pages (already free of control characters).
pub struct Extracted {
    pub pages: u32,
    pub text: String,
}
/// Read the text of `file` in a child process, as `render` draws a page.
pub fn text(file: &Path) -> Result<Extracted> {
    text_with(exe(), file, LIMIT)
}
fn text_with(exe: &Path, file: &Path, limit: Duration) -> Result<Extracted> {
    let args = ["__pdf-text".into(), file.into()];
    let bytes = run_child(exe, &args, MAX_TEXT + 256, limit)?;
    let nl = bytes
        .iter()
        .take(64)
        .position(|b| *b == b'\n')
        .context("the text reader sent no header")?;
    let head = std::str::from_utf8(&bytes[..nl]).context("the header is not text")?;
    let f: Vec<&str> = head.split(' ').collect();
    ensure!(
        f.len() == 3 && f[0] == TEXT_MAGIC,
        "the text reader's header is wrong"
    );
    let pages = f[1].parse::<u32>().context("the header is wrong")?;
    let len = f[2].parse::<usize>().context("the header is wrong")?;
    let body = &bytes[nl + 1..];
    ensure!(
        body.len() == len && len <= MAX_TEXT && pages > 0,
        "the text came back cut"
    );
    let text = String::from_utf8_lossy(body);
    // What the child says is data from a stranger's file: nothing that moves the cursor or reorders
    // the line reaches the screen, whatever the child sent.
    Ok(Extracted {
        pages,
        text: text
            .chars()
            .filter(|c| shown(*c) || *c == '\n' || *c == PAGE_BREAK)
            .collect(),
    })
}
/// A character that may be drawn from a PDF's text: not a control, and not one that reorders text.
fn shown(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// One glyph as the interpreter placed it, in device units with y down: where it starts, about how
/// far it goes (its ink and a little more; digits are as wide as a digit), its baseline and its size.
#[derive(Clone, Debug, PartialEq)]
pub struct Glyph {
    pub x: f64,
    pub adv: f64,
    pub y: f64,
    pub size: f64,
    pub text: String,
}
/// The text of a page from its glyphs, in reading order for one column: glyphs on one baseline
/// make a line, a word ends where the gap between one glyph's end and the next one's start is wider
/// than a seventh of the size (a PDF often has no space glyph to read, only positions), and a line farther from the one above
/// than one and a half usual line steps starts a paragraph. Several columns side by side are not
/// told apart: their lines run together. Control characters are dropped.
pub fn layout(glyphs: Vec<Glyph>) -> String {
    let mut gs: Vec<Glyph> = glyphs
        .into_iter()
        .map(|g| Glyph {
            text: g
                .text
                .chars()
                .filter(|c| shown(*c))
                .flat_map(|c| match c {
                    // Ligature glyphs read as the letters they join.
                    '\u{fb00}' => "ff".chars().collect::<Vec<_>>(),
                    '\u{fb01}' => "fi".chars().collect(),
                    '\u{fb02}' => "fl".chars().collect(),
                    '\u{fb03}' => "ffi".chars().collect(),
                    '\u{fb04}' => "ffl".chars().collect(),
                    c => vec![c],
                })
                .collect(),
            ..g
        })
        .filter(|g| !g.text.is_empty())
        .collect();
    gs.sort_by(|a, b| a.y.total_cmp(&b.y));
    // Lines: a glyph joins the line of the one before when its baseline is within 40 % of its size.
    let mut lines: Vec<(f64, Vec<Glyph>)> = vec![];
    for g in gs {
        match lines.last_mut() {
            Some((y, line)) if (g.y - *y).abs() <= 0.4 * g.size.max(line[0].size) => {
                *y = (*y * line.len() as f64 + g.y) / (line.len() + 1) as f64;
                line.push(g);
            }
            _ => lines.push((g.y, vec![g])),
        }
    }
    let steps: Vec<f64> = lines.windows(2).map(|w| w[1].0 - w[0].0).collect();
    let mut sorted = steps.clone();
    sorted.sort_by(f64::total_cmp);
    let usual = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let mut out = String::new();
    for (i, (_, mut line)) in lines.into_iter().enumerate() {
        line.sort_by(|a, b| a.x.total_cmp(&b.x));
        if i > 0 {
            out.push('\n');
            if usual > 0.0 && steps[i - 1] > usual * 1.5 {
                out.push('\n');
            }
        }
        let mut prev_end: Option<f64> = None;
        for g in line {
            if let Some(e) = prev_end
                && g.x - e > 0.14 * g.size
                && !out.ends_with(' ')
            {
                out.push(' ');
            }
            out.push_str(&g.text);
            prev_end = Some((g.x + g.adv).max(prev_end.unwrap_or(0.0)));
        }
    }
    out
}

/// `text` broken into lines of at most `width` columns, at spaces where it can (a longer word is
/// cut), a line break of the text kept. Width is what the terminal draws, not the characters counted.
pub fn wrap_text(text: &str, width: u16) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let width = usize::from(width.max(1));
    let mut out = vec![];
    for para in text.split('\n') {
        let (mut line, mut used) = (String::new(), 0usize);
        let mut word = String::new();
        let mut word_w = 0usize;
        let flush = |line: &mut String,
                     used: &mut usize,
                     word: &mut String,
                     word_w: &mut usize,
                     out: &mut Vec<String>| {
            if *word_w == 0 {
                return;
            }
            if *used > 0 && *used + 1 + *word_w > width {
                out.push(std::mem::take(line));
                *used = 0;
            }
            if *used > 0 {
                line.push(' ');
                *used += 1;
            }
            line.push_str(word);
            *used += *word_w;
            word.clear();
            *word_w = 0;
        };
        for c in para.chars() {
            if c == ' ' {
                flush(&mut line, &mut used, &mut word, &mut word_w, &mut out);
                continue;
            }
            let w = c.width().unwrap_or(0);
            if word_w + w > width {
                // A word longer than a line is cut where the line ends.
                flush(&mut line, &mut used, &mut word, &mut word_w, &mut out);
                if used > 0 {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                }
            }
            word.push(c);
            word_w += w;
            if word_w >= width {
                flush(&mut line, &mut used, &mut word, &mut word_w, &mut out);
                out.push(std::mem::take(&mut line));
                used = 0;
            }
        }
        flush(&mut line, &mut used, &mut word, &mut word_w, &mut out);
        out.push(line);
    }
    out
}

/// What a PDF card has of the text view: nothing asked, being read, ready (the text and where
/// it is scrolled, wrapped for one width at a time), or why there is none.
pub enum TextState {
    Off,
    Loading(std::sync::mpsc::Receiver<Result<Extracted>>),
    Ready(TextView),
    Failed(String),
}
#[derive(Clone)]
pub struct TextView {
    pub pages: u32,
    pub text: String,
    pub scroll: u32,
    wrapped: Option<(u16, Vec<String>)>,
}
impl TextView {
    pub fn new(e: Extracted) -> Self {
        Self {
            pages: e.pages,
            text: e.text,
            scroll: 0,
            wrapped: None,
        }
    }
    /// The lines for `width` columns (wrapped again only when the width changed). A form feed
    /// between pages shows as a rule with the page number.
    pub fn lines(&mut self, width: u16) -> &[String] {
        if self.wrapped.as_ref().is_none_or(|(w, _)| *w != width) {
            let mut text = String::new();
            for (i, page) in self.text.split(PAGE_BREAK).enumerate() {
                if i > 0 {
                    text.push_str(&format!("\n— page {} —\n\n", i + 1));
                }
                text.push_str(page.trim_matches('\n'));
                text.push('\n');
            }
            self.wrapped = Some((width, wrap_text(&text, width)));
        }
        self.wrapped.as_ref().map_or(&[], |(_, l)| l)
    }
}

/// The program that opens a file with the desktop's own viewer: `open` on macOS, `xdg-open`
/// elsewhere, or the one `PCTL_VIEWER` names (a person's own choice, and the tests' seam).
pub fn desktop_tool() -> String {
    std::env::var("PCTL_VIEWER")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            }
            .into()
        })
}
/// The status line when a PDF can be opened neither by the document listener nor by the desktop's
/// viewer: short. At 100 columns the status line has about 40 columns for a notice beside the
/// agent or document and the buttons (measured by the test in `pdf_integration`).
pub fn cannot_open() -> String {
    format!("No viewer ({}) or listener", desktop_tool())
}
/// Open a file with the desktop's own program (`open` on macOS, `xdg-open` elsewhere); the program's
/// name. The path is a canonical one, so it cannot read as an option.
pub fn desktop_open(path: &Path) -> Result<String> {
    let tool = desktop_tool();
    let mut child = crate::child_command(crate::web::docs::opener(&tool)?)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow::anyhow!("no desktop viewer here ({tool} is not installed)")
            }
            _ => anyhow::anyhow!("could not start {tool}: {e}"),
        })?;
    // Reaped when it ends; the app does not wait for the viewer.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(tool)
}

fn limit_resources() {
    let set = |what: libc::c_int, v: u64| {
        let lim = libc::rlimit {
            rlim_cur: v as libc::rlim_t,
            rlim_max: v as libc::rlim_t,
        };
        // SAFETY: a plain system call with a valid pointer.
        unsafe { libc::setrlimit(what as _, &lim) };
    };
    set(libc::RLIMIT_CPU as _, CPU_SECS);
    set(libc::RLIMIT_CORE as _, 0);
    // The address-space limit is honoured on Linux; macOS ignores it, where the CPU and time
    // limits hold.
    #[cfg(target_os = "linux")]
    set(libc::RLIMIT_AS as _, MEMORY);
    let _ = MEMORY;
}

/// The child: `__pdf-render FILE PAGE WIDTH ROW png|rgba`. Exit 0 with the page on stdout, 2 for a
/// file it cannot read, 3 when built without the renderer, 4 for a size it will not draw.
pub fn child(args: &[String]) -> i32 {
    let [file, page, width, row, fmt] = args else {
        return 2;
    };
    let (Ok(page), Ok(width), Ok(row)) = (
        page.parse::<u32>(),
        width.parse::<u32>(),
        row.parse::<u32>(),
    ) else {
        return 2;
    };
    child_render(Path::new(file), page, width, row.max(1), fmt == "png")
}
#[cfg(not(feature = "pdf"))]
fn child_render(_: &Path, _: u32, _: u32, _: u32, _: bool) -> i32 {
    3
}
#[cfg(feature = "pdf")]
fn child_render(file: &Path, page: u32, width: u32, row: u32, png: bool) -> i32 {
    use hayro::hayro_interpret::InterpreterSettings;
    use hayro::hayro_interpret::util::TransformExt;
    use hayro::hayro_syntax::Pdf;
    use hayro::kurbo::Affine;
    use hayro::vello_cpu::color::palette::css::WHITE;
    use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
    use hayro::{RenderCache, RenderSettings, render_into};
    if width == 0 || width > MAX_SIDE {
        return 4;
    }
    let Ok(meta) = std::fs::metadata(file) else {
        return 2;
    };
    if meta.len() > MAX_BYTES || !meta.is_file() {
        return 2;
    }
    let Ok(data) = std::fs::read(file) else {
        return 2;
    };
    let Ok(pdf) = Pdf::new(data) else {
        return 2;
    };
    let pages = pdf.pages();
    let Some(last) = pages.len().checked_sub(1) else {
        return 2;
    };
    let index = (page as usize).min(last);
    let page_ref = &pages[index];
    let (pw, ph) = page_ref.render_dimensions();
    if !(pw > 0.0 && ph > 0.0) {
        return 2;
    }
    let scale = width as f32 / pw;
    let natural = (ph * scale).ceil() as u32;
    let height = natural.div_ceil(row) * row;
    // A picture is at most MAX_SIDE tall (the terminal path), pixels in blocks at most what a u16 holds.
    let tallest = if png { MAX_SIDE } else { u32::from(u16::MAX) };
    if height == 0 || height > tallest || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return 4;
    }
    let (w16, h16) = (width as u16, height as u16);
    let mut ctx = RenderContext::new(w16, h16);
    let transform = Affine::scale(f64::from(scale)) * page_ref.initial_transform(true).to_kurbo();
    render_into(
        page_ref,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &mut ctx,
        transform,
    );
    ctx.flush();
    let mut pixmap = Pixmap::new(w16, h16);
    ctx.render_with(
        &mut pixmap,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..Default::default()
        },
    );
    let bytes = if png {
        match pixmap.into_png() {
            Ok(b) => b,
            Err(_) => return 4,
        }
    } else {
        pixmap.data_as_u8_slice().to_vec()
    };
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let head = format!(
        "{MAGIC} {} {index} {width} {height} {}\n",
        pages.len(),
        bytes.len()
    );
    if out
        .write_all(head.as_bytes())
        .and_then(|()| out.write_all(&bytes))
        .and_then(|()| out.flush())
        .is_err()
    {
        return 1;
    }
    0
}

/// The child that reads text: `__pdf-text FILE`. Exit 0 with a header and the text on stdout, 2 for
/// a file it cannot read, 3 when built without the renderer.
pub fn text_child(args: &[String]) -> i32 {
    let [file] = args else {
        return 2;
    };
    text_read(Path::new(file))
}
#[cfg(not(feature = "pdf"))]
fn text_read(_: &Path) -> i32 {
    3
}
#[cfg(feature = "pdf")]
fn text_read(file: &Path) -> i32 {
    use hayro::hayro_interpret::font::GlyphRun;
    use hayro::hayro_interpret::util::TransformExt;
    use hayro::hayro_interpret::{
        BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
        InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
    };
    use hayro::hayro_syntax::Pdf;
    use hayro::kurbo::{BezPath, Rect, Shape};
    /// A device that draws nothing and keeps where each glyph went and what it says.
    struct Collect {
        glyphs: Vec<Glyph>,
    }
    impl<'a> Device<'a> for Collect {
        fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
        fn push_clip_path(&mut self, _: &ClipPath) {}
        fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
        fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
            for g in run.glyphs() {
                let Some(u) = g.as_unicode() else {
                    continue;
                };
                let text = match u {
                    hayro::hayro_interpret::hayro_cmap::BfString::Char(c) => c.to_string(),
                    hayro::hayro_interpret::hayro_cmap::BfString::String(s) => s,
                };
                let t = props.transform * g.transform();
                let [a, b, _, _, e, f] = t.as_coeffs();
                let size = a.hypot(b) * 1000.0;
                if size.is_nan() || size <= 0.0 || b.abs() > a.abs() {
                    continue; // turned text is not read here
                }
                // Where the glyph ends: its ink and a little more for the sides (a digit is as wide
                // as a digit); a glyph without an outline is guessed.
                let adv = if text.len() == 1 && text.as_bytes()[0].is_ascii_digit() {
                    size * 0.556
                } else {
                    match &**g {
                        hayro::hayro_interpret::font::Glyph::Outline(o) => {
                            let bb = (t * o.outline()).bounding_box();
                            (bb.x1 - e).max(0.0) + size * 0.04
                        }
                        _ => size * 0.5,
                    }
                };
                self.glyphs.push(Glyph {
                    x: e,
                    adv,
                    y: f,
                    size,
                    text,
                });
            }
        }
        fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
        fn pop_clip(&mut self) {}
        fn pop_transparency_group(&mut self) {}
    }
    let Ok(meta) = std::fs::metadata(file) else {
        return 2;
    };
    if meta.len() > MAX_BYTES || !meta.is_file() {
        return 2;
    }
    let Ok(data) = std::fs::read(file) else {
        return 2;
    };
    let Ok(pdf) = Pdf::new(data) else {
        return 2;
    };
    let pages = pdf.pages();
    if pages.is_empty() {
        return 2;
    }
    let cache = InterpreterCache::new();
    let mut text = String::new();
    for (i, page) in pages.iter().enumerate() {
        let (w, h) = page.render_dimensions();
        let mut ctx = Context::new(
            page.initial_transform(true).to_kurbo(),
            Rect::new(0.0, 0.0, f64::from(w), f64::from(h)),
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut dev = Collect { glyphs: vec![] };
        interpret_page(page, &mut ctx, &mut dev);
        if i > 0 {
            text.push(PAGE_BREAK);
        }
        text.push_str(&layout(dev.glyphs));
        if text.len() > MAX_TEXT {
            text.truncate(text.floor_char_boundary(MAX_TEXT));
            break;
        }
    }
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let head = format!("{TEXT_MAGIC} {} {}\n", pages.len(), text.len());
    if out
        .write_all(head.as_bytes())
        .and_then(|()| out.write_all(text.as_bytes()))
        .and_then(|()| out.flush())
        .is_err()
    {
        return 1;
    }
    0
}

/// One screen cell of a page drawn in blocks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Block {
    pub ch: char,
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
}
/// The Braille cells for `cols` by `rows` cells of a page of raw RGBA pixels (`w` by `h`), from the
/// pixel (`x0`, `y0`). Each cell is eight pixels (2 by 4) shown with two colours: the darker pixels
/// are the dots, in their mean colour, over the lighter ones' mean colour; a cell that is nearly all
/// one colour is a plain block of it. Pixels past the page are white.
pub fn blocks(
    rgba: &[u8],
    w: u32,
    h: u32,
    x0: u32,
    y0: u32,
    cols: u16,
    rows: u16,
) -> Vec<Vec<Block>> {
    // The dot of each pixel of the cell: (column, row) → bit.
    const DOT: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
    let pixel = |x: u32, y: u32| -> [u32; 3] {
        if x >= w || y >= h {
            return [255; 3];
        }
        let i = ((y * w + x) * 4) as usize;
        [
            u32::from(rgba[i]),
            u32::from(rgba[i + 1]),
            u32::from(rgba[i + 2]),
        ]
    };
    let lum = |p: [u32; 3]| (p[0] * 299 + p[1] * 587 + p[2] * 114) / 1000;
    (0..u32::from(rows))
        .map(|cy| {
            (0..u32::from(cols))
                .map(|cx| {
                    let mut px = [[0u32; 3]; 8];
                    let mut l = [0u32; 8];
                    for i in 0..2u32 {
                        for j in 0..4u32 {
                            let k = (i * 4 + j) as usize;
                            px[k] = pixel(x0 + cx * 2 + i, y0 + cy * 4 + j);
                            l[k] = lum(px[k]);
                        }
                    }
                    let (lo, hi) = (*l.iter().min().unwrap_or(&0), *l.iter().max().unwrap_or(&0));
                    let mean = |sel: &dyn Fn(usize) -> bool| -> (u8, u8, u8) {
                        let (mut s, mut n) = ([0u32; 3], 0u32);
                        for k in (0..8).filter(|k| sel(*k)) {
                            for c in 0..3 {
                                s[c] += px[k][c];
                            }
                            n += 1;
                        }
                        let n = n.max(1);
                        ((s[0] / n) as u8, (s[1] / n) as u8, (s[2] / n) as u8)
                    };
                    if hi - lo < 32 {
                        let c = mean(&|_| true);
                        return Block {
                            ch: ' ',
                            fg: c,
                            bg: c,
                        };
                    }
                    // A little past the middle, so the soft edges of small text are dots too: the dots are
                    // thin, and text drawn with only its darkest pixels looks faint.
                    let mid = lo + (hi - lo) * 5 / 8;
                    let dark = |k: usize| l[k] <= mid;
                    // The strongest ink and the clearest paper of the cell, not their means: dots in a grey
                    // mean look faint on a screen.
                    let pick = |k: usize| (px[k][0] as u8, px[k][1] as u8, px[k][2] as u8);
                    let darkest = (0..8).min_by_key(|k| l[*k]).unwrap_or(0);
                    let lightest = (0..8).max_by_key(|k| l[*k]).unwrap_or(0);
                    let (fg, bg) = (pick(darkest), pick(lightest));
                    let mut bits = 0u8;
                    for (i, column) in DOT.iter().enumerate() {
                        for (j, dot) in column.iter().enumerate() {
                            if dark(i * 4 + j) {
                                bits |= dot;
                            }
                        }
                    }
                    if bits == 0xff {
                        return Block {
                            ch: ' ',
                            fg,
                            bg: fg,
                        };
                    }
                    Block {
                        ch: char::from_u32(0x2800 + u32::from(bits)).unwrap_or(' '),
                        fg,
                        bg,
                    }
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_renderer_is_chosen_by_what_the_terminal_and_the_build_have() {
        assert_eq!(choose(true, true), Draw::Pictures);
        assert_eq!(choose(false, true), Draw::Blocks);
        assert_eq!(choose(true, false), Draw::None);
        assert_eq!(choose(false, false), Draw::None);
    }
    #[test]
    fn the_words_for_a_pdf_that_cannot_be_opened_are_short() {
        let s = cannot_open();
        assert!(
            s.contains(&desktop_tool()) && s.starts_with("No viewer"),
            "{s}"
        );
        assert!(
            s.chars().count() <= 36,
            "{} columns: {s}",
            s.chars().count()
        );
    }
    #[test]
    fn a_zoom_steps_through_the_list_and_stops_at_its_ends() {
        assert_eq!(zoom_step(100, true), 125);
        assert_eq!(zoom_step(100, false), 75);
        assert_eq!(zoom_step(50, false), 50);
        assert_eq!(zoom_step(400, true), 400);
        // From a value that is not a step: the nearest one first.
        assert_eq!(zoom_step(110, true), 125);
        let mut z = 100;
        for _ in 0..20 {
            z = zoom_step(z, true);
        }
        assert_eq!(z, 400);
    }
    #[test]
    fn a_page_is_a_whole_number_of_columns_wide_and_never_past_the_limit() {
        assert_eq!(page_px(80, 8, 100), Some(640));
        assert_eq!(page_px(80, 8, 150), Some(960));
        assert_eq!(page_px(80, 8, 50), Some(320));
        assert_eq!(page_px(3, 8, 50), Some(8), "at least one column");
        assert_eq!(page_px(0, 8, 100), None);
        assert_eq!(page_px(300, 8, 400), None, "9600 px is past the limit");
        assert_eq!(page_px(80, 2, 100), Some(160));
        assert_eq!(max_pan(1280, 80, 8), 80);
        assert_eq!(max_pan(640, 80, 8), 0);
        assert_eq!(max_pan(320, 80, 8), 0);
    }
    #[test]
    fn paging_stays_inside_the_file_and_resets_the_scroll() {
        let mut v = View {
            pages: 5,
            scroll: 7,
            ..View::default()
        };
        assert!(!v.turn(-1), "no page before the first");
        assert_eq!((v.page, v.scroll), (0, 7));
        assert!(v.turn(1));
        assert_eq!((v.page, v.scroll), (1, 0));
        assert!(v.go(4) && v.page == 4);
        assert!(!v.turn(1), "no page after the last");
        assert!(v.go(0));
        assert!(!v.go(0));
        // Past the end: the last page, not further.
        assert!(v.go(99) && v.page == 4);
    }
    #[test]
    fn scrolling_carries_over_the_end_of_a_page() {
        let mut v = View {
            pages: 3,
            ..View::default()
        };
        assert!(!v.scroll_by(5, 20));
        assert_eq!(v.scroll, 5);
        assert!(!v.scroll_by(-9, 20), "the first page's top is a stop");
        assert_eq!(v.scroll, 0);
        v.scroll = 18;
        assert!(v.scroll_by(5, 20), "past the bottom: the next page");
        assert_eq!((v.page, v.scroll, v.bottom), (1, 0, false));
        assert!(
            v.scroll_by(-1, 20),
            "above the top: the page before, from its bottom"
        );
        assert_eq!((v.page, v.bottom), (0, true));
        v.go(2);
        v.scroll = 20;
        assert!(!v.scroll_by(5, 20), "the last page's bottom is a stop");
        assert_eq!(v.scroll, 20);
        // A page that does not scroll at all turns on any scroll.
        let mut one = View {
            pages: 2,
            ..View::default()
        };
        assert!(one.scroll_by(1, 0));
        assert_eq!(one.page, 1);
    }
    #[test]
    fn zooming_resets_the_pan() {
        let mut v = View {
            pan: 9,
            ..View::default()
        };
        assert!(v.zoom_by(true));
        assert_eq!((v.zoom, v.pan), (125, 0));
        v.zoom = 400;
        assert!(!v.zoom_by(true));
    }

    fn rgba(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let mut v = vec![];
        for y in 0..h {
            for x in 0..w {
                let c = f(x, y);
                v.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        v
    }
    #[test]
    fn a_blank_area_is_one_plain_colour_and_a_line_is_dots() {
        let white = rgba(4, 8, |_, _| [255, 255, 255]);
        let b = blocks(&white, 4, 8, 0, 0, 2, 2);
        assert!(
            b.iter()
                .flatten()
                .all(|c| c.ch == ' ' && c.bg == (255, 255, 255))
        );
        // A one-pixel-wide black column at x=0: the left dots of the first cell.
        let line = rgba(
            4,
            4,
            |x, _| if x == 0 { [0, 0, 0] } else { [255, 255, 255] },
        );
        let c = blocks(&line, 4, 4, 0, 0, 2, 1);
        assert_eq!(c[0][0].ch, '\u{2847}', "dots 1, 2, 3 and 7");
        assert_eq!((c[0][0].fg, c[0][0].bg), ((0, 0, 0), (255, 255, 255)));
        assert_eq!(c[0][1].ch, ' ');
        // A solid dark area is a block of its colour.
        let dark = rgba(2, 4, |_, _| [10, 10, 10]);
        let s = blocks(&dark, 2, 4, 0, 0, 1, 1);
        assert_eq!((s[0][0].ch, s[0][0].bg), (' ', (10, 10, 10)));
    }
    #[test]
    fn pixels_past_the_page_are_white_and_an_offset_moves_the_window() {
        let img = rgba(2, 4, |_, _| [0, 0, 0]);
        let b = blocks(&img, 2, 4, 0, 0, 2, 2);
        assert_eq!(b[0][0].bg, (0, 0, 0));
        assert_eq!(b[0][1].bg, (255, 255, 255), "a column past the page");
        assert_eq!(b[1][0].bg, (255, 255, 255), "a row past the page");
        let moved = blocks(&img, 2, 4, 2, 0, 1, 1);
        assert_eq!(moved[0][0].bg, (255, 255, 255));
    }
    #[test]
    fn the_answer_of_the_child_is_checked_before_it_is_believed() {
        let ok = |w: u32, h: u32, data: &[u8]| {
            let mut v = format!("{MAGIC} 3 1 {w} {h} {}\n", data.len()).into_bytes();
            v.extend_from_slice(data);
            v
        };
        let px = vec![0u8; 2 * 4 * 4];
        let r = parse(&ok(2, 4, &px), Out::Rgba).unwrap();
        assert_eq!((r.pages, r.page, r.px), (3, 1, (2, 4)));
        assert!(parse(&ok(2, 4, &px[..10]), Out::Rgba).is_err(), "cut");
        assert!(parse(&ok(0, 4, &px), Out::Rgba).is_err());
        assert!(parse(&ok(2, 4, &px), Out::Png).is_err(), "not a PNG");
        assert!(parse(b"garbage", Out::Rgba).is_err());
        assert!(parse(b"WRONG 3 1 2 4 32\n", Out::Rgba).is_err());
        assert!(
            parse(&format!("{MAGIC} 3 9 2 4 32\n").into_bytes(), Out::Rgba).is_err(),
            "page past the count"
        );
    }
    #[test]
    fn a_child_that_hangs_is_killed_at_the_limit() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let hang = d.path().join("hang");
        std::fs::write(&hang, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Instant::now();
        let err = render_with(
            &hang,
            Path::new("x"),
            0,
            100,
            4,
            Out::Rgba,
            Duration::from_millis(300),
        );
        assert!(t.elapsed() < Duration::from_secs(5));
        let reason = format!("{:#}", err.err().unwrap());
        assert!(reason.contains("took more than"), "{reason}");
    }
    #[test]
    fn a_child_that_fails_gives_its_reason() {
        let err = render_with(
            Path::new("/usr/bin/false"),
            Path::new("x"),
            0,
            100,
            4,
            Out::Rgba,
            LIMIT,
        );
        assert!(format!("{:#}", err.err().unwrap()).contains("stopped"));
    }
    #[cfg(feature = "pdf")]
    #[test]
    fn the_child_draws_a_page_and_refuses_what_is_not_one() {
        // The exit codes of the in-process entry point (the child's work without a process).
        assert_eq!(child(&[]), 2);
        assert_eq!(
            child_render(Path::new("/no/such/file.pdf"), 0, 100, 4, false),
            2
        );
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("not.pdf");
        std::fs::write(&f, "this is not a pdf").unwrap();
        assert_eq!(child_render(&f, 0, 100, 4, false), 2);
        assert_eq!(child_render(&f, 0, 99_999, 4, false), 4);
    }

    fn g(x: f64, y: f64, text: &str) -> Glyph {
        Glyph {
            x,
            adv: 5.0,
            y,
            size: 10.0,
            text: text.into(),
        }
    }
    #[test]
    fn glyphs_become_lines_words_and_paragraphs_in_reading_order() {
        // Two words on a line (a gap past a seventh of the size), given out of order, then a line
        // close under it, then one after a bigger gap.
        let text = layout(vec![
            g(20.0, 24.0, "b"),
            g(0.0, 24.0, "a"),
            g(5.0, 24.0, "a"),
            g(12.0, 24.0, "w"),
            g(0.0, 12.0, "x"),
            g(5.0, 12.0, "y"),
            g(0.0, 60.0, "z"),
            g(0.0, 36.0, "q"),
        ]);
        assert_eq!(text, "xy\naa w   b\nq\n\nz".replace("w   b", "w b"));
    }
    #[test]
    fn a_ligature_reads_as_its_letters_and_controls_never_reach_the_screen() {
        let text = layout(vec![
            g(0.0, 0.0, "\u{fb01}"),
            g(5.0, 0.0, "x\u{1b}[31m\u{202e}y"),
        ]);
        assert_eq!(text, "fix[31my");
        assert!(layout(vec![]).is_empty());
    }
    #[test]
    fn the_text_a_child_sends_is_cleaned_again_by_the_parent() {
        let d = tempfile::tempdir().unwrap();
        let fake = d.path().join("fake");
        std::fs::write(
            &fake,
            "#!/bin/sh\nprintf 'PCTLTXT1 2 16\\nhi\\033[31m\\342\\200\\256x\\014next'\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = text_with(&fake, Path::new("x"), LIMIT).unwrap();
        assert_eq!(e.pages, 2);
        assert_eq!(e.text, "hi[31mx\x0cnext");
        // A header that lies about the length is refused.
        std::fs::write(&fake, "#!/bin/sh\nprintf 'PCTLTXT1 1 99\\nshort'\n").unwrap();
        assert!(text_with(&fake, Path::new("x"), LIMIT).is_err());
    }
    #[test]
    fn text_wraps_at_spaces_by_what_the_terminal_draws() {
        assert_eq!(wrap_text("aaa bbb ccc", 7), ["aaa bbb", "ccc"]);
        assert_eq!(wrap_text("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        // Wide characters take two columns.
        assert_eq!(wrap_text("한글한글 한글", 8), ["한글한글", "한글"]);
        assert_eq!(wrap_text("a\n\nb", 5), ["a", "", "b"]);
        assert_eq!(wrap_text("", 5), [""]);
    }
    #[test]
    fn a_text_view_numbers_its_pages_and_wraps_again_for_another_width() {
        let mut v = TextView::new(Extracted {
            pages: 2,
            text: "one two three\x0cfour".into(),
        });
        let wide = v.lines(40).to_vec();
        assert!(wide.iter().any(|l| l.contains("page 2")), "{wide:?}");
        assert_eq!(wide[0], "one two three");
        let narrow = v.lines(6).len();
        assert!(narrow > wide.len());
    }
}
