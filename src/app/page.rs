//! A page (HTML) drawn in its cell: a headless Chromium-family browser renders the file to one tall
//! PNG, and the picture path of `gfx` draws it, a window of it at a time (the scroll moves the
//! window; the page is not rendered again). The browser is driven over the DevTools protocol on a
//! pipe (`--remote-debugging-pipe`), which needs no network port and no WebSocket. It runs with a
//! throwaway profile that is removed afterwards, so nothing of the person's own browser (profile,
//! cookies, extensions) is reachable. The page may reach only the CDNs an Artifact loads its
//! scripts from: every other address, loopback and the private network included, goes to a proxy
//! that is not there.
//!
//! Test seams: `PCTL_BROWSER` is the browser to run ("" for none), and a fake that speaks the same
//! protocol on fds 3 and 4 stands in for it; `PCTL_PAGE_LIMIT_MS` shortens the render limit.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{DirBuilderExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// How long a page may take to load before what it has drawn is taken, and how long the whole
/// render may take before the cell keeps its card.
const LOAD_WAIT: Duration = Duration::from_secs(10);
const LIMIT: Duration = Duration::from_secs(30);
/// The render limit, which a test shortens.
pub fn limit() -> Duration {
    std::env::var("PCTL_PAGE_LIMIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(LIMIT, Duration::from_millis)
}
/// How often a page on screen is looked at again for a changed file (as document cells do).
pub const LOOK: Duration = Duration::from_millis(1500);
/// An HTML file bigger than this is not drawn.
pub const MAX_HTML: u64 = 16 * 1024 * 1024;
/// The tallest picture of a page (a longer page is cut there), and the biggest PNG kept.
const MAX_PX_H: u32 = 16384;
const MAX_PNG: usize = 16 * 1024 * 1024;
/// What the browser may say in one go before pctl gives up on it.
const MAX_REPLY: usize = 64 * 1024 * 1024;
/// The profile's first preferences: WebRTC sends no UDP of its own (STUN to a named server, host
/// candidates), which the proxy does not carry. The switch `--force-webrtc-ip-handling-policy` with
/// the same value did not stop it (measured: 8 STUN packets reached a listener); this does.
const PREFERENCES: &str = r#"{"webrtc":{"ip_handling_policy":"disable_non_proxied_udp","multiple_routes_enabled":false,"nonproxied_udp_enabled":false}}"#;
/// The only hosts a page may reach (the CDNs a Claude Code Artifact loads from), by exact name.
const CDNS: &[&str] = &[
    "cdnjs.cloudflare.com",
    "cdn.jsdelivr.net",
    "unpkg.com",
    "cdn.tailwindcss.com",
    "code.jquery.com",
    "fonts.googleapis.com",
    "fonts.gstatic.com",
];

/// A browser pctl can run, as found: `PCTL_BROWSER`, else a Chromium-family name on PATH, else an
/// app of the usual macOS places. Looked up once.
pub fn browser() -> Option<PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            find_browser(
                std::env::var_os("PCTL_BROWSER"),
                std::env::var_os("PATH"),
                APPS,
            )
        })
        .clone()
}
const APPS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
];
fn find_browser(set: Option<OsString>, path: Option<OsString>, apps: &[&str]) -> Option<PathBuf> {
    let runs = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(p) = set {
        let p = PathBuf::from(p);
        return runs(&p).then_some(p);
    }
    const NAMES: &[&str] = &[
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
        "microsoft-edge",
        "brave-browser",
    ];
    let dirs: Vec<PathBuf> = path
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    NAMES
        .iter()
        .flat_map(|n| dirs.iter().map(move |d| d.join(n)))
        .chain(apps.iter().map(PathBuf::from))
        .find(|p| runs(p))
}

/// The size a page is rendered at for a cell: its width is the cell's width in pixels, so one
/// picture pixel is one screen pixel and the picture is placed without scaling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shot {
    /// The picture's width in pixels, and the page's layout width and the pixels per layout pixel
    /// (a terminal with tall cells is a dense screen: text is not drawn at half its size).
    pub px_w: u32,
    pub css_w: u32,
    pub scale: u32,
    /// A cell row in pixels, and the visible height in layout pixels (what `100vh` means).
    pub row: u32,
    pub css_h: u32,
    /// The tallest picture, a whole number of rows.
    pub max_h: u32,
}
/// The size for a cell area of `cols` by `rows` with cells of `cell` pixels; none when no picture
/// of that width can be drawn.
pub fn shot(cols: u16, rows: u16, cell: (u16, u16)) -> Option<Shot> {
    let (cw, row) = (u32::from(cell.0.max(1)), u32::from(cell.1.max(1)));
    let px_w = u32::from(cols) * cw;
    if px_w == 0 || px_w > super::gfx::MAX_SIDE {
        return None;
    }
    let scale = if row >= 28 { 2 } else { 1 };
    let pixels = u32::try_from(super::gfx::MAX_PIXELS / u64::from(px_w)).unwrap_or(u32::MAX);
    let max_h = MAX_PX_H.min(pixels) / row * row;
    (max_h >= row).then_some(Shot {
        px_w,
        css_w: (px_w / scale).max(1),
        scale,
        row,
        css_h: (u32::from(rows) * row / scale).max(1),
        max_h,
    })
}

/// Pixels a terminal row of a page at one picture pixel a CSS pixel.
fn one_x_row(shot: &Shot) -> u32 {
    (shot.row / shot.scale).max(1)
}

/// Pixels a terminal row of a page picture `png_w` wide: fewer than the shot's when the page was
/// drawn at a lower density to fit (`render`).
pub fn picture_row(shot: &Shot, png_w: u32) -> u32 {
    row_of(shot.row, shot.px_w, png_w)
}

/// The same from a cell's row and the width the page was rendered for.
pub fn row_of(row: u32, px_w: u32, png_w: u32) -> u32 {
    let (r, w, px_w) = (u64::from(row), u64::from(png_w), u64::from(px_w.max(1)));
    u32::try_from((r * w + px_w / 2) / px_w)
        .unwrap_or(row)
        .clamp(1, row.max(1))
}

/// What shows of a picture `png_h` pixels tall in `view_rows` rows of `row` pixels, scrolled by
/// `scroll` rows: the scroll kept in range, the rows shown, and the source rectangle's top and height.
pub fn view(png_h: u32, row: u32, view_rows: u16, scroll: u32) -> (u32, u16, u32, u32) {
    let row = row.max(1);
    let total = png_h.div_ceil(row);
    let view_rows = u32::from(view_rows);
    let at = scroll.min(total.saturating_sub(view_rows));
    let shown = view_rows.min(total - at);
    let y = at * row;
    (at, shown as u16, y, (shown * row).min(png_h - y))
}
/// The most a picture of `png_h` pixels can be scrolled in `view_rows` rows.
pub fn max_scroll(png_h: u32, row: u32, view_rows: u16) -> u32 {
    view(png_h, row, view_rows, u32::MAX).0
}

/// A file's size and time (nanoseconds), to tell whether it changed.
pub fn file_stamp(path: &str) -> Option<(u64, u128)> {
    let m = std::fs::metadata(path).ok()?;
    let nanos = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((m.len(), nanos))
}

