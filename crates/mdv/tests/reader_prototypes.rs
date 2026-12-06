//! Private, rerunnable layout comparison using real Reader frames; no terminal or live input.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use mdv::{
    Look, Style,
    reader::RemoteEntry,
    view::{DocInfo, Reader},
};
use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

fn key(r: &mut Reader, code: KeyCode) {
    r.key(KeyEvent::new(code, KeyModifiers::NONE));
}
fn reader(name: &str, path: &str, width: u16, dark: bool) -> Reader {
    let mut r = Reader::new(
        DocInfo {
            path: path.into(),
            name: name.into(),
            project: Some("Workspace".into()),
            host: "host-a".into(),
            converted: false,
        },
        Style::for_look(Look::Portal, dark),
        width,
        20,
    );
    let text = format!(
        "# {name}\n\n{}\n",
        (0..32)
            .map(|n| format!("Paragraph {n}: the reading destination stays available.\n\n"))
            .collect::<String>()
    );
    r.set_text(&text, None);
    r.set_shown(
        vec!["≡ Original plan".into()],
        vec!["original".into()],
        path.ends_with("plan.md").then_some(0),
    );
    r
}
fn entry(name: &str, dir: bool) -> RemoteEntry {
    RemoteEntry {
        name: name.into(),
        dir,
        link: None,
    }
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
fn color(c: vt100::Color, fallback: &str) -> String {
    match c {
        vt100::Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        vt100::Color::Idx(0) => "#151918".into(),
        vt100::Color::Idx(7) => "#e8ece4".into(),
        _ => fallback.into(),
    }
}
fn frame(r: &Reader, width: u16, dark: bool) -> String {
    let style = Style::for_look(Look::Portal, dark);
    let height = r.draw().len() as u16;
    let mut p = vt100::Parser::new(height, width, 0);
    for (y, row) in r.draw().iter().enumerate() {
        p.process(format!("\x1b[{};1H{}", y + 1, row).as_bytes());
    }
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\"><rect width=\"100%\" height=\"100%\" fill=\"{}\"/><g font-family=\"monospace\" font-size=\"14\">",
        width * 9,
        height * 20,
        style.paper
    );
    for y in 0..height {
        for x in 0..width {
            let cell = p.screen().cell(y, x).unwrap();
            let mut fg = color(cell.fgcolor(), &style.ink);
            let mut bg = color(cell.bgcolor(), &style.paper);
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
            }
            write!(svg, "<rect x=\"{}\" y=\"{}\" width=\"9\" height=\"20\" fill=\"{bg}\"/><text x=\"{}\" y=\"{}\" fill=\"{fg}\"{}>{}</text>", x*9,y*20,x*9,y*20+15,
                if cell.bold() { " font-weight=\"bold\"" } else { "" }, escape(cell.contents())).unwrap();
        }
    }
    svg.push_str("</g></svg>");
    svg
}

