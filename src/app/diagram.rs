//! Diagrams in a document cell: a ```` ```mermaid ```` block of the reader is drawn as a picture by
//! the page path (the headless browser renders mdweb's sealed diagram page, pele inline, no
//! network), once per source, width and colours, and placed on the rows the reader keeps for it.
//! Where the terminal draws no pictures, or there is no browser, the block shows its source under
//! a `diagram` row and Enter opens it, drawn, in the person's browser.
use super::gfx::{Crop, Graphics, Loaded, Pic, Want};
use super::page;
use anyhow::{Context, Result};
use mdv::view::Reader;
use ratatui::{layout::Rect, style::Color};
use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
};

/// Pictures kept for diagrams no longer on screen, to show again without a render.
const KEEP: usize = 32;
/// The `epoch` of a picture that is not in the terminal (it left the screen), and of one that is
/// on screen again and is to be sent.
const OFF: u32 = u32::MAX;
const WANTED: u32 = u32::MAX - 1;

/// The diagrams' pictures, by source, width and colours.
#[derive(Default)]
pub struct Diagrams {
    held: HashMap<u64, Pic>,
    /// Drawn this frame.
    seen: HashSet<u64>,
}

/// `bg,fg,line,surface` for the diagram page, from the reader's page (as the web reader does):
/// lines and boxes are the ink mixed into the paper, so the text in a box stays legible.
pub(super) fn colors(p: &crate::theme::Palette) -> Option<String> {
    let (bg, fg) = crate::theme::reader_colors(p);
    let (Color::Rgb(br, bg_, bb), Color::Rgb(fr, fg_, fb)) = (bg, fg) else {
        return None;
    };
    let mix = |pct: u16| {
        let m = |f: u8, b: u8| ((u16::from(f) * pct + u16::from(b) * (100 - pct)) / 100) as u8;
        format!("{:02x}{:02x}{:02x}", m(fr, br), m(fg_, bg_), m(fb, bb))
    };
    Some([mix(0), mix(100), mix(35), mix(8)].join(","))
}