/// Write a file and give it the modification time `ms` milliseconds after a fixed start, so a
/// test does not wait for the clock to move (a kernel may step it 10 ms at a time).
#[cfg(test)]
pub(super) fn write_at(path: &Path, content: &str, ms: u64) {
    std::fs::write(path, content).unwrap();
    let at = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(ms);
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

/// The browser's command line: a profile of its own, nothing it phones home for, no window.
fn args(profile: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = [
        "--headless=new",
        "--disable-gpu",
        "--remote-debugging-pipe",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--disable-sync",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-breakpad",
        // No keychain: the first run of a new profile on macOS asks the login keychain for a
        // storage key, which stalls under another HOME and is the person's own secret store.
        "--use-mock-keychain",
        "--password-store=basic",
        "--hide-scrollbars",
        "--mute-audio",
        "--force-color-profile=srgb",
        // Everything goes to a proxy at the discard port, where nothing listens, except the CDNs.
        // `<-loopback>` drops the browser's own rule that sends localhost and 127.0.0.1 direct.
        // Hosts are not resolved here, so a name that points inward cannot get past either.
        "--proxy-server=127.0.0.1:9",
    ]
    .map(OsString::from)
    .into();
    let mut bypass = OsString::from("--proxy-bypass-list=<-loopback>");
    for host in CDNS {
        bypass.push(";");
        bypass.push(host);
    }
    a.push(bypass);
    let mut dir = OsString::from("--user-data-dir=");
    dir.push(profile);
    a.push(dir);
    a.push("about:blank".into());
    a
}

/// `file://` and the path, percent-encoded.
fn file_url(path: &Path) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    ensure!(path.is_absolute(), "the page has no absolute path");
    let mut url = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            url.push(char::from(b));
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    Ok(url)
}

