//! What opening an item does by its kind, and the card a page or picture gets when an agent asks for
//! it beside itself. What agents showed in a project is listed in the reader's `Shown` list (shown.rs).
use super::{App, DocRow, Id, gfx::Scroll};
use crate::Core;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};

/// The glyph of a kind, as the sidebar's `≡` is for documents.
pub fn glyph(kind: &str) -> &'static str {
    match kind {
        "document" => "≡",
        "page" => "◧",
        "image" => "▣",
        "pdf" => "▤",
        _ => "·",
    }
}
/// "5m", "3h", "2d": how long ago, in the fewest characters.
pub fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}
/// What opening an item does, said in a word.
pub fn opens_in(kind: &str) -> &'static str {
    match kind {
        "document" => "the reader",
        "page" | "image" | "pdf" => "the browser",
        _ => "nowhere (not shown)",
    }
}

impl App {
    pub(super) fn is_card_cell(&self, cell: u32) -> bool {
        self.panes.get(&cell).is_some_and(|p| p.card.is_some())
    }
    /// A small card for a page or a picture: what it is and how to see it.
    pub(super) fn put_card(&mut self, cell: u32, doc: &Id) -> bool {
        if !self.doc_can_replace(cell) {
            return false;
        }
        self.retire_media_input(cell);
        self.stash_doc_pane(cell);
        let pane = self.panes.entry(cell).or_default();
        let old = pane.agent.take();
        pane.doc = None;
        pane.want_doc = None;
        pane.view.next = None;
        pane.card = Some(doc.clone());
        self.release(old);
        self.stamp(cell);
        true
    }
    /// Open an item the way its kind needs; it counts as read.
    pub(super) fn open_item(&mut self, core: &Core, d: &DocRow) {
        let id = Id::new(&d.machine, &d.id);
        match d.kind.as_str() {
            "document" => self.open_doc(core, &id),
            "pdf" if d.card() => self.open_doc(core, &id),
            "page" | "image" | "pdf" => {
                self.mark_read(&id);
                self.document_browser(&id);
            }
            _ => self.say(format!("{} is not shown here: {}", d.title, d.path)),
        }
    }
    pub(super) fn card_key(&mut self, core: &Core, k: &KeyEvent) {
        let cell = self.focused();
        if k.code == KeyCode::Char('b') {
            self.browse_card(cell);
            return;
        }

        let Some(id) = self.panes.get(&cell).and_then(|p| p.card.clone()) else {
            return;
        };
        if self.card_row(cell).is_some_and(|d| d.kind == "pdf") && self.pdf_key(core, cell, k) {
            return;
        }
        let how = match k.code {
            KeyCode::Up => Some(Scroll::Rows(-3)),
            KeyCode::Down => Some(Scroll::Rows(3)),
            KeyCode::PageUp => Some(Scroll::Pages(-1)),
            KeyCode::PageDown | KeyCode::Char(' ') => Some(Scroll::Pages(1)),
            KeyCode::Home => Some(Scroll::Top),
            KeyCode::End => Some(Scroll::Bottom),
            _ => None,
        };
        if let Some(how) = how
            && !self.live_scroll(cell, how)
        {
            self.scroll_page(cell, how);
        }
        if matches!(k.code, KeyCode::Enter | KeyCode::Char('o')) {
            let row = self
                .docs
                .iter()
                .chain(&self.done_docs)
                .find(|d| d.machine == id.machine && d.id == id.name)
                .cloned();
            match row {
                Some(d) => self.open_item(core, &d),
                None => self.say("That item is not listed any more"),
            }
        }
    }
    /// The row of a card's document, while it is listed.
    pub(super) fn card_row(&self, cell: u32) -> Option<&DocRow> {
        let id = self.panes.get(&cell)?.card.as_ref()?;
        self.docs
            .iter()
            .chain(&self.done_docs)
            .find(|d| d.machine == id.machine && d.id == id.name)
    }

