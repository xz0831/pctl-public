//! A one-line text box (a form field, the tab name): the text and a cursor, a char index into it.
//! A cursor past the end means at the end, so a box whose text is replaced needs no fix-up.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

/// The cursor at the end: where a box starts, and where it goes when its text is replaced.
pub(super) const END: usize = usize::MAX;

fn byte(text: &str, at: usize) -> usize {
    text.char_indices().nth(at).map_or(text.len(), |(b, _)| b)
}
fn width(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// What a key does to the text and the cursor; false when it is not a key for the box.
pub(super) fn key(text: &mut String, at: &mut usize, k: KeyEvent) -> bool {
    let len = text.chars().count();
    *at = (*at).min(len);
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Left => *at = at.saturating_sub(1),
        KeyCode::Right => *at = (*at + 1).min(len),
        KeyCode::Home => *at = 0,
        KeyCode::End => *at = len,
        KeyCode::Char('a') if ctrl => *at = 0,
        KeyCode::Char('e') if ctrl => *at = len,
        KeyCode::Backspace => {
            if *at > 0 {
                *at -= 1;
                text.remove(byte(text, *at));
            }
        }
        KeyCode::Delete => {
            if *at < len {
                text.remove(byte(text, *at));
            }
        }
        KeyCode::Char(c) if !ctrl => {
            text.insert(byte(text, *at), c);
            *at += 1;
        }
        _ => return false,
    }
    true
}
/// Pasted text goes in at the cursor, and the cursor after it.
pub(super) fn insert(text: &mut String, at: &mut usize, s: &str) {
    *at = (*at).min(text.chars().count());
    text.insert_str(byte(text, *at), s);
    *at += s.chars().count();
}
/// What fits in `room` columns with the cursor in view: the text shown, the cursor's column in
/// it, and the columns scrolled past on the left (a click needs them).
pub(super) fn view(text: &str, at: usize, room: usize) -> (String, usize, usize) {
    let room = room.max(1);
    let before: usize = text.chars().take(at).map(width).sum();
    // The cursor keeps one column of its own at the right edge.
    let cut = (before + 1).saturating_sub(room);
    // The drawing starts on a character boundary: a wide letter the cut falls inside is left out
    // whole, and the start reported is where the drawn text really begins.
    let (mut col, mut start, mut shown) = (0, None, String::new());
    for c in text.chars() {
        let w = width(c);
        if col >= cut {
            let from = *start.get_or_insert(col);
            if col - from + w > room {
                break;
            }
            shown.push(c);
        }
        col += w;
    }
    let start = start.unwrap_or(col);
    (shown, before.saturating_sub(start), start)
}
/// The cursor for a click `col` columns into the drawn text, scrolled `skip` columns: before the
/// character under the click, or after it when the click is on its right half.
pub(super) fn at_column(text: &str, skip: usize, col: usize) -> usize {
    let target = skip + col;
    let mut x = 0;
    for (i, c) in text.chars().enumerate() {
        let w = width(c);
        if target < x + w.div_ceil(2).max(1) {
            return i;
        }
        x += w;
    }
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn press(text: &mut String, at: &mut usize, code: KeyCode, ctrl: bool) -> bool {
        let m = if ctrl {
            KeyModifiers::CONTROL
        } else {
            KeyModifiers::NONE
        };
        key(text, at, KeyEvent::new(code, m))
    }
    #[test]
    fn every_key_moves_or_edits_at_the_cursor() {
        let (mut t, mut at) = ("alpha".to_string(), END);
        assert!(press(&mut t, &mut at, KeyCode::Left, false));
        assert!(press(&mut t, &mut at, KeyCode::Left, false));
        assert!(press(&mut t, &mut at, KeyCode::Char('X'), false));
        assert_eq!((t.as_str(), at), ("alpXha", 4));
        press(&mut t, &mut at, KeyCode::Backspace, false);
        assert_eq!((t.as_str(), at), ("alpha", 3));
        press(&mut t, &mut at, KeyCode::Delete, false);
        assert_eq!((t.as_str(), at), ("alpa", 3));
        press(&mut t, &mut at, KeyCode::Home, false);
        assert_eq!(at, 0);
        press(&mut t, &mut at, KeyCode::Backspace, false);
        assert_eq!(
            (t.as_str(), at),
            ("alpa", 0),
            "Backspace at the start keeps the text"
        );
        press(&mut t, &mut at, KeyCode::End, false);
        assert_eq!(at, 4);
        press(&mut t, &mut at, KeyCode::Delete, false);
        assert_eq!(
            (t.as_str(), at),
            ("alpa", 4),
            "Delete at the end keeps the text"
        );
        press(&mut t, &mut at, KeyCode::Char('a'), true);
        assert_eq!(
            (t.as_str(), at),
            ("alpa", 0),
            "ctrl+a goes to the start, types nothing"
        );
        press(&mut t, &mut at, KeyCode::Char('e'), true);
        assert_eq!(at, 4);
        press(&mut t, &mut at, KeyCode::Right, false);
        assert_eq!(at, 4, "Right stops at the end");
        assert!(
            !press(&mut t, &mut at, KeyCode::Up, false),
            "Up is not the box's"
        );
    }
    #[test]
    fn korean_text_and_paste_go_in_at_the_cursor() {
        let (mut t, mut at) = ("한국".to_string(), 1);
        press(&mut t, &mut at, KeyCode::Char('어'), false);
        assert_eq!((t.as_str(), at), ("한어국", 2));
        insert(&mut t, &mut at, "-x-");
        assert_eq!((t.as_str(), at), ("한어-x-국", 5));
        let (mut t, mut at) = ("ab".to_string(), END);
        insert(&mut t, &mut at, "cd");
        assert_eq!(
            (t.as_str(), at),
            ("abcd", 4),
            "END is clamped before inserting"
        );
    }
    #[test]
    fn the_view_keeps_the_cursor_in_sight_and_a_click_finds_it_again() {
        assert_eq!(view("alpha", 5, 20), ("alpha".into(), 5, 0));
        assert_eq!(view("alpha", 2, 20), ("alpha".into(), 2, 0));
        // A long path with the cursor at its end scrolls so the cursor has the last column.
        let (shown, col, skip) = view("/home/user/projects/alpha", 25, 10);
        assert_eq!((shown.as_str(), col, skip), ("cts/alpha", 9, 16));
        // Wide characters count two columns each.
        assert_eq!(view("한국어", 3, 20), ("한국어".into(), 6, 0));
        // A click on the left half of a character puts the cursor before it, the right half after.
        assert_eq!(at_column("alpha", 0, 2), 2);
        assert_eq!(at_column("한국어", 0, 2), 1);
        assert_eq!(at_column("한국어", 0, 3), 2);
        assert_eq!(at_column("alpha", 0, 40), 5, "past the end is the end");
        assert_eq!(at_column("/home/user/projects/alpha", 16, 4), 20);
    }
    #[test]
    fn a_wide_letter_cut_by_the_scroll_keeps_cursor_and_click_on_the_drawn_text() {
        // The review's case: 30 Hangul letters (60 columns) in Rename tab's 40 columns, the cursor
        // at the end. Scrolling 21 columns would cut the 11th letter (columns 20-21) in half, so
        // the text drawn starts at the 12th (index 11, column 22): 19 letters, the cursor after.
        let text = "한".repeat(30);
        let (shown, col, skip) = view(&text, 30, 40);
        assert_eq!((shown.chars().count(), col, skip), (19, 38, 22));
        // A click on the first drawn letter: its left half before it, its right half after it.
        assert_eq!(at_column(&text, skip, 0), 11);
        assert_eq!(at_column(&text, skip, 1), 12);
        // Left from the end: the view follows the cursor and starts on a letter again.
        let (_, col, skip) = view(&text, 29, 40);
        assert_eq!((col, skip), (38, 20));
        assert_eq!(
            at_column(&text, skip, col),
            29,
            "a click at the cursor finds it"
        );
        // Mixed widths: "ab" then Hangul; a cut letter is skipped whole, a narrow one is not.
        let mixed = format!("ab{}", "가".repeat(6));
        let (shown, col, skip) = view(&mixed, 8, 8);
        assert_eq!((shown.as_str(), col, skip), ("가가가", 6, 8));
        let (shown, col, skip) = view(&mixed, 8, 12);
        assert_eq!((shown.as_str(), col, skip), ("가가가가가", 10, 4));
        let (shown, col, skip) = view(&mixed, 8, 14);
        assert_eq!((shown.as_str(), col, skip), ("b가가가가가가", 13, 1));
        assert_eq!(at_column(&mixed, skip, 0), 1, "on b: before it");
        assert_eq!(
            at_column(&mixed, skip, 2),
            3,
            "the right half of the first 가: after it"
        );
    }
}
