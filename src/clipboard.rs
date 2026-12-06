//! The image on the clipboard of the computer this runs on. The app reads it (to send it to another
//! computer) and the bridge writes it (for an agent there that reads its own clipboard).
//!
//! Test seams: `PCTL_CLIP_READ` (a shell command that prints a PNG on stdout) and `PCTL_CLIP_WRITE`
//! (one that reads a PNG on stdin) stand in for the platform commands when set. Tests use them so
//! that no real clipboard is touched. `PCTL_CLIP_WRITE_TEXT` does the same for `write_text`,
//! `PCTL_CLIP_WRITE_PRIMARY` for the PRIMARY selection that a copy also sets on Linux, and
//! `PCTL_CLIP_READ_PRIMARY` / `PCTL_CLIP_READ_TEXT` for `read_text` (what a middle click pastes).
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The largest image, in PNG bytes, either side takes.
pub const MAX_IMAGE: usize = 20 << 20;
/// A read of the clipboard that takes longer is given up; a write gets longer for a big image.
const READ_WITHIN: Duration = Duration::from_secs(2);
const WRITE_WITHIN: Duration = Duration::from_secs(10);
/// Copied text is short and the app waits for the command, so it gets less time than an image.
const TEXT_WITHIN: Duration = Duration::from_secs(2);
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&PNG_SIGNATURE)
}

fn sh(script: std::ffi::OsString) -> Command {
    let mut c = crate::child_command("sh");
    c.arg("-c").arg(script);
    c
}

/// The PNG on the clipboard here, or None when there is none (or no tool to ask). Err: it took too
/// long, or the image is over `MAX_IMAGE`.
pub fn read_image() -> Result<Option<Vec<u8>>> {
    let mut hex = false;
    let cmd = if let Some(script) = std::env::var_os("PCTL_CLIP_READ") {
        sh(script)
    } else if cfg!(target_os = "macos") {
        hex = true;
        let mut c = crate::child_command("osascript");
        c.args(["-e", "the clipboard as «class PNGf»"]);
        c
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut c = crate::child_command("wl-paste");
        c.args(["--type", "image/png"]);
        c
    } else if std::env::var_os("DISPLAY").is_some() {
        let mut c = crate::child_command("xclip");
        c.args(["-selection", "clipboard", "-t", "image/png", "-o"]);
        c
    } else {
        return Ok(None);
    };
    // osascript prints each byte as two hex digits.
    let cap = if hex { 2 * MAX_IMAGE + 64 } else { MAX_IMAGE };
    let Some(out) = output_within(cmd, cap, READ_WITHIN)? else {
        return Ok(None);
    };
    let png = if hex {
        parse_pngf(&String::from_utf8_lossy(&out))
    } else {
        Some(out)
    };
    let png = png.filter(|p| is_png(p));
    ensure!(
        png.as_ref().is_none_or(|p| p.len() <= MAX_IMAGE),
        "image over {} MB",
        MAX_IMAGE >> 20
    );
    Ok(png)
}

/// The bytes inside `«data PNGf<hex>»`, which is how osascript prints a PNG.
pub fn parse_pngf(text: &str) -> Option<Vec<u8>> {
    let hex = text
        .split_once("«data PNGf")?
        .1
        .split_once('»')?
        .0
        .as_bytes();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    hex.chunks(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(p[1])?))
        .collect()
}

/// Put the PNG in `file` on the clipboard here.
pub fn write_image(file: &Path) -> Result<()> {
    let mut by_arg = false;
    let mut cmd = if let Some(script) = std::env::var_os("PCTL_CLIP_WRITE") {
        sh(script)
    } else if cfg!(target_os = "macos") {
        by_arg = true;
        let mut c = crate::child_command("osascript");
        c.args([
            "-e",
            "on run argv",
            "-e",
            "set the clipboard to (read (POSIX file (item 1 of argv)) as «class PNGf»)",
            "-e",
            "end run",
        ]);
        c.arg(file);
        c
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut c = crate::child_command("wl-copy");
        c.args(["--type", "image/png"]);
        c
    } else if std::env::var_os("DISPLAY").is_some() {
        let mut c = crate::child_command("xclip");
        c.args(["-selection", "clipboard", "-t", "image/png", "-i"]);
        c
    } else {
        bail!("no clipboard tool here (needs macOS, wl-copy or xclip)");
    };
    let stdin = if by_arg {
        Stdio::null()
    } else {
        File::open(file)?.into()
    };
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("could not start the clipboard command")?;
    match wait_within(&mut child, WRITE_WITHIN)? {
        status if status.success() => Ok(()),
        status => bail!("the clipboard command failed ({status})"),
    }
}