/// A running browser and the pipe pair its DevTools protocol goes over (messages end in a NUL).
struct Browser {
    child: Child,
    to: File,
    from: File,
    buf: Vec<u8>,
    next: u64,
    profile: PathBuf,
    end: Instant,
    /// Events that came while a reply was awaited.
    events: Vec<Value>,
    /// A live page's own frame, the link the person just clicked (its address, and when), and the
    /// links to open: a navigation of that frame is stopped as soon as it is heard of, or the page
    /// (and any call that waits on it, a screenshot) would wait for it.
    main_frame: Value,
    clicked: Option<(String, Instant)>,
    links: Vec<String>,
}
impl Drop for Browser {
    fn drop(&mut self) {
        // Cache writers must stop before their profile is removed.
        if self.child.try_wait().is_ok_and(|status| status.is_none())
            && self.send("Browser.close", json!({}), None).is_ok()
        {
            let end = Instant::now() + Duration::from_secs(1);
            while Instant::now() < end && self.child.try_wait().is_ok_and(|status| status.is_none())
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}
/// Remove the profiles an app left in `dir` when it was killed in the middle of a render: those of
/// a process that is gone, or older than an hour. Only real directories of this user are touched.
fn sweep(dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // SAFETY: geteuid has no arguments and cannot fail.
    let me = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name
            .strip_prefix("pctl-page-")
            .and_then(|rest| rest.split('-').next())
        else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(3600));
        if meta.is_dir() && meta.uid() == me && (old || !crate::pid_alive(pid)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
/// How a browser is started: its command line, and what the new profile holds. Tests change them.
#[derive(Clone, Copy)]
struct Setup {
    args: fn(&Path) -> Vec<OsString>,
    preferences: &'static str,
}
const SETUP: Setup = Setup {
    args,
    preferences: PREFERENCES,
};
fn timed_out() -> anyhow::Error {
    anyhow::anyhow!("the page did not render in {} s", limit().as_secs_f32())
}
impl Browser {
    fn launch(browser: &Path, end: Instant, setup: Setup) -> Result<Self> {
        sweep(&std::env::temp_dir());
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let profile = std::env::temp_dir().join(format!(
            "pctl-page-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&profile)?;
        let default = profile.join("Default");
        std::fs::DirBuilder::new().mode(0o700).create(&default)?;
        std::fs::write(default.join("Preferences"), setup.preferences)?;
        let launched = Self::spawn(browser, &profile, end, setup.args);
        if launched.is_err() {
            let _ = std::fs::remove_dir_all(&profile);
        }
        launched
    }
    fn spawn(
        browser: &Path,
        profile: &Path,
        end: Instant,
        args: fn(&Path) -> Vec<OsString>,
    ) -> Result<Self> {
        let pipe = || -> Result<(i32, i32)> {
            let mut fds = [0; 2];
            // SAFETY: pipe fills two descriptors.
            ensure!(unsafe { libc::pipe(fds.as_mut_ptr()) } == 0, "no pipe");
            Ok((fds[0], fds[1]))
        };
        // Out of the way of descriptors 3 and 4, which the browser is given, and not inherited.
        let high = |fd: i32| -> Result<i32> {
            // SAFETY: duplicates an open descriptor, then the original is closed.
            let d = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
            unsafe { libc::close(fd) };
            ensure!(d >= 0, "no descriptor");
            Ok(d)
        };
        let (to_r, to_w) = pipe()?;
        let (from_r, from_w) = pipe()?;
        let (to_r, to_w) = (high(to_r)?, high(to_w)?);
        let (from_r, from_w) = (high(from_r)?, high(from_w)?);
        let mut cmd = crate::child_command(browser);
        cmd.args(args(profile))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only dup2 between descriptors, in the child before exec.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(to_r, 3) < 0 || libc::dup2(from_w, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn();
        // SAFETY: each descriptor is owned here once; the child has its own copies.
        let (to, from) = unsafe {
            libc::close(to_r);
            libc::close(from_w);
            (File::from_raw_fd(to_w), File::from_raw_fd(from_r))
        };
        let child = child.with_context(|| format!("could not run {}", browser.display()))?;
        Ok(Self {
            child,
            to,
            from,
            buf: vec![],
            next: 0,
            profile: profile.to_path_buf(),
            end,
            events: vec![],
            main_frame: Value::Null,
            clicked: None,
            links: vec![],
        })
    }
    fn send(&mut self, method: &str, params: Value, session: Option<&str>) -> Result<u64> {
        self.next += 1;
        let mut m = json!({"id": self.next, "method": method, "params": params});
        if let Some(s) = session {
            m["sessionId"] = json!(s);
        }
        let mut bytes = serde_json::to_vec(&m)?;
        bytes.push(0);
        self.to
            .write_all(&bytes)
            .context("the browser closed the pipe")?;
        Ok(self.next)
    }
    /// The next message, none when `until` passes first.
    fn message(&mut self, until: Instant) -> Result<Option<Value>> {
        let until = until.min(self.end);
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == 0) {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                return Ok(Some(serde_json::from_slice(&line[..i])?));
            }
            ensure!(self.buf.len() < MAX_REPLY, "the browser sent too much");
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                ensure!(Instant::now() < self.end, timed_out());
                return Ok(None);
            }
            let mut p = libc::pollfd {
                fd: self.from.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, and a count of one.
            let ready = unsafe { libc::poll(&mut p, 1, left.as_millis().max(1) as libc::c_int) };
            if ready <= 0 {
                continue;
            }
            let mut chunk = vec![0u8; 1 << 16];
            match self.from.read(&mut chunk)? {
                0 => bail!("the browser ended before drawing the page"),
                n => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }
    /// What an event needs at once: a dialog the page opened is dismissed, or it would hold the page.
    fn note(&mut self, m: Value) -> Result<()> {
        let session = m["sessionId"].as_str().map(String::from);
        if m["method"] == "Page.javascriptDialogOpening" {
            self.send(
                "Page.handleJavaScriptDialog",
                json!({"accept": false}),
                session.as_deref(),
            )?;
        }
        // A live page's navigation: its own frame's is stopped, and the link kept when the person
        // just acted; a frame in it goes on to the proxy, as it would in a picture.
        if m["method"] == "Fetch.requestPaused" {
            let p = &m["params"];
            if p["frameId"] == self.main_frame {
                let stop = json!({"requestId": p["requestId"], "errorReason": "Aborted"});
                self.send("Fetch.failRequest", stop, session.as_deref())?;
                if let Some(url) = self.take_clicked(p["request"]["url"].as_str()) {
                    self.links.push(url);
                }
            } else {
                let go = json!({"requestId": p["requestId"]});
                self.send("Fetch.continueRequest", go, session.as_deref())?;
            }
            return Ok(());
        }
        // A live page's paint signal: Chrome sends the next only after this one is taken.
        if m["method"] == "Page.screencastFrame" {
            self.send(
                "Page.screencastFrameAck",
                json!({"sessionId": m["params"]["sessionId"]}),
                session.as_deref(),
            )?;
        }
        self.events.push(m);
        Ok(())
    }
    fn call(&mut self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        let id = self.send(method, params, session)?;
        loop {
            let m = self.message(self.end)?.ok_or_else(timed_out)?;
            if m["id"] == id {
                if let Some(e) = m["error"]["message"].as_str() {
                    bail!("the browser refused {method}: {e}");
                }
                return Ok(m["result"].clone());
            }
            self.note(m)?;
        }
    }
    /// Wait until the network has been quiet for a moment after loading `loader`, at most `until`.
    fn idle(&mut self, loader: &str, until: Instant) -> Result<bool> {
        let is_idle = |m: &Value| {
            m["method"] == "Page.lifecycleEvent"
                && m["params"]["name"] == "networkIdle"
                && m["params"]["loaderId"] == loader
        };
        loop {
            if self.events.iter().any(is_idle) {
                return Ok(true);
            }
            match self.message(until)? {
                Some(m) => self.note(m)?,
                None => return Ok(false),
            }
        }
    }
}

impl Browser {
    /// A tab of `shot`'s size showing `page`, loaded (or as far as it got in `LOAD_WAIT`) and laid
    /// out: its target and session. `before` sets the tab up before the page is opened.
    fn open(
        &mut self,
        page: &Path,
        shot: &Shot,
        before: impl FnOnce(&mut Self, &str) -> Result<()>,
    ) -> Result<(String, String)> {
        // A page written as a fragment (no doctype, as Claude Artifacts are) is drawn inside a minimal
        // skeleton, from a copy in the browser's own profile (so a file of the person's is never touched).
        let url = page_url(page, &self.profile)?;
        let target = self.call("Target.createTarget", json!({"url": "about:blank"}), None)?;
        let target = target["targetId"]
            .as_str()
            .context("no browser tab")?
            .to_string();
        let session = self.call(
            "Target.attachToTarget",
            json!({"targetId": target, "flatten": true}),
            None,
        )?;
        let session = session["sessionId"]
            .as_str()
            .context("no browser tab")?
            .to_string();
        let s = Some(session.as_str());
        self.call("Page.enable", json!({}), s)?;
        self.call(
            "Page.setLifecycleEventsEnabled",
            json!({"enabled": true}),
            s,
        )?;
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": shot.css_w, "height": shot.css_h, "deviceScaleFactor": shot.scale, "mobile": false}),
            s,
        )?;
        before(self, &session)?;
        let nav = self.call("Page.navigate", json!({"url": url}), s)?;
        if let Some(e) = nav["errorText"].as_str() {
            bail!("the browser could not open the page ({e})");
        }
        let loader = nav["loaderId"].as_str().unwrap_or_default().to_string();
        // A page that keeps the network busy is taken as it is after the wait.
        self.idle(&loader, Instant::now() + LOAD_WAIT)?;
        self.frames(&session)?;
        Ok((target, session))
    }
    /// Two frames, so what the page lays out on a change (a chart on a resize) has done so.
    fn frames(&mut self, session: &str) -> Result<()> {
        self.call(
            "Runtime.evaluate",
            json!({"expression": "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(1))))", "awaitPromise": true}),
            Some(session),
        )
        .map(drop)
    }
}

impl Browser {
    /// The address of the link the person just clicked, when `url` is it: once, and only within
    /// `GESTURE` of the click. A page's own navigation, or a second one, is never the person's.
    fn take_clicked(&mut self, url: Option<&str>) -> Option<String> {
        let page = |u: &str| u.split('#').next().unwrap_or_default().to_string();
        let (link, at) = self.clicked.as_ref()?;
        let its = at.elapsed() < GESTURE && url.is_some_and(|u| page(u) == page(link));
        its.then(|| self.clicked.take().map(|c| c.0)).flatten()
    }
    /// The link (http, https) at a point of the page, read in a world of pctl's own, where the
    /// page's scripts cannot change what `elementFromPoint`, `closest` or `href` do: the nearest
    /// `<a href>` around what is drawn there.
    fn link_at(&mut self, session: &str, x: f64, y: f64) -> Result<Option<String>> {
        let s = Some(session);
        let world = self.call(
            "Page.createIsolatedWorld",
            json!({"frameId": self.main_frame, "worldName": "pctl-link"}),
            s,
        )?;
        let expression = format!(
            "(() => {{ const e = document.elementFromPoint({x}, {y}); const a = e && e.closest('a[href]'); return a ? a.href : null }})()"
        );
        let r = self.call(
            "Runtime.evaluate",
            json!({"expression": expression, "contextId": world["executionContextId"], "returnByValue": true}),
            s,
        )?;
        Ok(r["result"]["value"]
            .as_str()
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .map(String::from))
    }
}

/// The skeleton-wrapped copy of `page` in `dir`, when the file is an HTML fragment.
fn fragment_copy(page: &Path, dir: &Path) -> Option<PathBuf> {
    use std::io::Read;
    let mut bytes = Vec::new();
    File::open(page)
        .ok()?
        .take(MAX_HTML)
        .read_to_end(&mut bytes)
        .ok()?;
    if !mdweb::is_fragment(&bytes) {
        return None;
    }
    let copy = dir.join("fragment.html");
    // The copy lives in the profile, so the page's own folder is said: its relative files load.
    let mut base = file_url(page.parent()?).ok()?;
    base.push('/');
    std::fs::write(&copy, mdweb::wrap_fragment(&bytes, Some(&base))).ok()?;
    Some(copy)
}

/// What the browser opens for `page`: the page itself, or for a fragment its copy in `profile`.
fn page_url(page: &Path, profile: &Path) -> Result<String> {
    match fragment_copy(page, profile) {
        Some(copy) => file_url(&copy),
        None => file_url(page),
    }
}

/// Render `page` (a local HTML file) at `shot`: the PNG of the whole page, up to the tallest
/// picture, its size, and whether it is only the page's top. One browser runs at a time.
pub fn render(browser: &Path, page: &Path, shot: &Shot) -> Result<(Vec<u8>, (u32, u32), bool)> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut b = Browser::launch(browser, Instant::now() + limit(), SETUP)?;
    let (_, session) = b.open(page, shot, |_, _| Ok(()))?;
    let s = Some(session.as_str());
    let size = b.call("Page.getLayoutMetrics", json!({}), s)?;
    let content = (size["cssContentSize"]["height"].as_f64().unwrap_or(0.0) * f64::from(shot.scale))
        .ceil() as u32;
    // A whole number of rows, so the picture scrolls by rows and the last one is not stretched.
    let whole = content.div_ceil(shot.row).max(1);
    let rows = whole.min(shot.max_h / shot.row);
    // The picture keeps to what may be drawn: fewer pixels a row first (the page whole, a little
    // softer), down to one a CSS pixel; past that, the page's top only.
    let row_px = (super::gfx::MAX_SIDE / rows).clamp(one_x_row(shot), shot.row);
    let rows = rows.min(super::gfx::MAX_SIDE / row_px);
    if row_px != shot.row {
        let dsf = f64::from(shot.scale) * f64::from(row_px) / f64::from(shot.row);
        b.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": shot.css_w, "height": shot.css_h, "deviceScaleFactor": dsf, "mobile": false}),
            s,
        )?;
        b.frames(&session)?;
    }
    let height = rows * shot.row;
    let done = b.call(
        "Page.captureScreenshot",
        json!({"format": "png", "captureBeyondViewport": true, "clip": {
            "x": 0, "y": 0, "width": shot.css_w,
            "height": f64::from(height) / f64::from(shot.scale), "scale": 1}}),
        s,
    )?;
    let png = done["data"]
        .as_str()
        .and_then(super::term::unbase64)
        .context("the browser sent no picture")?;
    ensure!(
        png.len() <= MAX_PNG,
        "page too large to draw ({} MiB)",
        png.len() >> 20
    );
    let px = super::gfx::png_size(&png).context("the browser's picture is not a whole PNG")?;
    Ok((png, px, rows < whole))
}

/// What the person does to a live page, in its layout pixels from the top left of what shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Click {
        x: f64,
        y: f64,
    },
    Wheel {
        x: f64,
        y: f64,
        dy: f64,
    },
    Text(String),
    /// A named key: its DOM `key` and `code`, its Windows key number, the text it types (Enter's
    /// "\r", which submits a form) and whether Shift is held (Shift+Tab).
    Key {
        key: &'static str,
        code: &'static str,
        vk: u32,
        text: &'static str,
        shift: bool,
    },
}
/// The named keys a page is given: DOM `key` (also the name on the wire), `code`, Windows key
/// number, and the text it types.
const KEYS: &[(&str, &str, u32, &str)] = &[
    ("Enter", "Enter", 13, "\r"),
    ("Backspace", "Backspace", 8, ""),
    ("Delete", "Delete", 46, ""),
    ("Tab", "Tab", 9, ""),
    ("ArrowLeft", "ArrowLeft", 37, ""),
    ("ArrowUp", "ArrowUp", 38, ""),
    ("ArrowRight", "ArrowRight", 39, ""),
    ("ArrowDown", "ArrowDown", 40, ""),
    ("Home", "Home", 36, ""),
    ("End", "End", 35, ""),
    ("PageUp", "PageUp", 33, ""),
    ("PageDown", "PageDown", 34, ""),
];
impl Input {
    /// The key of that DOM name, if a page is given it.
    pub fn named(name: &str, shift: bool) -> Option<Self> {
        let &(key, code, vk, text) = KEYS.iter().find(|k| k.0 == name)?;
        Some(Self::Key {
            key,
            code,
            vk,
            text,
            shift,
        })
    }
    /// As a viewer on another computer sends it to the page's owner.
    pub fn wire(&self) -> Value {
        match self {
            Self::Click { x, y } => json!({"click": [x, y]}),
            Self::Wheel { x, y, dy } => json!({"wheel": [x, y, dy]}),
            Self::Text(t) => json!({"text": t}),
            Self::Key { key, shift, .. } => json!({"key": key, "shift": shift}),
        }
    }
    /// What the owner takes from the wire: points on the page, a short text, a known key.
    pub fn from_wire(v: &Value) -> Option<Self> {
        let nums = |k: &str, n: usize| -> Option<Vec<f64>> {
            let a: Vec<f64> = v[k].as_array()?.iter().filter_map(Value::as_f64).collect();
            (a.len() == n && a.iter().all(|x| x.is_finite() && x.abs() <= 1e7)).then_some(a)
        };
        if let Some(a) = nums("click", 2) {
            return Some(Self::Click { x: a[0], y: a[1] });
        }
        if let Some(a) = nums("wheel", 3) {
            return Some(Self::Wheel {
                x: a[0],
                y: a[1],
                dy: a[2],
            });
        }
        if let Some(t) = v["text"].as_str() {
            return (t.len() <= 4096).then(|| Self::Text(t.into()));
        }
        Self::named(v["key"].as_str()?, v["shift"].as_bool().unwrap_or(false))
    }
}
/// What a live page sends: a picture of what shows (PNG, its size) when it changed, a link the
/// person followed (to open in their browser), or why it ended.
#[derive(Debug)]
pub enum Output {
    Frame(Vec<u8>, (u32, u32)),
    Position(f64),
    Open(String),
    Failed(String),
}
/// A live page is drawn at most this often, and not after `QUIET` without a change.
pub const FRAME_EVERY: Duration = Duration::from_millis(100);
pub const QUIET: Duration = Duration::from_secs(2);
/// How long after the person's click on a link its navigation may come to be opened in their
/// browser; anything else the page navigates to is held where it is.
const GESTURE: Duration = Duration::from_secs(1);
/// How often a live page looks for input, and the longest a step with the browser may take.
const POLL: Duration = Duration::from_millis(10);
const STEP: Duration = Duration::from_secs(5);

/// Keep `page` open at `shot`'s size, scrolled `top` layout pixels down, act on `inputs`, and
/// `send` a picture of what shows whenever it changed: on Chrome's paint signal (a screencast
/// frame unlike the last; a screenshot paints one too, so equal frames are not a change), at most
/// every `FRAME_EVERY`, and after `QUIET` with no change not at all until the next input. The
/// page reaches nothing it could not before: no file chooser, no downloads, no new tabs, and a
/// link out (http, https) is stopped and sent for the person's browser only when they just acted.
/// Ends when `inputs` closes or `send` says no one listens; an error says why the browser stopped.
pub fn live(
    browser: &Path,
    page: &Path,
    shot: &Shot,
    top: f64,
    inputs: &std::sync::mpsc::Receiver<Input>,
    send: impl Fn(Output) -> bool,
) -> Result<()> {
    let mut b = Browser::launch(browser, Instant::now() + limit(), SETUP)?;
    let (target, session) = b.open(page, shot, |b, s| {
        b.call("Target.setDiscoverTargets", json!({"discover": true}), None)?;
        b.call("Browser.setDownloadBehavior", json!({"behavior": "deny"}), None)?;
        b.call("Page.setInterceptFileChooserDialog", json!({"enabled": true}), Some(s))?;
        b.call(
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "http*", "resourceType": "Document", "requestStage": "Request"}]}),
            Some(s),
        )
        .map(drop)
    })?;
    let s = Some(session.as_str());
    b.main_frame = b.call("Page.getFrameTree", json!({}), s)?["frameTree"]["frame"]["id"].clone();
    b.call(
        "Runtime.evaluate",
        json!({"expression": format!("scrollTo(0, {top})")}),
        s,
    )?;
    let cast =
        json!({"format": "jpeg", "quality": 50, "maxWidth": shot.css_w, "maxHeight": shot.css_h});
    b.call("Page.startScreencast", cast.clone(), s)?;
    let (mut casting, mut dirty, mut changed) = (true, true, Instant::now());
    let (mut drawn, mut last_cast, mut last_png) =
        (Instant::now() - FRAME_EVERY, Value::Null, vec![]);
    let mut popups: Vec<(String, Instant)> = vec![];
    loop {
        b.end = Instant::now() + STEP;
        loop {
            let input = match inputs.try_recv() {
                Ok(i) => i,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Ok(()),
            };
            // Only a click on a link may open anything, and only that link: what is under the
            // point is read before the page sees the press.
            if let Input::Click { x, y } = input {
                b.clicked = b.link_at(&session, x, y)?.map(|u| (u, Instant::now()));
            }
            for (method, params) in input_events(&input) {
                b.call(method, params, s)?;
            }
            (dirty, changed) = (true, Instant::now());
            if !casting {
                b.call("Page.startScreencast", cast.clone(), s)?;
                casting = true;
            }
        }
        for url in std::mem::take(&mut b.links) {
            if !send(Output::Open(url)) {
                return Ok(());
            }
        }
        for m in std::mem::take(&mut b.events) {
            let p = &m["params"];
            match m["method"].as_str().unwrap_or_default() {
                "Page.screencastFrame" if p["data"] != last_cast => {
                    last_cast = p["data"].clone();
                    (dirty, changed) = (true, Instant::now());
                }
                "Target.targetCreated" | "Target.targetInfoChanged"
                    if p["targetInfo"]["openerId"] == target.as_str() =>
                {
                    let (id, url) = (
                        &p["targetInfo"]["targetId"],
                        p["targetInfo"]["url"].as_str().unwrap_or_default(),
                    );
                    let id = id.as_str().unwrap_or_default().to_string();
                    if url.starts_with("http://") || url.starts_with("https://") {
                        b.send("Target.closeTarget", json!({"targetId": id}), None)?;
                        popups.retain(|(p, _)| *p != id);
                        if let Some(url) = b.take_clicked(Some(url))
                            && !send(Output::Open(url))
                        {
                            return Ok(());
                        }
                    } else if !popups.iter().any(|(p, _)| *p == id) {
                        popups.push((id, Instant::now()));
                    }
                }
                _ => {}
            }
        }
        // A new tab that named no link in a moment is closed as it is.
        for (id, _) in popups.extract_if(.., |(_, at)| at.elapsed() >= GESTURE) {
            b.send("Target.closeTarget", json!({"targetId": id}), None)?;
        }
        if casting && changed.elapsed() >= QUIET {
            b.call("Page.stopScreencast", json!({}), s)?;
            casting = false;
        }
        if dirty && drawn.elapsed() >= FRAME_EVERY {
            b.frames(&session)?;
            let shot = b.call(
                "Page.captureScreenshot",
                json!({"format": "png", "optimizeForSpeed": true}),
                s,
            )?;
            let png = shot["data"]
                .as_str()
                .and_then(super::term::unbase64)
                .context("the browser sent no picture")?;
            (dirty, drawn) = (false, Instant::now());
            if png != last_png {
                let px = super::gfx::png_size(&png)
                    .context("the browser's picture is not a whole PNG")?;
                let top = b.call(
                    "Runtime.evaluate",
                    json!({"expression":"window.scrollY","returnByValue":true}),
                    s,
                )?["result"]["value"]
                    .as_f64()
                    .unwrap_or(0.0);
                if !send(Output::Position(top)) {
                    return Ok(());
                }
                if !send(Output::Frame(png.clone(), px)) {
                    return Ok(());
                }
                last_png = png;
            }
        }
        if let Some(m) = b.message(Instant::now() + POLL)? {
            b.note(m)?;
        }
    }
}

