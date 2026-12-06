//! Actual mdv rows projected through the app's ANSI parser into a TestBackend.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use mdv::{
    Style,
    reader::RemoteEntry,
    view::{DocInfo, Reader},
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    style::{Color, Modifier, Style as Tui},
};
use std::{
    fmt::Write,
    fs,
    path::{Path, PathBuf},
};
// Reuse the app's production parser without changing its visibility for an evidence tool.
#[allow(dead_code)]
#[path = "../src/app/term.rs"]
mod term;

fn reader(width: u16, height: u16) -> Reader {
    let mut r = Reader::new(
        DocInfo {
            path: "/workspace/docs/plan.md".into(),
            name: "Reading plan".into(),
            project: Some("Sample project".into()),
            host: "host-a".into(),
            converted: false,
        },
        Style::cream(),
        width,
        height,
    );
    r.set_text(&format!("# Reading plan\n\n{}",(1..=45).map(|n|format!("Paragraph {n}. Browse nearby files and return to the original reading position.\n\n")).collect::<String>()),None);
    r.set_shown(
        vec!["Reading plan".into()],
        vec!["original".into()],
        Some(0),
    );
    r.remote_folder("/workspace/docs".into());
    r.folder_listing(
        Path::new("/workspace/docs"),
        vec![
            RemoteEntry {
                name: "archive".into(),
                dir: true,
                link: None,
            },
            RemoteEntry {
                name: "notes.md".into(),
                dir: false,
                link: None,
            },
            RemoteEntry {
                name: "plan.md".into(),
                dir: false,
                link: None,
            },
        ],
        0,
    );
    r.folder_listing(
        Path::new("/workspace"),
        vec![
            RemoteEntry {
                name: "docs".into(),
                dir: true,
                link: None,
            },
            RemoteEntry {
                name: "images".into(),
                dir: true,
                link: None,
            },
        ],
        0,
    );
    r
}
fn hex(c: Color, fallback: &str) -> String {
    match c {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Indexed(n) => {
            if n >= 232 {
                let v = 8 + (n - 232) * 10;
                format!("#{v:02x}{v:02x}{v:02x}")
            } else if n >= 16 {
                let levels = [0, 95, 135, 175, 215, 255];
                let i = n - 16;
                format!(
                    "#{:02x}{:02x}{:02x}",
                    levels[(i / 36) as usize],
                    levels[(i / 6 % 6) as usize],
                    levels[(i % 6) as usize]
                )
            } else {
                fallback.into()
            }
        }
        _ => fallback.into(),
    }
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn project(r: &Reader, width: u16, height: u16) -> Buffer {
    let rows = term::parse_capture(&r.draw().join("\n"));
    let (page_bg, page_fg) = (
        mdv::CREAM_PAPER.parse::<Color>().unwrap(),
        mdv::CREAM_INK.parse::<Color>().unwrap(),
    );
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|f| {
            let buf = f.buffer_mut();
            for y in 0..height {
                for x in 0..width {
                    buf[(x, y)].reset();
                    buf[(x, y)].set_style(Tui::default().fg(page_fg).bg(page_bg));
                }
            }
            for (y, row) in rows.iter().take(height as usize).enumerate() {
                let mut x = 0;
                for (text, style) in row {
                    if x >= width {
                        break;
                    }
                    let style = Tui {
                        fg: Some(style.fg.filter(|c| *c != Color::Reset).unwrap_or(page_fg)),
                        bg: Some(style.bg.filter(|c| *c != Color::Reset).unwrap_or(page_bg)),
                        ..*style
                    };
                    x = buf
                        .set_stringn(x, y as u16, text, (width - x) as usize, style)
                        .0;
                }
            }
        })
        .unwrap();
    terminal.backend().buffer().clone()
}
fn capture(out: &Path, r: &Reader, width: u16, height: u16, stage: &str) {
    let buf = project(r, width, height);
    let mut text = String::new();
    let mut svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{}' height='{}'><g font-family='monospace' font-size='15'>",
        width * 10,
        height * 22
    );
    for y in 0..height {
        for x in 0..width {
            let c = &buf[(x, y)];
            text.push_str(c.symbol());
            let (mut fg, mut bg) = (hex(c.fg, mdv::CREAM_INK), hex(c.bg, mdv::CREAM_PAPER));
            if c.modifier.contains(Modifier::REVERSED) {
                std::mem::swap(&mut fg, &mut bg);
            }
            write!(svg,"<rect x='{}' y='{}' width='10' height='22' fill='{bg}'/><text x='{}' y='{}' fill='{fg}' font-weight='{}' text-decoration='{}'>{}</text>",x*10,y*22,x*10,y*22+17,if c.modifier.contains(Modifier::BOLD){700}else{400},if c.modifier.contains(Modifier::UNDERLINED){"underline"}else{"none"},escape(c.symbol())).unwrap();
        }
        text.push('\n');
    }
    svg.push_str("</g></svg>");
    let stem = format!("{width}x{height}-{stage}");
    fs::write(out.join(format!("{stem}.svg")), svg).unwrap();
    fs::write(out.join(format!("{stem}.txt")), text).unwrap();
    fs::write(out.join(format!("{stem}.ansi")), r.draw().join("\n")).unwrap();
}
fn main() {
    let out = PathBuf::from(std::env::args_os().nth(1).expect("output directory"));
    fs::create_dir_all(&out).unwrap();
    let mut checks = Vec::new();
    for (width, height) in [(120, 30), (80, 24), (40, 24)] {
        let mut original = reader(width, height);
        original.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        let rows = term::parse_capture(&original.draw().join("\n"));
        let (row, column) = rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| {
                let plain = row
                    .iter()
                    .map(|(text, _)| text.as_str())
                    .collect::<String>();
                plain.find("Paragraph").map(|x| (y as u16, x as u16))
            })
            .expect("visible paragraph for selection");
        original.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
        original.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: column + 9,
            row,
            modifiers: KeyModifiers::NONE,
        });
        assert!(original.top() > 0);
        assert!(original.selected_text().is_some_and(|s| !s.is_empty()));
        let at = original.position();
        let selected = original.selected_text();
        capture(&out, &original, width, height, "reading");
        original.show_folders(true);
        assert_eq!(original.source_path(), Path::new("/workspace/docs/plan.md"));
        capture(&out, &original, width, height, "browse");
        original.show_folders(false);
        assert_eq!(original.position(), at);
        assert_eq!(original.selected_text(), selected);
        capture(&out, &original, width, height, "return");
        checks.push(format!(
            "{width}x{height}: real Reader entry/browse/return keeps anchor and selection"
        ));
    }
    for (width, height) in [(40, 8), (24, 8), (10, 8)] {
        let mut r = reader(width, height);
        r.set_return(Some("Reading plan".into()));
        let line = term::parse_capture(&r.draw()[0])[0]
            .iter()
            .map(|(s, _)| s.as_str())
            .collect::<String>();
        capture(&out, &r, width, height, "controls");
        if let Some(x) = line.find("[Actions]") {
            assert!(r.header_click(x as u16, 0));
            assert!(r.popup_open());
            capture(&out, &r, width, height, "controls-open");
            for _ in 0..4 {
                r.mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 2,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                });
            }
            let visible = term::parse_capture(&r.draw().join("\n"))
                .iter()
                .flatten()
                .map(|(s, _)| s.as_str())
                .collect::<String>();
            assert!(visible.contains("Ask"));
            capture(&out, &r, width, height, "controls-scrolled");
            checks.push(format!(
                "{width}x{height}: actual Actions popup opens and wheel reaches Ask"
            ));
        } else {
            for label in ["[Return]", "[Browse]", "[Copy]", "[Ask]"] {
                assert!(line.contains(label));
            }
            assert!(r.header_click(line.find("[Browse]").unwrap() as u16, 0));
            assert!(r.folders_shown());
            capture(&out, &r, width, height, "controls-browse");
            checks.push(format!("{width}x{height}: direct Return/Browse/Copy/Ask controls fit; Browse click opens folders"));
        }
    }
    fs::write(
        out.join("checks.json"),
        serde_json::to_vec_pretty(&checks).unwrap(),
    )
    .unwrap();
    println!("{} projection checks passed", checks.len());
}
