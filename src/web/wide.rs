//! The wide page (an iPad, a desktop browser) is one more app: it speaks the bridge's own
//! operations, the ones the app of another computer sends, and hears the bridge's events (`screen`,
//! `changed`, `layout`) on one server-sent event stream per page. The stream runs on a thread of
//! its own, so it never holds one of the listener's handlers.
use crate::{
    Core,
    bridge::{self, Asked, Clip, LayoutPush, watch::Watch},
    control::Control,
    theme::{Palette, ThemeName},
};
use anyhow::{Context, Result, ensure};
use ratatui::style::Color;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write,
    net::TcpStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Open pages per listener; a page past this closes the oldest.
const MAX_PAGES: usize = 8;
/// A comment this often finds a closed page (the write fails) and keeps proxies from timing out.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// A stream that cannot take a write in this long is a page gone.
const WRITE_WITHIN: Duration = Duration::from_secs(5);
/// The bridge operations a page may send. Everything else is refused before the bridge sees it.
const OPS: &[&str] = &[
    "list",
    "layout_get",
    "layout_since",
    "watch",
    "focus",
    "view",
    "active",
    "take_size",
    "keys",
    "paste",
    "layout_ops",
    "act",
];
/// The bridge actions a page may request; creation permission travels with its Core.
const ACTS: &[&str] = &[
    "new_tab",
    "start",
    "stop",
    "restart",
    "end",
    "remove",
    "session_rename",
    "project_main",
    "project_rename",
    "project_remove",
];

struct Page {
    device: String,
    socket: Arc<TcpStream>,
    /// Its viewer record in this process (`viewers/<pid>-<viewer>.json`): each page is a place of
    /// its own, as two apps are.
    viewer: String,
    /// The app id it watches and focuses as (`web-<device>-<viewer>`); it sizes panes only after an explicit take.
    app: String,
    watch: Arc<Watch>,
    state: Mutex<(Asked, Clip)>,
    opened: Instant,
    gone: Mutex<Option<&'static str>>,
    /// The page's theme as it last said (`watch`): its screens' colours go through it.
    palette: Mutex<Option<Palette>>,
}

#[derive(Default)]
pub(super) struct Pages {
    open: Mutex<HashMap<String, Arc<Page>>>,
    opened: AtomicU64,
}

