//! Pictures in cells, using Kitty when the terminal answers its capability query, or the Linux
//! X11 backend when its parent and terminal geometry can be verified. Both consume the same
//! placements and source rectangles. Every PNG is checked for size, complete chunks, and CRCs;
//! Kitty decodes it in the terminal, while X11 decodes CPU pixels. Uploads ask Kitty to report errors only, and an
//! error that comes back on the input sends that picture back to its card.
//! The card returns for every failure pctl detects or the terminal reports; Ghostty reports no
//! error for a CRC-valid PNG whose pixel data does not decode, so that file shows a grey area.
//!
//! Test seams: `PCTL_TTY_REPLY` (a file holding what the terminal answers to the query; the tty
//! is not touched) and `PCTL_GFX_LOG` (a file that gets a copy of every escape sequence sent).
use super::{App, DocRow, Id, keys, media::Source, page, pdf, picture};
use crate::Core;
use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum MediaKey {
    Shown(Id),
    Preview { cell: u32, generation: u64 },
}
impl From<Id> for MediaKey {
    fn from(id: Id) -> Self {
        Self::Shown(id)
    }
}

/// How long the terminal has to answer the query; a plain terminal answers the device-attributes
/// question at once and ends the wait early.
const WAIT: Duration = Duration::from_millis(150);
/// How long the owner of a document of another computer has to draw it (a page takes seconds).
const PICTURE_WITHIN: Duration = Duration::from_secs(60);
/// A PNG file bigger than this is not drawn (the terminal decodes it), nor one with more pixels.
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const MAX_SIDE: u32 = 8192;
pub(super) const MAX_PIXELS: u64 = 40_000_000;
/// The least cell a picture is drawn in; smaller keeps the card.
const MIN_COLS: u16 = 6;
const MIN_ROWS: u16 = 3;
/// How long after the last screen clear a picture is sent again.
const SETTLE: Duration = Duration::from_millis(250);
/// Below the cell backgrounds, so a menu drawn over the picture covers it.
const Z: i32 = -1_073_741_825;
const QUERY: &[u8] = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c";
const DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";
/// Something was uploaded, so leaving the screen has to free it.
static DRAWN: AtomicBool = AtomicBool::new(false);

/// What the terminal can do, as it answered.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Caps {
    pub graphics_kitty: bool,
}

/// `[terminal] graphics` in config.toml.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Auto,
    On,
    Off,
}
impl Mode {
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "auto" => Some(Self::Auto),
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
    /// The configured mode; a value that is none of the three is `Auto` and comes back as a line to say.
    pub fn from_config() -> (Self, Option<String>) {
        let text = keys::config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        match keys::section(&text, "terminal")
            .into_iter()
            .find(|(k, _)| k == "graphics")
        {
            Some((_, v)) => Self::parse(&v).map_or_else(
                || {
                    (
                        Self::Auto,
                        Some(format!(
                            "[terminal] graphics = \"{v}\" is not auto, on or off; using auto"
                        )),
                    )
                },
                |m| (m, None),
            ),
            None => (Self::Auto, None),
        }
    }
}

/// What the bytes read so far say.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Graphics,
    No,
    Waiting,
}
/// The graphics answer comes before the device-attributes one, so a device-attributes reply
/// without it is a no.
pub fn read_reply(buf: &[u8]) -> Reply {
    let has = |needle: &[u8]| buf.windows(needle.len()).any(|w| w == needle);
    if has(b"i=31;OK") {
        return Reply::Graphics;
    }
    let attrs_done = buf
        .windows(3)
        .position(|w| w == b"\x1b[?")
        .is_some_and(|i| {
            buf[i + 3..]
                .iter()
                .find(|b| !(b.is_ascii_digit() || **b == b';'))
                == Some(&b'c')
        });
    if attrs_done {
        Reply::No
    } else {
        Reply::Waiting
    }
}

pub(super) fn log(bytes: &[u8]) {
    if let Some(path) = std::env::var_os("PCTL_GFX_LOG")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = f.write_all(bytes);
    }
}

/// Ask the terminal. Run on the alternate screen, in raw mode, before the input thread starts:
/// the answer is read from the tty here, and the screen is cleared by the caller afterwards, so
/// a terminal that prints what it does not understand leaves nothing.
// shortcut: an answer that comes after the wait is read as keys by the input thread; upgrade
// when a terminal that slow shows up.
pub fn detect(mode: Mode) -> Caps {
    let graphics_kitty = match mode {
        Mode::Off => false,
        Mode::On => true,
        Mode::Auto => match std::env::var_os("PCTL_TTY_REPLY") {
            Some(p) => {
                log(QUERY);
                read_reply(&std::fs::read(p).unwrap_or_default()) == Reply::Graphics
            }
            None => ask_tty() == Reply::Graphics,
        },
    };
    Caps { graphics_kitty }
}
fn ask_tty() -> Reply {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    {
        Ok(mut tty) => ask(&mut tty, WAIT),
        Err(_) => Reply::No,
    }
}
fn ask(tty: &mut std::fs::File, wait: Duration) -> Reply {
    if tty.write_all(QUERY).and_then(|()| tty.flush()).is_err() {
        return Reply::No;
    }
    let (end, mut buf) = (Instant::now() + wait, vec![]);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let mut p = libc::pollfd {
            fd: tty.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, and a count of one.
        let ready = unsafe { libc::poll(&mut p, 1, left.as_millis() as libc::c_int) };
        if ready <= 0 {
            return Reply::No;
        }
        let mut chunk = [0u8; 256];
        match tty.read(&mut chunk) {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return Reply::No,
        }
        match read_reply(&buf) {
            Reply::Waiting if buf.len() < 4096 => {}
            r => return if r == Reply::Graphics { r } else { Reply::No },
        }
    }
}

/// CRC-32 as PNG chunks use it.
fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0; 256];
        let mut n = 0;
        while n < 256 {
            let mut c = n as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 == 1 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[n] = c;
            n += 1;
        }
        t
    };
    !data.iter().fold(!0, |c, &b| {
        TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8)
    })
}

/// Width and height of a PNG, none when it is not a whole one (IHDR first, every chunk's CRC right,
/// IDAT present, IEND last and the file ends there) or is bigger than drawn.
pub fn png_size(b: &[u8]) -> Option<(u32, u32)> {
    if !crate::clipboard::is_png(b) || b.get(12..16)? != b"IHDR" {
        return None;
    }
    let n = |at: usize| Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let (w, h) = (n(16)?, n(20)?);
    let ok = w > 0
        && h > 0
        && w <= MAX_SIDE
        && h <= MAX_SIDE
        && u64::from(w) * u64::from(h) <= MAX_PIXELS;
    if !ok || n(8)? != 13 {
        return None;
    }
    let (mut at, mut data) = (8, false);
    loop {
        let len = n(at)? as usize;
        let end = at.checked_add(len)?.checked_add(12)?;
        let (kind, body) = (b.get(at + 4..at + 8)?, b.get(at + 4..end - 4)?);
        if n(end - 4)? != crc32(body) {
            return None;
        }
        data |= kind == b"IDAT";
        if kind == b"IEND" {
            return (data && len == 0 && end == b.len()).then_some((w, h));
        }
        at = end;
    }
}

/// The cells a picture of `px` pixels takes inside `r`: as large as fits without going past its own
/// size, the aspect ratio kept, centred. `cell` is a cell's size in pixels.
pub fn fit(px: (u32, u32), cell: (u16, u16), r: Rect) -> Rect {
    let (cw, ch) = (f64::from(cell.0.max(1)), f64::from(cell.1.max(1)));
    let (w, h) = (f64::from(px.0), f64::from(px.1));
    let scale = (f64::from(r.width) * cw / w)
        .min(f64::from(r.height) * ch / h)
        .min(1.0);
    let cols = ((w * scale / cw).round() as u16).clamp(1, r.width);
    let rows = ((h * scale / ch).round() as u16).clamp(1, r.height);
    Rect {
        x: r.x + (r.width - cols) / 2,
        y: r.y + (r.height - rows) / 2,
        width: cols,
        height: rows,
    }
}
/// A cell is big enough for a picture.
pub fn roomy(r: Rect) -> bool {
    r.width >= MIN_COLS && r.height >= MIN_ROWS
}

/// What a thread read or drew for a card: the bytes (a PNG, or raw RGBA when `rgba`), the size in
/// pixels and, for a PDF, which page it is and how many there are.
pub struct Loaded {
    pub data: Vec<u8>,
    pub px: (u32, u32),
    pub rgba: bool,
    pub pdf: Option<(u32, u32)>,
    /// A page picture that is only the page's top.
    pub cut: bool,
}
type Fetched = anyhow::Result<Loaded>;

