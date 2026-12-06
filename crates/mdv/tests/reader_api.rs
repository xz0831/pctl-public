use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use mdv::{
    Style, parse,
    reader::Position,
    threads,
    view::{CopyOutcome, DocInfo, Effect, Reader},
};
use unicode_width::UnicodeWidthStr;

fn reader(text: &str, width: u16, height: u16) -> Reader {
    let mut reader = Reader::new(
        DocInfo {
            path: "/fixture/document.md".into(),
            name: "Document".into(),
            project: Some("fixture".into()),
            host: String::new(),
            converted: false,
        },
        Style::default(),
        width,
        height,
    );
    reader.set_text(text, None);
    reader
}
fn key(reader: &mut Reader, code: KeyCode) -> bool {
    reader.key(KeyEvent::new(code, KeyModifiers::NONE))
}
fn plain(row: &str) -> String {
    let mut out = String::new();
    let mut rest = row;
    while !rest.is_empty() {
        if rest.starts_with("\x1b[") {
            let end = rest.find('m').expect("only SGR is allowed");
            assert!(
                rest[2..end]
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == ';' || c == ':')
            );
            rest = &rest[end + 1..];
        } else {
            let c = rest.chars().next().unwrap();
            assert!(!c.is_control());
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}
fn screen(reader: &Reader) -> String {
    reader
        .draw()
        .iter()
        .map(|s| plain(s))
        .collect::<Vec<_>>()
        .join("\n")
}
fn event(text: &str, block: usize, answer: &str) -> threads::Event {
    let doc = parse(text);
    let b = &doc.blocks[block];
    serde_json::from_value(serde_json::json!({"kind":"answer", "req_id":answer, "path":"/fixture/document.md", "feed_id":null, "block_id":block, "range":[b.range.start,b.range.end], "fingerprint":format!("{:016x}",b.fingerprint), "text":answer, "source":"fixture"})).unwrap()
}
#[test]
fn changing_source_cannot_retain_another_documents_question_draft() {
    let mut r = reader("# Original\n\nbody\n", 100, 12);
    for code in [
        KeyCode::Tab,
        KeyCode::Enter,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Enter,
    ] {
        key(&mut r, code);
    }
    for c in "question about original".chars() {
        key(&mut r, KeyCode::Char(c));
    }
    assert!(r.typing());
    r.set_source(DocInfo {
        path: "/fixture/other.md".into(),
        name: "Other".into(),
        project: Some("fixture".into()),
        host: String::new(),
        converted: false,
    });
    r.set_text("# Other\n", None);
    assert!(
        !r.typing(),
        "the original draft must never attach to the new source"
    );
    assert!(!screen(&r).contains("question about original"));
    assert!(r.take_effects().is_empty());
}

fn click_control(r: &mut Reader, label: &str) {
    let row = plain(&r.draw()[0]);
    let x = row
        .find(label)
        .unwrap_or_else(|| panic!("{label} missing: {row}"));
    r.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x as u16 + 1,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
}

fn click_reachable_control(r: &mut Reader, label: &str) {
    if !screen(r).contains(label) && !r.popup_open() {
        click_control(r, "[Actions]");
    }
    let rows = r.draw().iter().map(|s| plain(s)).collect::<Vec<_>>();
    let needle = label.trim_matches(['[', ']']);
    let (y, x) = rows
        .iter()
        .enumerate()
        .find_map(|(y, row)| row.find(needle).map(|x| (y, x)))
        .unwrap_or_else(|| panic!("{label} not reachable: {}", rows.join("\n")));
    r.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x as u16 + 1,
        row: y as u16,
        modifiers: KeyModifiers::NONE,
    });
}

#[test]
fn identical_text_recovery_clears_only_the_read_failure_and_keeps_reader_state() {
    let text = (0..40)
        .map(|n| format!("Paragraph {n}\n\n"))
        .collect::<String>();
    for newer_notice in [None, Some("Copied sentinel")] {
        let mut r = reader(&text, 80, 12);
        key(&mut r, KeyCode::PageDown);
        let anchor = r.position();
        click_control(&mut r, "[Ask]");
        for c in "draft sentinel".chars() {
            key(&mut r, KeyCode::Char(c));
        }
        r.load_failed("READ FAILURE");
        if let Some(notice) = newer_notice {
            r.say(notice);
        }
        r.set_text(&text, None);
        let drawn = screen(&r);
        assert!(!drawn.contains("READ FAILURE"), "{drawn}");
        if let Some(notice) = newer_notice {
            assert!(
                drawn.contains(notice),
                "recovery cleared a newer notice: {drawn}"
            );
        }
        assert_eq!(r.position(), anchor);
        assert!(r.typing() && drawn.contains("draft sentinel"));
    }
}

