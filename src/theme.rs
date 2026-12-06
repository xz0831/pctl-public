//! Viewer-local appearance. No agent status, input, or identity decisions.
pub mod custom;

use crate::{Core, atomic_json};
use anyhow::{Result, ensure};
use ratatui::style::{Color, Style};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ThemeName {
    #[default]
    Portal,
    // Portal kept dark or light whatever this device's appearance is (no `///`: clap would print it in every --help).
    #[serde(rename = "portal-dark")]
    PortalDark,
    #[serde(rename = "portal-light")]
    PortalLight,
    Garage,
    Nebula,
    Void,
    Lab,
    Classic,
    Mono,
}
impl ThemeName {
    pub const ALL: [ThemeName; 9] = [
        Self::Portal,
        Self::PortalDark,
        Self::PortalLight,
        Self::Garage,
        Self::Nebula,
        Self::Void,
        Self::Lab,
        Self::Classic,
        Self::Mono,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Portal => "PORTAL",
            Self::PortalDark => "PORTAL DARK",
            Self::PortalLight => "PORTAL LIGHT",
            Self::Garage => "GARAGE",
            Self::Nebula => "NEBULA",
            Self::Void => "VOID",
            Self::Lab => "LAB",
            Self::Classic => "CLASSIC",
            Self::Mono => "MONO",
        }
    }
    /// One line for the theme picker.
    pub fn about(self) -> &'static str {
        match self {
            Self::Portal => "green; light or dark with this device",
            Self::PortalDark => "green, dark on this device",
            Self::PortalLight => "green, light on this device",
            Self::Garage => "amber workbench; the real science happens next to the lawnmower",
            Self::Nebula => "pink and violet, mildly radioactive",
            Self::Void => "deep blue; stare long enough and it asks for a code review",
            Self::Lab => "light, for people whose lab has windows",
            Self::Classic => "your terminal's own colours, untouched",
            Self::Mono => "no colour at all; very serious, very brave",
        }
    }
    /// The name to type and to store: `portal`, `portal-dark`, `garage` …
    pub fn name(self) -> String {
        self.label().to_ascii_lowercase().replace(' ', "-")
    }
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|t| t.name() == name.to_ascii_lowercase())
    }
    pub fn palette(self) -> Palette {
        match self {
            Self::PortalLight => portal_light(self),
            Self::Portal | Self::PortalDark => Palette {
                name: self,
                bg: Color::Rgb(10, 19, 17),
                panel: Color::Rgb(16, 29, 24),
                raised: Color::Rgb(24, 42, 34),
                text: Color::Rgb(229, 239, 218),
                muted: Color::Rgb(143, 168, 150),
                border: Color::Rgb(50, 85, 63),
                accent: Color::Rgb(183, 244, 94),
                cyan: Color::Rgb(99, 213, 208),
                warn: Color::Rgb(245, 199, 107),
                danger: Color::Rgb(255, 136, 120),
                ink: Color::Rgb(12, 25, 16),
                term_bg: Color::Rgb(13, 23, 20),
                term_fg: Color::Rgb(219, 231, 210),
                ansi: Some([
                    Color::Rgb(22, 35, 29),
                    Color::Rgb(255, 122, 107),
                    Color::Rgb(159, 227, 90),
                    Color::Rgb(242, 199, 107),
                    Color::Rgb(95, 179, 217),
                    Color::Rgb(199, 146, 234),
                    Color::Rgb(99, 213, 208),
                    Color::Rgb(207, 220, 200),
                    Color::Rgb(58, 84, 70),
                    Color::Rgb(255, 155, 143),
                    Color::Rgb(196, 245, 122),
                    Color::Rgb(255, 217, 143),
                    Color::Rgb(134, 203, 234),
                    Color::Rgb(219, 170, 242),
                    Color::Rgb(142, 230, 225),
                    Color::Rgb(240, 247, 234),
                ]),
            },
            Self::Garage => Palette {
                name: self,
                bg: Color::Rgb(23, 19, 15),
                panel: Color::Rgb(33, 27, 22),
                raised: Color::Rgb(48, 40, 31),
                text: Color::Rgb(236, 226, 210),
                muted: Color::Rgb(168, 152, 130),
                border: Color::Rgb(86, 72, 56),
                accent: Color::Rgb(255, 176, 59),
                cyan: Color::Rgb(110, 200, 190),
                warn: Color::Rgb(255, 214, 102),
                danger: Color::Rgb(255, 120, 96),
                ink: Color::Rgb(28, 20, 10),
                term_bg: Color::Rgb(27, 22, 18),
                term_fg: Color::Rgb(230, 220, 203),
                ansi: Some([
                    Color::Rgb(42, 34, 27),
                    Color::Rgb(232, 103, 79),
                    Color::Rgb(168, 198, 108),
                    Color::Rgb(240, 178, 71),
                    Color::Rgb(111, 166, 201),
                    Color::Rgb(196, 138, 192),
                    Color::Rgb(110, 200, 190),
                    Color::Rgb(216, 204, 184),
                    Color::Rgb(90, 76, 62),
                    Color::Rgb(255, 138, 112),
                    Color::Rgb(195, 220, 138),
                    Color::Rgb(255, 205, 107),
                    Color::Rgb(146, 194, 224),
                    Color::Rgb(219, 166, 214),
                    Color::Rgb(148, 221, 212),
                    Color::Rgb(247, 239, 226),
                ]),
            },
            Self::Nebula => Palette {
                name: self,
                bg: Color::Rgb(20, 15, 30),
                panel: Color::Rgb(28, 21, 42),
                raised: Color::Rgb(42, 31, 62),
                text: Color::Rgb(234, 226, 250),
                muted: Color::Rgb(160, 146, 190),
                border: Color::Rgb(78, 60, 110),
                accent: Color::Rgb(255, 110, 199),
                cyan: Color::Rgb(120, 220, 255),
                warn: Color::Rgb(255, 210, 120),
                danger: Color::Rgb(255, 110, 130),
                ink: Color::Rgb(30, 10, 30),
                term_bg: Color::Rgb(24, 18, 42),
                term_fg: Color::Rgb(228, 220, 246),
                ansi: Some([
                    Color::Rgb(38, 29, 56),
                    Color::Rgb(255, 110, 130),
                    Color::Rgb(143, 224, 168),
                    Color::Rgb(255, 210, 120),
                    Color::Rgb(122, 162, 255),
                    Color::Rgb(255, 110, 199),
                    Color::Rgb(120, 220, 255),
                    Color::Rgb(214, 205, 239),
                    Color::Rgb(78, 60, 110),
                    Color::Rgb(255, 148, 164),
                    Color::Rgb(176, 240, 196),
                    Color::Rgb(255, 226, 158),
                    Color::Rgb(163, 192, 255),
                    Color::Rgb(255, 158, 219),
                    Color::Rgb(165, 232, 255),
                    Color::Rgb(246, 241, 255),
                ]),
            },
            Self::Void => Palette {
                name: self,
                bg: Color::Rgb(11, 17, 30),
                panel: Color::Rgb(16, 24, 42),
                raised: Color::Rgb(25, 37, 62),
                text: Color::Rgb(220, 232, 250),
                muted: Color::Rgb(140, 160, 190),
                border: Color::Rgb(48, 68, 105),
                accent: Color::Rgb(92, 214, 255),
                cyan: Color::Rgb(130, 240, 210),
                warn: Color::Rgb(255, 206, 110),
                danger: Color::Rgb(255, 120, 130),
                ink: Color::Rgb(6, 20, 31),
                term_bg: Color::Rgb(14, 21, 36),
                term_fg: Color::Rgb(214, 226, 244),
                ansi: Some([
                    Color::Rgb(24, 35, 58),
                    Color::Rgb(255, 120, 130),
                    Color::Rgb(127, 224, 160),
                    Color::Rgb(255, 206, 110),
                    Color::Rgb(92, 156, 255),
                    Color::Rgb(196, 155, 255),
                    Color::Rgb(92, 214, 255),
                    Color::Rgb(205, 216, 234),
                    Color::Rgb(58, 77, 114),
                    Color::Rgb(255, 154, 162),
                    Color::Rgb(166, 240, 192),
                    Color::Rgb(255, 224, 154),
                    Color::Rgb(140, 188, 255),
                    Color::Rgb(220, 188, 255),
                    Color::Rgb(142, 230, 255),
                    Color::Rgb(242, 247, 255),
                ]),
            },
            Self::Lab => Palette {
                name: self,
                bg: Color::Rgb(246, 248, 244),
                panel: Color::Rgb(236, 240, 233),
                raised: Color::Rgb(222, 229, 218),
                text: Color::Rgb(24, 33, 27),
                muted: Color::Rgb(95, 110, 100),
                border: Color::Rgb(190, 200, 188),
                accent: Color::Rgb(46, 125, 50),
                cyan: Color::Rgb(31, 95, 174),
                warn: Color::Rgb(176, 110, 0),
                danger: Color::Rgb(196, 40, 40),
                ink: Color::Rgb(255, 255, 255),
                term_bg: Color::Rgb(251, 252, 250),
                term_fg: Color::Rgb(28, 37, 31),
                ansi: Some([
                    Color::Rgb(28, 37, 31),
                    Color::Rgb(196, 40, 40),
                    Color::Rgb(46, 125, 50),
                    Color::Rgb(154, 106, 0),
                    Color::Rgb(31, 95, 174),
                    Color::Rgb(138, 63, 160),
                    Color::Rgb(0, 128, 140),
                    Color::Rgb(216, 221, 213),
                    Color::Rgb(95, 110, 100),
                    Color::Rgb(224, 74, 74),
                    Color::Rgb(63, 154, 68),
                    Color::Rgb(185, 134, 0),
                    Color::Rgb(63, 127, 208),
                    Color::Rgb(168, 92, 192),
                    Color::Rgb(22, 154, 166),
                    Color::Rgb(255, 255, 255),
                ]),
            },
            Self::Classic => Palette {
                name: self,
                // The terminal's own background, as in its cells: ANSI black is another colour in many profiles.
                bg: Color::Reset,
                panel: Color::Reset,
                raised: Color::Reset,
                text: Color::White,
                muted: Color::Gray,
                border: Color::DarkGray,
                accent: Color::Cyan,
                cyan: Color::LightCyan,
                warn: Color::LightYellow,
                danger: Color::LightRed,
                ink: Color::Black,
                term_bg: Color::Reset,
                term_fg: Color::Reset,
                ansi: None,
            },
            Self::Mono => Palette {
                name: self,
                bg: Color::Reset,
                panel: Color::Reset,
                raised: Color::Reset,
                text: Color::Reset,
                muted: Color::Reset,
                border: Color::Reset,
                accent: Color::Reset,
                cyan: Color::Reset,
                warn: Color::Reset,
                danger: Color::Reset,
                ink: Color::Reset,
                term_bg: Color::Reset,
                term_fg: Color::Reset,
                ansi: None,
            },
        }
    }
    /// Portal follows this device's light or dark; every other theme, Portal dark and Portal light
    /// included, stays as it is.
    pub fn device_palette(self, dark: bool) -> Palette {
        if self == Self::Portal && !dark {
            return portal_light(self);
        }
        self.palette()
    }
}
/// Portal's light page.
fn portal_light(name: ThemeName) -> Palette {
    Palette {
        name,
        bg: Color::Rgb(246, 249, 240),
        panel: Color::Rgb(236, 243, 227),
        raised: Color::Rgb(222, 234, 210),
        text: Color::Rgb(18, 33, 22),
        muted: Color::Rgb(76, 96, 80),
        border: Color::Rgb(176, 198, 166),
        accent: Color::Rgb(56, 110, 0),
        cyan: Color::Rgb(20, 100, 146),
        warn: Color::Rgb(140, 88, 0),
        danger: Color::Rgb(186, 46, 32),
        ink: Color::Rgb(255, 255, 255),
        term_bg: Color::Rgb(250, 252, 246),
        term_fg: Color::Rgb(20, 34, 25),
        ansi: Some([
            Color::Rgb(24, 38, 28),
            Color::Rgb(184, 46, 34),
            Color::Rgb(58, 116, 0),
            Color::Rgb(134, 92, 0),
            Color::Rgb(20, 100, 146),
            Color::Rgb(128, 64, 164),
            Color::Rgb(0, 112, 106),
            Color::Rgb(214, 224, 206),
            Color::Rgb(82, 102, 86),
            Color::Rgb(160, 40, 28),
            Color::Rgb(48, 100, 0),
            Color::Rgb(116, 78, 0),
            Color::Rgb(16, 86, 128),
            Color::Rgb(110, 52, 144),
            Color::Rgb(0, 96, 92),
            Color::Rgb(255, 255, 255),
        ]),
    }
}