impl Pages {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Page>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The page closed its end. A 1 ms read timeout bounds the look; nothing else reads this socket.
fn closed(s: &TcpStream) -> bool {
    s.set_read_timeout(Some(Duration::from_millis(1))).is_ok()
        && matches!(s.peek(&mut [0u8; 1]), Ok(0))
}

fn event(out: &mut TcpStream, name: &str, data: &Value) -> std::io::Result<()> {
    // JSON has no raw newline, so one `data:` line carries it.
    write!(out, "event: {name}\ndata: {data}\n\n")?;
    out.flush()
}

/// Answer `GET /api/stream` (already authorized for `device`): the page's id first, then its
/// events until the page closes.
pub(super) fn open(
    core: &Core,
    pages: &Arc<Pages>,
    s: &TcpStream,
    device: &str,
    devices: &Arc<super::devices::Streams>,
) -> Result<()> {
    let mut out = s.try_clone()?;
    out.set_write_timeout(Some(WRITE_WITHIN))?;
    let id = super::secret();
    let (tx, rx) = mpsc::sync_channel::<Value>(64);
    // Its own control connections for its screens only: `serve` would route the whole process's
    // tmux reads through the newest page.
    let control = Control::new(core);
    // A full channel waits for the writer; a writer that ended makes the send fail at once.
    let watch = Watch::new(
        control.clone(),
        Box::new(move |ev| {
            let _ = tx.send(ev);
        }),
    );
    let viewer = format!("w{}", pages.opened.fetch_add(1, Ordering::Relaxed) + 1);
    let page = Arc::new(Page {
        device: device.into(),
        socket: Arc::new(s.try_clone()?),
        app: format!("web-{device}-{viewer}"),
        viewer,
        watch: watch.clone(),
        state: Mutex::new((Asked::new(), Clip::new(core))),
        opened: Instant::now(),
        gone: Mutex::new(None),
        palette: Mutex::new(None),
    });
    {
        let mut all = pages.lock();
        if all.len() >= MAX_PAGES
            && let Some(oldest) = all
                .iter()
                .min_by_key(|(_, p)| p.opened)
                .map(|(k, _)| k.clone())
            && let Some(p) = all.remove(&oldest)
        {
            *p.gone.lock().unwrap_or_else(|e| e.into_inner()) = Some("replaced by a newer page");
        }
        all.insert(id.clone(), page.clone());
    }
    let revoked = Arc::downgrade(&page);
    devices.watch(core, device, &page.socket, move || {
        if let Some(page) = revoked.upgrade() {
            *page.gone.lock().unwrap_or_else(|e| e.into_inner()) = Some("device revoked");
        }
    });
    write!(
        out,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nX-Accel-Buffering: no\r\nConnection: close\r\n\r\n"
    )?;
    event(&mut out, "hello", &json!({"page": id, "app": page.app}))?;
    let (core, pages) = (core.clone(), pages.clone());
    thread::spawn(move || {
        let mut layouts = LayoutPush::default();
        let mut beat = Instant::now();
        let ended = (|| -> std::io::Result<&str> {
            loop {
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(mut ev) => {
                        let name = ev["ev"].as_str().unwrap_or("screen").to_owned();
                        let palette = *page.palette.lock().unwrap_or_else(|e| e.into_inner());
                        if name == "screen"
                            && let Some(p) = palette.filter(Palette::light)
                            && let Some(rows) = ev["rows"].as_str()
                        {
                            ev["rows"] = json!(recolor(rows, &p));
                        }
                        event(&mut out, &name, &ev)?;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok("its watch ended"),
                }
                // Before `closed`: a replaced page that hears so closes its stream at once.
                if let Some(why) = *page.gone.lock().unwrap_or_else(|e| e.into_inner()) {
                    return Ok(why);
                }
                if closed(&out) {
                    return Ok("closed by the page");
                }
                for ev in layouts.tick(&core) {
                    event(&mut out, "layout", &ev)?;
                }
                if beat.elapsed() >= HEARTBEAT {
                    beat = Instant::now();
                    out.write_all(b": beat\n\n")?;
                    out.flush()?;
                }
            }
        })();
        // Why a page's stream ended, beside the request lines: the page reconnects either way.
        let why = match &ended {
            Ok(why) => (*why).to_owned(),
            Err(e) => format!("a write failed ({})", e.kind()),
        };
        eprintln!("{} stream {} ended: {why}", crate::now(), page.viewer);
        pages.lock().remove(&id);
        page.watch.stop();
        let _ = core.leave_app(&page.viewer);
        control.close();
    });
    Ok(())
}

/// `POST /api/bridge`: one bridge operation for the page `page`, as the person on `device`.
/// Keys and pastes into a session that is not an agent run as commands there: the phone's rule,
/// on the listener's `--allow-shell`. A shell running an agent's program takes them like the agent.
fn shell_refused(core: &Core, agent: &str) -> Result<bool> {
    let r = core.registry()?;
    if !crate::session::harness(&core.by_name(&r, agent)?.argv).is_empty() {
        return Ok(false);
    }
    let s = core.session_get(agent)?;
    let harness = s["foreground"]["harness"]
        .as_str()
        .or(s["harness"].as_str())
        .unwrap_or("");
    Ok(matches!(harness, "" | "none" | "bash"))
}

pub(super) fn api(
    core: &Core,
    pages: &Pages,
    device: &str,
    allow_shell: bool,
    v: &Value,
) -> Result<Value> {
    let core = core.for_web(allow_shell);
    let core = &core;
    let page = pages
        .lock()
        .get(v["page"].as_str().unwrap_or_default())
        .cloned()
        .context("changed: the page's stream is closed; reload")?;
    ensure!(page.device == device, "this page belongs to another device");
    let op = v["op"].as_str().context("missing op")?;
    ensure!(OPS.contains(&op), "the page may not send {op}");
    if op == "act" {
        let action = v["action"].as_str().unwrap_or_default();
        ensure!(ACTS.contains(&action), "the page may not ask for {action}");
    }
    if matches!(op, "keys" | "paste") && !allow_shell {
        ensure!(
            !shell_refused(core, v["agent"].as_str().unwrap_or_default())?,
            "shell input refused (requires --allow-shell)"
        );
    }
    if op == "watch" {
        *page.palette.lock().unwrap_or_else(|e| e.into_inner()) = page_palette(&v["theme"]);
    }
    let mut req = v.clone();
    // Who acts and which app it is come from the login, never from the page.
    req["device"] = json!(format!("web:{device}"));
    req["app"] = json!(page.app);
    req["viewer"] = json!(page.viewer);
    // Each layout operation is this person's, from this device.
    if let Some(ops) = req["ops"].as_array_mut() {
        for o in ops.iter_mut().filter(|o| o.is_object()) {
            o["actor"] = json!("person");
            o["device"] = json!(format!("web:{device}"));
        }
    }
    // Whether an app draws pictures in the terminal is the Mac app's to say; a page draws none.
    req["graphics"] = json!(false);
    let mut state = page.state.lock().unwrap_or_else(|e| e.into_inner());
    let (asked, clip) = &mut *state;
    bridge::op(core, &req, asked, clip, &page.watch)
}

/// The palette of a page's theme: `{name, dark}`, the name as the theme picker has it (a built-in
/// or one of this computer's own), `dark` the browser's own light or dark for Portal.
fn page_palette(theme: &Value) -> Option<Palette> {
    let name = theme["name"].as_str()?;
    let dark = theme["dark"].as_bool().unwrap_or(true);
    if let Some(t) = ThemeName::from_name(name) {
        return Some(t.device_palette(dark));
    }
    crate::theme::custom::load_all()
        .0
        .into_iter()
        .find(|c| c.name == name)
        .map(|c| c.palette)
}

/// A screen's rows (`capture-pane -e`, SGR per row as the page reads them) with every colour as
/// `Palette::cell_for` gives it, the app's own rule; dim baked in where the palette says so. The
/// colours go right before each run of text, which the rule may need to see.
fn recolor(rows: &str, p: &Palette) -> String {
    let mut out = String::with_capacity(rows.len() + rows.len() / 4);
    for (i, line) in rows.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let (mut fg, mut bg, mut dim): (Option<Color>, Option<Color>, bool) = (None, None, false);
        let (mut keep, mut changed): (Vec<u32>, bool) = (Vec::new(), false);
        let text =
            |out: &mut String, run: &str, keep: &mut Vec<u32>, changed: &mut bool, fg, bg, dim| {
                if run.is_empty() {
                    return;
                }
                if *changed {
                    let (f, b, still_dim) = p.cell_for(run, fg, bg, dim);
                    if still_dim {
                        keep.push(2);
                    }
                    keep_codes(out, keep);
                    keep.clear();
                    let colour = |c: Color, base: u32| match c {
                        Color::Rgb(r, g, b) => format!("{base};2;{r};{g};{b}"),
                        Color::Indexed(n) => format!("{base};5;{n}"),
                        _ => format!("{}", base + 1),
                    };
                    if fg.is_none() && bg.is_none() && !dim {
                        out.push_str("\x1b[39;49m");
                    } else {
                        out.push_str(&format!("\x1b[{};{}m", colour(f, 38), colour(b, 48)));
                    }
                    *changed = false;
                }
                out.push_str(run);
            };
        let mut rest = line;
        while let Some(at) = rest.find("\x1b[") {
            text(&mut out, &rest[..at], &mut keep, &mut changed, fg, bg, dim);
            let tail = &rest[at + 2..];
            let end = tail.find(|c: char| !(c.is_ascii_digit() || c == ';' || c == ':'));
            let Some(end) = end.filter(|&e| tail.as_bytes()[e] == b'm') else {
                out.push_str("\x1b[");
                rest = tail;
                continue;
            };
            let codes: Vec<u32> = tail[..end]
                .split([';', ':'])
                .map(|c| c.parse().unwrap_or(0))
                .collect();
            rest = &tail[end + 1..];
            changed = true;
            let mut k = 0;
            while k < codes.len() {
                let c = codes[k];
                let indexed = |n: u32| Some(Color::Indexed(n.min(255) as u8));
                match c {
                    0 => {
                        (fg, bg, dim) = (None, None, false);
                        keep.clear();
                        keep.push(0);
                    }
                    2 => dim = true,
                    22 => {
                        dim = false;
                        keep.push(22);
                    }
                    30..=37 => fg = indexed(c - 30),
                    90..=97 => fg = indexed(c - 82),
                    40..=47 => bg = indexed(c - 40),
                    100..=107 => bg = indexed(c - 92),
                    39 => fg = None,
                    49 => bg = None,
                    38 | 48 => {
                        let colour = match codes.get(k + 1) {
                            Some(5) => {
                                k += 2;
                                codes.get(k).map(|&n| Color::Indexed(n.min(255) as u8))
                            }
                            Some(2) => {
                                k += 4;
                                let v = |j: usize| codes.get(j).map_or(0, |&n| n.min(255) as u8);
                                Some(Color::Rgb(v(k - 2), v(k - 1), v(k)))
                            }
                            _ => None,
                        };
                        if c == 38 { fg = colour } else { bg = colour }
                    }
                    _ => keep.push(c),
                }
                k += 1;
            }
        }
        text(&mut out, rest, &mut keep, &mut changed, fg, bg, dim);
        // Attributes set after the last text (a reset at the end of a row) still go out.
        if changed {
            keep_codes(&mut out, &keep);
        }
    }
    out
}
fn keep_codes(out: &mut String, keep: &[u32]) {
    if !keep.is_empty() {
        let codes: Vec<String> = keep.iter().map(u32::to_string).collect();
        out.push_str(&format!("\x1b[{}m", codes.join(";")));
    }
}