/// The DevTools calls for one input.
fn input_events(input: &Input) -> Vec<(&'static str, Value)> {
    let mouse = |kind: &str, x: f64, y: f64| json!({"type": kind, "x": x, "y": y, "button": "left", "clickCount": 1});
    match input {
        Input::Click { x, y } => vec![
            (
                "Input.dispatchMouseEvent",
                json!({"type": "mouseMoved", "x": x, "y": y}),
            ),
            ("Input.dispatchMouseEvent", mouse("mousePressed", *x, *y)),
            ("Input.dispatchMouseEvent", mouse("mouseReleased", *x, *y)),
        ],
        Input::Wheel { x, y, dy } => vec![(
            "Input.dispatchMouseEvent",
            json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": 0, "deltaY": dy}),
        )],
        Input::Text(t) => vec![("Input.insertText", json!({"text": t}))],
        Input::Key {
            key,
            code,
            vk,
            text,
            shift,
        } => {
            let modifiers = if *shift { 8 } else { 0 };
            let down = json!({"type": "keyDown", "key": key, "code": code, "windowsVirtualKeyCode": vk, "text": text, "modifiers": modifiers});
            let up = json!({"type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk, "modifiers": modifiers});
            vec![
                ("Input.dispatchKeyEvent", down),
                ("Input.dispatchKeyEvent", up),
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_render_is_as_wide_as_the_cell_and_a_dense_screen_lays_out_at_half() {
        // 100 columns of 8 px cells: 800 px, laid out at 800.
        let s = shot(100, 20, (8, 16)).unwrap();
        assert_eq!((s.px_w, s.css_w, s.scale, s.css_h), (800, 800, 1, 320));
        // Cells 18 x 36 (a 2x screen): 1800 px picture, laid out at 900 with two pixels each.
        let s = shot(100, 20, (18, 36)).unwrap();
        assert_eq!((s.px_w, s.css_w, s.scale, s.css_h), (1800, 900, 2, 360));
        // The picture is cut at 16384 px, and by the pixel limit for a wide one.
        assert_eq!(shot(100, 20, (8, 16)).unwrap().max_h, 16384);
        let wide = shot(400, 20, (20, 40)).unwrap();
        assert_eq!(wide.px_w, 8000);
        assert!(wide.max_h.is_multiple_of(40) && u64::from(wide.max_h) * 8000 <= 40_000_000);
        // Wider than a picture may be, or no width at all: no render.
        assert_eq!(shot(500, 20, (20, 40)), None);
        assert_eq!(shot(0, 20, (8, 16)), None);
        // A terminal that does not say its cells has none of zero size.
        assert!(shot(10, 5, (0, 0)).is_some());
    }
    #[test]
    fn a_lower_density_picture_keeps_its_rows() {
        // Cells 18 x 36 (a 2x screen): 36 picture pixels a row at the shot's density.
        let s = shot(100, 20, (18, 36)).unwrap();
        assert_eq!(picture_row(&s, s.px_w), 36);
        assert_eq!(
            picture_row(&s, s.px_w * 25 / 36),
            25,
            "a page drawn at 25 pixels a row"
        );
        assert_eq!(picture_row(&s, s.px_w / 2), 18, "one pixel a CSS pixel");
    }
    #[test]
    fn a_tall_picture_is_shown_a_window_of_rows_at_a_time() {
        // 1000 px of 16 px rows is 63 rows (the last one short); 20 are in view.
        assert_eq!(view(1000, 16, 20, 0), (0, 20, 0, 320));
        assert_eq!(view(1000, 16, 20, 10), (10, 20, 160, 320));
        // Scrolled past the end stops where the last row is at the bottom.
        assert_eq!(view(1000, 16, 20, 999), (43, 20, 688, 312));
        assert_eq!(max_scroll(1000, 16, 20), 43);
        // A picture shorter than the window shows what there is and cannot scroll.
        assert_eq!(view(100, 16, 20, 5), (0, 7, 0, 100));
        assert_eq!(max_scroll(100, 16, 20), 0);
        // Exactly the window.
        assert_eq!(view(320, 16, 20, 3), (0, 20, 0, 320));
    }
    #[test]
    fn the_browser_runs_headless_with_a_profile_of_its_own() {
        let a = args(Path::new("/tmp/p x"));
        let a: Vec<&str> = a.iter().map(|s| s.to_str().unwrap()).collect();
        for want in [
            "--headless=new",
            "--remote-debugging-pipe",
            "--disable-extensions",
            "--use-mock-keychain",
            "--user-data-dir=/tmp/p x",
        ] {
            assert!(a.contains(&want), "{want} in {a:?}");
        }
        assert_eq!(a.last(), Some(&"about:blank"));
        assert!(a.iter().all(|x| !x.contains("remote-debugging-port")));
    }
    #[test]
    fn a_fragment_is_drawn_from_a_skeleton_copy_and_a_whole_page_from_itself() {
        let d = tempfile::tempdir().unwrap();
        let profile = d.path().join("profile");
        std::fs::create_dir(&profile).unwrap();
        let fragment = d.path().join("plan.artifact.html");
        std::fs::write(&fragment, "<title>Plan</title><h1>Plan</h1>").unwrap();
        let copy = fragment_copy(&fragment, &profile).expect("a fragment gets a copy");
        let text = std::fs::read_to_string(&copy).unwrap();
        assert!(
            copy.starts_with(&profile) && text.starts_with("<!doctype html>"),
            "{text}"
        );
        assert!(text.contains("<title>Plan</title><h1>Plan</h1>"), "{text}");
        assert_eq!(
            std::fs::read_to_string(&fragment).unwrap(),
            "<title>Plan</title><h1>Plan</h1>"
        );
        let whole = d.path().join("whole.html");
        std::fs::write(&whole, "<!doctype html><h1>x</h1>").unwrap();
        assert!(fragment_copy(&whole, &profile).is_none());
        assert!(fragment_copy(&d.path().join("missing.html"), &profile).is_none());
    }
    /// A test that counts the profiles in the temp folder, and one that owns one, do not overlap.
    static PROFILES: Mutex<()> = Mutex::new(());
    /// The sizes of what a page loaded from its own folder, read in a real browser: images that
    /// decoded, the stylesheet's colour, the web font. Nothing to check where no browser is installed.
    fn loaded_from_beside(page: &Path) -> Option<Value> {
        let b = browser()?;
        let _alone = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        let mut x = Browser::launch(&b, Instant::now() + Duration::from_secs(60), SETUP).unwrap();
        let url = page_url(page, &x.profile).unwrap();
        let t = x
            .call("Target.createTarget", json!({"url": "about:blank"}), None)
            .unwrap();
        let s = x
            .call(
                "Target.attachToTarget",
                json!({"targetId": t["targetId"], "flatten": true}),
                None,
            )
            .unwrap();
        let s = s["sessionId"].as_str().unwrap().to_string();
        x.call("Page.enable", json!({}), Some(&s)).unwrap();
        x.call(
            "Page.setLifecycleEventsEnabled",
            json!({"enabled": true}),
            Some(&s),
        )
        .unwrap();
        let nav = x
            .call("Page.navigate", json!({"url": url}), Some(&s))
            .unwrap();
        let loader = nav["loaderId"].as_str().unwrap_or_default().to_string();
        x.idle(&loader, Instant::now() + Duration::from_secs(20))
            .unwrap();
        let probe = r#"(async () => { await document.fonts.ready; return JSON.stringify({
            images: [...document.images].map(i => i.naturalWidth),
            colour: getComputedStyle(document.body).backgroundColor,
            font: document.fonts.check('16px Probe') }); })()"#;
        let r = x
            .call(
                "Runtime.evaluate",
                json!({"expression": probe, "awaitPromise": true, "returnByValue": true}),
                Some(&s),
            )
            .unwrap();
        Some(serde_json::from_str(r["result"]["value"].as_str().unwrap()).unwrap())
    }
    #[test]
    fn a_fragment_page_loads_its_images_styles_and_fonts_from_its_own_folder() {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let font = [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
        .into_iter()
        .find(|f| Path::new(f).is_file());
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("img")).unwrap();
        let png = {
            // No base64 crate here: the page carries the picture as a file, decoded by `base64`.
            let out = crate::child_command("base64")
                .args(["-d"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut c| {
                    use std::io::Write;
                    c.stdin.take().unwrap().write_all(PNG.as_bytes())?;
                    c.wait_with_output()
                });
            match out {
                Ok(o) if o.status.success() => o.stdout,
                _ => return,
            }
        };
        for n in ["a", "b", "c"] {
            std::fs::write(d.path().join(format!("img/{n}.png")), &png).unwrap();
        }
        std::fs::write(d.path().join("s.css"), "body{background:rgb(1,2,3)}").unwrap();
        if let Some(font) = font {
            std::fs::copy(font, d.path().join("f.ttf")).unwrap();
        }
        let body = r#"<link rel=stylesheet href=s.css>
<style>@font-face{font-family:Probe;src:url(f.ttf)} p{font-family:Probe}</style>
<p>text</p><img src="img/a.png"><img src=img/b.png><img src='img/c.png'>"#;
        let fragment = d.path().join("index.html");
        std::fs::write(&fragment, format!("<title>t</title>{body}")).unwrap();
        let whole = d.path().join("whole.html");
        std::fs::write(&whole, format!("<!doctype html><title>t</title>{body}")).unwrap();
        let (Some(from_whole), Some(from_fragment)) =
            (loaded_from_beside(&whole), loaded_from_beside(&fragment))
        else {
            return;
        };
        assert_eq!(
            from_whole["images"],
            json!([1, 1, 1]),
            "the control: {from_whole}"
        );
        assert_eq!(from_whole["colour"], "rgb(1, 2, 3)");
        assert_eq!(from_fragment["images"], json!([1, 1, 1]), "{from_fragment}");
        assert_eq!(from_fragment["colour"], "rgb(1, 2, 3)", "{from_fragment}");
        if font.is_some() {
            assert_eq!(from_whole["font"], true, "the control: {from_whole}");
            assert_eq!(from_fragment["font"], true, "{from_fragment}");
        }
        // A mention of `<base` in a comment is not one, and a base of the page's own that is
        // relative still means its folder (what the review of the first version found).
        let commented = d.path().join("commented.html");
        std::fs::write(
            &commented,
            "<title>t</title><!-- <base href=\"old/\"> was removed --><img src=img/a.png>",
        )
        .unwrap();
        let based = d.path().join("based.html");
        std::fs::write(
            &based,
            "<title>t</title><base href=\"img/\"><img src=a.png>",
        )
        .unwrap();
        // An empty base is the page's own folder; an entity in a relative one is read once.
        let empty = d.path().join("empty.html");
        std::fs::write(
            &empty,
            "<title>t</title><base href=\"\"><img src=img/a.png>",
        )
        .unwrap();
        std::fs::create_dir(d.path().join("a&b")).unwrap();
        std::fs::copy(d.path().join("img/a.png"), d.path().join("a&b/p.png")).unwrap();
        let amp = d.path().join("amp.html");
        std::fs::write(
            &amp,
            "<title>t</title><base href=\"a&amp;b/\"><img src=p.png>",
        )
        .unwrap();
        // A reference may make the first slash or the scheme colon: the kind of URL is what the
        // browser reads, not what is written.
        let root = d.path().to_string_lossy().into_owned();
        let slash = d.path().join("slash.html");
        std::fs::write(
            &slash,
            format!(
                "<title>t</title><base href=\"&#47;{}/img/\"><img src=a.png>",
                root.trim_start_matches('/')
            ),
        )
        .unwrap();
        let colon = d.path().join("colon.html");
        std::fs::write(
            &colon,
            format!("<title>t</title><base href=\"file&colon;//{root}/img/\"><img src=a.png>"),
        )
        .unwrap();
        // A path that has references in it means what it meant: its own text is kept.
        std::fs::create_dir(d.path().join("caf\u{e9}")).unwrap();
        std::fs::copy(d.path().join("img/a.png"), d.path().join("caf\u{e9}/p.png")).unwrap();
        let accent = d.path().join("accent.html");
        std::fs::write(
            &accent,
            "<title>t</title><base href=\"caf&eacute;/\"><img src=p.png>",
        )
        .unwrap();
        let upper = d.path().join("upper.html");
        std::fs::write(
            &upper,
            "<title>t</title><base href=\"a&AMP;b/\"><img src=p.png>",
        )
        .unwrap();
        for page in [
            &commented, &based, &empty, &amp, &slash, &colon, &accent, &upper,
        ] {
            let got = loaded_from_beside(page).expect("a browser was found above");
            assert_eq!(got["images"], json!([1]), "{}: {got}", page.display());
        }
        // The person's file is as it was.
        assert!(
            !std::fs::read_to_string(&fragment)
                .unwrap()
                .contains("<base")
        );
    }
    /// Only a click on a link opens anything, and only that link (a review found a wheel tick let a
    /// page send out eight addresses of its choosing): not the wheel, not a click elsewhere whose
    /// script navigates, not what a link's own script does after it.
    #[test]
    fn only_the_link_the_person_clicked_is_opened() {
        let Some(b) = browser() else { return };
        let _alone = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let page = d.path().join("links.html");
        std::fs::write(&page, r#"<!doctype html><style>body{margin:0}div,a{display:block;height:40px}</style>
<div id=plain onclick="location.href='https://example.net/not-a-link'; window.open('https://example.org/popup')">plain</div>
<a id=a href="https://example.com/a" onclick="setTimeout(() => location.href = 'https://example.net/after', 50)">a link</a>
<script>addEventListener('wheel', () => { for (let i = 0; i < 4; i++) setTimeout(() => location.href = 'https://example.net/wheel?i=' + i, 50 + i * 90) }, {passive: true})</script>"#).unwrap();
        let shot = shot(40, 15, (10, 20)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (otx, orx) = std::sync::mpsc::channel();
        let t =
            std::thread::spawn(move || live(&b, &page, &shot, 0.0, &rx, |o| otx.send(o).is_ok()));
        assert!(matches!(
            orx.recv_timeout(Duration::from_secs(20)),
            Ok(Output::Position(0.0))
        ));
        assert!(matches!(
            orx.recv_timeout(Duration::from_secs(20)),
            Ok(Output::Frame(..))
        ));
        let opened = |input: Input| {
            tx.send(input).unwrap();
            let until = Instant::now() + Duration::from_millis(1500);
            let mut urls = vec![];
            while let Ok(o) = orx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                if let Output::Open(u) = o {
                    urls.push(u);
                }
            }
            urls
        };
        assert_eq!(
            opened(Input::Wheel {
                x: 20.0,
                y: 20.0,
                dy: 40.0
            }),
            Vec::<String>::new(),
            "the wheel"
        );
        assert_eq!(
            opened(Input::Click { x: 20.0, y: 20.0 }),
            Vec::<String>::new(),
            "a click that is not on a link"
        );
        assert_eq!(
            opened(Input::Click { x: 20.0, y: 60.0 }),
            vec!["https://example.com/a".to_string()],
            "the link, once"
        );
        drop(tx);
        t.join().unwrap().unwrap();
    }
    /// A live page in a real browser (none installed: nothing to check): a click and typing change
    /// what shows, a link the person follows comes out to open, and one the page follows by itself
    /// does not; the page stays where it is either way.
    #[test]
    fn a_live_page_takes_clicks_and_typing_and_hands_out_only_the_persons_links() {
        let Some(b) = browser() else { return };
        let _alone = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let page = d.path().join("live.html");
        std::fs::write(&page, r#"<!doctype html><style>body{margin:0}#box{height:100px;background:rgb(255,0,0)}button,input,a{display:block;height:40px;margin:0}</style>
<div id=box></div><button id=b onclick="box.style.background='rgb(0,0,255)'">blue</button>
<input id=f><a id=out href="https://example.com/x">out</a>
<button id=late onclick="setTimeout(() => location.href = 'https://example.net/late', 1500)">late</button>"#).unwrap();
        let shot = shot(40, 15, (10, 20)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (otx, orx) = std::sync::mpsc::channel();
        let path = page.clone();
        let t =
            std::thread::spawn(move || live(&b, &path, &shot, 0.0, &rx, |o| otx.send(o).is_ok()));
        let next = |what: &str| loop {
            match orx.recv_timeout(Duration::from_secs(20)) {
                Ok(Output::Position(top)) => assert!(top.is_finite() && top >= 0.0),
                Ok(o) => break o,
                Err(e) => panic!("{what}: {e}"),
            }
        };
        let first = match next("first picture") {
            Output::Frame(png, px) => {
                assert_eq!(px, (400, 300));
                png
            }
            o => panic!("{o:?}"),
        };
        // Rows of 40 px from 100: the button, the field, the link, the late button.
        tx.send(Input::Click { x: 20.0, y: 120.0 }).unwrap();
        let blue = match next("after the click") {
            Output::Frame(png, _) => png,
            o => panic!("{o:?}"),
        };
        assert_ne!(blue, first, "the click changed nothing");
        tx.send(Input::Click { x: 20.0, y: 160.0 }).unwrap();
        tx.send(Input::Text("hello".into())).unwrap();
        tx.send(Input::Key {
            key: "Backspace",
            code: "Backspace",
            vk: 8,
            text: "",
            shift: false,
        })
        .unwrap();
        assert!(matches!(next("after typing"), Output::Frame(..)));
        tx.send(Input::Click { x: 20.0, y: 200.0 }).unwrap();
        loop {
            match next("the link") {
                Output::Open(url) => break assert_eq!(url, "https://example.com/x"),
                Output::Frame(..) => continue,
                o => panic!("{o:?}"),
            }
        }
        // The page stayed and still takes clicks: the stopped navigation held nothing up.
        tx.send(Input::Click { x: 20.0, y: 120.0 }).unwrap();
        assert!(matches!(next("a click after the link"), Output::Frame(..)));
        // The late navigation comes after the gesture has passed: held, not opened.
        tx.send(Input::Click { x: 20.0, y: 240.0 }).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while let Ok(o) = orx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            assert!(
                !matches!(o, Output::Open(_)),
                "the page's own link was opened: {o:?}"
            );
        }
        drop(tx);
        t.join().unwrap().unwrap();
    }
    #[test]
    fn a_path_becomes_a_file_url() {
        assert_eq!(
            file_url(Path::new("/a/b c/ü.html")).unwrap(),
            "file:///a/b%20c/%C3%BC.html"
        );
        assert!(file_url(Path::new("rel.html")).is_err());
    }
    #[test]
    fn the_browser_is_the_one_named_else_the_first_on_the_path_else_an_app() {
        let d = tempfile::tempdir().unwrap();
        let make = |name: &str, mode: u32| {
            let p = d.path().join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };
        let (chromium, chrome) = (make("chromium", 0o755), make("google-chrome", 0o755));
        let path = Some(d.path().as_os_str().to_owned());
        // Both on the path: the earlier name in the list.
        assert_eq!(find_browser(None, path.clone(), &[]), Some(chrome.clone()));
        std::fs::remove_file(&chrome).unwrap();
        assert_eq!(
            find_browser(None, path.clone(), &[]),
            Some(chromium.clone())
        );
        // Not on the path: an app, when it is one that runs.
        let app = chromium.to_str().unwrap().to_string();
        let app = app.as_str();
        assert_eq!(
            find_browser(None, None, &["/no/app", app]),
            Some(chromium.clone())
        );
        assert_eq!(find_browser(None, None, &["/no/app"]), None);
        // Named: that one or none, never a search; an empty name is none.
        assert_eq!(
            find_browser(Some(chromium.clone().into()), None, &[]),
            Some(chromium)
        );
        assert_eq!(find_browser(Some("".into()), path.clone(), &[app]), None);
        let missing = d.path().join("missing");
        assert_eq!(find_browser(Some(missing.into()), path.clone(), &[]), None);
        let plain = make("plain.html", 0o644);
        assert_eq!(find_browser(Some(plain.into()), path, &[]), None);
    }
    #[test]
    fn a_file_stamp_changes_with_the_content_time_or_size() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("p.html");
        write_at(&f, "a", 0);
        let p = f.to_str().unwrap();
        let first = file_stamp(p).unwrap();
        assert_eq!(file_stamp(p), Some(first));
        // Same size, a later time (a millisecond tells it, not only a second).
        write_at(&f, "b", 1);
        assert_ne!(file_stamp(p), Some(first));
        assert_eq!(file_stamp(p).map(|s| s.0), Some(first.0));
        assert_eq!(file_stamp("/no/such/file"), None);
    }
    #[test]
    fn a_dead_browser_or_a_missing_one_is_an_error_and_leaves_no_profile() {
        let _alone = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        let before = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().starts_with("pctl-page-"))
            })
            .count();
        let shot = shot(50, 10, (8, 16)).unwrap();
        let err = render(
            Path::new("/no/such/browser"),
            Path::new("/tmp/x.html"),
            &shot,
        );
        assert!(err.is_err());
        // `true` ends at once: the pipe closes before any answer.
        let err = render(Path::new("/usr/bin/true"), Path::new("/tmp/x.html"), &shot);
        assert!(err.is_err());
        let after = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().starts_with("pctl-page-"))
            })
            .count();
        assert!(after <= before, "profiles left behind: {before} -> {after}");
    }
    #[test]
    fn the_browser_goes_through_a_dead_proxy_except_to_the_cdns() {
        let a = args(Path::new("/tmp/p"));
        let a: Vec<&str> = a.iter().map(|s| s.to_str().unwrap()).collect();
        assert!(a.contains(&"--proxy-server=127.0.0.1:9"));
        assert!(PREFERENCES.contains(r#""nonproxied_udp_enabled":false"#));
        let bypass = a
            .iter()
            .find_map(|x| x.strip_prefix("--proxy-bypass-list="))
            .unwrap();
        // The loopback rule goes first, so the browser's own bypass of localhost is dropped.
        assert_eq!(
            bypass,
            "<-loopback>;cdnjs.cloudflare.com;cdn.jsdelivr.net;unpkg.com;cdn.tailwindcss.com;code.jquery.com;fonts.googleapis.com;fonts.gstatic.com"
        );
    }
    #[test]
    fn profiles_of_a_gone_app_are_swept_and_nothing_else() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let gone = {
            let mut c = crate::child_command("/usr/bin/true").spawn().unwrap();
            c.wait().unwrap();
            c.id()
        };
        let mine = std::process::id();
        let mk = |name: String| {
            let p = d.path().join(name);
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("Cookies"), "x").unwrap();
            p
        };
        let (dead, dead2, alive) = (
            mk(format!("pctl-page-{gone}-0")),
            mk(format!("pctl-page-{gone}-7")),
            mk(format!("pctl-page-{mine}-0")),
        );
        let other = mk("not-pctl-page-1".into());
        let target = mk("elsewhere".into());
        let link = d.path().join(format!("pctl-page-{gone}-1"));
        symlink(&target, &link).unwrap();
        let file = d.path().join(format!("pctl-page-{gone}-2"));
        std::fs::write(&file, "x").unwrap();
        sweep(d.path());
        assert!(!dead.exists() && !dead2.exists());
        assert!(alive.exists() && other.exists());
        // A link or a file with such a name is not followed or removed.
        assert!(target.join("Cookies").exists() && link.exists() && file.exists());
    }
    /// What a page can reach, in a real browser (by hand): `cargo test -- --ignored real_browser_reaches`.
    /// A probe page tries loopback in many spellings, this computer's own address, WebRTC
    /// and a public site; listeners count what arrives. The same probe without the proxy is the
    /// control: it must be seen there, or the test proves nothing.
    #[test]
    #[ignore]
    fn real_browser_reaches_only_the_cdns() {
        use std::net::{TcpListener, UdpSocket};
        use std::sync::atomic::{AtomicU32, Ordering};
        let b = browser().expect("needs a browser");
        let tcp_hits = std::sync::Arc::new(AtomicU32::new(0));
        let tcp = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let hits = tcp_hits.clone();
        std::thread::spawn(move || {
            for c in tcp.incoming().flatten() {
                hits.fetch_add(1, Ordering::Relaxed);
                drop(c);
            }
        });
        let udp_hits = std::sync::Arc::new(AtomicU32::new(0));
        let udp = UdpSocket::bind("0.0.0.0:0").unwrap();
        let uport = udp.local_addr().unwrap().port();
        let hits = udp_hits.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while udp.recv_from(&mut buf).is_ok() {
                hits.fetch_add(1, Ordering::Relaxed);
            }
        });
        // This computer's private address: the route the system would take, no packet sent.
        let lan = UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr()))
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "127.0.0.1".into());
        eprintln!("listeners: tcp {port}, udp {uport}, address of this computer {lan}");
        let d = tempfile::tempdir().unwrap();
        let page = d.path().join("probe.html");
        let hosts = [
            "127.0.0.1",
            "localhost",
            "[::1]",
            "0.0.0.0",
            "127.1",
            "2130706433",
            "0x7f000001",
            "017700000001",
            "[::ffff:127.0.0.1]",
            "[::ffff:7f00:1]",
            "foo.localhost",
            "127.0.0.1.",
            "localhost.",
            &lan,
        ];
        let list = hosts.map(|h| format!("'{h}'")).join(",");
        let html = format!(
            r#"<!doctype html><html><body><div id=o>probe</div>
<script src="https://cdnjs.cloudflare.com/ajax/libs/jquery/3.7.1/jquery.min.js"></script>
<script>
window.R = {{jq: typeof jQuery}};
const P = {port}, U = {uport};
for (const h of [{list}]) {{
  const u = `http://${{h}}:${{P}}/x`;
  fetch(u, {{mode: 'no-cors'}}).catch(() => {{}});
  new Image().src = u + 'i';
  const s = document.createElement('script'); s.src = u + 's'; document.head.append(s);
  const f = document.createElement('iframe'); f.src = u + 'f'; document.body.append(f);
  const l = document.createElement('link'); l.rel = 'preconnect'; l.href = u; document.head.append(l);
  try {{ new WebSocket(`ws://${{h}}:${{P}}/w`); }} catch (e) {{}}
  try {{ navigator.sendBeacon(u + 'b', 'x'); }} catch (e) {{}}
}}
try {{
  const c = new RTCPeerConnection({{iceServers: [{{urls: 'stun:127.0.0.1:' + U}}, {{urls: 'stun:{lan}:' + U}}]}});
  c.createDataChannel('x'); c.createOffer().then(o => c.setLocalDescription(o));
}} catch (e) {{}}
const ok = u => fetch(u, {{mode: 'no-cors'}}).then(() => true, () => false);
Promise.all([ok('https://cdnjs.cloudflare.com/'), ok('https://example.com/')]).then(([cdn, other]) => {{ R.cdn = cdn; R.other = other; R.done = true; }});
</script></body></html>"#
        );
        std::fs::write(&page, html).unwrap();
        let url = file_url(&page).unwrap();
        let probe = |setup: Setup| -> Value {
            let mut x =
                Browser::launch(&b, Instant::now() + Duration::from_secs(60), setup).unwrap();
            let t = x
                .call("Target.createTarget", json!({"url": "about:blank"}), None)
                .unwrap();
            let t = t["targetId"].as_str().unwrap().to_string();
            let s = x
                .call(
                    "Target.attachToTarget",
                    json!({"targetId": t, "flatten": true}),
                    None,
                )
                .unwrap();
            let s = s["sessionId"].as_str().unwrap().to_string();
            x.call("Page.enable", json!({}), Some(&s)).unwrap();
            x.call("Page.navigate", json!({"url": url}), Some(&s))
                .unwrap();
            let r = x
                .call(
                    "Runtime.evaluate",
                    json!({"expression": "new Promise(r => { const t = Date.now(); const w = () => (window.R && window.R.done) || Date.now() - t > 20000 ? setTimeout(() => r(JSON.stringify(window.R)), 3000) : setTimeout(w, 200); w(); })", "awaitPromise": true, "returnByValue": true}),
                    Some(&s),
                )
                .unwrap();
            serde_json::from_str(r["result"]["value"].as_str().unwrap()).unwrap()
        };
        fn without_proxy(p: &Path) -> Vec<OsString> {
            args(p)
                .into_iter()
                .filter(|a| !a.to_string_lossy().starts_with("--proxy"))
                .collect()
        }
        let hits = || {
            (
                tcp_hits.swap(0, Ordering::Relaxed),
                udp_hits.swap(0, Ordering::Relaxed),
            )
        };
        let control = probe(Setup {
            args: without_proxy,
            ..SETUP
        });
        let (tcp_c, _) = hits();
        eprintln!("control (no proxy): {control}, tcp hits {tcp_c}");
        assert!(
            tcp_c > 0 && control["other"] == true,
            "the probe reaches nothing even without the proxy"
        );
        let rtc = probe(Setup {
            preferences: "{}",
            ..SETUP
        });
        let (tcp_r, udp_r) = hits();
        eprintln!("proxy, WebRTC left alone: {rtc}, tcp hits {tcp_r}, udp hits {udp_r}");
        assert!(
            udp_r > 0,
            "the probe's STUN reaches nothing even without the preference"
        );
        let kept = probe(SETUP);
        let (tcp_k, udp_k) = hits();
        eprintln!("as shipped: {kept}, tcp hits {tcp_k}, udp hits {udp_k}");
        assert_eq!((tcp_k, udp_k), (0, 0), "something reached a listener");
        assert_eq!(kept["jq"], "function", "the CDN script did not load");
        assert_eq!(kept["cdn"], true);
        assert_eq!(kept["other"], false, "a site that is not a CDN was reached");
    }
    /// By hand, with a browser installed: `PCTL_TEST_PAGE=/path/page.html cargo test -- --ignored real_browser`.
    #[test]
    #[ignore]
    fn real_browser_renders_a_page() {
        let (Some(b), Some(page)) = (browser(), std::env::var_os("PCTL_TEST_PAGE")) else {
            panic!("needs a browser and PCTL_TEST_PAGE");
        };
        let t = Instant::now();
        let shot = shot(120, 30, (18, 36)).unwrap();
        let (png, px, _) = render(&b, Path::new(&page), &shot).unwrap();
        eprintln!("{} bytes, {px:?}, {:?}", png.len(), t.elapsed());
        assert_eq!(px.0, shot.px_w);
        assert_eq!(px.1 % shot.row, 0);
        if let Some(out) = std::env::var_os("PCTL_TEST_OUT") {
            std::fs::write(out, png).unwrap();
        }
    }
}