/// Read the viewer's OS, never the computer whose sessions it shows.
pub(crate) fn system_dark() -> Option<bool> {
    if crate::web::docs::testing() {
        return std::env::var_os("PCTL_TEST_APPEARANCE")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or(Some(true), |s| appearance(&s));
    }
    let read = |program: &str, args: &[&str]| {
        let mut command = crate::child_command(program);
        command.args(args);
        crate::clipboard::output_within(command, 4096, std::time::Duration::from_millis(200))
    };
    if cfg!(target_os = "macos") {
        return read("/usr/bin/defaults", &["read", "-g", "AppleInterfaceStyle"])
            .ok()
            .map(|s| s.is_some_and(|s| s.eq_ignore_ascii_case(b"dark\n")));
    }
    if let Ok(Some(value)) = read(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "color-scheme"],
    ) && let Some(dark) = appearance(&String::from_utf8_lossy(&value))
    {
        return Some(dark);
    }
    for schema in ["org.mate.interface", "org.gnome.desktop.interface"] {
        if let Ok(Some(value)) = read("gsettings", &["get", schema, "gtk-theme"]) {
            return Some(
                String::from_utf8_lossy(&value)
                    .to_ascii_lowercase()
                    .contains("dark"),
            );
        }
    }
    None
}
fn appearance(value: &str) -> Option<bool> {
    match value
        .trim()
        .trim_matches('\'')
        .to_ascii_lowercase()
        .as_str()
    {
        "dark" | "prefer-dark" => Some(true),
        "light" | "prefer-light" => Some(false),
        _ => None,
    }
}
/// OS commands run off the input thread; a missing or slow appearance service keeps the last palette.
pub(crate) fn watch_appearance(mut dark: bool) -> std::sync::mpsc::Receiver<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            dark = system_dark().unwrap_or(dark);
            if tx.send(dark).is_err() {
                break;
            }
        }
    });
    rx
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub name: ThemeName,
    pub bg: Color,
    pub panel: Color,
    pub raised: Color,
    pub text: Color,
    pub muted: Color,
    pub border: Color,
    pub accent: Color,
    pub cyan: Color,
    pub warn: Color,
    pub danger: Color,
    pub ink: Color,
    /// The terminal area of the pctl app: default background and text, and the 16 ANSI
    /// colours remapped to the theme (None keeps the terminal's own).
    pub term_bg: Color,
    pub term_fg: Color,
    pub ansi: Option<[Color; 16]>,
}
#[cfg(test)]
thread_local! {
    /// A test asks for one page or the other without a config file.
    static TEST_PAPER: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
pub(crate) fn set_paper_for_test(cream: bool) {
    TEST_PAPER.with(|p| p.set(Some(cream)));
}
/// `[reader] paper = "cream" | "theme"` in the config file: the page of a document is a warm
/// off-white whatever the theme is (the default), or wears the theme. Read once per process.
pub(crate) fn cream_paper() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_PAPER.with(std::cell::Cell::get) {
        return v;
    }
    static CREAM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CREAM.get_or_init(|| {
        crate::app::keys::config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .is_none_or(|text| paper_setting(&text).0)
    })
}
/// Whether the config text asks for the cream page, and a word about a value that is neither.
pub(crate) fn paper_setting(text: &str) -> (bool, Option<String>) {
    let value = crate::app::keys::section(text, "reader")
        .into_iter()
        .rev()
        .find(|(k, _)| k == "paper")
        .map(|(_, v)| v);
    match value.as_deref() {
        None | Some("cream") => (true, None),
        Some("theme") => (false, None),
        Some(other) => (
            true,
            Some(format!(
                "[reader] paper = {other:?} is not cream or theme; using cream"
            )),
        ),
    }
}
/// The ground and the text of a document page: the cream page, or the terminal area of the theme.
pub(crate) fn reader_colors(p: &Palette) -> (Color, Color) {
    reader_colors_with(p, cream_paper())
}
pub(crate) fn reader_colors_with(p: &Palette, cream: bool) -> (Color, Color) {
    if !cream {
        return (p.term_bg, p.term_fg);
    }
    let hex = |h: &str| {
        let v = |i: usize| u8::from_str_radix(&h[1 + 2 * i..3 + 2 * i], 16).unwrap_or(0);
        Color::Rgb(v(0), v(1), v(2))
    };
    (hex(mdv::CREAM_PAPER), hex(mdv::CREAM_INK))
}
/// `Style` strings for the reader from the app's palette, so a theme change recolours it.
pub(crate) fn reader_style(p: &Palette) -> mdv::Style {
    reader_style_with(p, cream_paper())
}
pub(crate) fn reader_style_with(p: &Palette, cream: bool) -> mdv::Style {
    if cream {
        return mdv::Style::cream();
    }
    let fg = |c: Color| match c {
        Color::Rgb(r, g, b) => format!("\x1b[38;2;{r};{g};{b}m"),
        Color::Indexed(n) => format!("\x1b[38;5;{n}m"),
        _ => String::new(),
    };
    let dark = match p.term_bg {
        Color::Rgb(r, g, b) => (r as u32 * 3 + g as u32 * 6 + b as u32) / 10 < 128,
        _ => true,
    };
    let bg = |c: Color| match c {
        Color::Rgb(r, g, b) => format!("\x1b[48;2;{r};{g};{b}m"),
        Color::Indexed(n) => format!("\x1b[48;5;{n}m"),
        _ => String::new(),
    };
    let mut s = mdv::Style::for_look(mdv::Look::Portal, dark);
    s.inline_code = format!("{}{}", bg(p.raised), fg(p.text));
    s.link = format!("\x1b[4m{}", fg(p.accent));
    s.heading = format!("\x1b[1m{}", fg(p.accent));
    s.quote = fg(p.cyan);
    s.code = fg(p.muted);
    s.table = fg(p.muted);
    s.focus_gutter = format!("{}[ {}", fg(p.accent), s.reset);
    s
}