#[cfg(test)]
mod colour_tests {
    use super::*;
    #[test]
    fn a_light_page_gets_the_apps_cell_colours_and_a_dark_one_its_rows_as_they_came() {
        let light = ThemeName::PortalLight.palette();
        let (f, b, _) = light.cell(Some(Color::Indexed(224)), None, false);
        let (Color::Rgb(fr, fg, fb), Color::Rgb(br, bgg, bb)) = (f, b) else {
            panic!("RGB")
        };
        assert_eq!(
            recolor("  \x1b[38;5;224mOpus 5.5\x1b[39m done", &light),
            format!("  \x1b[38;2;{fr};{fg};{fb};48;2;{br};{bgg};{bb}mOpus 5.5\x1b[39;49m done")
        );
        // Codex's dark box with dim text: the box and the text as the app has them, dim baked in.
        let (f, b, dim) = light.cell(None, Some(Color::Rgb(42, 50, 48)), true);
        assert!(!dim);
        let (Color::Rgb(fr, fg, fb), Color::Rgb(br, bgg, bb)) = (f, b) else {
            panic!("RGB")
        };
        let row = recolor("\x1b[48;2;42;50;48m \x1b[2mAsk Codex\x1b[0m", &light);
        assert!(
            row.contains(&format!(
                "38;2;{fr};{fg};{fb};48;2;{br};{bgg};{bb}mAsk Codex"
            )),
            "{row:?}"
        );
        assert!(
            !row.contains("\x1b[2m"),
            "no dim for the page to fade again: {row:?}"
        );
        // OpenCode's box edge in half blocks takes the box's light colour, not a text colour.
        let (_, b, _) = light.cell(None, Some(Color::Rgb(30, 30, 30)), false);
        let Color::Rgb(br, bgg, bb) = b else {
            panic!("RGB")
        };
        let edge = recolor("\x1b[38;2;30;30;30m▀▀▀▀\x1b[39m", &light);
        assert!(
            edge.starts_with(&format!("\x1b[38;2;{br};{bgg};{bb};")),
            "{edge:?}"
        );
        // Two rows keep their own state; an OSC link passes through.
        let two = recolor("\x1b[38;5;246ma\nb\x1b]8;;x\x1b\\c", &light);
        assert!(two.ends_with("\nb\x1b]8;;x\x1b\\c"), "{two:?}");
    }
}