/// A directory of this run that only this user reads; the page sweep removes it once the run
/// has ended.
fn private_dir(what: &str) -> Result<PathBuf> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pctl-page-{}-{what}{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

/// Enter on a diagram where it is not drawn: the page opens in the person's browser.
pub(super) fn open(source: &str, colors: Option<&str>) -> Result<()> {
    let file = private_dir("open")?.join("diagram.html");
    std::fs::write(&file, mdweb::diagram_page(source, colors))?;
    let command = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    crate::web::docs::launch_browser(command, &file.to_string_lossy())
}

/// The page drawn to a PNG as wide as `shot`, as tall as the diagram.
fn render(
    browser: &std::path::Path,
    source: &str,
    colors: Option<&str>,
    shot: &page::Shot,
) -> Result<Loaded> {
    let dir = private_dir("diagram")?;
    let file = dir.join("diagram.html");
    let drawn = std::fs::write(&file, mdweb::diagram_page(source, colors))
        .context("could not write the diagram page")
        .and_then(|()| page::render(browser, &file, shot));
    let _ = std::fs::remove_dir_all(&dir);
    let (data, px, _) = drawn?;
    Ok(Loaded {
        data,
        px,
        rgba: false,
        pdf: None,
        cut: false,
    })
}

/// The placement number of picture `i` of a cell: apart from the cells' own (`cell + 1`).
fn slot(cell: u32, i: usize) -> u32 {
    0x8000_0000 | (cell << 8) | (i as u32 & 0xff)
}

impl Diagrams {
    /// Before the reader is drawn: start what is not rendered yet, and tell the reader how many
    /// rows each picture that is ready takes. Without pictures the reader shows the sources.
    /// The picture of each block, by its fingerprint.
    pub(super) fn prepare(
        &mut self,
        reader: &mut Reader,
        gfx: &Graphics,
        colors: Option<&str>,
    ) -> HashMap<u64, u64> {
        let mut rows = HashMap::new();
        let mut keys = HashMap::new();
        let shot = page::shot(reader.text_columns(), 1, gfx.cell);
        let browser = page::browser();
        if let (true, Some(shot), Some(browser)) = (gfx.pictures(), shot, browser) {
            for (fingerprint, source) in reader.diagrams() {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                (&source, shot.px_w, shot.row, colors).hash(&mut h);
                let key = h.finish();
                self.seen.insert(key);
                keys.insert(fingerprint, key);
                let pic = self.held.entry(key).or_insert_with(|| {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (browser, colors) = (browser.clone(), colors.map(String::from));
                    std::thread::spawn(move || {
                        let _ = tx.send(render(&browser, &source, colors.as_deref(), &shot));
                    });
                    Pic::Loading(rx)
                });
                if let Pic::Ready { px, epoch, .. } = pic {
                    rows.insert(fingerprint, px.1.div_ceil(shot.row) as u16);
                    if *epoch == OFF {
                        *epoch = WANTED;
                    }
                }
            }
        }
        reader.set_diagram_rows(rows);
        keys
    }
    /// After the reader is drawn: where its pictures go in `r`, the reader's rectangle in cell
    /// `cell`. The rectangles the pictures take (to clear of text).
    pub(super) fn place(
        &self,
        reader: &Reader,
        keys: &HashMap<u64, u64>,
        cell: u32,
        r: Rect,
        gfx: &Graphics,
        want: &mut Vec<Want>,
    ) -> Vec<Rect> {
        let row = u32::from(gfx.cell.1.max(1));
        let mut out = Vec::new();
        for (i, p) in reader.diagram_places().into_iter().enumerate() {
            let Some(Pic::Ready { img, px, epoch, .. }) =
                keys.get(&p.fingerprint).and_then(|k| self.held.get(k))
            else {
                continue;
            };
            if *epoch != gfx.epoch() || p.x >= r.width || p.y >= r.height {
                continue;
            }
            let at = Rect {
                x: r.x + p.x,
                y: r.y + p.y,
                width: p.cols.min(r.width - p.x),
                height: p.rows.min(r.height - p.y),
            };
            let y = u32::from(p.skip) * row;
            let crop = Crop {
                x: 0,
                y,
                w: px.0,
                h: (u32::from(at.height) * row).min(px.1.saturating_sub(y)),
            };
            want.push((slot(cell, i), *img, at, Some(crop)));
            out.push(at);
        }
        out
    }
    /// Take what the renders finished and send it to the terminal, and send again what a screen
    /// clear may have dropped. Whether anything changed.
    pub(super) fn drive(&mut self, gfx: &mut Graphics) -> bool {
        let mut dirty = false;
        for pic in self.held.values_mut() {
            let next = match pic {
                Pic::Loading(rx) => match rx.try_recv() {
                    Err(std::sync::mpsc::TryRecvError::Empty) => continue,
                    Ok(Ok(l)) => match gfx.upload(&l.data) {
                        Some(img) => Pic::Ready {
                            img,
                            px: l.px,
                            png: l.data,
                            epoch: gfx.epoch(),
                        },
                        None => Pic::Failed("the terminal did not take it".into()),
                    },
                    Ok(Err(e)) => Pic::Failed(format!("{e:#}")),
                    Err(_) => Pic::Failed("could not be drawn".into()),
                },
                Pic::Ready { epoch, .. }
                    if *epoch == gfx.epoch() || *epoch == OFF || !gfx.settled() =>
                {
                    continue;
                }
                Pic::Ready { px, png, .. } => match gfx.upload(png) {
                    Some(img) => Pic::Ready {
                        img,
                        px: *px,
                        png: std::mem::take(png),
                        epoch: gfx.epoch(),
                    },
                    None => Pic::Failed("the terminal did not take it".into()),
                },
                Pic::Pixels { .. } | Pic::Failed(_) => continue,
            };
            *pic = next;
            dirty = true;
        }
        dirty
    }
    /// After a frame: the pictures not on screen leave the terminal; their PNG stays for a
    /// while (`KEEP`), to be sent again when the diagram comes back.
    pub(super) fn sweep(&mut self, gfx: &mut Graphics) {
        let seen = std::mem::take(&mut self.seen);
        for (key, pic) in &mut self.held {
            if let Pic::Ready { img, epoch, .. } = pic
                && !seen.contains(key)
                && *epoch != OFF
            {
                gfx.free(*img);
                *epoch = OFF;
            }
        }
        if self.held.len() > KEEP {
            self.held.retain(|key, _| seen.contains(key));
        }
    }
    /// Pictures off: everything goes, and the sources show.
    pub(super) fn clear(&mut self) {
        self.held.clear();
        self.seen.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cells_diagram_slots_are_apart_from_cell_placements_and_each_other() {
        assert_ne!(slot(3, 0), 3);
        assert_ne!(slot(3, 0), slot(3, 1));
        assert_ne!(slot(3, 0), slot(4, 0));
        // `p = slot + 1` stays a valid number for any cell the app makes.
        assert!(slot(0xffff, 255).checked_add(1).is_some());
    }

    #[test]
    fn the_diagram_colours_are_the_readers_paper_and_ink_and_boxes_stay_legible() {
        let mut p = crate::theme::ThemeName::default().palette();
        p.term_bg = Color::Rgb(0x10, 0x20, 0x30);
        p.term_fg = Color::Rgb(0xf0, 0xf0, 0xf0);
        crate::theme::set_paper_for_test(false);
        assert_eq!(colors(&p).as_deref(), Some("102030,f0f0f0,5e6873,21303f"));
        crate::theme::set_paper_for_test(true);
        let c = colors(&p).unwrap();
        assert!(c.starts_with("fdfbf6,2e2a22,"), "paper and ink: {c}");
        p.term_fg = Color::Indexed(7);
        crate::theme::set_paper_for_test(false);
        assert_eq!(colors(&p), None, "no true colour: pele's own");
    }

    #[test]
    fn a_render_is_sent_once_leaves_the_terminal_off_screen_and_is_sent_again_only_when_back() {
        let mut gfx = Graphics::new();
        gfx.caps.graphics_kitty = true;
        gfx.capture = Some(vec![]);
        let mut d = Diagrams::default();
        let (tx, rx) = std::sync::mpsc::channel();
        d.held.insert(7, Pic::Loading(rx));
        assert!(!d.drive(&mut gfx), "nothing yet");
        tx.send(Ok(Loaded {
            data: vec![1, 2, 3],
            px: (80, 32),
            rgba: false,
            pdf: None,
            cut: false,
        }))
        .unwrap();
        assert!(d.drive(&mut gfx));
        assert!(matches!(d.held[&7], Pic::Ready { epoch, .. } if epoch == gfx.epoch()));
        let sent = |g: &Graphics| String::from_utf8_lossy(g.capture.as_ref().unwrap()).into_owned();
        assert_eq!(sent(&gfx).matches("a=t,").count(), 1);
        // On screen this frame: it stays. Off screen: freed in the terminal, the PNG kept.
        d.seen.insert(7);
        d.sweep(&mut gfx);
        assert!(!sent(&gfx).contains("a=d,d=I"));
        d.sweep(&mut gfx);
        assert!(sent(&gfx).contains("a=d,d=I,i=1,"));
        assert!(matches!(&d.held[&7], Pic::Ready { epoch: OFF, png, .. } if png == &[1, 2, 3]));
        assert!(!d.drive(&mut gfx), "not sent again while off screen");
        // Back on screen (prepare marks it): sent again once, when no screen clear is recent.
        std::thread::sleep(std::time::Duration::from_millis(260));
        if let Some(Pic::Ready { epoch, .. }) = d.held.get_mut(&7) {
            *epoch = WANTED;
        }
        assert!(d.drive(&mut gfx));
        assert_eq!(sent(&gfx).matches("a=t,").count(), 2);
        assert!(!d.drive(&mut gfx));
    }
}