#[test]
#[ignore = "writes private review artifacts when READER_PROTOTYPES is supplied"]
fn actual_reader_prototypes() {
    let out =
        PathBuf::from(std::env::var_os("READER_PROTOTYPES").expect("private output directory"));
    std::fs::create_dir_all(&out).unwrap();
    let mut html = String::from(
        "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'><title>Reader flow comparison</title><style>body{font:16px system-ui;margin:24px;background:#eceeea;color:#20271e}section{margin:32px 0;padding:16px;background:white;border-radius:8px}article{margin:16px 0}svg{width:100%;display:block}button{font:inherit;padding:8px;margin:3px}nav{display:flex;justify-content:flex-end}.pair{display:flex;gap:8px}.pair svg{width:49%}.step[hidden]{display:none}p{max-width:78ch}</style><h1>Reader: browse and return</h1><p>Actual shared Reader output. This private comparison replays captured frames; its outer controls compare candidate layouts, not shipped mouse behavior. Controls and right navigation now come from the actual native Reader renderer.</p>",
    );
    for dark in [false, true] {
        for width in [60, 120] {
            for candidate in ['B'] {
                let id = format!("{candidate}-{width}-{dark}");
                let mut original = reader("Original plan", "/workspace/docs/plan.md", width, dark);
                key(&mut original, KeyCode::PageDown);
                original.mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 3,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                });
                original.mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: 24,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                });
                let at = original.position();
                assert!(original.selected_text().is_some_and(|s| !s.is_empty()));
                assert!(original.top() > 0);
                let mut steps = vec![("Reading: navigation closed", frame(&original, width, dark))];
                original.remote_folder("/workspace/docs".into());
                original.folder_listing(
                    Path::new("/workspace/docs"),
                    vec![entry("plan.md", false)],
                    0,
                );
                original.show_folders(true);
                steps.push((
                    "Browse opens immediately; document stays",
                    frame(&original, width, dark),
                ));
                original.side_select(0);
                original.side_activate();
                assert_eq!(original.folder(), Path::new("/workspace"));
                original.folder_listing(
                    Path::new("/workspace"),
                    vec![entry("docs", true), entry("notes", true)],
                    0,
                );
                assert_eq!(original.source_path(), Path::new("/workspace/docs/plan.md"));
                steps.push((
                    "Up changes location, not the document",
                    frame(&original, width, dark),
                ));
                original.side_select(2);
                original.side_activate();
                assert_eq!(original.folder(), Path::new("/workspace/notes"));
                original.folder_listing(
                    Path::new("/workspace/notes"),
                    vec![entry("other.md", false)],
                    0,
                );
                steps.push((
                    "Inside another folder; original remains open",
                    frame(&original, width, dark),
                ));
                original.show_folders(false);
                let original_at = original.position();
                let original_rows = original.draw();
                let mut browse = reader("Other notes", "/workspace/notes/other.md", width, dark);
                browse.set_return(Some("Original plan".into()));
                browse.remote_folder("/workspace/notes".into());
                browse.folder_listing(
                    Path::new("/workspace/notes"),
                    vec![entry("other.md", false)],
                    0,
                );
                browse.show_folders(true);
                steps.push((
                    "Other file in this cell; Return to Original stays visible",
                    frame(&browse, width, dark),
                ));
                drop(browse);
                assert_eq!(original.draw(), original_rows);
                assert_eq!(original.position(), original_at);
                assert!(at.is_some());
                steps.push((
                    "Return restores original identity, selection and reading position",
                    frame(&original, width, dark),
                ));
                write!(
                    html,
                    "<section id='{id}'><h2>{candidate}: Reversible same-cell browsing · {width} columns · {}</h2><nav>",
                    if dark { "dark" } else { "light" }
                )
                .unwrap();
                for (n, (label, _)) in steps.iter().enumerate() {
                    write!(
                        html,
                        "<button onclick=\"show('{id}',{n})\">{} {}</button>",
                        n + 1,
                        escape(label)
                    )
                    .unwrap();
                }
                html.push_str("</nav>");
                for (n, (label, svg)) in steps.iter().enumerate() {
                    write!(
                        html,
                        "<article class=step {}><p>{}</p><object type='image/svg+xml' data='{id}-{}.svg' style='width:100%'></object></article>",
                        if n == 0 { "" } else { "hidden" },
                        escape(label), n+1
                    )
                    .unwrap();
                    std::fs::write(out.join(format!("{id}-{}.svg", n + 1)), svg).unwrap();
                }
                html.push_str("</section>");
            }
        }
    }
    html.push_str("<script>function show(id,n){document.querySelectorAll('#'+id+' .step').forEach((e,i)=>e.hidden=i!==n)}</script>");
    for width in [10, 24] {
        for dark in [false, true] {
            let mut r = reader("Browsed", "/workspace/notes/other.md", width, dark);
            r.set_return(Some("Original".into()));
            let x = r.draw()[0].find("[Actions]").unwrap() as u16;
            assert!(r.header_click(x, 0));
            assert!(r.popup_open());
            for label in ["Return", "Browse", "Copy", "Ask"] {
                assert!(r.draw().join("\n").contains(label));
            }
            std::fs::write(
                out.join(format!("controls-{width}-{dark}.svg")),
                frame(&r, width, dark),
            )
            .unwrap();
            r.resize(width, 8);
            for _ in 0..4 {
                r.mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 2,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                });
            }
            assert!(r.draw().join("\n").contains("Ask"));
            std::fs::write(
                out.join(format!("controls-short-{width}-{dark}.svg")),
                frame(&r, width, dark),
            )
            .unwrap();
        }
    }
    std::fs::write(out.join("index.html"), html).unwrap();
}