#[test]
fn failed_source_reasons_wrap_without_horizontal_navigation() {
    for width in [24, 40] {
        let mut r = reader("", width, 20);
        r.set_source(r.source_info());
        r.load_failed("cannot open /private/workspace/documents/synthetic.md: a private place");
        let flat = screen(&r).split_whitespace().collect::<String>();
        assert!(flat.contains("aprivateplace"), "{}", screen(&r));
        r.resize(20, 20);
        assert!(
            screen(&r)
                .split_whitespace()
                .collect::<String>()
                .contains("aprivateplace")
        );
        r.set_text("# Recovered\n", None);
        assert!(screen(&r).contains("Recovered"));
        assert!(!screen(&r).contains("Cannot open"));
    }
}

#[test]
fn short_actions_scroll_and_remain_mouse_reachable_after_resize() {
    for width in [10, 24] {
        for initial_height in [8, 20] {
            let mut r = reader("# Original\n\nbody\n", width, initial_height);
            r.set_return(Some("Original".into()));
            click_control(&mut r, "[Actions]");
            r.resize(width, 8);
            let wheel = |r: &mut Reader, kind| {
                for _ in 0..4 {
                    r.mouse(MouseEvent {
                        kind,
                        column: 2,
                        row: 2,
                        modifiers: KeyModifiers::NONE,
                    });
                }
            };
            wheel(&mut r, MouseEventKind::ScrollDown);
            assert!(screen(&r).contains("Ask"), "{width}x8: {}", screen(&r));
            r.resize(width, 20);
            r.resize(width, 8);
            assert!(screen(&r).contains("Ask"), "resize hid the selected action");
            wheel(&mut r, MouseEventKind::ScrollUp);
            click_reachable_control(&mut r, "[Return]");
            assert!(matches!(r.take_effects().as_slice(), [Effect::Return]));
            click_control(&mut r, "[Actions]");
            wheel(&mut r, MouseEventKind::ScrollDown);
            click_reachable_control(&mut r, "[Ask]");
            assert!(r.typing(), "the visible Ask row must start a question");
        }
    }
}

#[test]
fn review_primary_controls_remain_mouse_reachable_in_small_cells() {
    use mdv::view::List;
    for width in [10, 16, 20, 24, 32] {
        let mut r = reader("# Original\n\nbody\n", width, 20);
        r.set_return(Some("Original".into()));
        r.remote_folder("/fixture".into());
        click_reachable_control(&mut r, "[Copy]");
        assert!(matches!(r.take_effects().as_slice(),[Effect::Copy(s)] if s=="Original"));
        click_reachable_control(&mut r, "[Return]");
        assert!(matches!(r.take_effects().as_slice(), [Effect::Return]));
        click_reachable_control(&mut r, "[Browse]");
        assert_eq!(r.side_list(), Some(List::Files));
        click_reachable_control(&mut r, "[Close]");
        assert_eq!(r.side_list(), None);
        click_reachable_control(&mut r, "[Ask]");
        assert!(r.typing());
    }
}

#[test]
fn browse_close_and_resize_work_without_keyboard_knowledge() {
    use mdv::view::List;
    for width in [40, 60, 90, 120] {
        let mut r = reader("# Original\n\nbody\n", width, 20);
        r.remote_folder("/fixture".into());
        assert_eq!(r.side_list(), None);
        click_control(&mut r, "[Browse]");
        assert_eq!(r.side_list(), Some(List::Files));
        r.resize(120, 20);
        assert_eq!(r.side_list(), Some(List::Files));
        assert!(!r.in_side(119, 5));
        assert!(r.in_side(1, 5));
        click_control(&mut r, "[Close]");
        r.resize(40, 20);
        assert_eq!(r.side_list(), None);
        assert_eq!(
            r.source_path(),
            std::path::Path::new("/fixture/document.md")
        );
    }
}

#[test]
fn clickable_copy_and_ask_use_the_visible_source() {
    let mut r = reader("# Original\n\nbody\n", 80, 20);
    click_control(&mut r, "[Copy]");
    assert!(matches!(r.take_effects().as_slice(),[Effect::Copy(s)] if s=="Original"));
    click_control(&mut r, "[Ask]");
    assert!(r.typing());
    for c in "why?".chars() {
        key(&mut r, KeyCode::Char(c));
    }
    key(&mut r, KeyCode::Enter);
    assert!(
        matches!(r.take_effects().as_slice(),[Effect::Ask(e)] if e.path=="/fixture/document.md" && e.text=="why?")
    );
}