impl Palette {
    pub fn base(self) -> Style {
        Style::default().fg(self.text).bg(self.bg)
    }
    pub fn body(self) -> Style {
        Style::default().fg(self.text).bg(self.panel)
    }
    /// A pane cell's colours on this theme, the one place the app and the web take them: the
    /// default text and ground and the 16 ANSI colours are the theme's; other colours as sent.
    /// The third value: whether the cell is still drawn dim (a light theme bakes dim into the
    /// colour, so the terminal's or browser's own dimming does not undo the contrast).
    pub fn cell(&self, fg: Option<Color>, bg: Option<Color>, dim: bool) -> (Color, Color, bool) {
        let tone = |c: Option<Color>, default: Color| match c {
            None | Some(Color::Reset) => default,
            Some(Color::Indexed(n)) if n < 16 => {
                self.ansi.map_or(Color::Indexed(n), |a| a[n as usize])
            }
            Some(c) => c,
        };
        let (f, b) = (tone(fg, self.term_fg), tone(bg, self.term_bg));
        if !self.light() {
            return (f, b, dim);
        }
        // A light theme: harness colours made for a dark ground. A ground the harness paints
        // itself (not the theme's) that is dark turns light, keeping its hue; then the text gets
        // at least 4.5:1 against its ground (WCAG AA), leaving colours that already have it.
        let (Some(fr), Some(br)) = (rgb(f), rgb(b)) else {
            return (f, b, dim);
        };
        let own_ground = matches!(bg, Some(Color::Rgb(..)) | Some(Color::Indexed(16..)));
        let (fr, br) = lifted(fr, br, own_ground, dim);
        (
            Color::Rgb(fr.0, fr.1, fr.2),
            Color::Rgb(br.0, br.1, br.2),
            false,
        )
    }
    /// `cell` for a run of text: a run of block elements (▀ ▄ █ ▌ ░ …) is ground a harness draws
    /// with text colour (the edge of a box), so on a light theme that colour turns as the
    /// harness's own ground does, not as text.
    pub fn cell_for(
        &self,
        text: &str,
        fg: Option<Color>,
        bg: Option<Color>,
        dim: bool,
    ) -> (Color, Color, bool) {
        let block = |c: char| ('\u{2580}'..='\u{259f}').contains(&c);
        if self.light()
            && text.chars().any(block)
            && text.chars().all(|c| block(c) || c == ' ')
            && let Some(f) = fg.filter(|c| matches!(c, Color::Rgb(..) | Color::Indexed(16..)))
        {
            let (_, ground, _) = self.cell(None, Some(f), false);
            let (_, b, d) = self.cell(None, bg, dim);
            return (ground, b, d);
        }
        self.cell(fg, bg, dim)
    }
    /// A theme whose terminal ground is light (Portal light, Lab): the one `cell` lifts colours on.
    pub fn light(&self) -> bool {
        rgb(self.term_bg).is_some_and(|c| luminance(c) > 0.5)
    }
}
type Rgb = (u8, u8, u8);
/// An RGB value for a colour: the xterm 256-colour table for an index; None for the terminal's own.
pub(crate) fn rgb(c: Color) -> Option<Rgb> {
    match c {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Indexed(n) if n >= 232 => {
            let v = 8 + (n - 232) * 10;
            Some((v, v, v))
        }
        Color::Indexed(n) if n >= 16 => {
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            let n = n - 16;
            Some((level(n / 36), level(n / 6 % 6), level(n % 6)))
        }
        _ => None,
    }
}
/// The light-theme rule for one (text, ground) pair, remembered: a harness repaints the same few
/// colours every frame, and the rule (luminance, a bisection, a hue turn) costs a full colourful
/// screen about 17 ms. It depends on nothing but its inputs, so one table serves every palette.
fn lifted(fg: Rgb, bg: Rgb, own_ground: bool, dim: bool) -> (Rgb, Rgb) {
    type Key = (Rgb, Rgb, bool, bool);
    thread_local! {
        static SEEN: std::cell::RefCell<std::collections::HashMap<Key, (Rgb, Rgb)>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let key = (fg, bg, own_ground, dim);
    if let Some(v) = SEEN.with(|m| m.borrow().get(&key).copied()) {
        return v;
    }
    let mut br = bg;
    if own_ground && luminance(br) < 0.2 {
        br = flip_lightness(br);
    }
    let fr = if dim { mix(fg, br, 0.45) } else { fg };
    let v = (min_contrast(fr, br, 4.5), br);
    SEEN.with(|m| {
        let mut m = m.borrow_mut();
        // A screen of random colours must not grow it without end.
        if m.len() >= 1 << 15 {
            m.clear();
        }
        m.insert(key, v);
    });
    v
}
/// WCAG relative luminance.
fn luminance((r, g, b): Rgb) -> f64 {
    let ch = |v: u8| {
        let v = f64::from(v) / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
}
fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}
fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let m = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}
/// `fg` moved toward black or white (whichever reads better on `bg`) just far enough to reach
/// `target`, as a terminal's minimum-contrast setting does.
fn min_contrast(fg: Rgb, bg: Rgb, target: f64) -> Rgb {
    if contrast(fg, bg) >= target {
        return fg;
    }
    let toward = if contrast((0, 0, 0), bg) >= contrast((255, 255, 255), bg) {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..20 {
        let m = (lo + hi) / 2.0;
        if contrast(mix(fg, toward, m), bg) >= target {
            hi = m;
        } else {
            lo = m;
        }
    }
    mix(fg, toward, hi)
}
/// The same hue and saturation, lightness turned over: a dark box becomes a light one.
fn flip_lightness((r, g, b): Rgb) -> Rgb {
    let (r, g, b) = (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    );
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let l = (max + min) / 2.0;
    if max == min {
        let v = ((1.0 - l) * 255.0).round() as u8;
        return (v, v, v);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } / 6.0;
    let l = 1.0 - l;
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue = |mut t: f64| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        let v = if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        };
        (v * 255.0).round() as u8
    };
    (hue(h + 1.0 / 3.0), hue(h), hue(h - 1.0 / 3.0))
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Appearance {
    theme: ThemeName,
}
impl Core {
    pub(crate) fn save_viewer_theme(&self, theme: ThemeName) -> Result<()> {
        let _lock = self.lock()?;
        atomic_json(&self.state.join("appearance.json"), &Appearance { theme })
    }
    pub fn theme(&self) -> Result<ThemeName> {
        let path = self.state.join("appearance.json");
        if !path.exists() {
            return Ok(ThemeName::default());
        }
        ensure!(
            std::fs::metadata(&path)?.len() <= 4096,
            "appearance config exceeds read limit"
        );
        Ok(serde_json::from_slice::<Appearance>(&std::fs::read(path)?)?.theme)
    }
    pub fn set_theme(&self, theme: ThemeName) -> Result<()> {
        let _lock = self.lock()?;
        if self.state.join("tmux.sock").exists() {
            ensure!(
                self.server()? == self.registry()?.server_instance,
                "server identity changed; theme locked"
            );
        }
        atomic_json(&self.state.join("appearance.json"), &Appearance { theme })?;
        if self.state.join("tmux.sock").exists() {
            self.apply_theme_chrome()?;
        }
        Ok(())
    }
    /// A custom theme (kept by the app, not in the state) colours the terminal area too.
    pub fn set_terminal_colors(&self, p: &Palette) -> Result<()> {
        let _lock = self.lock()?;
        if self.state.join("tmux.sock").exists() {
            ensure!(
                self.server()? == self.registry()?.server_instance,
                "server identity changed; theme locked"
            );
            self.backend().apply_terminal_colors(p)?;
        }
        Ok(())
    }
    pub(crate) fn apply_theme_chrome(&self) -> Result<()> {
        self.backend().apply_theme_chrome(self.theme()?)
    }
}

