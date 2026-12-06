//! A page cell the person works in. A click on a page drawn in a cell opens it in a browser of its
//! own (`page::live`) that stays while the cell has the focus: clicks, the wheel and typing go to
//! the page, and each change comes back as a picture of the cell. Esc gives the keys back to the
//! app; leaving the cell, or a minute without input, closes the browser, and the cell shows its
//! picture again. The page answers nothing to the app but pictures and the links the person follows.
//!
//! A page of another computer is worked in the same way where its owner can (`page_live`): the
//! owner keeps the browser, each ask carries the input since the last and comes back with the
//! newest picture, and while the page keeps changing the next ask goes as soon as one is answered.
use super::{
    App,
    gfx::{MediaKey, Scroll},
    media::Source,
    page, picture, term,
};
use crate::Core;
use anyhow::{Context, Result, bail, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

/// A live page with no input this long is closed.
const IDLE: Duration = Duration::from_secs(60);

/// The picture of a live page in the terminal: its image number and size, the PNG (sent again after
/// a screen clear), and the screen epoch it was sent in.
pub struct Shown {
    pub img: u32,
    pub px: (u32, u32),
    png: Vec<u8>,
    pub epoch: u32,
}

/// Where a live page's browser runs.
enum Link {
    /// This computer, on a thread.
    Local {
        to: mpsc::Sender<page::Input>,
        from: mpsc::Receiver<page::Output>,
    },
    /// The computer that owns the page: input goes at once, in an ask of its own, and an ask with
    /// none goes on while the page changed in the last `page::QUIET`, so a later change comes too.
    /// The first ask opens the page there, and input waits in `queued` until it is answered.
    Remote {
        top: f64,
        queued: Vec<page::Input>,
        asking: Vec<mpsc::Receiver<Result<Value>>>,
        /// The opening ask was sent, and answered; this page's own number, which every ask and the
        /// close name from the first, so a late one cannot touch a page opened after it.
        opened: bool,
        open: bool,
        live: u64,
        changed: Instant,
    },
}

pub struct Live {
    pub(super) key: MediaKey,
    source: Source,
    pub cell: u32,
    link: Link,
    pub img: Option<Shown>,
    /// Keys go to the page, until Esc.
    pub typing: bool,
    touched: Instant,
    shot: page::Shot,
}

/// `[page] live = true` in the config file: a click on a drawn page works in the page.
pub(super) fn by_click() -> bool {
    crate::app::keys::config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|text| {
            crate::app::keys::section(&text, "page")
                .into_iter()
                .any(|(k, v)| k == "live" && v == "true")
        })
}