#[test]
fn rows_fit_including_hangul_and_tiny_sizes() {
    for (width, height) in [(0, 0), (0, 3), (1, 1), (2, 2), (9, 4), (40, 12)] {
        let mut r = reader(
            "# 한글 제목\n\n한글과 emoji 👩‍💻 본문입니다.\n",
            width,
            height,
        );
        for code in [KeyCode::Null, KeyCode::Tab, KeyCode::Enter] {
            key(&mut r, code);
            let rows = r.draw();
            assert_eq!(rows.len(), height as usize);
            for row in rows {
                assert!(UnicodeWidthStr::width(plain(&row).as_str()) <= width as usize);
            }
        }
    }
}
#[test]
fn answers_keep_top_at_bottom_and_on_discussion() {
    let text = (0..50)
        .map(|i| format!("paragraph {i}\n\n"))
        .collect::<String>();
    let mut r = reader(&text, 60, 12);
    key(&mut r, KeyCode::Char('G'));
    let top = r.top();
    let before = plain(&r.draw()[1]);
    let first = event(&text, 0, "first answer");
    r.set_threads(vec![first.clone()]);
    assert_eq!(plain(&r.draw()[1]), before);
    assert!(r.top() > top);
    key(&mut r, KeyCode::Char('g'));
    key(&mut r, KeyCode::Down);
    while !plain(&r.draw()[1]).contains("first answer") {
        key(&mut r, KeyCode::Down);
        assert!(r.top() < r.max_top());
    }
    let before = plain(&r.draw()[1]);
    let top = r.top();
    r.set_threads(vec![first, event(&text, 0, "second answer")]);
    assert_eq!(r.top(), top);
    assert_eq!(plain(&r.draw()[1]), before);
}
#[test]
fn captured_question_emits_once_and_completion_sets_status() {
    let text = "# Original 한글\n\nbody\n";
    let mut r = reader(text, 100, 12);
    for code in [
        KeyCode::Tab,
        KeyCode::Enter,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Enter,
    ] {
        key(&mut r, code);
    }
    for c in "why?".chars() {
        key(&mut r, KeyCode::Char(c));
    }
    key(&mut r, KeyCode::Enter);
    let effects = r.take_effects();
    assert_eq!(effects.len(), 1);
    let Effect::Ask(e) = &effects[0] else {
        panic!("expected Ask")
    };
    assert_eq!(e.path, "/fixture/document.md");
    assert_eq!(e.text, "why?");
    assert_eq!(e.quote.as_deref(), Some("# Original 한글\n"));
    assert!(e.doc_hash.is_some());
    assert!(r.take_effects().is_empty());
    r.ask_done("unrelated", Ok("ignored".into()));
    assert!(screen(&r).contains("Saving"));
    r.ask_done(&e.req_id, Ok("delivered".into()));
    assert!(screen(&r).contains("Saved · delivered"));
}
#[test]
fn copy_effect_and_honest_failure() {
    let mut r = reader("# Title\n\n본문\n", 100, 10);
    key(&mut r, KeyCode::Tab);
    key(&mut r, KeyCode::Char('y'));
    assert!(matches!(r.take_effects().as_slice(),[Effect::Copy(text)] if text=="Title"));
    r.copy_done(CopyOutcome::Failed("unavailable".into()));
    assert!(screen(&r).contains("Copy failed: unavailable"));
}
#[test]
fn changed_text_keeps_position_and_marks_blocks() {
    let old = (0..50)
        .map(|i| format!("paragraph {i}\n\n"))
        .collect::<String>();
    let mut r = reader(&old, 70, 10);
    for _ in 0..20 {
        key(&mut r, KeyCode::Down);
    }
    let at = r.position().unwrap();
    let new = old.replace("paragraph 0", "changed paragraph");
    r.set_text(&new, Some(&old));
    assert_eq!(r.position(), Some(at));
    key(&mut r, KeyCode::Char('g'));
    assert!(plain(&r.draw()[1]).starts_with("!"));
    r.set_position(at);
    assert_eq!(r.position(), Some(at));
}
#[test]
fn style_keeps_top_and_cursor_counts_hangul_cells() {
    let text = "본문\n\n".repeat(40);
    let mut r = reader(&text, 40, 12);
    for _ in 0..9 {
        key(&mut r, KeyCode::Down);
    }
    let top = r.top();
    r.set_style(Style::for_look(mdv::Look::Garage, true));
    assert_eq!(r.top(), top);
    key(&mut r, KeyCode::Char('/'));
    for c in "한글".chars() {
        key(&mut r, KeyCode::Char(c));
    }
    assert_eq!(r.cursor(), Some((13, 11)));
    for c in "가".repeat(50).chars() {
        key(&mut r, KeyCode::Char(c));
    }
    let (x, y) = r.cursor().unwrap();
    assert!(x < 40);
    assert_eq!(y, 11);
}
#[test]
fn release_is_ignored_and_mouse_coordinates_are_local() {
    let mut r = reader("# Title\n\n본문\n", 40, 12);
    let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
    release.kind = KeyEventKind::Release;
    assert!(r.key(release));
    r.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert!(r.selected_text().is_none());
    assert!(!key(&mut r, KeyCode::Char('q')));
    let _: Option<(u64, Position)> = r.position();
    assert!(!r.tick());
}

