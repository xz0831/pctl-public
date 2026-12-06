use mdv::{
    Style,
    view::{DocInfo, Reader},
};
#[test]
fn external_body_geometry_excludes_controls_and_navigation() {
    for (width, height) in [(120, 24), (80, 24), (40, 24), (24, 8), (10, 2)] {
        let mut r = Reader::new(
            DocInfo {
                path: "/sample/image.png".into(),
                name: "Image".into(),
                project: None,
                host: String::new(),
                converted: false,
            },
            Style::cream(),
            width,
            height,
        );
        r.external_content(true);
        if height < 3 {
            assert!(r.external_content_rect().is_none());
            continue;
        }
        let body = r.external_content_rect().unwrap();
        assert!(body.y >= 1 && body.y + body.height <= height.saturating_sub(2));
        assert!(body.x + body.width <= width);
        assert!(r.diagrams().is_empty());
        assert!(!r.draw().join("\n").contains("[Ask]"));
    }
}

#[test]
fn folder_overlay_hides_body_actions_and_retains_the_draft() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut r = Reader::new(
        DocInfo {
            path: "/sample/note.md".into(),
            name: "Note".into(),
            project: None,
            host: String::new(),
            converted: false,
        },
        Style::cream(),
        40,
        24,
    );
    r.set_text(
        "# Note\n\nA real paragraph for the original question.\n",
        None,
    );
    assert!(r.header_click(39, 0));
    r.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(r.typing());
    r.remote_folder("/sample".into());
    r.show_folders(true);
    let frame = r.draw().join("\n");
    assert!(!frame.contains("[Ask]"));
    assert!(!frame.contains("[Copy]"));
    assert!(!frame.contains("Drag to select"));
    assert!(frame.contains("Choose file | Close: preview"));
    r.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
    assert!(
        r.cursor().is_none(),
        "the covered draft has no visible caret"
    );
    assert!(r.typing());
    assert!(r.header_click(39, 0));
    assert!(!r.overlaid());
    assert!(r.typing());
    assert!(r.draw().join("\n").contains('x'));
}

#[test]
fn page_keys_move_the_short_folder_list_before_enter_opens_the_file() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use mdv::{reader::RemoteEntry, view::Effect};
    let mut r = Reader::new(
        DocInfo {
            path: "/workspace/original.md".into(),
            name: "Original".into(),
            project: None,
            host: "remote".into(),
            converted: false,
        },
        Style::cream(),
        40,
        8,
    );
    r.remote_folder("/workspace".into());
    r.folder_listing(
        std::path::Path::new("/workspace"),
        (0..40)
            .map(|i| RemoteEntry {
                name: format!("{i:02}.md"),
                dir: false,
                link: None,
            })
            .collect(),
        0,
    );
    r.show_folders(true);
    r.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    r.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(r.take_effects().as_slice(), [Effect::Open(path)] if path == std::path::Path::new("/workspace/05.md"))
    );
}

#[test]
fn parent_and_current_are_independent_owner_scoped_locations() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use mdv::reader::RemoteEntry;
    use std::path::Path;
    let mut r = Reader::new(
        DocInfo {
            path: "/workspace/docs/plan.md".into(),
            name: "Plan".into(),
            project: None,
            host: "remote".into(),
            converted: false,
        },
        Style::cream(),
        120,
        24,
    );
    r.set_text("# Plan\n\nKeep this source visible.\n", None);
    r.remote_folder("/workspace/docs".into());
    r.show_folders(true);
    assert_eq!(
        r.take_folder_want().as_deref(),
        Some(Path::new("/workspace/docs"))
    );
    assert_eq!(
        r.take_folder_want().as_deref(),
        Some(Path::new("/workspace"))
    );
    r.folder_listing(
        Path::new("/workspace/docs"),
        vec![RemoteEntry {
            name: "notes.md".into(),
            dir: false,
            link: None,
        }],
        0,
    );
    r.folder_failed(Path::new("/workspace"), "parent denied");
    assert_eq!(r.folder(), Path::new("/workspace/docs"));
    assert!(r.draw().join("\n").contains("notes.md"));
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
    let epoch = r.folder_epoch();
    r.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(r.folder(), Path::new("/workspace/images"));
    assert!(r.folder_epoch() > epoch);
    assert_eq!(r.source_path(), Path::new("/workspace/docs/plan.md"));
    r.folder_listing(
        Path::new("/workspace/docs"),
        vec![RemoteEntry {
            name: "obsolete.md".into(),
            dir: false,
            link: None,
        }],
        0,
    );
    assert!(!r.draw().join("\n").contains("obsolete.md"));
    assert!(r.header_click(2, 0));
    assert_eq!(r.folder(), Path::new("/workspace"));
    assert_eq!(
        r.take_folder_want().as_deref(),
        Some(Path::new("/workspace"))
    );
}