    pub(super) fn render_card(&mut self, f: &mut Frame, id: u32, r: Rect) {
        let p = self.pal;
        f.render_widget(Block::default().style(p.base()), r);
        let Some(d) = self.card_row(id).cloned() else {
            self.center(f, r, vec![Line::from("That item is not listed any more")]);
            return;
        };
        // The longest of a page's lines that fits the cell.
        let fit = |lines: &[&str]| {
            let w = usize::from(r.width);
            let last = lines.last().copied().unwrap_or_default();
            lines
                .iter()
                .find(|l| l.chars().count() <= w)
                .copied()
                .unwrap_or(last)
                .to_string()
        };
        let hint = Line::from(Span::styled(
            if d.kind == "pdf" && d.card() {
                "Enter opens it in a viewer".to_string()
            } else if self.live_typing(id) {
                fit(&[
                    "Clicks and keys go to the page · Esc gives the keys back",
                    "Clicks and keys go to the page · Esc",
                    "Clicks and keys go to the page",
                ])
            } else if d.kind == "page" && self.gfx.pictures() {
                // A page opened by the menu and left with Esc still takes a click.
                let open = self.live.as_ref().is_some_and(|l| l.cell == id);
                if open || self.page_live && self.can_live(&d.machine) {
                    fit(&[
                        "Click to use it · Enter opens it in the browser",
                        "Click to use it · Enter opens the browser",
                        "Click to use it · Enter opens",
                    ])
                } else {
                    fit(&["Enter opens it in the browser", "Enter opens the browser"])
                }
            } else {
                format!("Enter opens it in {}", opens_in(&d.kind))
            },
            Style::default().fg(p.accent),
        ));
        let title = Line::from(Span::styled(
            format!("{} {}", glyph(&d.kind), d.title),
            Style::default().add_modifier(Modifier::BOLD),
        ));
        // The terminal draws the picture above two lines of text; its cells keep the terminal's own
        // background, since the picture sits below backgrounds.
        let pic = Rect {
            height: r.height.saturating_sub(2),
            ..r
        };
        if d.kind == "pdf" && d.card() {
            // The page and its line, or the card with the reason.
            match self.render_pdf(f, id, &d, r) {
                Ok(()) => return,
                Err(note) => return self.card_text(f, id, &d, r, hint, title, note),
            }
        }
        let note = match self.picture_in(id, &d, pic) {
            Ok(at) => {
                f.render_widget(Clear, at);
                let text = Rect {
                    y: r.bottom().saturating_sub(2),
                    height: 2.min(r.height),
                    ..r
                };
                f.render_widget(
                    Paragraph::new(vec![title, hint])
                        .alignment(ratatui::layout::Alignment::Center)
                        .style(p.base()),
                    text,
                );
                return;
            }
            Err(note) => note,
        };
        self.card_text(f, id, &d, r, hint, title, note);
    }
    /// The card as text: title, kind, who and when, how it opens, and why it is not drawn.
    #[allow(clippy::too_many_arguments)]
    fn card_text(
        &mut self,
        f: &mut Frame,
        _id: u32,
        d: &DocRow,
        r: Rect,
        hint: Line<'static>,
        title: Line<'static>,
        note: Option<String>,
    ) {
        let p = self.pal;
        let now = crate::now();
        let who = d.by.as_deref().unwrap_or("you");
        let mut lines = vec![
            title,
            Line::from(""),
            Line::from(format!(
                "{} · shown by {who} · {} ago",
                d.kind,
                ago(now, d.shown)
            )),
            Line::from(""),
            hint,
        ];
        if d.kind == "pdf" && d.card() {
            lines.push(Line::from(Span::styled(
                "t reads its text".to_string(),
                Style::default().fg(p.accent),
            )));
        }
        // The reason wraps to the cell: a long one is not cut at its edge.
        let width = usize::from(r.width.saturating_sub(4)).max(10);
        for part in note.iter().flat_map(|n| wrap(n, width)) {
            lines.push(Line::from(Span::styled(part, Style::default().fg(p.muted))));
        }
        self.center(f, r, lines);
    }
}

/// `text` broken at spaces into lines of at most `width` characters (a longer word is cut).
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for word in text.split_whitespace() {
        let mut word = word.chars().collect::<Vec<_>>();
        loop {
            let last = out.last().map_or(0, |l| l.chars().count());
            if let Some(l) = out.last_mut().filter(|_| last + 1 + word.len() <= width) {
                l.push(' ');
                l.extend(word.iter());
                break;
            }
            let take = word.len().min(width);
            out.push(word.drain(..take).collect());
            if word.is_empty() {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::wrap;

    #[test]
    fn a_reason_wraps_at_spaces_and_cuts_only_a_word_longer_than_the_line() {
        assert_eq!(
            wrap("not drawn: this terminal has no graphics", 51),
            ["not drawn: this terminal has no graphics"]
        );
        assert_eq!(
            wrap("a page of another computer is not drawn here", 20),
            ["a page of another", "computer is not", "drawn here"]
        );
        assert_eq!(wrap("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
        assert_eq!(wrap("", 10), Vec::<String>::new());
        assert!(
            wrap(
                "x y z the browser could not open the page (net::ERR_FILE_NOT_FOUND)",
                12
            )
            .iter()
            .all(|l| l.chars().count() <= 12)
        );
    }
}