impl App {
    #[cfg(test)]
    pub(super) fn live_png(&self, cell: u32) -> Option<&[u8]> {
        self.live
            .as_ref()
            .filter(|l| l.cell == cell)?
            .img
            .as_ref()
            .map(|s| s.png.as_slice())
    }
    /// The live page of `cell`, if it has one.
    fn live_of(&mut self, cell: u32) -> Option<&mut Live> {
        self.live.as_mut().filter(|l| l.cell == cell)
    }
    /// Whether keys in `cell` go to its page.
    pub(super) fn live_typing(&self, cell: u32) -> bool {
        self.live
            .as_ref()
            .is_some_and(|l| l.cell == cell && l.typing)
    }
    /// Screen (column, row) as a point of the page shown in `cell`, in its layout pixels from the
    /// top left of what shows: the middle of that terminal cell.
    fn page_point(&self, cell: u32, column: u16, row: u16) -> Option<(f64, f64, page::Shot)> {
        point(*self.page_at.get(&cell)?, self.gfx.cell, column, row)
    }
    /// A left press in `cell`: on a page drawn there, the click goes to the page (opened live
    /// first) and its keys with it. Whether the press was the page's.
    pub(super) fn page_click(&mut self, core: &Core, cell: u32, column: u16, row: u16) -> bool {
        // A click only focuses the cell unless the person chose to work in pages here.
        if self.live_of(cell).is_none() && !self.page_live {
            return false;
        }
        let Some((x, y, shot)) = self.page_point(cell, column, row) else {
            return false;
        };
        if self.live_of(cell).is_none() && !self.go_live(core, cell, shot) {
            return false;
        }
        self.live_input(cell, page::Input::Click { x, y });
        if let Some(l) = self.live_of(cell) {
            l.typing = true;
        }
        true
    }
    /// The wheel over a live page scrolls the page itself. Whether it was one.
    pub(super) fn live_wheel(&mut self, cell: u32, column: u16, row: u16, rows: i64) -> bool {
        if self.live_of(cell).is_none() {
            return false;
        }
        let Some((x, y, shot)) = self.page_point(cell, column, row) else {
            return false;
        };
        let dy = rows as f64 * f64::from(shot.row) / f64::from(shot.scale);
        self.live_input(cell, page::Input::Wheel { x, y, dy })
    }
    /// The card's scroll keys move a live page as the wheel does. Whether it was one.
    pub(super) fn live_scroll(&mut self, cell: u32, how: Scroll) -> bool {
        let Some(l) = self.live_of(cell) else {
            return false;
        };
        let (row, view) = (
            f64::from(l.shot.row) / f64::from(l.shot.scale),
            f64::from(l.shot.css_h),
        );
        let dy = match how {
            Scroll::Rows(n) => n as f64 * row,
            Scroll::Pages(n) => n as f64 * (view - row).max(row),
            Scroll::Top => -1e7,
            Scroll::Bottom => 1e7,
        };
        let (x, y) = (f64::from(l.shot.css_w) / 2.0, view / 2.0);
        self.live_input(cell, page::Input::Wheel { x, y, dy })
    }
    /// A key while the page has them: Esc gives them back; letters are typed, named keys pressed,
    /// and other combinations dropped (they mean nothing to a page here).
    pub(super) fn live_key(&mut self, cell: u32, k: &KeyEvent) {
        if k.code == KeyCode::Esc {
            if let Some(l) = self.live_of(cell) {
                l.typing = false;
            }
            return;
        }
        if let Some(input) = key_input(k) {
            self.live_input(cell, input);
        }
    }
    fn live_input(&mut self, cell: u32, input: page::Input) -> bool {
        let Some(l) = self.live_of(cell) else {
            return false;
        };
        l.touched = Instant::now();
        match &mut l.link {
            Link::Local { to, .. } => drop(to.send(input)),
            Link::Remote { queued, .. } => queued.push(input),
        }
        true
    }
    /// The cell menu's Use the page here: the page opens live and takes the keys until Esc.
    pub(super) fn use_page_here(&mut self, core: &Core, cell: u32) {
        if !self.media_body_visible(cell) {
            return self.say("The page is not drawn in this cell");
        }
        // Already open (left with Esc): give it the keys again and keep what was done in it.
        if let Some(l) = self.live_of(cell) {
            l.typing = true;
            return;
        }
        let Some(shot) = self
            .page_at
            .get(&cell)
            .and_then(|r| page::shot(r.width, r.height, self.gfx.cell))
        else {
            return self.say("The page is not drawn in this cell");
        };
        if self.go_live(core, cell, shot)
            && let Some(l) = self.live_of(cell)
        {
            l.typing = true;
        }
    }
    /// Open the page of `cell` in a browser that stays, where the picture of it is scrolled to.
    fn go_live(&mut self, core: &Core, cell: u32, shot: page::Shot) -> bool {
        let Some((key, source)) = self.active_media(cell) else {
            return false;
        };
        if source.kind() != "page" || !self.gfx.pictures() || !self.can_live(source.machine()) {
            return false;
        }
        let scroll = self
            .pics
            .get(&key)
            .and_then(|h| h.page.as_ref())
            .map_or_else(super::gfx::PageScroll::default, |p| p.scroll);
        let top = scroll.css(&shot);
        self.close_live();
        if source.remote() {
            let link = Link::Remote {
                top,
                queued: vec![],
                asking: vec![],
                opened: false,
                open: false,
                live: number(),
                changed: Instant::now(),
            };
            self.live = Some(Live::new(key, source, cell, link, shot));
            return true;
        }
        let Some(browser) = page::browser() else {
            return false;
        };
        let (to, inputs) = mpsc::channel();
        let (out, from) = mpsc::channel();
        let (core, id, wake) = (core.clone(), source.clone(), self.machine_waker.clone());
        std::thread::spawn(move || {
            // Every picture wakes the app's loop, so the cell is drawn at once.
            let send = |o| {
                let ok = out.send(o).is_ok();
                if let Some(w) = &wake {
                    w(false);
                }
                ok
            };
            let ran = id
                .page(&core, page::MAX_HTML)
                .and_then(|path| page::live(&browser, &path, &shot, top, &inputs, send));
            if let Err(e) = ran {
                send(page::Output::Failed(format!("{e:#}")));
            }
        });
        self.live = Some(Live::new(key, source, cell, Link::Local { to, from }, shot));
        true
    }
    /// Whether a page of `machine` can be worked in here: one of this computer, where there is a
    /// browser, or of an owner that keeps live pages for its viewers.
    pub(super) fn can_live(&self, machine: &str) -> bool {
        if machine.is_empty() {
            page::browser().is_some()
        } else {
            self.mach(machine).is_some_and(|m| m.can("page_live"))
        }
    }
    /// The browser of the live page ends, and its picture goes from the terminal.
    pub(super) fn close_live(&mut self) {
        let Some(l) = self.live.take() else { return };
        if let Some(shown) = l.img {
            self.gfx.free(shown.img);
        }
        if let Link::Remote {
            opened: true, live, ..
        } = l.link
            && let Some(d) = l.source.shown()
        {
            let op = json!({"op":"page_live","doc":d.id,"close":true,"live":live});
            let _ = self.request(&d.machine, op, None);
        }
    }
    /// Take what the live page sent: pictures go to the terminal, links to the person's browser.
    /// The page closes when its cell lost the focus, shows something else or another size, after
    /// a minute without input, or when pictures are off. Whether the cell changed.
    pub(super) fn drive_live(&mut self) -> bool {
        let Some(l) = &self.live else {
            return false;
        };
        let size = self
            .page_at
            .get(&l.cell)
            .and_then(|r| page::shot(r.width, r.height, self.gfx.cell));
        let gone = !self.gfx.pictures()
            || self.focused() != l.cell
            || l.touched.elapsed() >= IDLE
            || self
                .active_media(l.cell)
                .is_none_or(|(key, _)| key != l.key)
            || size.is_some_and(|s| s != l.shot);
        if gone {
            self.close_live();
            return true;
        }
        let mut dirty = false;
        let mut got = self.remote_ask();
        loop {
            let Some(l) = self.live.as_mut() else {
                return true;
            };
            if let Link::Local { from, .. } = &l.link {
                match from.try_recv() {
                    Ok(o) => got.push(o),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.close_live();
                        return true;
                    }
                }
            }
            if got.is_empty() {
                break;
            }
            match got.remove(0) {
                page::Output::Position(top) => {
                    if let Some(h) = self.pics.get_mut(&l.key)
                        && let Some(p) = h.page.as_mut()
                    {
                        p.scroll = super::gfx::PageScroll::Css(top);
                    }
                }
                page::Output::Frame(png, px) => {
                    let Some(img) = self.gfx.upload(&png) else {
                        self.close_live();
                        return true;
                    };
                    let epoch = self.gfx.epoch();
                    if let Some(old) = l.img.replace(Shown {
                        img,
                        px,
                        png,
                        epoch,
                    }) {
                        self.gfx.free(old.img);
                    }
                    dirty = true;
                }
                page::Output::Open(url) => match crate::web::docs::open_url(&url) {
                    Ok(()) => self.say(format!("Opened in the browser: {url}")),
                    Err(e) => self.say(format!("Could not open {url}: {e:#}")),
                },
                page::Output::Failed(why) => {
                    self.say(format!("The page stopped taking clicks: {why}"));
                    self.close_live();
                    return true;
                }
            }
        }
        // A clear since the upload: the terminal may have dropped it, so it is sent again.
        let epoch = self.gfx.epoch();
        if self.gfx.settled()
            && let Some(l) = self.live.as_mut()
            && let Some(s) = l.img.as_mut()
            && s.epoch != epoch
        {
            match self.gfx.upload(&s.png) {
                Some(new) => (s.img, s.epoch, dirty) = (new, epoch, true),
                None => self.close_live(),
            }
        }
        dirty
    }
    /// A remote live page: its answer taken (what the page sent), and the next ask sent when there
    /// is input for it or the page is still changing.
    fn remote_ask(&mut self) -> Vec<page::Output> {
        let Some(Live {
            source,
            link:
                Link::Remote {
                    top,
                    queued,
                    asking,
                    opened,
                    open,
                    live,
                    changed,
                },
            shot,
            ..
        }) = self.live.as_mut()
        else {
            return vec![];
        };
        let mut got = vec![];
        asking.retain(|rx| {
            let answer = match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return true,
                Ok(Ok(v)) => received(&v),
                Ok(Err(e)) => Err(e),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(anyhow::anyhow!("the computer did not answer"))
                }
            };
            match answer {
                Ok(mut out) => {
                    if out.iter().any(|o| matches!(o, page::Output::Frame(..))) {
                        *changed = Instant::now();
                    }
                    got.append(&mut out);
                }
                Err(e) => got.push(page::Output::Failed(format!("{e:#}"))),
            }
            *open = true;
            false
        });
        // Until the page is open there, input waits for the ask that opens it.
        let ask = !*opened
            || (*open && !queued.is_empty())
            || (*open && asking.is_empty() && changed.elapsed() < page::QUIET);
        if ask {
            let inputs: Vec<Value> = queued.drain(..).map(|i| i.wire()).collect();
            let d = source.shown().expect("remote live source is registered");
            let op = json!({"op": "page_live", "doc": d.id, "shot": picture::shot_wire(shot),
                "top": top, "inputs": inputs, "live": live});
            let (machine, first) = (d.machine.clone(), !std::mem::replace(opened, true));
            if !inputs.is_empty() {
                *changed = Instant::now();
            }
            // The first ask opens the page there, which takes as long as a picture of it.
            let within = if first { page::limit() + ASK } else { ASK };
            match self.request(&machine, op, Some(within)) {
                Some(rx) => {
                    if let Some(Live {
                        link: Link::Remote { asking, .. },
                        ..
                    }) = self.live.as_mut()
                    {
                        asking.push(rx);
                    }
                }
                None => got.push(page::Output::Failed("the computer is not reachable".into())),
            }
        }
        got
    }
}