/// The command that puts text on this computer's clipboard, by environment: `wl-copy` under
/// Wayland, else `xclip` or `xsel` under X. `has` says whether a command is installed.
fn text_tool(
    macos: bool,
    wayland: bool,
    x11: bool,
    has: impl Fn(&str) -> bool,
) -> Option<(&'static str, &'static [&'static str])> {
    if macos {
        return Some(("pbcopy", &[]));
    }
    if wayland && has("wl-copy") {
        return Some(("wl-copy", &[]));
    }
    if x11 && has("xclip") {
        return Some(("xclip", &["-selection", "clipboard", "-i"]));
    }
    (x11 && has("xsel")).then_some(("xsel", &["-ib"]))
}

/// The command that puts text on the PRIMARY selection (what a middle click pastes in X and
/// Wayland terminals); macOS has none.
fn primary_tool(
    wayland: bool,
    x11: bool,
    has: impl Fn(&str) -> bool,
) -> Option<(&'static str, &'static [&'static str])> {
    if wayland && has("wl-copy") {
        return Some(("wl-copy", &["--primary"]));
    }
    if x11 && has("xclip") {
        return Some(("xclip", &["-selection", "primary", "-i"]));
    }
    (x11 && has("xsel")).then_some(("xsel", &["-ip"]))
}

/// The commands that print the text to paste, in the order tried: on Linux PRIMARY, then the
/// clipboard; on macOS the clipboard.
fn read_tools(
    macos: bool,
    wayland: bool,
    x11: bool,
    has: impl Fn(&str) -> bool,
) -> Vec<(&'static str, &'static [&'static str])> {
    if macos {
        return vec![("pbpaste", &[])];
    }
    if wayland && has("wl-paste") {
        return vec![
            ("wl-paste", &["--primary", "--no-newline"]),
            ("wl-paste", &["--no-newline"]),
        ];
    }
    if x11 && has("xclip") {
        return vec![
            ("xclip", &["-selection", "primary", "-o"]),
            ("xclip", &["-selection", "clipboard", "-o"]),
        ];
    }
    if x11 && has("xsel") {
        return vec![("xsel", &["-op"]), ("xsel", &["-ob"])];
    }
    vec![]
}

fn on_path(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            std::fs::metadata(dir.join(name))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// A copy longer than this is refused: an OSC 52 sequence this size is more than a terminal reads.
pub const MAX_COPY: usize = 100_000;

/// Put `text` on the clipboard of the computer this runs on, waiting at most `TEXT_WITHIN`. Err:
/// there is no tool (or no display) here, or the tool failed or was too slow.
pub fn write_text(text: &str) -> Result<()> {
    let cmd = if let Some(script) = std::env::var_os("PCTL_CLIP_WRITE_TEXT") {
        sh(script)
    } else {
        let (name, args) = text_tool(
            cfg!(target_os = "macos"),
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            std::env::var_os("DISPLAY").is_some(),
            on_path,
        )
        .ok_or_else(|| anyhow!("no clipboard tool here (needs pbcopy, wl-copy, xclip or xsel)"))?;
        let mut c = crate::child_command(name);
        c.args(args);
        c
    };
    pipe_text(cmd, text)
}

/// Put `text` on the PRIMARY selection too, so a middle click elsewhere pastes it. Err: no tool
/// (macOS has no such selection) or the tool failed.
pub fn write_primary(text: &str) -> Result<()> {
    let cmd = if let Some(script) = std::env::var_os("PCTL_CLIP_WRITE_PRIMARY") {
        sh(script)
    } else {
        let (name, args) = primary_tool(
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            std::env::var_os("DISPLAY").is_some(),
            on_path,
        )
        .ok_or_else(|| anyhow!("no PRIMARY selection tool here (needs wl-copy, xclip or xsel)"))?;
        let mut c = crate::child_command(name);
        c.args(args);
        c
    };
    pipe_text(cmd, text)
}

fn pipe_text(mut cmd: Command, text: &str) -> Result<()> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("could not start the clipboard command")?;
    let mut stdin = child.stdin.take().context("stdin is piped")?;
    let text = text.to_owned();
    // Not joined: a command that never reads must not hold the caller; it dies at the deadline.
    thread::spawn(move || {
        let _ = stdin.write_all(text.as_bytes());
    });
    match wait_within(&mut child, TEXT_WITHIN)? {
        status if status.success() => Ok(()),
        status => bail!("the clipboard command failed ({status})"),
    }
}

/// The text a middle click pastes: PRIMARY on Linux, and the clipboard when PRIMARY is empty or
/// there is none; the clipboard on macOS. None: nothing to paste. Err: the tool was too slow or
/// the text is over `MAX_COPY`.
pub fn read_text() -> Result<Option<String>> {
    let mut cmds: Vec<Command> = ["PCTL_CLIP_READ_PRIMARY", "PCTL_CLIP_READ_TEXT"]
        .iter()
        .filter_map(|k| std::env::var_os(k).map(sh))
        .collect();
    if cmds.is_empty() {
        cmds = read_tools(
            cfg!(target_os = "macos"),
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            std::env::var_os("DISPLAY").is_some(),
            on_path,
        )
        .into_iter()
        .map(|(name, args)| {
            let mut c = crate::child_command(name);
            c.args(args);
            c
        })
        .collect();
    }
    for cmd in cmds {
        let out = output_within(cmd, MAX_COPY, READ_WITHIN)
            .map_err(|_| anyhow!("the clipboard text is too long or did not come in time"))?;
        if let Some(out) = out {
            let text = String::from_utf8_lossy(&out).into_owned();
            if !text.is_empty() {
                return Ok(Some(text));
            }
        }
    }
    Ok(None)
}

/// Copy at the person's desktop, or send only to a terminal known to handle OSC 52.
pub(crate) fn copy_text(text: &str) -> Result<CopyWay> {
    ensure!(text.len() < MAX_COPY, "selection too long to copy");
    let local = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .all(|key| std::env::var_os(key).is_none_or(|v| v.is_empty()));
    let way = CopyWay::from_env(local && write_text(text).is_ok());
    // A copy also fills PRIMARY (a middle click pastes it elsewhere); there is none on macOS.
    if local {
        let _ = write_primary(text);
    }
    // Unsupported terminals can render an overlong OSC payload as ordinary text.
    if way.send_osc52() {
        let mut out = std::io::stdout();
        out.write_all(mdv::reader::osc52(text).as_bytes())
            .and_then(|()| out.flush())
            .context("could not write clipboard sequence")?;
    }
    Ok(way)
}

/// Terminals whose documentation says an OSC 52 write reaches the clipboard by default. iTerm2 is
/// not one: it asks the person to allow it first.
fn honours_osc52(program: &str, term: &str) -> bool {
    ["ghostty", "WezTerm"].contains(&program)
        || ["xterm-ghostty", "xterm-kitty", "alacritty"].contains(&term)
}

/// What the terminal is known to do with an OSC 52 write.
pub struct CopyWay {
    /// `write_text` put the text on the clipboard.
    pub command_ok: bool,
    /// The terminal is one known to turn OSC 52 into a clipboard.
    pub honours_osc52: bool,
    /// The terminal is a VTE one (MATE Terminal, GNOME Terminal), which ignores OSC 52.
    pub vte: bool,
}

impl CopyWay {
    pub fn from_env(command_ok: bool) -> Self {
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        CopyWay {
            command_ok,
            honours_osc52: honours_osc52(&var("TERM_PROGRAM"), &var("TERM")),
            vte: std::env::var_os("VTE_VERSION").is_some(),
        }
    }

    pub fn send_osc52(&self) -> bool {
        !self.command_ok && self.honours_osc52 && !self.vte
    }

    /// The status line after a copy of `count` characters: only a copy that is known to have
    /// landed says "Copied". The status line cuts a notice at the window edge, so these are short.
    pub fn status(&self, count: usize) -> String {
        if self.command_ok {
            format!("Copied {count} characters")
        } else if self.send_osc52() {
            format!("Sent {count} characters to terminal clipboard (unconfirmed)")
        } else if self.vte {
            "This terminal ignores copying: Shift+drag, then ctrl+shift+c".into()
        } else {
            "Clipboard unavailable here; Shift+drag, then use your terminal's Copy".into()
        }
    }
}

/// Bounded stdout of a successful command. None: missing, failed or empty output.
/// Timeout or output over `cap` is an error; the command is killed and reaped.
pub(crate) fn output_within(
    mut cmd: Command,
    cap: usize,
    within: Duration,
) -> Result<Option<Vec<u8>>> {
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("could not start the clipboard command"),
    };
    let mut stdout = child.stdout.take().context("stdout is piped")?;
    let (tx, rx) = mpsc::channel();
    // Not joined: a grandchild that keeps the pipe open must not hold the caller.
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = tx.send(
            stdout
                .by_ref()
                .take(cap as u64 + 1)
                .read_to_end(&mut buf)
                .map(|_| buf),
        );
    });
    let result = (|| -> Result<Option<Vec<u8>>> {
        let buf = rx
            .recv_timeout(within)
            .map_err(|_| anyhow!("the clipboard did not answer in time"))??;
        ensure!(buf.len() <= cap, "image over {} MB", MAX_IMAGE >> 20);
        let status = wait_within(&mut child, within)?;
        Ok((status.success() && !buf.is_empty()).then_some(buf))
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Wait for `child` at most `within`; a child still running then is killed and reaped.
pub(crate) fn wait_within(child: &mut Child, within: Duration) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("the clipboard command did not finish in time");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SHORT: Duration = Duration::from_millis(300);

    #[test]
    fn osascript_hex_becomes_bytes() {
        let png = parse_pngf("«data PNGf89504E470D0A1A0A00ff»\n").expect("hex");
        assert_eq!(png, [0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 255]);
        assert!(is_png(&png));
        assert_eq!(parse_pngf("«data PNGf»"), Some(vec![]));
        assert_eq!(parse_pngf("«data PNGf8»"), None, "odd number of digits");
        assert_eq!(parse_pngf("«data PNGf8G»"), None, "not hex");
        assert_eq!(parse_pngf("«data PNGf89"), None, "no closing mark");
        assert_eq!(parse_pngf("«data TIFF89»"), None);
        assert_eq!(parse_pngf(""), None);
    }

    #[test]
    fn a_png_needs_its_signature() {
        assert!(!is_png(b""));
        assert!(!is_png(&PNG_SIGNATURE[..7]));
        assert!(!is_png(b"GIF89a-not-a-png"));
    }

    #[test]
    fn output_is_returned_only_for_a_success_with_content() {
        let got = output_within(sh("printf abc".into()), 10, SHORT).expect("runs");
        assert_eq!(got.as_deref(), Some(&b"abc"[..]));
        assert_eq!(
            output_within(sh("exit 1".into()), 10, SHORT).expect("runs"),
            None
        );
        assert_eq!(
            output_within(sh("true".into()), 10, SHORT).expect("runs"),
            None
        );
        let missing = crate::child_command("pctl-no-such-clipboard-tool");
        assert_eq!(output_within(missing, 10, SHORT).expect("runs"), None);
    }

    #[test]
    fn output_over_the_cap_is_an_error() {
        let e = output_within(sh("printf 0123456789ABC; sleep 30".into()), 10, SHORT)
            .expect_err("over the cap");
        assert!(e.to_string().contains("over"), "{e:#}");
    }

    #[test]
    fn a_grandchild_holding_the_pipe_cannot_hold_the_caller() {
        let started = Instant::now();
        let e =
            output_within(sh("sleep 30 & echo x; wait".into()), 10, SHORT).expect_err("never ends");
        assert!(e.to_string().contains("in time"), "{e:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn an_exited_command_with_inherited_stdout_is_bounded() {
        let started = Instant::now();
        assert!(output_within(sh("sleep 2 & printf x".into()), 10, SHORT).is_err());
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "an exited helper's descendant kept stdout open"
        );
    }

    #[test]
    fn a_copy_also_sets_primary_where_there_is_one_and_a_paste_tries_primary_first() {
        let all = |_: &str| true;
        let only = |n: &'static str| move |c: &str| c == n;
        assert_eq!(
            primary_tool(true, true, all),
            Some(("wl-copy", &["--primary"][..]))
        );
        assert_eq!(
            primary_tool(false, true, all),
            Some(("xclip", &["-selection", "primary", "-i"][..]))
        );
        assert_eq!(
            primary_tool(false, true, only("xsel")),
            Some(("xsel", &["-ip"][..]))
        );
        assert_eq!(primary_tool(false, false, all), None, "no display");
        assert_eq!(
            primary_tool(true, false, only("xclip")),
            None,
            "wayland without wl-copy"
        );
        // macOS has no PRIMARY: the clipboard is what a middle click pastes.
        assert_eq!(
            read_tools(true, false, false, |_| false),
            [("pbpaste", &[][..])]
        );
        assert_eq!(
            read_tools(false, true, true, all),
            [
                ("wl-paste", &["--primary", "--no-newline"][..]),
                ("wl-paste", &["--no-newline"][..])
            ],
            "PRIMARY first, then the clipboard"
        );
        assert_eq!(
            read_tools(false, false, true, all),
            [
                ("xclip", &["-selection", "primary", "-o"][..]),
                ("xclip", &["-selection", "clipboard", "-o"][..])
            ]
        );
        assert_eq!(
            read_tools(false, false, true, only("xsel")),
            [("xsel", &["-op"][..]), ("xsel", &["-ob"][..])]
        );
        assert!(read_tools(false, false, false, all).is_empty());
    }

    #[test]
    fn the_text_tool_follows_the_environment() {
        let all = |_: &str| true;
        let only = |n: &'static str| move |c: &str| c == n;
        assert_eq!(
            text_tool(true, false, false, |_| false).map(|t| t.0),
            Some("pbcopy")
        );
        assert_eq!(
            text_tool(false, true, true, all).map(|t| t.0),
            Some("wl-copy")
        );
        assert_eq!(
            text_tool(false, false, true, all).map(|t| t.0),
            Some("xclip")
        );
        assert_eq!(
            text_tool(false, false, true, only("xsel")).map(|t| t.0),
            Some("xsel")
        );
        // Wayland without wl-copy still reaches X clipboards through XWayland.
        assert_eq!(
            text_tool(false, true, true, only("xclip")).map(|t| t.0),
            Some("xclip")
        );
        assert_eq!(
            text_tool(false, true, false, only("xclip")),
            None,
            "no DISPLAY"
        );
        assert_eq!(
            text_tool(false, false, false, all),
            None,
            "no display at all"
        );
        assert_eq!(text_tool(false, false, true, |_| false), None, "no tool");
    }

    #[test]
    fn only_terminals_that_copy_by_default_count_as_honouring_osc52() {
        assert!(honours_osc52("ghostty", "xterm-ghostty"));
        assert!(honours_osc52("", "xterm-kitty"));
        assert!(honours_osc52("WezTerm", "xterm-256color"));
        assert!(
            !honours_osc52("iTerm.app", "xterm-256color"),
            "off until allowed"
        );
        assert!(!honours_osc52("", "xterm-256color"));
        assert!(
            !honours_osc52("tmux", "screen-256color"),
            "a multiplexer says nothing of the terminal behind it"
        );
    }

    #[test]
    fn the_copy_status_says_only_what_is_known() {
        let way = |command_ok, honours_osc52, vte| CopyWay {
            command_ok,
            honours_osc52,
            vte,
        };
        assert_eq!(way(true, false, true).status(5), "Copied 5 characters");
        assert_eq!(
            way(false, true, false).status(5),
            "Sent 5 characters to terminal clipboard (unconfirmed)"
        );
        for command in [false, true] {
            for supported in [false, true] {
                for vte in [false, true] {
                    assert_eq!(
                        way(command, supported, vte).send_osc52(),
                        !command && supported && !vte
                    );
                }
            }
        }
        assert_eq!(
            way(false, false, true).status(5),
            "This terminal ignores copying: Shift+drag, then ctrl+shift+c"
        );
        let unknown = way(false, false, false).status(5);
        assert!(
            unknown.starts_with("Clipboard unavailable") && unknown.contains("Shift+drag"),
            "{unknown}"
        );
    }

    #[test]
    fn written_text_reaches_the_command_and_a_stuck_command_is_cut_off() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = dir.path().join("out");
        // Env is process-wide: this is the only test that sets the seam.
        // SAFETY: no other test reads or writes this variable.
        unsafe { std::env::set_var("PCTL_CLIP_WRITE_TEXT", format!("cat > {}", out.display())) };
        let big = "한글 line\n".repeat(10_000);
        write_text(&big).expect("written");
        assert_eq!(std::fs::read_to_string(&out).expect("read"), big);
        unsafe { std::env::set_var("PCTL_CLIP_WRITE_TEXT", "exit 3") };
        assert!(write_text("x").is_err(), "a failing command is an error");
        unsafe { std::env::set_var("PCTL_CLIP_WRITE_TEXT", "sleep 30") };
        let started = Instant::now();
        assert!(write_text(&big).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cut off at the deadline"
        );
        unsafe { std::env::remove_var("PCTL_CLIP_WRITE_TEXT") };
    }

    #[test]
    fn a_write_command_gets_the_file_on_stdin() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, b"png-bytes").expect("write");
        let mut c = sh(format!("cat > {}", to.display()).into());
        c.stdin(File::open(&from).expect("open"));
        let mut child = c.spawn().expect("spawn");
        assert!(
            wait_within(&mut child, Duration::from_secs(5))
                .expect("ends")
                .success()
        );
        assert_eq!(std::fs::read(&to).expect("read"), b"png-bytes");
        let mut slow = sh("sleep 30".into()).spawn().expect("spawn");
        assert!(
            wait_within(&mut slow, SHORT).is_err(),
            "killed at the deadline"
        );
        assert!(slow.try_wait().expect("reaped").is_some());
    }
}
