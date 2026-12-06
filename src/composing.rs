//! Read the editor, not transcript/user-message rows. Never persist its text.
use std::time::Duration;

pub(crate) fn recent(last: Duration, at: Duration) -> bool {
    at.checked_sub(last)
        .is_none_or(|age| age < Duration::from_secs(3))
}
/// Claude Code 2.1.30x's box while its own queue holds messages; which one shows depends on how
/// often the hint was seen and on the queue mode (read from the program's strings).
const QUEUED_HINTS: [&str; 6] = [
    "Press up to edit queued messages",
    "Press up to edit queued messages, Enter to send them immediately",
    "Press up to select a queued message, then Enter to edit it",
    "Press up to select a queued message to edit, or Enter to send them now",
    "Press Enter to edit the selected message, or up again for history",
    "Press Enter to edit the selected message, or up again for an older one",
];
fn placeholder(harness: &str, raw: &str, text: &str) -> bool {
    if harness == "qwen" {
        return qwen_empty_box(raw);
    }
    let text = text.trim();
    let hint = (text.starts_with("Try \"") && text.ends_with('"'))
        || text == "Ask Codex to do anything"
        || text.starts_with("Ask anything…")
        || text.starts_with("Ask anything...")
        || (harness == "claude" && QUEUED_HINTS.contains(&text));
    // shortcut: colorless placeholder copy can equal literal input; use editor metadata when available.
    hint && placeholder_ink(raw)
}
fn placeholder_ink(raw: &str) -> bool {
    raw.contains("\x1b[2m")
        || !raw.contains("\x1b[")
        || raw.contains("128;128;128")
        || raw.contains("38;5;24")
        // OpenCode 2.0.32 draws it in palette grey 8 (bright black).
        || raw.contains("38;5;8m")
        || raw.contains("\x1b[90m")
}
/// Qwen Code's box row while empty: the marker, its cursor on a blank cell (underlined), a reset,
/// then the placeholder in a colour of its own. The placeholder's words are translated, and typed
/// text is never drawn after an underlined blank right at the marker.
fn qwen_empty_box(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("> ") else {
        return false;
    };
    let Some(mut rest) = rest.strip_prefix("\x1b[4m") else {
        return false;
    };
    while let Some(sgr) = rest.strip_prefix("\x1b[") {
        let Some(end) = sgr.find('m') else {
            return false;
        };
        rest = &sgr[end + 1..];
    }
    rest.strip_prefix(' ')
        .and_then(|r| r.strip_prefix("\x1b[0m"))
        .is_some_and(|r| r.is_empty() || r.starts_with("\x1b[38;"))
}
/// How `session read` labels a suggested prompt, and what `session keys Enter` looks for.
pub(crate) const SUGGESTION: &str = "suggestion shown by the harness, not typed:";
/// The screen as plain lines, with a dim suggestion in the input box labelled as not typed:
/// `❯ [suggestion shown by the harness, not typed: …]`. Placeholders stay as they are.
pub(crate) fn label_suggestion(harness: &str, screen: &str) -> Vec<String> {
    let lines: Vec<&str> = screen.lines().collect();
    let mut out: Vec<String> = lines.iter().map(|l| crate::session::plain(l)).collect();
    // Only Claude's arbitrary dim next-prompt suggestions are known; unknown Codex dim text
    // stays a draft so it cannot be overwritten as though the editor were empty.
    let markers: &[char] = match harness {
        "claude" => &['❯'],
        _ => return out,
    };
    let Some(i) = (0..out.len()).rev().find(|&i| {
        let l = out[i].trim_start();
        let above = i.checked_sub(1).map(|j| out[j].as_str());
        l.starts_with(markers) && crate::session::not_a_choice(above, l)
    }) else {
        return out;
    };
    let typed = typed(lines[i]);
    let (typed, shown) = (typed.trim_end(), out[i].trim_end());
    if let Some(rest) = shown.strip_prefix(typed).map(str::trim)
        && !rest.is_empty()
        && !placeholder(harness, lines[i], rest)
    {
        out[i] = format!("{typed} [{SUGGESTION} {rest}]");
    }
    out
}
pub(crate) fn draft(harness: &str, screen: &str) -> Option<String> {
    composer(harness, screen).map(|(text, _)| text)
}
/// A public composer glyph witnesses grid clears that do not advance tmux's output counter.
pub(crate) fn guard_marker(harness: &str, screen: &str) -> Option<(char, usize)> {
    let (_, rows) = composer(harness, screen)?;
    let lines: Vec<_> = screen.lines().map(crate::session::plain).collect();
    let marker = [rows.start.checked_sub(1), Some(rows.end)]
        .into_iter()
        .flatten()
        .filter_map(|row| lines.get(row))
        .any(|line| line.trim_start().starts_with('─'))
        .then_some('─')
        .or_else(|| {
            lines
                .get(rows.start)?
                .chars()
                .find(|c| matches!(c, '❯' | '›' | '»' | '>' | '┃' | '│' | 'λ' | '$'))
        })?;
    // tmux's C search returns the first matching visible row, including transcript rows.
    let first = lines.iter().position(|line| line.contains(marker))?;
    Some((marker, first + 1))
}
/// Preserve the input anchor and real footer/dialog controls, without classifying pasted prose.
pub(crate) fn without_draft(harness: &str, screen: &str) -> String {
    let Some((_, rows)) = composer(harness, screen) else {
        return screen.into();
    };
    screen
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if !rows.contains(&i) {
                return line.to_string();
            }
            if harness == "hermes"
                && i == rows.start
                && let Some(rest) = crate::session::hermes_composer_text(line)
            {
                return format!("{}\x1b[0m", &line[..line.len() - rest.len()]);
            }
            // Hermes draws its state icon in front of the marker; it stays with the marker. Qwen's
            // marker is ">".
            let marker = line.find(['❯', '›', '»', '>']).filter(|&at| {
                i == rows.start && crate::session::plain(&line[..at]).trim().chars().count() <= 1
            });
            match marker {
                Some(at) => {
                    let at = at + line[at..].chars().next().map_or(0, char::len_utf8);
                    format!("{}\x1b[0m", &line[..at])
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn composer(harness: &str, screen: &str) -> Option<(String, std::ops::Range<usize>)> {
    let lines: Vec<_> = screen.lines().collect();
    let plain: Vec<_> = lines.iter().map(|l| crate::session::plain(l)).collect();
    if harness == "opencode" {
        let bottom = plain
            .iter()
            .rposition(|l| l.contains('╹') && l.contains('▀'))?;
        let mut start = bottom;
        while start > 0 && plain[start - 1].contains('┃') {
            start -= 1;
        }
        // The last written bar row is the agent/model footer, not editor content. A long model
        // name leaves a blank bar row under it (OpenCode 2.0.32, seen live).
        let footer = (start..bottom).rev().find(|&i| {
            plain[i]
                .split_once('┃')
                .is_some_and(|(_, s)| !s.trim().is_empty())
        })?;
        if footer <= start {
            return None;
        }
        let rows: Vec<_> = (start..footer)
            .filter_map(|i| plain[i].split_once('┃').map(|(_, s)| (lines[i], s.trim())))
            .collect();
        let rows: Vec<_> = rows.into_iter().skip_while(|(_, s)| s.is_empty()).collect();
        if rows
            .first()
            .is_some_and(|(raw, s)| placeholder(harness, raw, s))
        {
            return Some((String::new(), start..footer));
        }
        return Some((
            rows.iter()
                .map(|(_, s)| *s)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .into(),
            start..footer,
        ));
    }
    // Kimi Code's box: "│ > text │", continuations "│   text │", closed by "╰".
    if harness == "kimi" {
        let start = plain
            .iter()
            .rposition(|l| l.trim_start().starts_with("│ >"))?;
        let end = (start + 1..plain.len())
            .find(|&i| !plain[i].trim_start().starts_with('│'))
            .unwrap_or(plain.len());
        let rows: Vec<_> = (start..end)
            .map(|i| {
                let inner = plain[i]
                    .trim()
                    .trim_start_matches('│')
                    .trim_end_matches('│');
                let inner = if i == start {
                    &inner.trim_start()[1..]
                } else {
                    inner
                };
                inner.trim().to_string()
            })
            .collect();
        return Some((rows.join("\n").trim().into(), start..end));
    }
    // Hermes's box sits between rule lines, its first row "❯ " after a state icon or none; its
    // placeholder (and the hint while it works) is italic. Wrapped rows are not indented.
    if harness == "hermes" {
        if let Some((start, working)) = crate::session::hermes_modern_composer(
            &lines.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
        ) {
            let first = crate::session::hermes_composer_text(lines[start])?;
            let text = crate::session::plain(first).trim().to_string();
            let hint = placeholder(harness, lines[start], &text)
                || hermes_hint_cursor(first)
                || (working && text == "Ctrl+C to interrupt…");
            let first = if hint { String::new() } else { text };
            let margin = plain[start].len() - plain[start].trim_start().len();
            let end = (start + 1..plain.len())
                .find(|&i| {
                    let row = &plain[i];
                    row.len() - row.trim_start().len() == margin
                        && row.trim().starts_with("─ ")
                        && row.contains(" │ ")
                })
                .unwrap_or(lines.len());
            let content_end = (start + 1..end)
                .find(|&i| {
                    if !first.trim_start().starts_with("[[ ")
                        || !plain[i].trim_start().starts_with("Ctrl+P")
                    {
                        return false;
                    }
                    let label = std::iter::once(first.as_str())
                        .chain(plain[start + 1..i].iter().map(String::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let hint = compact(&plain[i..end].join("\n"));
                    let expected = compact("Ctrl+P expand paste to read / edit");
                    compact(&label).ends_with("]]")
                        && (hint == expected
                            || (end == lines.len()
                                && lines.last().is_some_and(|l| !l.trim().is_empty())
                                && expected.starts_with(&hint)))
                })
                .unwrap_or(end);
            let rows = std::iter::once(first).chain(
                (start + 1..content_end)
                    .map(|i| crate::session::plain(lines[i]).trim_end().to_string()),
            );
            return Some((
                rows.collect::<Vec<_>>().join("\n").trim().into(),
                start..end,
            ));
        }
        let (start, end) = crate::session::hermes_classic_composer(&plain)?;
        let first = unstyled(lines[start], "3");
        let first = if first.trim().is_empty() {
            ""
        } else {
            crate::session::hermes_composer_text(&first)?.trim()
        };
        let rows = std::iter::once(first.to_string())
            .chain((start + 1..end).map(|i| unstyled(lines[i], "3").trim_end().to_string()));
        return Some((
            rows.collect::<Vec<_>>().join("\n").trim().into(),
            start..end,
        ));
    }
    // Codex 0.163 draws its composer with `›` or, in some states, `»`, and keeps `›` before old
    // prompts in the transcript: the bottom-most marker line is the composer.
    let markers: &[char] = match harness {
        "claude" => &['❯'],
        "codex" => &['›', '»'],
        "qwen" => &['>'],
        _ => return None,
    };
    let question = (harness == "codex")
        .then(|| crate::session::live_question_footer(&plain))
        .flatten()
        .filter(|(_, kind)| *kind == crate::session::QuestionKind::Codex);
    let question_top = question.and_then(|(end, _)| {
        plain[..end]
            .iter()
            .rposition(|l| crate::session::codex_question_header(l))
    });
    let start = (0..plain.len()).rev().find(|&i| {
        let l = plain[i].trim_start();
        let above = i.checked_sub(1).map(|j| plain[j].as_str());
        // Qwen Code's box row starts in the first column under a rule; the person's prompts in its
        // transcript and its slash-command popup are indented "  > …".
        let boxed = harness != "qwen"
            || (plain[i].starts_with('>')
                && above.is_some_and(|a| {
                    a.trim().starts_with('─') && a.trim().chars().all(|c| c == '─')
                }));
        l.starts_with(markers) && boxed && crate::session::not_a_choice(above, l)
    })?;
    if question_top.is_some_and(|top| start < top) {
        return None;
    }
    let editor_text = |raw: &str| {
        if harness == "codex" {
            crate::session::plain(raw)
        } else {
            // Qwen Code draws its cursor as a zero-width space.
            typed(raw).replace('\u{200b}', "")
        }
    };
    let first = editor_text(lines[start]);
    let first = first.trim_start().strip_prefix(markers)?.trim_start();
    let mut content = Vec::new();
    let notes_hint =
        question_top.is_some() && first == "Add notes" && placeholder_ink(lines[start]);
    if !notes_hint && !placeholder(harness, lines[start], first) {
        content.push(first.trim_end().to_string());
    }
    let bottom = question
        .filter(|(row, _)| *row > start)
        .map_or(plain.len(), |(row, _)| row);
    let mut end = start + 1;
    while end < bottom {
        let l = plain[end].trim();
        // Only a footer line ends the text, never words inside it: a message that mentions
        // "GPT-6" or "for shortcuts" was read cut short and called mixed (seen live).
        let footer = harness == "codex"
            && (l.starts_with(['?', '←'])
                || l.starts_with("tab to queue")
                || (l.starts_with("GPT-") && l.contains(" · ")));
        // A blank row inside a multiline draft is not the empty padding above a footer.
        if l.is_empty() {
            let next = plain[end + 1..bottom]
                .iter()
                .find(|row| !row.trim().is_empty());
            if next.is_some_and(|row| {
                let l = row.trim();
                row.starts_with("  ")
                    && !l.starts_with(['─', '╰', '╭', '?', '←'])
                    && !l.starts_with("tab to queue")
                    && ![
                        "enter to confirm",
                        "enter confirm",
                        "esc to cancel",
                        "(y/n)",
                        "[y/n]",
                    ]
                    .iter()
                    .any(|control| l.to_lowercase().contains(control))
                    && !(l.starts_with("GPT-") && l.contains(" · "))
            }) {
                content.push(String::new());
                end += 1;
                continue;
            }
            break;
        }
        if l.starts_with(['─', '╰', '╭']) || footer {
            break;
        }
        // Continuations are indented; do not consume a later transcript entry/footer.
        if !plain[end].starts_with("  ") {
            break;
        }
        content.push(editor_text(lines[end]).trim().to_string());
        end += 1;
    }
    // Codex 0.164 scrolls a draft taller than its box and ends the first row with `↑`: its mark.
    if harness == "codex"
        && let Some(first) = content.first_mut()
        && let Some(rest) = first.strip_suffix(SCROLLED)
    {
        *first = rest.trim_end().into();
    }
    Some((content.join("\n").trim().into(), start..end))
}

fn hermes_hint_cursor(raw: &str) -> bool {
    let Some((_, background)) = raw.split_once("\x1b[48;") else {
        return false;
    };
    let Some((color, after)) = background.split_once('m') else {
        return false;
    };
    let foreground = format!("\x1b[38;{color}m");
    let Some((cell, rest)) = after.split_once(&foreground) else {
        return false;
    };
    cell.chars().count() == 1 && rest.starts_with("\x1b[49m")
}
const SCROLLED: char = '↑';
/// Codex's box hides the head of a draft taller than it, and says so on its first row.
fn codex_scrolled(screen: &str) -> bool {
    composer("codex", screen).is_some_and(|(_, rows)| {
        screen
            .lines()
            .nth(rows.start)
            .is_some_and(|row| crate::session::plain(row).trim_end().ends_with(SCROLLED))
    })
}
/// Claude Code draws an arbitrary suggested next prompt dim (SGR 2), separate from typed text.
fn typed(raw: &str) -> String {
    unstyled(raw, "2")
}
/// The text of `raw` not drawn in the SGR style `code` (2 dim, 3 italic).
fn unstyled(raw: &str, code: &str) -> String {
    let off = if code == "2" { "22" } else { "23" };
    let (mut out, mut dim, mut chars) = (String::new(), false, raw.chars().peekable());
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            if !dim {
                out.push(c);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                for p in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&p) {
                        if p == 'm' {
                            let mut ns = params.split([';', ':']);
                            while let Some(n) = ns.next() {
                                match n {
                                    _ if n == code => dim = true,
                                    _ if n == off || n.is_empty() || n == "0" => dim = false,
                                    // A colour's own numbers (38;5;2, 38;2;r;g;b) are not styles.
                                    "38" | "48" | "58" => {
                                        let skip = if ns.next() == Some("5") { 1 } else { 3 };
                                        ns.by_ref().take(skip).for_each(drop);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        break;
                    }
                    params.push(p);
                }
            }
            // OSC (a hyperlink): skip to BEL or ST.
            Some(']') => {
                while let Some(p) = chars.next() {
                    if p == '\x07' || (p == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}
/// Text as a box shows it, so a box can be compared with what was pasted: Claude Code draws a
/// paste composed (decomposed Hangul as one syllable) and tmux drops a lone zero-width character
/// (a final jamo with nothing before it). Seen live: five hours of messages held behind one paste.
fn shown(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.nfc()
        .filter(|c| c.is_whitespace() || unicode_width::UnicodeWidthChar::width(*c) != Some(0))
        .collect()
}
fn compact(s: &str) -> String {
    shown(s).chars().filter(|c| !c.is_whitespace()).collect()
}
/// A transition can swallow either end of a paste. This never claims text with extra content.
pub(crate) fn own_fragment(actual: &str, sent: &str) -> bool {
    let actual = compact(actual);
    let sent = compact(sent);
    !actual.is_empty()
        && (sent.starts_with(&actual)
            || sent.ends_with(&actual)
            || (["[Pastedtext", "[PastedContent", "[Pasted~"]
                .iter()
                .any(|prefix| actual.starts_with(prefix))
                && actual.ends_with(']')
                && actual.matches(']').count() == 1))
}

/// A chip left in the composer belongs at the computer, never in automatic cleanup.
pub(crate) fn hermes_chip(actual: &str) -> bool {
    actual.contains("[[")
}

// Native labels can be clipped or contain stale painted cells. Only a captured composer
// from the same live paste may authorize Hermes text; extra person text never matches it.
pub(crate) fn own_fragment_for(
    harness: &str,
    actual: &str,
    sent: &str,
    observed: Option<&str>,
) -> bool {
    if harness == "hermes" {
        return !actual.is_empty() && observed == Some(actual);
    }
    own_fragment(actual, sent)
}
pub(crate) fn own_paste(harness: &str, screen: &str, sent: &str, observed: Option<&str>) -> bool {
    let Some((actual, _)) = composer(harness, screen) else {
        return false;
    };
    if harness == "hermes" {
        return !actual.is_empty() && observed == Some(actual.as_str());
    }
    exact_own(&actual, sent)
}

/// A collapsed paste exposes no bytes with which to establish ownership.
pub(crate) fn opaque_paste(actual: &str) -> bool {
    let actual = compact(actual);
    ["[Pastedtext", "[PastedContent", "[Pasted~"]
        .iter()
        .any(|prefix| actual.starts_with(prefix))
        && actual.ends_with(']')
}

/// The native Claude badge carries an ID and a newline count, not the pasted bytes.
pub(crate) fn claude_badge(actual: &str) -> Option<(u64, u64)> {
    let text = compact(actual);
    let inner = text.strip_prefix("[Pastedtext#")?.strip_suffix(']')?;
    let (id, lines) = inner.split_once('+').map_or((inner, "0"), |(id, rest)| {
        (id, rest.strip_suffix("lines").unwrap_or("invalid"))
    });
    let id = id.parse::<u64>().ok().filter(|id| *id > 0)?;
    Some((id, lines.parse().ok()?))
}

/// A recovery must match all our text, never a lost end or an opaque paste badge.
/// Composer-added wraps may split a word or trim whitespace only at row boundaries.
pub(crate) fn exact_own(actual: &str, sent: &str) -> bool {
    let (actual, sent) = (shown(actual), shown(sent));
    if actual.trim().is_empty() {
        return false;
    }
    let mut rest = sent.trim();
    for (i, line) in actual.trim().lines().enumerate() {
        if i > 0 {
            rest = rest.trim_start_matches([' ', '\t']);
            if let Some(next) = rest.strip_prefix('\n') {
                rest = next.trim_start_matches([' ', '\t']);
            } else if line.trim().is_empty() {
                return false;
            }
        }
        let Some(next) = rest.strip_prefix(line.trim()) else {
            return false;
        };
        rest = next;
    }
    rest.is_empty()
}

/// Only inspect the visible editor. Wrapped rows/spacing do not make a false mix.
pub(crate) fn mixed(harness: &str, screen: &str, sent: &str) -> bool {
    let Some(actual) = draft(harness, screen) else {
        return false;
    };
    if actual.is_empty() || compact(&actual) == compact(sent) {
        return false;
    }
    if harness == "hermes" && own_paste(harness, screen, sent, None) {
        return false;
    }
    if harness == "claude" && scrolled_tail(&actual, sent, screen.lines().count()) {
        return false;
    }
    // The tail of our text, under Codex's own mark that the head is above it.
    if harness == "codex" && codex_scrolled(screen) && compact(sent).ends_with(&compact(&actual)) {
        return false;
    }
    // Each harness folds a long paste into its own placeholder: Claude `[Pasted text #1 +3 lines]`,
    // Codex `[Pasted Content 1234 chars]`, OpenCode `[Pasted ~1 lines]`.
    if let Some(start) = actual.find("[Pasted ")
        && let Some(end) = actual[start..].find(']')
    {
        let mut rest = actual.clone();
        rest.replace_range(start..start + end + 1, "");
        return !rest.trim().is_empty();
    }
    true
}

/// Claude Code caps its input box and scrolls a longer paste with no sign of it, drawing `❯` on
/// the first visible row: the box shows the end of the text. Only a full box scrolls, and Claude
/// word-wraps, so the hidden head ends at whitespace; a head lost in transit fails one or both.
/// shortcut: the cap is measured on 2.1.309 (rows 20, 24, 26 -> 5, 7, 8: half the pane less 5);
/// another cap only refuses again, as before.
fn scrolled_tail(actual: &str, sent: &str, height: usize) -> bool {
    let cap = (height / 2).saturating_sub(5);
    if cap < 2 || actual.lines().count() != cap {
        return false;
    }
    let (actual, sent) = (shown(actual), shown(sent));
    let mut head = sent.trim_end();
    for c in actual.chars().rev().filter(|c| !c.is_whitespace()) {
        let Some(rest) = head.trim_end().strip_suffix(c) else {
            return false;
        };
        head = rest;
    }
    !head.trim().is_empty() && head.ends_with(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_question_controls_inside_a_normal_draft_are_still_draft_text() {
        let screen = "› Explain the controls\n  tab or esc to clear notes | enter to submit answer\n\n  GPT-6.1-Sol · Context 25% used\n  ← for agents · ? for shortcuts\n";
        assert_eq!(
            draft("codex", screen).as_deref(),
            Some("Explain the controls\ntab or esc to clear notes | enter to submit answer")
        );
        assert!(!without_draft("codex", screen).contains("enter to submit answer"));
    }
    #[test]
    fn own_fragments_allow_lost_ends_but_never_extra_text() {
        let sent = "[from fixture] first line\nsecond line 끝";
        assert!(own_fragment(sent, sent));
        assert!(own_fragment("second line 끝", sent));
        assert!(own_fragment("[from fixture] first", sent));
        assert!(own_fragment("second\n  line 끝", sent));
        assert!(!own_fragment("", sent));
        assert!(!own_fragment("first line", sent));
        assert!(!own_fragment(&format!("{sent}PERSON"), sent));
        assert!(!own_fragment(&format!("PERSON{sent}"), sent));
        for badge in [
            "[Pasted text #1 +3 lines]",
            "[Pasted Content 701 chars]",
            "[Pasted ~1 lines]",
        ] {
            assert!(own_fragment(badge, sent));
            assert!(!own_fragment(&format!("{badge}PERSON"), sent));
            assert!(!own_fragment(&format!("PERSON{badge}"), sent));
        }
    }
    #[test]
    fn a_paste_the_box_draws_composed_or_without_a_lone_jamo_is_still_ours() {
        // The text that stuck: decomposed Hangul and a lone final jamo, as the box showed it.
        let sent = "NFD \u{ac01} (\u{1100}\u{1161}\u{11a8}) cuts after \u{1100}; before trailing \u{11a8}. end";
        let box_ = "NFD 각 (각) cuts after \u{1100}; before trailing . end";
        let screen = format!("❯ {box_}\n────\n  footer");
        assert!(!mixed("claude", &screen, sent));
        assert!(own_fragment(box_, sent));
        assert!(exact_own(box_, sent));
        assert!(own_fragment("NFD 각 (각) cuts", sent));
        // A person's extra text, also in another script, is never ours.
        for extra in ["사람", "e\u{301}", "x"] {
            assert!(!own_fragment(&format!("{box_}{extra}"), sent));
            assert!(!exact_own(&format!("{box_}{extra}"), sent));
            assert!(mixed("claude", &format!("❯ {box_}{extra}\n────"), sent));
        }
        // A person who types only a different syllable is not the paste.
        assert!(!own_fragment("NFD 각 (깍)", sent));
    }
    #[test]
    fn a_pasted_message_that_mentions_a_model_or_shortcuts_is_read_whole() {
        // Seen live: a message containing "(4 GPT-6 Luna low turns)" was cut at that line,
        // called mixed and left unsent in the box, holding six messages behind it.
        let sent = "[from w] done: tests pass\n(4 GPT-6 Luna low turns), see ? for shortcuts";
        let screen = "❯ [from w] done: tests pass\n  (4 GPT-6 Luna low turns), see ? for shortcuts\n────\n  footer";
        assert_eq!(
            draft("claude", screen).as_deref(),
            Some("[from w] done: tests pass\n(4 GPT-6 Luna low turns), see ? for shortcuts")
        );
        assert!(!mixed("claude", screen, sent));
        // Codex's real footer still ends its text.
        let codex = "› typed\n  GPT-6.1-Sol medium · Context 3% used\n  ? for shortcuts";
        assert_eq!(draft("codex", codex).as_deref(), Some("typed"));
    }
    #[test]
    fn codex_dim_nonplaceholder_is_a_draft_not_a_suggestion() {
        let screen = "\x1b[1;2m» synthetic queued draft\x1b[0m\n  ← for agents · ? for shortcuts";
        assert_eq!(
            draft("codex", screen).as_deref(),
            Some("synthetic queued draft")
        );
        assert_eq!(
            label_suggestion("codex", screen)[0],
            "» synthetic queued draft"
        );
        assert_eq!(
            draft("codex", "» \x1b[2mAsk Codex to do anything\x1b[0m").as_deref(),
            Some("")
        );
    }
    #[test]
    fn qwen_placeholder_is_empty_and_its_draft_drops_the_cursor() {
        let screen = |name: &str| {
            std::fs::read_to_string(format!(
                "{}/tests/fixtures/harness-screens/qwen-{name}.ansi",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
        };
        assert_eq!(draft("qwen", &screen("idle")).as_deref(), Some(""));
        assert_eq!(draft("qwen", &screen("working")).as_deref(), Some(""));
        // Its placeholder is translated: an empty box is told by its cursor, not the words.
        assert_eq!(draft("qwen", &screen("idle-zh")).as_deref(), Some(""));
        assert_eq!(draft("qwen", &screen("working-zh")).as_deref(), Some(""));
        // A permission menu replaces the box; the person's prompt in the transcript is no editor.
        assert_eq!(draft("qwen", &screen("permission-under-prompt")), None);
        // The slash-command popup under the box ("  > quit  exit the cli") is no editor either.
        assert_eq!(
            draft("qwen", &screen("slash-popup")).as_deref(),
            Some("/quit")
        );
        assert!(!mixed("qwen", &screen("slash-popup"), "/quit"));
        let typed = screen("multiline-draft");
        assert_eq!(
            draft("qwen", &typed).as_deref(),
            Some(
                "first line of a note\nsecond line of the same note that is fairly long so it wraps around the edge of the box maybe yes\nindeed it goes on"
            )
        );
        assert!(!mixed(
            "qwen",
            &typed,
            "first line of a note\nsecond line of the same note that is fairly long so it wraps around the edge of the box maybe yes indeed it goes on"
        ));
    }
    #[test]
    fn kimi_box_draft_is_read_and_its_transcript_prompt_is_not() {
        let screen = |name: &str| {
            std::fs::read_to_string(format!(
                "{}/tests/fixtures/harness-screens/kimi-{name}.ansi",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
        };
        assert_eq!(draft("kimi", &screen("idle")).as_deref(), Some(""));
        assert_eq!(draft("kimi", &screen("done-idle")).as_deref(), Some(""));
        assert_eq!(draft("kimi", &screen("working")).as_deref(), Some(""));
        let typed = screen("multiline-draft");
        assert_eq!(
            draft("kimi", &typed).as_deref(),
            Some(
                "first line of a note\nsecond line of the same note that is fairly long so it wraps around the edge of the box maybe yes indeed it\ngoes on"
            )
        );
        assert!(!mixed(
            "kimi",
            &typed,
            "first line of a note\nsecond line of the same note that is fairly long so it wraps around the edge of the box maybe yes indeed it goes on"
        ));
    }
    #[test]
    fn hermes_placeholder_is_empty_and_its_wrapped_draft_is_read_whole() {
        let screen = |name: &str| {
            std::fs::read_to_string(format!(
                "{}/tests/fixtures/harness-screens/hermes-{name}.ansi",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
        };
        assert_eq!(draft("hermes", &screen("idle")).as_deref(), Some(""));
        assert_eq!(draft("hermes", &screen("working")).as_deref(), Some(""));
        let typed = screen("multiline-draft");
        assert_eq!(
            draft("hermes", &typed).as_deref(),
            Some(
                "first line of a note\nsecond line of the same note that is fairly long so it wraps around the edge of the box maybe yes in\ndeed it goes on"
            )
        );
        let sent = "first line of a note\nsecond line of the same note that is fairly long so it wraps around the edge of the box maybe yes indeed it goes on";
        assert!(!mixed("hermes", &typed, sent));
        assert!(mixed("hermes", &typed, "another message"));
    }

    #[test]
    fn an_opencode_placeholder_in_palette_grey_is_not_a_draft() {
        // OpenCode 2.0.32, empty editor (seen live: messages were held as "typing").
        let screen = "  \x1b[38;5;75m┃\x1b[38;5;15m\x1b[48;5;234m  \x1b[38;5;8mAsk anything… \"What is the tech stack of this project?\"\x1b[38;5;15m   \x1b[48;5;232m\n  \x1b[38;5;75m┃\x1b[38;5;15m  \n  \x1b[38;5;75m┃\x1b[38;5;15m  Build · Some Model\n  \x1b[38;5;75m╹▀▀▀▀▀▀▀▀\n";
        assert_eq!(draft("opencode", screen), Some(String::new()));
        let typed = screen.replace(
            "\x1b[38;5;8mAsk anything… \"What is the tech stack of this project?\"",
            "fix the build",
        );
        assert_eq!(draft("opencode", &typed).as_deref(), Some("fix the build"));
    }
    #[test]
    fn queued_rows_menus_mixes_and_unknown_harnesses() {
        assert_eq!(
            draft(
                "claude",
                "❯ old queued message\n────────────────\n❯ \n────────────────"
            ),
            Some(String::new())
        );
        assert_eq!(
            draft("claude", "❯ Try \"fix it\" plus my draft"),
            Some("Try \"fix it\" plus my draft".into())
        );
        assert_eq!(
            draft("claude", "\x1b[37m❯ Try \"fix it\"\x1b[0m"),
            Some("Try \"fix it\"".into())
        );
        assert_eq!(draft("claude", "❯ 1. Yes"), None);
        assert_eq!(draft("unknown", "› abc"), None);
        assert!(!mixed(
            "codex",
            "› [from sender] message",
            "[from sender] message"
        ));
        assert!(mixed(
            "codex",
            "› abc[from sender] message",
            "[from sender] message"
        ));
        assert!(!mixed("codex", "› [Pasted text #1 +3 lines]", "long paste"));
        assert!(mixed(
            "codex",
            "› abc [Pasted text #1 +3 lines]",
            "long paste"
        ));
        assert!(!mixed(
            "codex",
            "› [Pasted Content 1234 chars]",
            "long paste"
        ));
        // Claude Code's suggested next prompt, in the shape seen live (any text): drawn dim, never
        // typed by the person.
        let suggested = "\x1b[39m❯ \x1b[2m다음 단계를 진행해 주세요\x1b[0m";
        assert_eq!(draft("claude", suggested).as_deref(), Some(""));
        // One starting "0." is still the box under its rule, not a menu choice (live 2026-10-23).
        let rule = "─".repeat(40);
        let numbered =
            format!("❯ old\n{rule}\n\x1b[39m❯\u{a0}\x1b[2m0.12.0 배포는?\x1b[0m\n{rule}");
        assert_eq!(draft("claude", &numbered).as_deref(), Some(""));
        assert_eq!(
            label_suggestion("claude", &numbered)[2],
            "❯ [suggestion shown by the harness, not typed: 0.12.0 배포는?]"
        );
        // `session read` labels it, so an agent reading the screen cannot take it for the
        // person's words; typed text and placeholders read as they are.
        assert_eq!(
            label_suggestion("claude", &format!("● done\n{suggested}")),
            [
                "● done",
                "❯ [suggestion shown by the harness, not typed: 다음 단계를 진행해 주세요]"
            ]
        );
        assert_eq!(
            label_suggestion("claude", "\x1b[39m❯ ab\x1b[2mc more\x1b[0m"),
            ["❯ ab [suggestion shown by the harness, not typed: c more]"]
        );
        assert_eq!(
            label_suggestion("claude", "❯ typed by me"),
            ["❯ typed by me"]
        );
        assert_eq!(
            crate::session::plain("a \x1b]8;id=1;https://x.invalid/1\x1b\\PR #1\x1b]8;;\x07 b"),
            "a PR #1 b",
            "a hyperlink leaves only its text"
        );
        assert_eq!(
            label_suggestion(
                "codex",
                "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"
            ),
            ["› Ask Codex to do anything"]
        );
        assert_eq!(
            draft("claude", "\x1b[39m❯ ab\x1b[2mc rest of a suggestion\x1b[0m").as_deref(),
            Some("ab")
        );
        assert_eq!(
            draft("claude", "\x1b[38;5;2m❯ \x1b[38;2;2;2;2mtyped\x1b[0m").as_deref(),
            Some("typed"),
            "colour numbers are not the dim style"
        );
        // An idle Codex 0.163 composer seen live: `»` below an old `›` prompt in the transcript.
        let idle = "› [from x] an old prompt\n\n• done\n\n» Ask Codex to do anything\n  GPT-6.1-Sol ultra · Context 25% used · weekly 94% left";
        assert_eq!(draft("codex", idle).as_deref(), Some(""));
        assert_eq!(
            draft(
                "codex",
                &idle.replace("» Ask Codex to do anything", "» typed")
            )
            .as_deref(),
            Some("typed")
        );
        let opencode =
            "  ┃\n  ┃  [Pasted ~1 lines]\n  ┃\n  ┃  Build · Some Model OpenCode\n  ╹▀▀▀▀▀▀▀▀";
        assert!(!mixed("opencode", opencode, "[from sender] a long message"));
        assert!(mixed(
            "opencode",
            &opencode.replace("[Pasted", "abc [Pasted"),
            "[from sender] a long message"
        ));
    }
    #[test]
    fn recent_input_has_full_range_and_exact_three_second_boundary() {
        assert!(recent(Duration::ZERO, Duration::from_millis(2999)));
        assert!(!recent(Duration::ZERO, Duration::from_secs(3)));
        assert!(recent(Duration::MAX, Duration::MAX));
        assert!(recent(
            Duration::MAX - Duration::from_nanos(1),
            Duration::MAX
        ));
        assert!(recent(Duration::MAX, Duration::ZERO));
        assert!(!recent(Duration::ZERO, Duration::MAX));
    }
    #[test]
    fn own_recovery_requires_complete_text_and_preserves_within_row_spaces() {
        for actual in [
            "header body tail",
            "header body\n  tail",
            "header bo\n  dy tail",
        ] {
            assert!(exact_own(actual, "header body tail"), "{actual:?}");
        }
        assert!(exact_own("line one\n\nline two", "line one\n\nline two"));
        for actual in [
            "body tail",
            "header body",
            "header body tail PERSON",
            "header  body tail",
            "header\n\nbody tail",
            "[Pasted text #1 +2 lines]",
            "",
        ] {
            assert!(!exact_own(actual, "header body tail"), "{actual:?}");
        }
    }
    #[test]
    fn claude_update_title_and_queue_hint_are_chrome_not_human_drafts() {
        for working in ["", "esc to interrupt\n"] {
            for text in [
                "",
                "synthetic full message",
                "Press up to edit queued messages",
            ] {
                let raw = format!(
                    "{working}\x1b[38;5;114m✔ Update installed · Restart to update\x1b[0m\n──── fixture title ────\n❯ {text}\n────────────────────\n"
                );
                let expected = if text.starts_with("Press up") {
                    ""
                } else {
                    text
                };
                assert_eq!(draft("claude", &raw).as_deref(), Some(expected));
            }
        }
    }
}

#[cfg(test)]
mod hermes_observed_ownership_tests {
    #[test]
    fn a_persons_append_or_replacement_never_matches_our_observed_composer() {
        use super::*;
        let observed = "[[ own native token ]]";
        assert!(own_fragment_for(
            "hermes",
            observed,
            "logical body",
            Some(observed)
        ));
        for actual in [
            "[[ own native token ]] PERSONWORDS",
            "[[ a different token ]]",
            "[[ own native token ]] [[ person token ]]",
            "[[ own native token ]]\nperson text",
        ] {
            assert!(
                !own_fragment_for("hermes", actual, "logical body", Some(observed)),
                "{actual}"
            );
        }
        let clipped = "[[ native NFD label …";
        assert!(own_fragment_for(
            "hermes",
            clipped,
            "logical body",
            Some(clipped)
        ));
        assert!(!own_fragment_for("hermes", clipped, "logical body", None));
    }
}