impl Live {
    fn new(key: MediaKey, source: Source, cell: u32, link: Link, shot: page::Shot) -> Self {
        Self {
            key,
            source,
            cell,
            link,
            img: None,
            typing: true,
            touched: Instant::now(),
            shot,
        }
    }
}

/// How long an ask to the owner may take, past the wait the owner itself allows.
const ASK: Duration = Duration::from_secs(10);
/// How long the owner waits for a picture: after input, and when only asked whether it changed.
const AFTER_INPUT: Duration = Duration::from_secs(2);
const LOOK: Duration = Duration::from_secs(1);

/// What the owner's answer says, as a local live page would have sent it.
fn received(v: &Value) -> Result<Vec<page::Output>> {
    let mut out = vec![];
    if let Some(top) = v["top"]
        .as_f64()
        .filter(|n| n.is_finite() && (0.0..=1e7).contains(n))
    {
        out.push(page::Output::Position(top));
    }
    if let Some(data) = v["png"].as_str() {
        let png = term::unbase64(data).context("the picture is not base64")?;
        let px = super::gfx::png_size(&png).context("the picture is not a whole PNG")?;
        out.push(page::Output::Frame(png, px));
    }
    for url in v["open"].as_array().into_iter().flatten() {
        let url = url.as_str().unwrap_or_default();
        if url.starts_with("http://") || url.starts_with("https://") {
            out.push(page::Output::Open(url.to_string()));
        }
    }
    Ok(out)
}