/// What a picture cell knows of its file.
pub enum Pic {
    /// Being read on a thread: the PNG bytes and its size.
    Loading(std::sync::mpsc::Receiver<Fetched>),
    /// In the terminal under this image number, since screen clear number `epoch`; the bytes stay
    /// to send again when a clear (a resize) made the terminal drop it.
    Ready {
        img: u32,
        px: (u32, u32),
        png: Vec<u8>,
        epoch: u32,
    },
    /// A PDF page drawn in blocks, as raw RGBA pixels.
    Pixels {
        px: (u32, u32),
        rgba: std::sync::Arc<Vec<u8>>,
    },
    /// Why it is a card.
    Failed(String),
}
/// Where a person is in a PDF and what was drawn for it.
pub struct PdfState {
    pub view: pdf::View,
    /// The page and zoom the picture shows: another want renders again.
    pub shown: (u32, u32),
    /// The text of the file, read by the renderer when the person asks (`t` where no converter
    /// exists), and whether the cell shows it now instead of the pages.
    pub text: pdf::TextState,
    pub reading: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum PageScroll {
    Rows(u32),
    Css(f64),
}
impl Default for PageScroll {
    fn default() -> Self {
        Self::Rows(0)
    }
}
impl PageScroll {
    pub(super) fn rows(self, shot: &page::Shot) -> u32 {
        match self {
            Self::Rows(n) => n,
            Self::Css(top) => (top * f64::from(shot.scale) / f64::from(shot.row)).max(0.0) as u32,
        }
    }
    pub(super) fn css(self, shot: &page::Shot) -> f64 {
        match self {
            Self::Css(top) => top,
            Self::Rows(n) => f64::from(n) * f64::from(shot.row) / f64::from(shot.scale),
        }
    }
}

/// What a cell keeps of a page besides its picture.
pub struct PageState {
    /// The width in pixels the page was rendered at: another width renders it again.
    pub width: u32,
    /// The file's size and time when it was rendered, and when that was last looked at: a change
    /// renders it again.
    pub file: Option<(u64, u128)>,
    pub looked: Instant,
    /// How many rows the picture is scrolled.
    pub(super) scroll: PageScroll,
    /// A PDF's page, zoom and pan.
    pub pdf: Option<PdfState>,
    /// Its picture is only the page's top (`page::render`), and the status line said so.
    pub cut: bool,
    pub cut_said: bool,
}
#[derive(Clone, Default)]
pub(super) struct SavedView {
    pub(super) scroll: PageScroll,
    pdf: Option<(pdf::View, bool, Option<pdf::TextView>)>,
}
impl SavedView {
    fn of(held: &Held) -> Self {
        let Some(p) = held.page.as_ref() else {
            return Self::default();
        };
        Self {
            scroll: p.scroll,
            pdf: p.pdf.as_ref().map(|s| {
                (
                    s.view,
                    s.reading,
                    match &s.text {
                        pdf::TextState::Ready(t) => Some(t.clone()),
                        _ => None,
                    },
                )
            }),
        }
    }
    fn apply(&self, held: &mut Held) {
        if let Some(p) = held.page.as_mut() {
            p.scroll = self.scroll;
            if let (Some((view, reading, text)), Some(pdf)) = (&self.pdf, p.pdf.as_mut()) {
                pdf.view = *view;
                pdf.reading = *reading;
                if let Some(text) = text {
                    pdf.text = pdf::TextState::Ready(text.clone());
                }
            }
        }
    }
}

/// A fetched picture, and the stamp of the row it was fetched for (shown, size, revision): another
/// showing of the file reads it again. A page also has its `PageState`.
pub struct Held {
    pub stamp: (u64, u64, String),
    pub pic: Pic,
    pub page: Option<PageState>,
}
/// How a key or the wheel moves a page.
#[derive(Clone, Copy)]
pub enum Scroll {
    Rows(i64),
    Pages(i64),
    Top,
    Bottom,
}

/// The part of an image a placement shows, in the image's pixels (the kitty source rectangle): a
/// page drawn from one tall picture scrolls by moving it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}
/// What a cell wants on screen: the cell, the image, the rectangle and the part of the image.
pub type Want = (u32, u32, Rect, Option<Crop>);

/// The escape output and what it put on screen.
pub struct Graphics {
    pub caps: Caps,
    /// A cell's size in pixels.
    pub cell: (u16, u16),
    next: u32,
    /// Counts the screen clears: what a terminal holds from before one may be gone.
    epoch: u32,
    cleared: Instant,
    /// Cell → the image and the rectangle placed there.
    placed: HashMap<u32, (u32, Rect, Option<Crop>)>,
    /// Bytes are collected here, not written, in tests.
    pub capture: Option<Vec<u8>>,
    #[cfg(target_os = "linux")]
    x11: Option<super::x11::Backend>,
    failure: Option<String>,
    /// An answer of the terminal being read from the input, as far as it came.
    apc: Option<String>,
}
impl Graphics {
    pub fn new() -> Self {
        Self {
            caps: Caps::default(),
            cell: (8, 16),
            next: 1,
            epoch: 0,
            cleared: Instant::now(),
            placed: HashMap::new(),
            capture: None,
            #[cfg(target_os = "linux")]
            x11: None,
            failure: None,
            apc: None,
        }
    }
    pub fn initialize(&mut self, mode: Mode) {
        self.caps = detect(mode);
        #[cfg(target_os = "linux")]
        if mode == Mode::Auto && !self.caps.graphics_kitty {
            self.x11 = super::x11::Backend::start();
        }
    }
    pub fn native_active(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.x11.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    pub fn pictures(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.x11.as_ref().is_some_and(|x| x.ready) {
            return true;
        }
        self.caps.graphics_kitty
    }
    pub fn failure(&self) -> String {
        self.failure
            .clone()
            .unwrap_or_else(|| "not drawn: this terminal has no graphics".into())
    }
    pub fn poll(&mut self) -> (bool, Vec<(u32, String)>) {
        #[cfg(target_os = "linux")]
        {
            let mut changed = false;
            let mut refused = vec![];
            while let Some(update) = self.x11.as_mut().and_then(|x| x.update()) {
                changed = true;
                match update {
                    super::x11::Update::Geometry(_, m) => {
                        if m.visible && m.cell != self.cell {
                            self.cell = m.cell;
                            self.forget();
                        }
                    }
                    super::x11::Update::Refused(id, why) => refused.push((id, why)),
                    super::x11::Update::Unavailable => {}
                    super::x11::Update::Failed(why) => {
                        self.failure = Some(why);
                        self.x11 = None;
                    }
                }
            }
            (changed, refused)
        }
        #[cfg(not(target_os = "linux"))]
        {
            (false, vec![])
        }
    }
    /// A cell's size in pixels, from the tty; a terminal that does not tell has cells twice as tall as wide.
    pub fn measure(&mut self) {
        if self.native_active() {
            return;
        }
        self.cell = crossterm::terminal::window_size()
            .ok()
            .filter(|w| w.width > 0 && w.height > 0 && w.columns > 0 && w.rows > 0)
            .map_or((8, 16), |w| (w.width / w.columns, w.height / w.rows));
    }
    /// A write that fails ends pictures for this run: every cell goes back to its card.
    fn send(&mut self, bytes: &[u8]) -> bool {
        log(bytes);
        let ok = match &mut self.capture {
            Some(c) => {
                c.extend_from_slice(bytes);
                true
            }
            None => {
                let mut out = io::stdout().lock();
                out.write_all(bytes).and_then(|()| out.flush()).is_ok()
            }
        };
        if !ok {
            self.caps.graphics_kitty = false;
            self.placed.clear();
        }
        ok
    }
    /// Send a PNG to the terminal; its image number.
    pub fn upload(&mut self, png: &[u8]) -> Option<u32> {
        let id = self.next;
        self.next += 1;
        #[cfg(target_os = "linux")]
        if let Some(x) = &mut self.x11 {
            if x.upload(id, png) {
                return Some(id);
            }
            self.x11 = None;
            self.failure = Some("X11 renderer ended".into());
            return None;
        }
        if !self.caps.graphics_kitty {
            return None;
        }
        let data = super::term::base64(png);
        let chunks: Vec<&str> = data
            .as_bytes()
            .chunks(4096)
            .map(|c| std::str::from_utf8(c).unwrap_or_default())
            .collect();
        let mut out = String::new();
        for (i, c) in chunks.iter().enumerate() {
            let more = u8::from(i + 1 < chunks.len());
            let keys = if i == 0 {
                format!("a=t,f=100,i={id},q=1,m={more}")
            } else {
                format!("m={more}")
            };
            out.push_str(&format!("\x1b_G{keys};{c}\x1b\\"));
        }
        DRAWN.store(true, Ordering::Relaxed);
        self.send(out.as_bytes()).then_some(id)
    }
    /// Free an image and its placements.
    pub fn free(&mut self, img: u32) {
        self.placed.retain(|_, (i, ..)| *i != img);
        #[cfg(target_os = "linux")]
        if let Some(x) = &mut self.x11 {
            if !x.free(img) {
                self.x11 = None;
            }
            return;
        }
        if !self.caps.graphics_kitty && !DRAWN.load(Ordering::Relaxed) {
            return;
        }
        self.send(format!("\x1b_Ga=d,d=I,i={img},q=2\x1b\\").as_bytes());
    }
    /// Make the screen's placements those of `want` (cell, image, rectangle): nothing is sent for
    /// one that is already there, so a redraw does not flicker. Whether anything was sent.
    pub fn sync(&mut self, want: &[Want]) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(x) = &mut self.x11 {
            if !x.sync(want) {
                self.x11 = None;
                self.failure = Some("X11 renderer ended".into());
            }
            return true;
        }
        let mut sent = false;
        let gone: Vec<u32> = self
            .placed
            .iter()
            .filter(|(c, (i, ..))| !want.iter().any(|(wc, wi, ..)| wc == *c && wi == i))
            .map(|(c, _)| *c)
            .collect();
        for cell in gone {
            if let Some((img, ..)) = self.placed.remove(&cell) {
                self.send(format!("\x1b_Ga=d,d=i,i={img},p={},q=2\x1b\\", cell + 1).as_bytes());
                sent = true;
            }
        }
        for &(cell, img, r, crop) in want {
            if self.placed.get(&cell) == Some(&(img, r, crop)) {
                continue;
            }
            let part = crop.map_or_else(String::new, |c| {
                format!("x={},y={},w={},h={},", c.x, c.y, c.w, c.h)
            });
            // The cursor goes where the picture starts and comes back; `C=1` keeps it still.
            let put = format!(
                "\x1b7\x1b[{};{}H\x1b_Ga=p,i={img},p={},{part}c={},r={},C=1,z={Z},q=2\x1b\\\x1b8",
                r.y + 1,
                r.x + 1,
                cell + 1,
                r.width,
                r.height
            );
            if self.send(put.as_bytes()) {
                self.placed.insert(cell, (img, r, crop));
            }
            sent = true;
        }
        sent
    }
    /// The screen was cleared (a resize, a restart). Some terminals free their images on a clear, so
    /// nothing uploaded before can be placed: all of it is freed, and each picture is sent again
    /// once the clears stop coming.
    pub fn forget(&mut self) {
        self.epoch += 1;
        self.cleared = Instant::now();
        self.placed.clear();
        #[cfg(target_os = "linux")]
        if let Some(x) = &mut self.x11 {
            if !x.forget() {
                self.x11 = None;
            }
            return;
        }
        if DRAWN.load(Ordering::Relaxed) {
            self.send(DELETE_ALL);
        }
    }
    pub fn epoch(&self) -> u32 {
        self.epoch
    }
    /// No clear for a moment: a drag of the window edge has ended.
    pub fn settled(&self) -> bool {
        self.cleared.elapsed() >= SETTLE
    }
}

/// Leaving the screen frees what was uploaded, when anything was.
pub fn leave() {
    #[cfg(target_os = "linux")]
    super::x11::leave();
    if DRAWN.swap(false, Ordering::Relaxed) {
        log(DELETE_ALL);
        let mut out = io::stdout().lock();
        let _ = out.write_all(DELETE_ALL).and_then(|()| out.flush());
    }
}

/// The card is drawn: a picture or a page of this computer, small enough, by a terminal that
/// draws pictures; a PDF also in blocks where the renderer is there.
fn drawable(d: &DocRow, kitty: bool, remote_ok: bool) -> bool {
    // A document of another computer is drawn from the picture its owner carries (`doc_picture`):
    // only where this terminal draws pictures, and only from an owner that can.
    if !d.machine.is_empty() {
        return remote_ok
            && kitty
            && match d.kind.as_str() {
                "image" => d.size <= MAX_BYTES,
                "page" => d.size <= page::MAX_HTML,
                "pdf" => d.size <= pdf::MAX_BYTES,
                _ => false,
            };
    }
    d.machine.is_empty()
        && match d.kind.as_str() {
            "image" => kitty && d.size <= MAX_BYTES,
            "page" => kitty && d.size <= page::MAX_HTML,
            "pdf" => pdf::available() && d.size <= pdf::MAX_BYTES,
            _ => false,
        }
}

impl App {
    pub(super) fn refresh_graphics(&mut self, core: &Core) -> bool {
        let before = self.gfx.pictures();
        let (changed, refused) = self.gfx.poll();
        for (id, why) in refused {
            self.picture_failed(id, why);
        }
        if before != self.gfx.pictures() && self.is_active(core) {
            self.become_active(core, true);
        }
        changed
    }
    /// Read the pictures of the cards on screen (on a thread each) and send what was read to the
    /// terminal; pages are rendered by a browser instead, once their cell's size is known. Whether
    /// a card has something new to say.
    pub(super) fn drive_pictures(&mut self, core: &Core) -> bool {
        let mut rows = vec![];
        for cell in self.visible() {
            if !self.media_body_visible(cell) {
                self.retire_media_input(cell);
                continue;
            }
            if let Some(source) = self.active_media(cell) {
                rows.push(source);
            }
        }
        let mut dirty = false;
        for (key, source) in rows {
            let stamp = source.stamp();
            let page = source.kind() == "page";
            let is_pdf = source.kind() == "pdf";
            let drawable = match &source {
                Source::Shown(d) => drawable(d, self.gfx.pictures(), self.draws_for_us(&d.machine)),
                Source::File(f) => match f.kind {
                    "image" => self.gfx.pictures() && f.size <= MAX_BYTES,
                    "page" => self.gfx.pictures() && f.size <= page::MAX_HTML,
                    "pdf" => pdf::available() && f.size <= pdf::MAX_BYTES,
                    _ => false,
                },
            };
            if !drawable {
                continue;
            }
            let path = if source.remote() { "" } else { source.path() };
            let mut stale = self.pics.get(&key).is_some_and(|h| h.stamp != stamp);
            if page && !stale {
                stale = self.page_changed(&key, path);
            }
            if is_pdf && !stale {
                stale = self.pdf_changed(&key, path, source.remote());
            }
            if (page || is_pdf) && !self.page_area.contains_key(&key) {
                continue;
            }
            let mut view = self.take_media_view(&key).unwrap_or_default();
            if stale {
                if self.live.as_ref().is_some_and(|l| l.key == key) {
                    self.close_live();
                }
                if let Some(old) = self.drop_picture(&key) {
                    view = SavedView::of(&old);
                    dirty = true;
                }
            }
            if !self.pics.contains_key(&key) {
                if page {
                    dirty |= self.start_page(core, &key, &source, stamp, view.scroll);
                } else if is_pdf {
                    let pdf = view.pdf.as_ref().map_or_else(pdf::View::default, |s| s.0);
                    dirty |= self.start_pdf(core, &key, &source, stamp, pdf);
                } else if let Some(d) = source.shown().filter(|d| !d.machine.is_empty()) {
                    let rx =
                        self.remote_picture(&d.machine, json!({"op":"doc_picture","doc":d.id}));
                    self.pics.insert(
                        key.clone(),
                        Held {
                            stamp,
                            pic: Pic::Loading(rx),
                            page: None,
                        },
                    );
                } else {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let core = core.clone();
                    let source = source.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(source.image(&core, MAX_BYTES).and_then(|data| {
                            let px = png_size(&data).context("not a whole supported PNG")?;
                            Ok(Loaded {
                                data,
                                px,
                                rgba: false,
                                pdf: None,
                                cut: false,
                            })
                        }));
                    });
                    self.pics.insert(
                        key.clone(),
                        Held {
                            stamp,
                            pic: Pic::Loading(rx),
                            page: None,
                        },
                    );
                }
                if let Some(held) = self.pics.get_mut(&key) {
                    view.apply(held);
                }
                if view
                    .pdf
                    .as_ref()
                    .is_some_and(|(_, reading, text)| *reading && text.is_none())
                {
                    if let Some(Held {
                        page: Some(PageState { pdf: Some(pdf), .. }),
                        ..
                    }) = self.pics.get_mut(&key)
                    {
                        pdf.reading = false;
                    }
                    self.toggle_pdf_source(core, &key, &source);
                }
                continue;
            }
            dirty |= self.poll_picture(&key);
        }
        dirty
    }
    pub(super) fn media_view(&self, cell: u32) -> SavedView {
        self.active_media(cell)
            .and_then(|(k, _)| self.pics.get(&k))
            .map(SavedView::of)
            .or_else(|| {
                self.panes
                    .get(&cell)
                    .and_then(|p| p.doc.as_ref())
                    .and_then(|d| match &d.body {
                        super::doccell::Body::Media { view, .. } => view.clone(),
                        _ => None,
                    })
            })
            .unwrap_or_default()
    }
    fn poll_picture(&mut self, k: &MediaKey) -> bool {
        let Some(h) = self.pics.get(k) else {
            return false;
        };
        let (mut meta, mut cut) = (None, false);
        let pic = match &h.pic {
            Pic::Pixels { .. } => return false,
            Pic::Ready { epoch, .. } if *epoch == self.gfx.epoch => return false,
            Pic::Ready { .. } if !self.gfx.settled() => return false,
            // A clear since the upload: the terminal may have dropped it, so send it again.
            Pic::Ready { px, png, .. } => match self.gfx.upload(png) {
                Some(img) => Pic::Ready {
                    img,
                    px: *px,
                    png: png.clone(),
                    epoch: self.gfx.epoch,
                },
                None => Pic::Failed("the terminal did not take it".into()),
            },
            Pic::Failed(_) => return false,
            Pic::Loading(rx) => match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                Ok(Ok(l)) if l.rgba => {
                    (meta, cut) = (l.pdf, l.cut);
                    Pic::Pixels {
                        px: l.px,
                        rgba: std::sync::Arc::new(l.data),
                    }
                }
                Ok(Ok(l)) => match self.gfx.upload(&l.data) {
                    Some(img) => {
                        (meta, cut) = (l.pdf, l.cut);
                        Pic::Ready {
                            img,
                            px: l.px,
                            png: l.data,
                            epoch: self.gfx.epoch,
                        }
                    }
                    None => Pic::Failed("the terminal did not take it".into()),
                },
                Ok(Err(e)) => Pic::Failed(format!("{e:#}")),
                Err(_) => Pic::Failed("could not be read".into()),
            },
        };
        if let Some(h) = self.pics.get_mut(k) {
            h.pic = pic;
            if let Some(ps) = h.page.as_mut() {
                ps.cut = cut;
            }
            if let (Some((page, pages)), Some(PageState { pdf: Some(s), .. })) =
                (meta, h.page.as_mut())
            {
                s.view.pages = pages;
                s.view.page = page;
                s.shown = (page, s.view.zoom);
                if std::mem::take(&mut s.view.bottom) {
                    s.view.scroll = u32::MAX;
                }
            }
        }
        true
    }
    #[cfg(test)]
    pub(super) fn preview_key(&self, cell: u32) -> Option<MediaKey> {
        let dc = self.panes.get(&cell)?.doc.as_ref()?;
        match &dc.body {
            super::doccell::Body::Media { generation, .. } => Some(MediaKey::Preview {
                cell,
                generation: *generation,
            }),
            _ => None,
        }
    }
    pub(super) fn render_preview(&mut self, f: &mut ratatui::Frame, cell: u32, r: Rect) {
        if r.width == 0 || r.height == 0 {
            return;
        }
        let Some((key, source)) = self.active_media(cell) else {
            return;
        };
        let result = if source.kind() == "pdf" {
            self.render_pdf_source(f, cell, &key, &source, r)
        } else {
            self.picture_for_source(cell, &key, &source, r).map(|at| {
                f.render_widget(ratatui::widgets::Clear, at);
            })
        };
        if let Err(note) = result {
            self.center(
                f,
                r,
                vec![ratatui::text::Line::from(
                    note.unwrap_or_else(|| "Opening preview…".into()),
                )],
            );
        }
    }
    /// Take a card's picture away, and the image from the terminal.
    fn drop_picture(&mut self, k: &MediaKey) -> Option<Held> {
        let h = self.pics.remove(k)?;
        if let Pic::Ready { img, .. } = h.pic {
            self.gfx.free(img);
        }
        Some(h)
    }
    /// Whether the computer that owns a document draws pictures for us (this computer always does).
    fn draws_for_us(&self, machine: &str) -> bool {
        machine.is_empty() || self.mach(machine).is_some_and(|m| m.can("doc_picture"))
    }
    /// Ask the owner for a picture of a document and hand it to the card as a local one is: a thread
    /// waits for the answer so the drawing never does. A computer that cannot be asked fails the card.
    fn remote_picture(
        &mut self,
        machine: &str,
        op: Value,
    ) -> std::sync::mpsc::Receiver<Result<Loaded>> {
        let (tx, rx) = std::sync::mpsc::channel();
        match self.request(machine, op, Some(PICTURE_WITHIN)) {
            Some(answer) => {
                std::thread::spawn(move || {
                    let _ = tx.send(
                        answer
                            .recv()
                            .context("the computer did not answer")
                            .and_then(|v| v)
                            .and_then(|v| picture::received(&v))
                            .map(|c| Loaded {
                                data: c.png,
                                px: c.px,
                                rgba: false,
                                pdf: c.pdf,
                                cut: c.cut,
                            }),
                    );
                });
            }
            None => {
                let _ = tx.send(Err(anyhow::anyhow!("the computer is not reachable")));
            }
        }
        rx
    }
    /// A page that was rendered is rendered again when its file changed (looked at every
    /// `page::LOOK`) or its cell is wider or narrower now (once the screen has settled).
    pub(super) fn page_changed(&mut self, k: &MediaKey, path: &str) -> bool {
        let settled = self.gfx.settled();
        let width = self
            .page_area
            .get(k)
            .and_then(|&(cols, rows)| page::shot(cols, rows, self.gfx.cell))
            .map(|s| s.px_w);
        let Some(Held {
            pic,
            page: Some(ps),
            ..
        }) = self.pics.get_mut(k)
        else {
            return false;
        };
        let ready = match pic {
            Pic::Loading(_) => return false,
            Pic::Ready { .. } | Pic::Pixels { .. } => true,
            Pic::Failed(_) => false,
        };
        let mut changed = ready && settled && width.is_some_and(|w| w != ps.width);
        if ps.looked.elapsed() >= page::LOOK {
            ps.looked = Instant::now();
            changed |= page::file_stamp(path) != ps.file;
        }
        changed
    }
    /// Render a page in a thread, for the size of its cell. A card that cannot be drawn says why.
    /// Whether the card changed.
    fn start_page(
        &mut self,
        core: &Core,
        k: &MediaKey,
        d: &Source,
        stamp: (u64, u64, String),
        scroll: PageScroll,
    ) -> bool {
        // The cell's size is known once it was drawn as a card.
        let Some(&(cols, rows)) = self.page_area.get(k) else {
            return false;
        };
        let shot = page::shot(cols, rows, self.gfx.cell);
        let remote = d.remote();
        let held = |pic, width| Held {
            stamp: stamp.clone(),
            pic,
            page: Some(PageState {
                cut: false,
                cut_said: false,
                width,
                file: if remote {
                    None
                } else {
                    page::file_stamp(d.path())
                },
                looked: Instant::now(),
                scroll,
                pdf: None,
            }),
        };
        let held = match (page::browser(), shot) {
            (None, _) if !remote => held(
                Pic::Failed("no browser found (PCTL_BROWSER names one)".into()),
                0,
            ),
            (_, None) => held(
                Pic::Failed("this cell is too wide to draw a page in".into()),
                0,
            ),
            (_, Some(shot)) if remote => {
                // The owner has the file and the browser: it draws the page, the bridge carries it.
                let op = json!({"op": "doc_picture", "doc": d.shown().expect("remote source is registered").id, "shot": picture::shot_wire(&shot)});
                let rx = self.remote_picture(d.machine(), op);
                held(Pic::Loading(rx), shot.px_w)
            }
            (Some(browser), Some(shot)) => {
                let (tx, rx) = std::sync::mpsc::channel();
                let (core, id) = (core.clone(), d.clone());
                std::thread::spawn(move || {
                    let _ = tx.send(
                        id.page(&core, page::MAX_HTML)
                            .and_then(|path| page::render(&browser, &path, &shot))
                            .map(|(data, px, cut)| Loaded {
                                data,
                                px,
                                rgba: false,
                                pdf: None,
                                cut,
                            }),
                    );
                });
                held(Pic::Loading(rx), shot.px_w)
            }
            (None, _) => unreachable!("handled above"),
        };
        self.pics.insert(k.clone(), held);
        true
    }
    /// How a PDF is drawn here: a pixel is a screen pixel (a picture) or a quarter of a Braille cell
    /// (blocks); None where there is no renderer.
    /// The same for a PDF of another computer: its owner draws it, so only this terminal's pictures
    /// count (a PNG through kitty), never the renderer here.
    fn pdf_unit_for(&self, remote: bool) -> Option<((u32, u32), pdf::Out)> {
        if remote {
            return self.gfx.pictures().then(|| {
                (
                    (
                        u32::from(self.gfx.cell.0.max(1)),
                        u32::from(self.gfx.cell.1.max(1)),
                    ),
                    pdf::Out::Png,
                )
            });
        }
        match pdf::choose(self.gfx.pictures(), pdf::available()) {
            pdf::Draw::Pictures => Some((
                (
                    u32::from(self.gfx.cell.0.max(1)),
                    u32::from(self.gfx.cell.1.max(1)),
                ),
                pdf::Out::Png,
            )),
            pdf::Draw::Blocks => Some((pdf::BLOCK, pdf::Out::Rgba)),
            pdf::Draw::None => None,
        }
    }
    /// A PDF is drawn again when the person turned the page or zoomed, when its cell has another
    /// width (once the screen has settled) or when its file changed (looked at as a page is).
    fn pdf_changed(&mut self, k: &MediaKey, path: &str, remote: bool) -> bool {
        let settled = self.gfx.settled();
        let unit = self.pdf_unit_for(remote).map(|u| u.0.0);
        let area = self.page_area.get(k).copied();
        let Some(Held {
            pic,
            page: Some(ps),
            ..
        }) = self.pics.get_mut(k)
        else {
            return false;
        };
        if matches!(pic, Pic::Loading(_)) {
            return false;
        }
        let ready = !matches!(pic, Pic::Failed(_));
        let Some(PdfState { view, shown, .. }) = &ps.pdf else {
            return false;
        };
        let mut changed = *shown != (view.page, view.zoom);
        let want = area
            .zip(unit)
            .and_then(|((cols, _), u)| pdf::page_px(cols, u, view.zoom));
        changed |= ready && settled && want.is_some_and(|w| w != ps.width);
        if ps.looked.elapsed() >= page::LOOK {
            ps.looked = Instant::now();
            changed |= page::file_stamp(path) != ps.file;
        }
        changed
    }
    /// Draw a page of a PDF in a child process, for the size of its cell and the person's view.
    fn start_pdf(
        &mut self,
        core: &Core,
        k: &MediaKey,
        d: &Source,
        stamp: (u64, u64, String),
        view: pdf::View,
    ) -> bool {
        let Some(&(cols, _)) = self.page_area.get(k) else {
            return false;
        };
        let state = |width| PageState {
            cut: false,
            cut_said: false,
            width,
            file: if !d.remote() {
                page::file_stamp(d.path())
            } else {
                None
            },
            looked: Instant::now(),
            scroll: PageScroll::Rows(0),
            pdf: Some(PdfState {
                view,
                shown: (view.page, view.zoom),
                text: pdf::TextState::Off,
                reading: false,
            }),
        };
        let remote = d.remote();
        let held = match self.pdf_unit_for(remote) {
            None => Held {
                stamp,
                pic: Pic::Failed(if remote {
                    "a PDF of another computer is drawn only where the terminal draws pictures"
                        .into()
                } else {
                    "this build of pctl has no PDF renderer".into()
                }),
                page: Some(state(0)),
            },
            Some((unit, out)) => match pdf::page_px(cols, unit.0, view.zoom) {
                None => Held {
                    stamp,
                    pic: Pic::Failed("this cell is too wide to draw a PDF page in".into()),
                    page: Some(state(0)),
                },
                Some(width) if remote => {
                    let op = json!({"op": "doc_picture", "doc": d.shown().expect("remote source is registered").id, "page": view.page, "width": width, "row": unit.1});
                    Held {
                        stamp,
                        pic: Pic::Loading(self.remote_picture(d.machine(), op)),
                        page: Some(state(width)),
                    }
                }
                Some(width) => {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (core, id, page) = (core.clone(), d.clone(), view.page);
                    std::thread::spawn(move || {
                        let _ = tx.send(id.page(&core, pdf::MAX_BYTES).and_then(|path| {
                            let r = pdf::render(&path, page, width, unit.1, out)?;
                            Ok(Loaded {
                                data: r.data,
                                px: r.px,
                                rgba: out == pdf::Out::Rgba,
                                pdf: Some((r.page, r.pages)),
                                cut: false,
                            })
                        }));
                    });
                    Held {
                        stamp,
                        pic: Pic::Loading(rx),
                        page: Some(state(width)),
                    }
                }
            },
        };
        self.pics.insert(k.clone(), held);
        true
    }
    /// Keys of a PDF card: pages, zoom, pan, its text and the browser. Whether the key was one.
    pub(super) fn pdf_key(&mut self, core: &Core, cell: u32, k: &KeyEvent) -> bool {
        let Some((key, source)) = self.active_media(cell).filter(|(_, s)| s.kind() == "pdf") else {
            return false;
        };
        let row = source.shown().cloned();
        let unit = self.pdf_unit_for(source.remote()).map_or(1, |u| u.0.0);
        let cols = self.page_area.get(&key).map_or(0, |a| a.0);
        match k.code {
            KeyCode::Enter | KeyCode::Char('o') => {
                if let Some(d) = row {
                    self.mark_read(&Id::new(&d.machine, &d.id));
                    self.open_pdf_outside(core, &d);
                } else {
                    let opened = source
                        .page(core, pdf::MAX_BYTES)
                        .and_then(|p| pdf::desktop_open(&p));
                    self.say(match opened {
                        Ok(tool) => format!("Opened with {tool}"),
                        Err(e) => format!("{e:#}"),
                    });
                }
                return true;
            }
            KeyCode::Char('t') => {
                if source.remote() {
                    self.say("The text of a PDF of another computer is not read here");
                } else if self.panes.get(&cell).is_some_and(|p| p.card.is_some())
                    && pdf::text_available()
                {
                    if let Some(d) = row {
                        self.open_reader_program(core, d);
                    }
                } else {
                    self.toggle_pdf_source(core, &key, &source);
                }
                return true;
            }
            _ => {}
        }
        let Some(Held {
            pic,
            page:
                Some(PageState {
                    pdf: Some(s),
                    width,
                    ..
                }),
            ..
        }) = self.pics.get_mut(&key)
        else {
            return matches!(
                k.code,
                KeyCode::Char('n' | 'p' | '+' | '=' | '-' | '0' | 'h' | 'l')
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
            );
        };
        let page_w = match pic {
            Pic::Ready { px, .. } | Pic::Pixels { px, .. } => px.0,
            _ => *width,
        };
        if s.reading {
            // The text takes the scroll keys (the generic ones); these are for the pages.
            match k.code {
                KeyCode::Home | KeyCode::End => {
                    if let pdf::TextState::Ready(v) = &mut s.text {
                        v.scroll = if k.code == KeyCode::Home { 0 } else { u32::MAX };
                    }
                }
                KeyCode::Char('n' | 'p' | '+' | '=' | '-' | '0' | 'h' | 'l')
                | KeyCode::Left
                | KeyCode::Right => {}
                _ => return false,
            }
            return true;
        }
        let by = (cols / 4).max(1) as i64;
        let pan = |s: &mut PdfState, d: i64| {
            let max = i64::from(pdf::max_pan(page_w, cols, unit));
            s.view.pan = (i64::from(s.view.pan) + d).clamp(0, max) as u32;
        };
        match k.code {
            KeyCode::Char('n') => {
                s.view.turn(1);
            }
            KeyCode::Char('p') => {
                s.view.turn(-1);
            }
            KeyCode::Home => {
                s.view.go(0);
            }
            KeyCode::End => {
                let last = s.view.pages.saturating_sub(1);
                s.view.go(last);
            }
            KeyCode::Char('+' | '=') => {
                s.view.zoom_by(true);
            }
            KeyCode::Char('-') => {
                s.view.zoom_by(false);
            }
            KeyCode::Char('0') => {
                s.view.zoom = 100;
                s.view.pan = 0;
            }
            KeyCode::Left | KeyCode::Char('h') => pan(s, -by),
            KeyCode::Right | KeyCode::Char('l') => pan(s, by),
            _ => return false,
        }
        true
    }
    /// Enter or `o` on a PDF: the browser through the document listener, and where that is not set up
    /// the desktop's own viewer (`open`, `xdg-open`), which is what a person without a browser path
    /// has on a desktop.
    pub(super) fn open_pdf_outside(&mut self, core: &Core, d: &DocRow) {
        let id = Id::new(&d.machine, &d.id);
        let Err(_) = crate::web::docs::open(&id.machine, &id.name) else {
            return self.say("Opened document in browser");
        };
        if !id.machine.is_empty() {
            return self.document_browser(&id);
        }
        let opened = core
            .doc_page(&d.id, pdf::MAX_BYTES)
            .and_then(|path| pdf::desktop_open(&path));
        self.say(match opened {
            Ok(tool) => format!("Opened {} with {tool}", d.title),
            // Short, so the status line does not cut it: what failed and what the person can set up.
            Err(_) => pdf::cannot_open(),
        });
    }
    /// `t` on a PDF without a converter: show the text the renderer reads, in the cell, or go back to
    /// the pages. The text is read in a child process the first time.
    fn toggle_pdf_source(&mut self, core: &Core, key: &MediaKey, source: &Source) {
        let Some(Held {
            page: Some(PageState { pdf: Some(s), .. }),
            ..
        }) = self.pics.get_mut(key)
        else {
            return;
        };
        s.reading = !s.reading;
        if s.reading && matches!(s.text, pdf::TextState::Off | pdf::TextState::Failed(_)) {
            let (tx, rx) = std::sync::mpsc::channel();
            let (core, source) = (core.clone(), source.clone());
            std::thread::spawn(move || {
                let _ = tx.send(
                    source
                        .page(&core, pdf::MAX_BYTES)
                        .and_then(|path| pdf::text(&path)),
                );
            });
            s.text = pdf::TextState::Loading(rx);
        }
    }
    /// A PDF card: its page in the picture or in blocks above a line that says where the person is,
    /// or what to say instead.
    pub(super) fn render_pdf(
        &mut self,
        f: &mut ratatui::Frame,
        cell: u32,
        d: &DocRow,
        r: Rect,
    ) -> Result<(), Option<String>> {
        self.render_pdf_source(
            f,
            cell,
            &MediaKey::Shown(Id::new(&d.machine, &d.id)),
            &Source::Shown(d.clone()),
            r,
        )
    }
    fn render_pdf_source(
        &mut self,
        f: &mut ratatui::Frame,
        cell: u32,
        k: &MediaKey,
        d: &Source,
        r: Rect,
    ) -> Result<(), Option<String>> {
        let remote = d.remote();
        let Some((unit, out)) = self.pdf_unit_for(remote) else {
            return Err(Some(if remote {
                "a PDF of another computer is drawn only where the terminal draws pictures".into()
            } else {
                "this build of pctl has no PDF renderer".into()
            }));
        };
        self.seen_pics.insert(k.clone());
        if d.size() > pdf::MAX_BYTES {
            return Err(Some(format!(
                "too big to draw here ({} MiB)",
                d.size() >> 20
            )));
        }
        let body = Rect {
            height: r.height.saturating_sub(1),
            ..r
        };
        self.page_area.insert(k.clone(), (body.width, body.height));
        if !roomy(body) {
            return Err(None);
        }
        let epoch = self.gfx.epoch;
        let Some(Held {
            pic,
            page: Some(ps),
            ..
        }) = self.pics.get_mut(k)
        else {
            return Err(None);
        };
        let Some(PdfState {
            view,
            text,
            reading,
            ..
        }) = &mut ps.pdf
        else {
            return Err(None);
        };
        if *reading {
            if let pdf::TextState::Loading(rx) = text {
                match rx.try_recv() {
                    Ok(Ok(e)) => *text = pdf::TextState::Ready(pdf::TextView::new(e)),
                    Ok(Err(e)) => *text = pdf::TextState::Failed(format!("{e:#}")),
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(_) => *text = pdf::TextState::Failed("could not be read".into()),
                }
            }
            let width = body.width.saturating_sub(2).max(1);
            let rows = usize::from(body.height);
            let lines: Vec<String> = match text {
                pdf::TextState::Ready(v) => {
                    let total = v.lines(width).len();
                    v.scroll = v.scroll.min(total.saturating_sub(rows) as u32);
                    let from = v.scroll as usize;
                    v.lines(width)[from..total.min(from + rows)].to_vec()
                }
                pdf::TextState::Failed(why) => vec![
                    why.clone(),
                    String::new(),
                    "t goes back to the pages".into(),
                ],
                _ => vec!["Reading the text of the PDF…".into()],
            };
            let line = " Text of the PDF · Up Down PageUp PageDown scroll · t pages · Enter open";
            let p = self.pal;
            f.render_widget(ratatui::widgets::Block::default().style(p.base()), r);
            f.render_widget(
                ratatui::widgets::Paragraph::new(lines.join("\n")).style(p.base()),
                Rect {
                    x: body.x + 1,
                    width,
                    ..body
                },
            );
            let foot = Rect {
                y: r.bottom().saturating_sub(1),
                height: 1,
                ..r
            };
            let shorter = if usize::from(body.width) < line.chars().count() {
                " Text · t pages"
            } else {
                line
            };
            f.render_widget(
                ratatui::widgets::Paragraph::new(shorter).style(
                    Style::default()
                        .fg(p.muted)
                        .bg(p.base().bg.unwrap_or(Color::Reset)),
                ),
                foot,
            );
            return Ok(());
        }
        // Rendered for another size (the cell changed): the card until it is drawn again.
        if let Pic::Failed(why) = pic {
            return Err(Some(why.clone()));
        }
        if pdf::page_px(body.width, unit.0, view.zoom) != Some(ps.width) {
            return Err(None);
        }
        let page_w = match pic {
            Pic::Ready { px, .. } | Pic::Pixels { px, .. } => px.0,
            _ => return Err(None),
        };
        let (scroll, shown, y, h) = page::view(
            match pic {
                Pic::Ready { px, .. } | Pic::Pixels { px, .. } => px.1,
                _ => 0,
            },
            unit.1,
            body.height,
            view.scroll,
        );
        view.scroll = scroll;
        view.pan = view.pan.min(pdf::max_pan(page_w, body.width, unit.0));
        let x = view.pan * unit.0;
        let visible_w = (u32::from(body.width) * unit.0).min(page_w - x);
        let at = Rect {
            width: (visible_w / unit.0) as u16,
            height: shown,
            ..body
        };
        let (n, of, zoom) = (view.page + 1, view.pages, view.zoom);
        let pan = if zoom > 100 { "←→ pan · " } else { "" };
        let text = " · t text";
        // The longest line that fits the cell.
        let line = [
            format!(" Page {n} of {of} · {zoom}% · n p page · + - zoom · {pan}Enter open{text}"),
            format!(" {n}/{of} · {zoom}% · n p + - · {pan}Enter open{text}"),
            format!(
                " {n}/{of} · {zoom}% · n p + -{}",
                if zoom > 100 { " ←→" } else { "" }
            ),
            format!(" {n}/{of}"),
        ]
        .into_iter()
        .find(|l| l.chars().count() <= usize::from(body.width))
        .unwrap_or_default();
        match (pic, out) {
            (Pic::Ready { img, epoch: e, .. }, pdf::Out::Png) if *e == epoch => {
                self.want_pics.push((
                    cell,
                    *img,
                    at,
                    Some(Crop {
                        x,
                        y,
                        w: visible_w,
                        h,
                    }),
                ));
                f.render_widget(ratatui::widgets::Clear, at);
            }
            (Pic::Pixels { px, rgba }, pdf::Out::Rgba) => {
                let rgba = rgba.clone();
                let px = *px;
                let cells = pdf::blocks(&rgba, px.0, px.1, x, y, at.width, at.height);
                let buf = f.buffer_mut();
                for (cy, row) in cells.iter().enumerate() {
                    for (cx, b) in row.iter().enumerate() {
                        let rgb = |c: (u8, u8, u8)| Color::Rgb(c.0, c.1, c.2);
                        buf[(at.x + cx as u16, at.y + cy as u16)]
                            .set_char(b.ch)
                            .set_style(Style::default().fg(rgb(b.fg)).bg(rgb(b.bg)));
                    }
                }
            }
            _ => return Err(None),
        }
        let foot = Rect {
            y: r.bottom().saturating_sub(1),
            height: 1,
            ..r
        };
        let p = self.pal;
        f.render_widget(
            ratatui::widgets::Paragraph::new(line).style(
                Style::default()
                    .fg(p.muted)
                    .bg(p.base().bg.unwrap_or(Color::Reset)),
            ),
            foot,
        );
        Ok(())
    }
    /// Move the page of a card cell. Whether the cell shows a page that was drawn.
    pub(super) fn scroll_page(&mut self, cell: u32, how: Scroll) -> bool {
        let Some((id, source)) = self.active_media(cell) else {
            return false;
        };
        let Some(&(cols, rows)) = self.page_area.get(&id) else {
            return false;
        };
        let shot = page::shot(cols, rows, self.gfx.cell);
        let unit_row = self.pdf_unit_for(source.remote()).map_or(1, |u| u.0.1);
        let row = u32::from(self.gfx.cell.1.max(1));
        // The text of a PDF, when the cell shows it: its lines scroll, the pages do not.
        if let Some(Held {
            page:
                Some(PageState {
                    pdf:
                        Some(PdfState {
                            reading: true,
                            text: pdf::TextState::Ready(v),
                            ..
                        }),
                    ..
                }),
            ..
        }) = self.pics.get_mut(&id)
        {
            let cols = self
                .page_area
                .get(&id)
                .map_or(1, |a| a.0.saturating_sub(2).max(1));
            let total = v.lines(cols).len() as i64;
            let max = (total - i64::from(rows)).max(0);
            let page = i64::from(rows.saturating_sub(1).max(1));
            let to = match how {
                Scroll::Rows(n) => i64::from(v.scroll) + n,
                Scroll::Pages(n) => i64::from(v.scroll) + n * page,
                Scroll::Top => 0,
                Scroll::Bottom => max,
            };
            v.scroll = to.clamp(0, max) as u32;
            return true;
        }
        let Some(Held {
            pic: Pic::Ready { px, .. } | Pic::Pixels { px, .. },
            page: Some(ps),
            ..
        }) = self.pics.get_mut(&id)
        else {
            return false;
        };
        if let Some(PdfState { view, .. }) = &mut ps.pdf {
            let max = page::max_scroll(px.1, unit_row, rows);
            let page_rows = i64::from(rows.saturating_sub(1).max(1));
            match how {
                Scroll::Rows(n) => view.scroll_by(n, max),
                Scroll::Pages(n) => view.scroll_by(n * page_rows, max),
                Scroll::Top => view.go(0),
                Scroll::Bottom => view.go(view.pages.saturating_sub(1)),
            };
            return true;
        }
        // The picture's own rows, as it is drawn: fewer pixels each for a page drawn at a lower density.
        let row = page::row_of(row, ps.width, px.0);
        let max = i64::from(page::max_scroll(px.1, row, rows));
        let Some(shot) = shot else {
            return false;
        };
        let row_css = f64::from(shot.row) / f64::from(shot.scale);
        let max = f64::from(max as u32) * row_css;
        let now = ps.scroll.css(&shot);
        let to = match how {
            Scroll::Rows(n) => now + n as f64 * row_css,
            Scroll::Pages(n) => now + n as f64 * f64::from(rows.saturating_sub(1).max(1)) * row_css,
            Scroll::Top => 0.0,
            Scroll::Bottom => max,
        };
        ps.scroll = PageScroll::Css(to.clamp(0.0, max));
        true
    }
    /// A terminal's graphics answer comes on the input as keys: `Esc _ G i=<id>;<message> Esc \\`
    /// reads as Alt+_, the text, Alt+\\. Those are taken here, never typed anywhere; an error
    /// sends that picture back to its card. Whether the event was part of an answer.
    pub(super) fn gfx_reply(&mut self, ev: &Event) -> bool {
        let Event::Key(k) = ev else {
            self.gfx.apc = None;
            return false;
        };
        if k.kind == KeyEventKind::Release {
            return self.gfx.apc.is_some();
        }
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let Some(text) = &mut self.gfx.apc else {
            let start = DRAWN.load(Ordering::Relaxed) && alt && k.code == KeyCode::Char('_');
            if start {
                self.gfx.apc = Some(String::new());
            }
            return start;
        };
        match k.code {
            KeyCode::Char('\\') if alt => {
                let text = self.gfx.apc.take().unwrap_or_default();
                self.picture_refused(&text);
            }
            KeyCode::Char(c) if !alt && text.len() < 256 => text.push(c),
            _ => {
                self.gfx.apc = None;
                return false;
            }
        }
        true
    }
    /// `G i=<id>;<message>`: the picture that was refused goes back to its card.
    fn picture_refused(&mut self, text: &str) {
        let Some((keys, msg)) = text.strip_prefix('G').and_then(|t| t.split_once(';')) else {
            return;
        };
        let id = keys.split(',').find_map(|kv| kv.strip_prefix("i="));
        let Some(id) = id
            .and_then(|i| i.parse::<u32>().ok())
            .filter(|_| msg != "OK")
        else {
            return;
        };
        let why: String = msg.chars().take(120).collect();
        self.picture_failed(id, format!("the terminal refused it ({why})"));
    }
    fn picture_failed(&mut self, id: u32, why: String) {
        let held = self
            .pics
            .values_mut()
            .find(|h| matches!(h.pic, Pic::Ready { img, .. } if img == id));
        if let Some(h) = held {
            h.pic = Pic::Failed(why);
            self.gfx.free(id);
        }
    }
    /// After a draw: the placements on screen become the ones this frame asked for, and the pictures
    /// of cards no longer on screen are freed. Whether pictures were turned off (a write failed),
    /// which sends every cell back to its card.
    pub(super) fn sync_pictures(&mut self) -> bool {
        let on = self.gfx.pictures();
        let mut want = std::mem::take(&mut self.want_pics);
        if self.gfx.native_active() && self.modal.is_some() {
            want.clear();
        }
        self.gfx.sync(&want);
        self.diagrams.sweep(&mut self.gfx);
        let seen = std::mem::take(&mut self.seen_pics);
        self.page_area.retain(|k, _| seen.contains(k));
        let gone: Vec<MediaKey> = self
            .pics
            .keys()
            .filter(|k| !seen.contains(*k))
            .cloned()
            .collect();
        for k in gone {
            if let Some(held) = self.drop_picture(&k)
                && let MediaKey::Preview { cell, generation } = k
                && let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut())
                && let super::doccell::Body::Media {
                    generation: current,
                    view,
                    ..
                } = &mut dc.body
                && *current == generation
            {
                *view = Some(SavedView::of(&held));
                self.retire_media_input(cell);
            }
        }
        if on && !self.gfx.pictures() {
            self.pics.clear();
            self.diagrams.clear();
        }
        on && !self.gfx.pictures()
    }
    /// A card's picture: the rectangle it takes inside `r` when it is ready to be drawn, else
    /// what to say about it. Notes the card as on screen. A page fills the width of `r` and shows
    /// the rows its scroll says.
    pub(super) fn picture_in(
        &mut self,
        cell: u32,
        d: &DocRow,
        r: Rect,
    ) -> Result<Rect, Option<String>> {
        self.picture_for_source(
            cell,
            &MediaKey::Shown(Id::new(&d.machine, &d.id)),
            &Source::Shown(d.clone()),
            r,
        )
    }
    fn picture_for_source(
        &mut self,
        cell: u32,
        key: &MediaKey,
        d: &Source,
        r: Rect,
    ) -> Result<Rect, Option<String>> {
        let page = d.kind() == "page";
        if d.kind() != "image" && !page {
            return Err(None);
        }
        if d.remote() && !self.draws_for_us(d.machine()) {
            return Err(page.then(|| "a page of another computer is not drawn here".into()));
        }
        if d.size() > if page { page::MAX_HTML } else { MAX_BYTES } {
            return Err(Some(format!(
                "too big to draw here ({} MiB)",
                d.size() / (1 << 20)
            )));
        }
        self.picture_at(cell, key.clone(), page, r)
    }
    fn picture_at(
        &mut self,
        cell: u32,
        k: MediaKey,
        page: bool,
        r: Rect,
    ) -> Result<Rect, Option<String>> {
        self.seen_pics.insert(k.clone());
        if !self.gfx.pictures() {
            return Err(Some(self.gfx.failure()));
        }
        if page {
            self.page_area.insert(k.clone(), (r.width, r.height));
            // The page the person works in shows its own latest picture.
            if let Some(l) = &self.live
                && (l.cell, &l.key) == (cell, &k)
                && let Some(s) = &l.img
                && s.epoch == self.gfx.epoch()
                && roomy(r)
            {
                let (img, rows) = (s.img, s.px.1 / u32::from(self.gfx.cell.1.max(1)));
                let at = Rect {
                    height: r.height.min(rows as u16),
                    ..r
                };
                self.want_pics.push((cell, img, at, None));
                self.page_at.insert(cell, r);
                return Ok(at);
            }
        }
        let mut cut = false;
        let drawn = match self.pics.get_mut(&k) {
            Some(Held {
                pic: Pic::Ready { img, px, epoch, .. },
                page: None,
                ..
            }) if roomy(r) && *epoch == self.gfx.epoch => {
                let at = fit(*px, self.gfx.cell, r);
                self.want_pics.push((cell, *img, at, None));
                Ok(at)
            }
            Some(Held {
                pic: Pic::Ready { img, px, epoch, .. },
                page: Some(ps),
                ..
            }) if roomy(r) && *epoch == self.gfx.epoch => {
                // Rendered for another width (the cell changed): the card until it is rendered again.
                let shot = page::shot(r.width, r.height, self.gfx.cell)
                    .filter(|s| s.px_w == ps.width)
                    .ok_or(None)?;
                let row = page::picture_row(&shot, px.0);
                let requested = ps.scroll.rows(&shot);
                let (scroll, mut shown, mut y, mut h) = page::view(px.1, row, r.height, requested);
                if scroll != requested {
                    ps.scroll = PageScroll::Rows(scroll);
                } else if let PageScroll::Css(top) = ps.scroll {
                    y = (top * f64::from(px.0) / f64::from(shot.css_w)).max(0.0) as u32;
                    y = y.min(px.1.saturating_sub(1));
                    h = (u32::from(r.height) * row).min(px.1 - y);
                    shown = (h.div_ceil(row) as u16).min(r.height);
                }
                cut = ps.cut && !std::mem::replace(&mut ps.cut_said, true);
                let at = Rect { height: shown, ..r };
                let crop = Crop {
                    x: 0,
                    y,
                    w: px.0,
                    h,
                };
                self.want_pics.push((cell, *img, at, Some(crop)));
                self.page_at.insert(cell, r);
                Ok(at)
            }
            Some(Held {
                pic: Pic::Failed(why),
                ..
            }) => Err(Some(why.clone())),
            _ => Err(None),
        };
        if cut {
            let key = self.keys.label(super::keys::Action::OpenDocumentBrowser);
            // The key can be turned off; the cell's menu always has the item.
            let key = if key.is_empty() {
                "the cell menu's Open in browser".to_string()
            } else {
                key
            };
            let browser = crate::web::docs::browser_name();
            self.say(format!(
                "Page cut to its top · {key} opens it all in {browser}"
            ));
        }
        drawn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_upload_without_graphics_sends_no_image_protocol() {
        let mut g = Graphics::new();
        g.capture = Some(vec![]);
        assert!(g.upload(&png(10, 10)).is_none());
        assert!(g.capture.unwrap().is_empty());
    }

    fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
        let mut c = (data.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(data);
        c.extend_from_slice(&crc32(&c[4..]).to_be_bytes());
        c
    }
    /// A whole PNG as far as pctl looks: the pixels are not valid, the terminal decodes those.
    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut ihdr = [w.to_be_bytes(), h.to_be_bytes()].concat();
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        [
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..],
            &chunk(b"IHDR", &ihdr),
            &chunk(b"IDAT", b"pixels"),
            &chunk(b"IEND", b""),
        ]
        .concat()
    }

    #[test]
    fn the_answer_is_graphics_only_when_the_terminal_said_ok_before_its_attributes() {
        let ok = b"\x1b_Gi=31;OK\x1b\\\x1b[?62;4c";
        assert_eq!(read_reply(ok), Reply::Graphics);
        // The answer in two reads.
        assert_eq!(read_reply(&ok[..8]), Reply::Waiting);
        assert_eq!(
            read_reply(b"\x1b_Gi=31;ENOTSUPP:no\x1b\\\x1b[?1;2c"),
            Reply::No
        );
        assert_eq!(read_reply(b"\x1b[?62;4c"), Reply::No);
        assert_eq!(read_reply(b"\x1b[?62;4"), Reply::Waiting);
        assert_eq!(read_reply(b""), Reply::Waiting);
        assert_eq!(read_reply(b"\x00garbage\xff"), Reply::Waiting);
    }
    #[test]
    fn the_config_value_is_one_of_three() {
        assert_eq!(Mode::parse("auto"), Some(Mode::Auto));
        assert_eq!(Mode::parse("on"), Some(Mode::On));
        assert_eq!(Mode::parse("off"), Some(Mode::Off));
        assert_eq!(Mode::parse("yes"), None);
        assert_eq!(detect(Mode::Off), Caps::default());
        assert!(detect(Mode::On).graphics_kitty);
    }
    #[test]
    fn a_png_is_sized_from_its_header_and_the_limits_hold() {
        assert_eq!(png_size(&png(640, 480)), Some((640, 480)));
        assert_eq!(png_size(&png(0, 480)), None);
        assert_eq!(png_size(&png(9000, 10)), None);
        assert_eq!(png_size(&png(8000, 8000)), None);
        assert_eq!(png_size(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(png_size(b"GIF89a....................."), None);
    }
    #[test]
    fn a_png_that_is_not_whole_is_not_drawn() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let good = png(64, 32);
        // Cut anywhere, the file is refused; so is a header alone.
        for n in 0..good.len() {
            assert_eq!(png_size(&good[..n]), None, "cut at {n}");
        }
        // One flipped byte in the header, the data or the end breaks a CRC.
        for at in [17, 33, good.len() - 6] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            assert_eq!(png_size(&bad), None, "byte {at}");
        }
        let (head, rest) = good.split_at(33);
        let no_data = [head, &rest[rest.len() - 12..]].concat();
        assert_eq!(png_size(&no_data), None, "no IDAT");
        assert_eq!(
            png_size(&[&good[..], b"x"].concat()),
            None,
            "bytes after IEND"
        );
        let huge = [&good[..33], &chunk(b"IDAT", &[0; 8])[..4], &[0xff; 8]].concat();
        assert_eq!(png_size(&huge), None, "a chunk longer than the file");
    }
    #[test]
    fn a_picture_fits_its_cell_keeping_its_ratio_and_never_leaves_it() {
        let cell = Rect::new(10, 5, 40, 20);
        // 8x16 px cells: the cell is 320x320 px.
        let wide = fit((1600, 800), (8, 16), cell);
        assert_eq!((wide.width, wide.height), (40, 10));
        assert_eq!((wide.x, wide.y), (10, 10));
        let tall = fit((400, 1600), (8, 16), cell);
        assert_eq!((tall.width, tall.height), (10, 20));
        // Not enlarged past its own size: 80x32 px is 10x2 cells.
        let small = fit((80, 32), (8, 16), cell);
        assert_eq!((small.width, small.height), (10, 2));
        let tiny = fit((1, 1), (8, 16), cell);
        assert_eq!((tiny.width, tiny.height), (1, 1));
        for px in [(1600, 800), (400, 1600), (3, 9000)] {
            let f = fit(px, (0, 0), cell);
            assert!(f.x >= cell.x && f.y >= cell.y);
            assert!(f.right() <= cell.right() && f.bottom() <= cell.bottom());
        }
    }
    #[test]
    fn placements_are_sent_once_and_taken_back_when_the_cell_goes() {
        let mut g = Graphics::new();
        g.caps.graphics_kitty = true;
        g.capture = Some(vec![]);
        let img = g.upload(&png(10, 10)).unwrap();
        let r = Rect::new(2, 3, 12, 6);
        assert!(g.sync(&[(7, img, r, None)]));
        let sent = |g: &Graphics| String::from_utf8_lossy(g.capture.as_ref().unwrap()).into_owned();
        assert!(
            sent(&g).contains(&format!("a=p,i={img},p=8,c=12,r=6,C=1")),
            "{}",
            sent(&g)
        );
        assert!(sent(&g).contains("\x1b[4;3H"));
        // The same again sends nothing.
        let before = sent(&g).len();
        assert!(!g.sync(&[(7, img, r, None)]));
        assert_eq!(sent(&g).len(), before);
        // A new size places again; the cell closing deletes.
        assert!(g.sync(&[(7, img, Rect::new(2, 3, 6, 3), None)]));
        assert!(g.sync(&[]));
        assert!(sent(&g).ends_with(&format!("a=d,d=i,i={img},p=8,q=2\x1b\\")));
        g.free(img);
        assert!(sent(&g).ends_with(&format!("a=d,d=I,i={img},q=2\x1b\\")));
    }
    #[test]
    fn a_big_file_goes_in_chunks_that_end_with_m0() {
        let mut g = Graphics::new();
        g.caps.graphics_kitty = true;
        g.capture = Some(vec![]);
        g.upload(&vec![7u8; 10_000]).unwrap();
        let s = String::from_utf8(g.capture.unwrap()).unwrap();
        assert_eq!(s.matches("\x1b_G").count(), 4);
        assert!(s.starts_with("\x1b_Ga=t,f=100,i=1,q=1,m=1;"));
        assert_eq!(
            s.matches(",m=0;").count() + s.matches("\x1b_Gm=0;").count(),
            1
        );
    }
    /// A pty whose far end answers the query with `answer` (after `delay`), or never.
    fn asked(answer: Option<&'static [u8]>, wait: Duration) -> (Reply, Duration) {
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills two descriptors; each is owned by one File below.
        let (m, sl) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                0
            );
            let mut t: libc::termios = std::mem::zeroed();
            libc::tcgetattr(slave, &mut t);
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(slave, libc::TCSANOW, &t);
            (
                std::fs::File::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
            )
        };
        let far = std::thread::spawn(move || {
            let mut m = m;
            let mut q = [0u8; 256];
            let n = m.read(&mut q).unwrap();
            assert!(q[..n].starts_with(b"\x1b_Gi=31"), "the query goes first");
            if let Some(a) = answer {
                m.write_all(a).unwrap();
            }
            std::thread::sleep(Duration::from_millis(300));
        });
        let mut sl = sl;
        let t = Instant::now();
        let r = ask(&mut sl, wait);
        far.join().unwrap();
        (r, t.elapsed())
    }
    #[test]
    fn the_tty_is_asked_and_a_silent_or_plain_terminal_costs_little() {
        let long = Duration::from_millis(2000);
        assert_eq!(
            asked(Some(b"\x1b_Gi=31;OK\x1b\\\x1b[?62c"), long).0,
            Reply::Graphics
        );
        // A terminal that only says what it is ends the wait at once.
        let (r, took) = asked(Some(b"\x1b[?1;2c"), long);
        assert_eq!(r, Reply::No);
        assert!(took < Duration::from_millis(1000), "{took:?}");
        // One that says nothing costs the wait and no more.
        let (r, took) = asked(None, Duration::from_millis(150));
        assert_eq!(r, Reply::No);
        assert!(
            took >= Duration::from_millis(140) && took < Duration::from_millis(1000),
            "{took:?}"
        );
    }
}