#[test]
fn composer_cursor_and_draft_survive_source_updates() {
    let mut r = reader("# Original\n\n본문\n", 120, 12);
    for code in [
        KeyCode::Tab,
        KeyCode::Enter,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Enter,
    ] {
        key(&mut r, code);
    }
    for c in "한글".chars() {
        key(&mut r, KeyCode::Char(c));
    }
    assert_eq!(r.cursor(), Some((19, 11)));
    r.set_text("# Changed\n\n본문\n", None);
    key(&mut r, KeyCode::Enter);
    assert!(r.take_effects().is_empty());
    assert!(screen(&r).contains("refresh before sending"));
    key(&mut r, KeyCode::Esc);
    key(&mut r, KeyCode::Esc);
    key(&mut r, KeyCode::Char('r'));
    assert!(screen(&r).contains("Changed"));
}
#[test]
fn pinned_refresh_uses_the_supplied_text_and_selection_is_text_only() {
    let mut r = reader("# Title\n\n본문\n", 80, 12);
    let mouse = |kind, column| MouseEvent {
        kind,
        column,
        row: 3,
        modifiers: KeyModifiers::NONE,
    };
    r.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2));
    r.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 6));
    assert_eq!(r.selected_text().as_deref(), Some("본문"));
    key(&mut r, KeyCode::Char('p'));
    r.set_text("# Updated\n\n새 본문\n", None);
    assert!(screen(&r).contains("Title"));
    key(&mut r, KeyCode::Char('r'));
    assert!(screen(&r).contains("Updated"));
    assert!(r.selected_text().is_none());
}

#[test]
fn detached_threads_before_text_are_safe_through_all_reader_operations() {
    let mut r = Reader::new(
        DocInfo {
            path: "/fixture/document.md".into(),
            name: "Document".into(),
            project: None,
            host: String::new(),
            converted: false,
        },
        Style::default(),
        80,
        12,
    );
    let orphan = event("# Old source\n", 0, "orphan reply");
    r.set_threads(vec![orphan.clone()]);
    assert!(screen(&r).contains("orphan reply"));
    assert!(r.position().is_none());
    r.set_threads(vec![orphan]);
    r.resize(40, 8);
    r.set_style(Style::default());
    r.set_position((0, Position { block: 0, byte: 0 }));
    for code in [
        KeyCode::Tab,
        KeyCode::Char('G'),
        KeyCode::Char('g'),
        KeyCode::Char('o'),
        KeyCode::Down,
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::Char('d'),
        KeyCode::Char('y'),
        KeyCode::Char('r'),
    ] {
        assert!(key(&mut r, code));
    }
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::ScrollDown,
    ] {
        r.mouse(MouseEvent {
            kind,
            column: 2,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
    }
    assert!(r.position().is_none());
    assert!(r.selected_text().is_none());
    assert!(r.cursor().is_none());
    assert_eq!(r.draw().len(), 8);
    assert_eq!(r.max_top().max(r.top()), r.max_top());
    r.take_effects();
    r.ask_done("unknown", Err("failed".into()));
    r.copy_done(CopyOutcome::Copied);
    r.tick();
    r.set_text("# New source\n", None);
    assert!(screen(&r).contains("orphan reply"));
    assert!(r.position().is_some());
    r.set_text("", None);
    r.set_threads(vec![event("# Old source\n", 0, "another reply")]);
    assert!(r.position().is_none());
    r.set_text("# Reopened\n", None);
    assert!(screen(&r).contains("another reply"));
}

#[test]
fn oversized_text_is_a_bounded_source_preview_without_questions() {
    let text = format!("# literal\n{}한글", "x".repeat(mdv::MAX_RENDER - 11));
    assert!(text.len() > mdv::MAX_RENDER);
    let mut r = reader(&text, 120, 40);
    assert!(screen(&r).contains("Source preview: document too large; Ask off"));
    assert!(screen(&r).contains("# literal"));
    assert_eq!(r.draw().len(), 40);
    for code in [
        KeyCode::Tab,
        KeyCode::Enter,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Enter,
    ] {
        key(&mut r, code);
    }
    for c in "why?".chars() {
        key(&mut r, KeyCode::Char(c));
    }
    key(&mut r, KeyCode::Enter);
    assert!(
        !r.take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Ask(_) | Effect::Retry(_)))
    );
    r.set_text("# Small again\n", None);
    assert!(!screen(&r).contains("Source preview"));
}