#[cfg(test)]
mod tests {
    /// WCAG contrast of two RGB colours (test only).
    fn contrast(a: Color, b: Color) -> f64 {
        let lum = |c: Color| {
            let Color::Rgb(r, g, b) = c else {
                panic!("not RGB: {c:?}")
            };
            let ch = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }
    #[test]
    fn a_remembered_light_colour_is_the_one_the_rule_gives() {
        let light = ThemeName::PortalLight.palette();
        let pairs = [
            (Some(Color::Indexed(224)), None),
            (
                Some(Color::Rgb(219, 231, 210)),
                Some(Color::Rgb(42, 50, 48)),
            ),
            (None, Some(Color::Rgb(10, 10, 10))),
        ];
        for (fg, bg) in pairs {
            for dim in [false, true] {
                let first = light.cell(fg, bg, dim);
                assert_eq!(
                    light.cell(fg, bg, dim),
                    first,
                    "remembered: {fg:?} {bg:?} {dim}"
                );
            }
        }
        // The table is keyed by the colours alone: the rule's own answer, computed fresh.
        let (fg, bg) = ((136, 147, 134), (250, 252, 246));
        assert_eq!(lifted(fg, bg, false, false).0, min_contrast(fg, bg, 4.5));
    }
    #[test]
    fn harness_colours_read_on_portal_light_and_stay_as_sent_on_dark_themes() {
        // The captured colours (results/2026-10-24_light-contrast): Claude Code's 256-colour
        // pastels and greys, Codex's 24-bit text and its dark input box.
        let light = ThemeName::PortalLight.palette();
        let sent = [
            (Some(Color::Indexed(224)), None),
            (Some(Color::Indexed(114)), None),
            (Some(Color::Indexed(145)), None),
            (Some(Color::Indexed(246)), None),
            (Some(Color::Rgb(219, 231, 210)), None),
            (Some(Color::Rgb(246, 226, 183)), None),
            (Some(Color::Rgb(136, 147, 134)), None),
            (None, Some(Color::Rgb(42, 50, 48))),
            (None, Some(Color::Rgb(51, 60, 57))),
            (
                Some(Color::Rgb(166, 227, 161)),
                Some(Color::Rgb(42, 50, 48)),
            ),
        ];
        for (fg, bg) in sent {
            for dim in [false, true] {
                let (f, b, still_dim) = light.cell(fg, bg, dim);
                assert!(contrast(f, b) >= 4.5, "{fg:?} on {bg:?} -> {f:?} on {b:?}");
                assert!(!still_dim, "a light theme bakes dim into the colour");
            }
            let (_, b, _) = light.cell(fg, bg, false);
            if bg.is_some() {
                assert!(
                    contrast(b, Color::Rgb(0, 0, 0)) > 7.0,
                    "a harness's dark box turns light: {b:?}"
                );
            }
        }
        // OpenCode's box edge: half blocks in the box's colour turn light with the box.
        let edge = Some(Color::Rgb(30, 30, 30));
        let (f, _, _) = light.cell_for("▀▀▀▀", edge, None, false);
        let (_, b, _) = light.cell(None, edge, false);
        assert_eq!(f, b, "the edge matches the box");
        let (f, _, _) = light.cell_for("Build", edge, None, false);
        assert!(
            contrast(f, light.term_bg) >= 4.5,
            "text in that colour is still text"
        );
        // A dark theme keeps every colour as the harness sent it (the 16 ANSI as the theme's).
        for theme in [
            ThemeName::PortalDark,
            ThemeName::Garage,
            ThemeName::Classic,
            ThemeName::Mono,
        ] {
            let p = theme.palette();
            for (fg, bg) in sent {
                let (f, b, dim) = p.cell(fg, bg, true);
                assert_eq!(f, fg.unwrap_or(p.term_fg), "{theme:?}");
                assert_eq!(b, bg.unwrap_or(p.term_bg), "{theme:?}");
                assert!(dim, "a dark theme leaves dim to the terminal");
            }
        }
    }
    #[test]
    fn portal_dark_and_light_stay_put_and_round_trip_by_name() {
        let (dark, light) = (
            ThemeName::Portal.device_palette(true),
            ThemeName::Portal.device_palette(false),
        );
        for os_dark in [true, false] {
            let pinned = ThemeName::PortalLight.device_palette(os_dark);
            assert_eq!((pinned.bg, pinned.name), (light.bg, ThemeName::PortalLight));
            let pinned = ThemeName::PortalDark.device_palette(os_dark);
            assert_eq!((pinned.bg, pinned.name), (dark.bg, ThemeName::PortalDark));
        }
        for t in ThemeName::ALL {
            assert_eq!(ThemeName::from_name(&t.name()), Some(t));
            let stored = serde_json::to_string(&t).unwrap();
            assert_eq!(
                stored,
                format!("\"{}\"", t.name()),
                "appearance.json keeps the typed name"
            );
            assert_eq!(serde_json::from_str::<ThemeName>(&stored).unwrap(), t);
        }
        assert_eq!(
            ThemeName::from_name("Portal-Light"),
            Some(ThemeName::PortalLight)
        );
        use clap::ValueEnum;
        let typed = ThemeName::from_str("portal-dark", false).unwrap();
        assert_eq!(typed, ThemeName::PortalDark, "pctl theme portal-dark");
    }
    #[test]
    fn light_status_marks_keep_distinct_blue_and_green_on_each_surface() {
        use ratatui::{Terminal, backend::TestBackend, text::Span, widgets::Paragraph};
        for p in [
            ThemeName::Portal.device_palette(false),
            ThemeName::Lab.palette(),
        ] {
            let Color::Rgb(r, g, b) = p.cyan else {
                panic!("working color must be explicit")
            };
            assert!(
                b > g && b > r,
                "working is blue, separate from the green idle mark"
            );
            for background in [p.bg, p.panel, p.raised] {
                let mut terminal = Terminal::new(TestBackend::new(2, 1)).unwrap();
                terminal
                    .draw(|f| {
                        f.render_widget(
                            Paragraph::new(vec![ratatui::text::Line::from(vec![
                                Span::styled("●", Style::default().fg(p.accent)),
                                Span::styled("●", Style::default().fg(p.cyan)),
                            ])])
                            .style(Style::default().bg(background)),
                            f.area(),
                        )
                    })
                    .unwrap();
                let cells = terminal.backend().buffer();
                assert_eq!((cells[(0, 0)].fg, cells[(1, 0)].fg), (p.accent, p.cyan));
                assert_eq!(
                    (cells[(0, 0)].bg, cells[(1, 0)].bg),
                    (background, background)
                );
                assert_ne!(cells[(0, 0)].fg, cells[(1, 0)].fg);
            }
        }
    }
    #[test]
    fn only_portal_follows_appearance() {
        for theme in ThemeName::ALL {
            assert_eq!(theme.device_palette(true), theme.palette());
            if theme != ThemeName::Portal {
                assert_eq!(theme.device_palette(false), theme.palette());
            }
        }
        let light = ThemeName::Portal.device_palette(false);
        assert_eq!(light.bg, Color::Rgb(246, 249, 240));
        assert_ne!(light, ThemeName::Lab.palette());
        assert_eq!(light.ink, Color::Rgb(255, 255, 255));
        for value in ["Dark\n", "'prefer-dark'\n"] {
            assert_eq!(appearance(value), Some(true));
        }
        for value in ["light", "'prefer-light'"] {
            assert_eq!(appearance(value), Some(false));
        }
        assert_eq!(appearance("default"), None);
        assert_eq!(appearance("unknown"), None);
    }
    #[test]
    fn the_cream_page_is_the_default_and_the_setting_turns_it_back_to_the_theme() {
        assert_eq!(paper_setting(""), (true, None));
        assert_eq!(paper_setting("[reader]\npaper = \"cream\"\n"), (true, None));
        assert_eq!(
            paper_setting("[reader]\npaper = \"theme\"\n"),
            (false, None)
        );
        assert_eq!(
            paper_setting("[ui]\npaper = \"theme\"\n"),
            (true, None),
            "another section"
        );
        let (cream, warn) = paper_setting("[reader]\npaper = \"sepia\"\n");
        assert!(
            cream && warn.is_some_and(|w| w.contains("sepia")),
            "a bad value is said and cream is kept"
        );
        // Cream on every theme, light or dark: the same page, colours chosen for it.
        for t in ThemeName::ALL {
            let p = t.palette();
            let want = reader_colors_with(&p, true);
            assert_eq!(
                want,
                (Color::Rgb(0xFD, 0xFB, 0xF6), Color::Rgb(0x2E, 0x2A, 0x22))
            );
            assert_eq!(reader_style_with(&p, true).paper, "#FDFBF6");
            assert_eq!(
                reader_style_with(&p, true).heading,
                mdv::Style::cream().heading
            );
            // `theme` keeps the terminal area of the theme.
            assert_eq!(reader_colors_with(&p, false), (p.term_bg, p.term_fg));
        }
        assert_ne!(
            reader_style_with(&ThemeName::Nebula.palette(), false).heading,
            mdv::Style::cream().heading
        );
    }
    use super::*;
    #[test]
    fn presets_are_bounded_and_persist_in_state_only() {
        let root = tempfile::tempdir().unwrap();
        let c = Core::new(root.path().join("state"), "/not/tmux".into()).unwrap();
        assert_eq!(c.theme().unwrap(), ThemeName::Portal);
        for theme in [ThemeName::Classic, ThemeName::Mono, ThemeName::Portal] {
            c.set_theme(theme).unwrap();
            assert_eq!(c.theme().unwrap(), theme);
        }
        std::fs::write(c.state.join("appearance.json"), r#"{"theme":"execute"}"#).unwrap();
        assert!(c.theme().is_err());
        std::fs::write(
            c.state.join("appearance.json"),
            r#"{"theme":"portal","command":"sh"}"#,
        )
        .unwrap();
        assert!(c.theme().is_err());
        assert!(c.registry().unwrap().runs.is_empty());
    }
}
