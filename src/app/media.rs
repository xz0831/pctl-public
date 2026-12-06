//! Authority and cache identity of the media displayed in a cell.
use super::{
    App, DocRow, Id,
    gfx::{self, MediaKey},
};
use crate::{Core, docs::LocalPreview};
use anyhow::{Result, ensure};
use std::path::PathBuf;
#[derive(Clone)]
pub(super) enum Source {
    Shown(DocRow),
    File(LocalPreview),
}
impl Source {
    pub fn kind(&self) -> &str {
        match self {
            Self::Shown(d) => &d.kind,
            Self::File(f) => f.kind,
        }
    }
    pub fn path(&self) -> &str {
        match self {
            Self::Shown(d) => &d.path,
            Self::File(f) => f.path.to_str().unwrap_or(""),
        }
    }
    pub fn machine(&self) -> &str {
        match self {
            Self::Shown(d) => &d.machine,
            Self::File(_) => "",
        }
    }
    pub fn remote(&self) -> bool {
        !self.machine().is_empty()
    }
    pub fn size(&self) -> u64 {
        match self {
            Self::Shown(d) => d.size,
            Self::File(f) => f.size,
        }
    }
    pub fn shown(&self) -> Option<&DocRow> {
        match self {
            Self::Shown(d) => Some(d),
            Self::File(_) => None,
        }
    }
    pub fn stamp(&self) -> (u64, u64, String) {
        match self {
            Self::Shown(d) => (d.shown, d.size, d.rev.clone()),
            Self::File(_) => {
                let stamp = super::page::file_stamp(self.path());
                (0, stamp.map_or(0, |v| v.0), format!("{stamp:?}"))
            }
        }
    }
    pub fn page(&self, core: &Core, cap: u64) -> Result<PathBuf> {
        ensure!(!self.remote(), "the file belongs to another computer");
        match self {
            Self::Shown(d) => core.doc_page(&d.id, cap),
            Self::File(f) => core.preview_page(f, cap),
        }
    }
    pub fn image(&self, core: &Core, cap: u64) -> Result<Vec<u8>> {
        ensure!(!self.remote(), "the file belongs to another computer");
        match self {
            Self::Shown(d) => core.doc_image(&d.id, cap),
            Self::File(f) => core.preview_image(f, cap),
        }
    }
}
impl App {
    pub(super) fn active_media(&self, cell: u32) -> Option<(MediaKey, Source)> {
        let pane = self.panes.get(&cell)?;
        if let Some(dc) = &pane.doc {
            if let super::doccell::Body::Media {
                source, generation, ..
            } = &dc.body
            {
                let source = match source.as_ref() {
                    Source::Shown(d) => Source::Shown(
                        self.docs
                            .iter()
                            .chain(&self.done_docs)
                            .find(|r| r.machine == d.machine && r.id == d.id)?
                            .clone(),
                    ),
                    Source::File(f) => Source::File(f.clone()),
                };
                return Some((
                    MediaKey::Preview {
                        cell,
                        generation: *generation,
                    },
                    source,
                ));
            }
            return None;
        }
        let d = self.card_row(cell)?;
        Some((
            MediaKey::Shown(Id::new(&d.machine, &d.id)),
            Source::Shown(d.clone()),
        ))
    }
    pub(super) fn media_body_visible(&self, cell: u32) -> bool {
        let Some(p) = self.panes.get(&cell) else {
            return false;
        };
        if let Some(dc) = &p.doc {
            return dc
                .reader
                .as_ref()
                .and_then(|r| r.external_content_rect())
                .is_some_and(|r| r.width > 0 && r.height > 0);
        }
        p.card.is_some() && p.inner.width > 0 && p.inner.height > 0
    }
    pub(super) fn take_media_view(&mut self, key: &MediaKey) -> Option<gfx::SavedView> {
        let MediaKey::Preview { cell, generation } = key else {
            return None;
        };
        let dc = self.panes.get_mut(cell)?.doc.as_mut()?;
        match &mut dc.body {
            super::doccell::Body::Media {
                generation: g,
                view,
                ..
            } if g == generation => view.take(),
            _ => None,
        }
    }
    pub(super) fn retire_media_input(&mut self, cell: u32) {
        if self.live.as_ref().is_some_and(|l| l.cell == cell) {
            self.close_live();
        }
    }
}