/// The owner's side: the one live page a bridge keeps for its viewer.
#[derive(Clone, Default)]
pub struct Served(Arc<Mutex<Pages>>);
/// The page open, and the numbers of pages closed or replaced (the newest `GONE`): an ask for one
/// of those is refused, so a late one cannot open its page again over the one shown.
#[derive(Default)]
struct Pages {
    open: Option<Owned>,
    gone: std::collections::VecDeque<u64>,
}
const GONE: usize = 1024;
impl Pages {
    fn retire(&mut self, n: u64) {
        if !self.gone.contains(&n) {
            if self.gone.len() == GONE {
                self.gone.pop_front();
            }
            self.gone.push_back(n);
        }
    }
}
/// A number for a live page of another computer, new for each: the time, and a count for two in
/// the same tick.
fn number() -> u64 {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos.wrapping_add(COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}
struct Owned {
    /// The viewer's number for this page: its asks and its close name it.
    n: u64,
    doc: String,
    shot: page::Shot,
    to: mpsc::Sender<page::Input>,
    /// Asks wait here one after another; input of a later ask reaches the page meanwhile, and the
    /// ask that is waiting carries its picture.
    from: Arc<Mutex<mpsc::Receiver<page::Output>>>,
}

/// `page_live` from a viewer: `{doc, shot, top, inputs}` gives the inputs to that page (opened
/// first, or again for another page or size), then answers with its newest picture
/// (`{png, px, open}`), waiting for one at most `AFTER_INPUT` after input and `LOOK` otherwise.
/// Every ask and `{doc, close: true, live}` names its page by the viewer's number (`live`): an ask
/// for a page closed or replaced is refused, a close touches only its own page, and a page that
/// fails ends only itself.
pub fn serve(core: &Core, served: &Served, req: &Value) -> Result<Value> {
    let mut pages = served.0.lock().unwrap_or_else(|e| e.into_inner());
    let doc = req["doc"].as_str().context("missing doc")?;
    // Every ask and close names its page: one sent before the viewer moved on (even before its
    // page was open) may come after a newer one, and must touch nothing but its own.
    let n = req["live"]
        .as_u64()
        .context("a live page needs its number")?;
    if req["close"] == true {
        if pages.open.as_ref().is_some_and(|h| h.n == n) {
            pages.open = None;
        }
        pages.retire(n);
        return Ok(json!({}));
    }
    ensure!(!pages.gone.contains(&n), "that page was closed");
    let shot = picture::shot_of(&req["shot"])?;
    let top = req["top"].as_f64().unwrap_or(0.0);
    ensure!((0.0..=1e7).contains(&top), "that is not a place on a page");
    let inputs = req["inputs"].as_array().map_or(&[][..], Vec::as_slice);
    ensure!(inputs.len() <= 256, "too much input at once");
    let inputs: Vec<page::Input> = inputs
        .iter()
        .map(|i| page::Input::from_wire(i).context("not an input a page takes"))
        .collect::<Result<_>>()?;
    let fresh = pages
        .open
        .as_ref()
        .is_none_or(|h| h.n != n || h.doc != doc || h.shot != shot);
    if fresh {
        if let Some(old) = pages.open.take() {
            pages.retire(old.n);
        }
        let is_page = core.doc_list(None).into_iter().any(|d| {
            // An older record has no kind: it is the file's, as `doc_picture` reads it.
            d.id == doc
                && (d.kind == "page"
                    || d.kind.is_empty()
                        && crate::docs::kind_of(std::path::Path::new(&d.path)) == "page")
        });
        ensure!(is_page, "{doc} is not a page of this computer");
        let browser = page::browser().context("no browser here to keep the page open")?;
        let path = core.doc_page(doc, page::MAX_HTML)?;
        let (to, inputs) = mpsc::channel();
        let (out, from) = mpsc::channel();
        std::thread::spawn(move || {
            let send = |o| out.send(o).is_ok();
            if let Err(e) = page::live(&browser, &path, &shot, top, &inputs, send) {
                send(page::Output::Failed(format!("{e:#}")));
            }
        });
        pages.open = Some(Owned {
            n,
            doc: doc.to_string(),
            shot,
            to,
            from: Arc::new(Mutex::new(from)),
        });
    }
    let Some(h) = pages.open.as_mut() else {
        bail!("the page is not open");
    };
    let wait = if fresh {
        page::limit()
    } else if inputs.is_empty() {
        LOOK
    } else {
        AFTER_INPUT
    };
    for i in inputs {
        ensure!(h.to.send(i).is_ok(), "the page closed");
    }
    let from = h.from.clone();
    drop(pages);
    let from = from.lock().unwrap_or_else(|e| e.into_inner());
    let (mut png, mut open, mut top) = (None, vec![], None);
    let mut next = from.recv_timeout(wait).ok();
    while let Some(o) = next {
        match o {
            page::Output::Frame(data, px) => png = Some((data, px)),
            page::Output::Position(y) => top = Some(y),
            page::Output::Open(url) => open.push(url),
            page::Output::Failed(why) => {
                // Only this ask's own page ends: another may have been opened since.
                let mut pages = served.0.lock().unwrap_or_else(|e| e.into_inner());
                if pages.open.as_ref().is_some_and(|h| h.n == n) {
                    pages.open = None;
                }
                pages.retire(n);
                bail!(why);
            }
        }
        next = from.try_recv().ok();
    }
    let mut answer = json!({"open": open});
    if let Some(top) = top {
        answer["top"] = json!(top);
    }
    if let Some((data, px)) = png {
        answer["png"] = json!(term::base64(&data));
        answer["px"] = json!([px.0, px.1]);
    }
    Ok(answer)
}

/// Screen (column, row) in a page drawn in `r` with cells of `cell` pixels: the middle of that
/// terminal cell in the page's layout pixels from the top left of what shows, and the page's size.
fn point(r: Rect, cell: (u16, u16), column: u16, row: u16) -> Option<(f64, f64, page::Shot)> {
    let inside = column >= r.x && column < r.right() && row >= r.y && row < r.bottom();
    let shot = page::shot(r.width, r.height, cell).filter(|_| inside)?;
    let (cw, ch) = (f64::from(cell.0.max(1)), f64::from(cell.1.max(1)));
    let scale = f64::from(shot.scale);
    Some((
        (f64::from(column - r.x) + 0.5) * cw / scale,
        (f64::from(row - r.y) + 0.5) * ch / scale,
        shot,
    ))
}

/// What a key typed into a page sends it.
fn key_input(k: &KeyEvent) -> Option<page::Input> {
    if k.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return None;
    }
    let name = match k.code {
        KeyCode::Char(c) => return Some(page::Input::Text(c.to_string())),
        KeyCode::BackTab => return page::Input::named("Tab", true),
        KeyCode::Enter => "Enter",
        KeyCode::Backspace => "Backspace",
        KeyCode::Delete => "Delete",
        KeyCode::Tab => "Tab",
        KeyCode::Left => "ArrowLeft",
        KeyCode::Up => "ArrowUp",
        KeyCode::Right => "ArrowRight",
        KeyCode::Down => "ArrowDown",
        KeyCode::Home => "Home",
        KeyCode::End => "End",
        KeyCode::PageUp => "PageUp",
        KeyCode::PageDown => "PageDown",
        _ => return None,
    };
    page::Input::named(name, k.modifiers.contains(KeyModifiers::SHIFT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_lands_in_the_middle_of_its_terminal_cell_on_the_page() {
        let r = Rect::new(30, 2, 40, 20);
        // Cells of 8 x 16: one layout pixel each; the cell at (3, 6) of the page is at 28, 104.
        let (x, y, shot) = point(r, (8, 16), 33, 8).unwrap();
        assert_eq!((x, y, shot.css_w, shot.css_h), (28.0, 104.0, 320, 320));
        // Cells of 18 x 36 lay out at half: the same cell is at 31.5, 117.
        let (x, y, shot) = point(r, (18, 36), 33, 8).unwrap();
        assert_eq!((x, y, shot.scale), (31.5, 117.0, 2));
        // Outside the page: the row under it, the column after it, the cell before it.
        assert!(point(r, (8, 16), 33, 22).is_none());
        assert!(point(r, (8, 16), 70, 8).is_none());
        assert!(point(r, (8, 16), 29, 8).is_none());
    }
    #[test]
    fn the_owner_takes_only_inputs_a_page_takes() {
        for i in [
            page::Input::Click { x: 1.5, y: 2.0 },
            page::Input::Wheel {
                x: 1.0,
                y: 2.0,
                dy: -48.0,
            },
            page::Input::Text("héllo".into()),
            page::Input::named("Tab", true).unwrap(),
        ] {
            assert_eq!(page::Input::from_wire(&i.wire()), Some(i));
        }
        for bad in [
            json!({"click": [1]}),
            json!({"click": [1, "x"]}),
            json!({"wheel": [1, 2, 1e300]}),
            json!({"key": "F5"}),
            json!({"text": "x".repeat(5000)}),
            json!({}),
        ] {
            assert_eq!(page::Input::from_wire(&bad), None, "{bad}");
        }
    }
    #[test]
    fn letters_are_typed_named_keys_pressed_and_shortcuts_dropped() {
        let k = |code, mods| key_input(&KeyEvent::new(code, mods));
        assert_eq!(
            k(KeyCode::Char('é'), KeyModifiers::NONE),
            Some(page::Input::Text("é".into()))
        );
        assert_eq!(
            k(KeyCode::Char('A'), KeyModifiers::SHIFT),
            Some(page::Input::Text("A".into()))
        );
        assert!(matches!(
            k(KeyCode::Enter, KeyModifiers::NONE),
            Some(page::Input::Key {
                key: "Enter",
                vk: 13,
                text: "\r",
                shift: false,
                ..
            })
        ));
        assert!(matches!(
            k(KeyCode::BackTab, KeyModifiers::SHIFT),
            Some(page::Input::Key {
                key: "Tab",
                shift: true,
                ..
            })
        ));
        assert_eq!(k(KeyCode::Char('c'), KeyModifiers::CONTROL), None);
        assert_eq!(k(KeyCode::F(5), KeyModifiers::NONE), None);
    }
}

#[cfg(test)]
mod position_tests {
    use super::*;
    #[test]
    fn live_scroll_metadata_is_optional_and_bounded() {
        assert!(
            matches!(received(&json!({"top":203.5})).unwrap().as_slice(),[page::Output::Position(y)] if *y==203.5)
        );
        for value in [
            json!({}),
            json!({"top":-1}),
            json!({"top":1e8}),
            json!({"top":"203"}),
        ] {
            assert!(received(&value).unwrap().is_empty());
        }
    }
}
