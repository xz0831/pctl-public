//! A picture of a document for a viewer on another computer. The computer that owns the document draws
//! it (a page by its headless browser, a PDF page by the `hayro` child, a picture is the file) and the
//! bridge carries the PNG in one line (`doc_picture`, cap `doc_picture`), so the viewer draws it
//! through the same kitty path as a document of its own. A drawn page or PDF page is kept in the
//! owner's state for the next ask (same document version, same size), so a second viewer or a second
//! look costs no render.
use super::{gfx, page, pdf, term};
use crate::Core;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

/// The most a carried PNG may be: its base64 must fit a bridge line (12 MiB).
pub const CARRIED: usize = 8 << 20;
/// How many drawn pictures the owner keeps, and how many bytes of them.
const KEEP_FILES: usize = 48;
const KEEP_BYTES: u64 = 128 << 20;

/// A picture as the viewer gets it.
pub struct Carried {
    pub png: Vec<u8>,
    pub px: (u32, u32),
    /// A PDF page: which page this is and how many pages the file has.
    pub pdf: Option<(u32, u32)>,
    /// A page picture that is only the page's top (too long even at one pixel a CSS pixel).
    pub cut: bool,
}

/// What the viewer asks for a page: the numbers of its `page::Shot`, in this order.
pub fn shot_wire(s: &page::Shot) -> Value {
    json!([s.px_w, s.css_w, s.scale, s.row, s.css_h, s.max_h])
}
pub(super) fn shot_of(v: &Value) -> Result<page::Shot> {
    let n: Vec<u32> = v
        .as_array()
        .context("a page needs its size")?
        .iter()
        .filter_map(|x| x.as_u64().and_then(|n| u32::try_from(n).ok()))
        .collect();
    let [px_w, css_w, scale, row, css_h, max_h] = n[..] else {
        bail!("a page's size is six numbers");
    };
    ensure!(
        (1..=gfx::MAX_SIDE).contains(&px_w)
            && css_w >= 1
            && (1..=4).contains(&scale)
            && (1..=512).contains(&row)
            && css_h >= 1
            && max_h >= row
            && max_h <= 16384,
        "that page size is not one a cell has"
    );
    Ok(page::Shot {
        px_w,
        css_w,
        scale,
        row,
        css_h,
        max_h,
    })
}

/// The owner's answer to a viewer's `doc_picture`: `{png (base64), px, pdf}`.
pub fn carry(core: &Core, req: &Value) -> Result<Value> {
    let id = req["doc"].as_str().context("missing doc")?;
    let doc = core
        .doc_list(None)
        .into_iter()
        .find(|d| d.id == id)
        .with_context(|| format!("unknown document {id}"))?;
    let kind = if doc.kind.is_empty() {
        crate::docs::kind_of(Path::new(&doc.path)).to_string()
    } else {
        doc.kind.clone()
    };
    let carried = match kind.as_str() {
        "image" => {
            let png = core.doc_image(id, gfx::MAX_BYTES)?;
            let px = gfx::png_size(&png).context("not a whole PNG, or too large to draw")?;
            Carried {
                png,
                px,
                pdf: None,
                cut: false,
            }
        }
        "page" => {
            let shot = shot_of(&req["shot"])?;
            let path = core.doc_page(id, page::MAX_HTML)?;
            let key = key(&path, &format!("page {:?}", shot));
            kept(&core.state, &key).map_or_else(
                || {
                    let browser = page::browser()
                        .context("no browser found on this computer (PCTL_BROWSER names one)")?;
                    let (png, px, cut) = page::render(&browser, &path, &shot)?;
                    let c = Carried {
                        png,
                        px,
                        pdf: None,
                        cut,
                    };
                    keep(&core.state, &key, &c);
                    Ok::<_, anyhow::Error>(c)
                },
                Ok,
            )?
        }
        "pdf" => {
            let n = |name: &str| {
                req[name]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .with_context(|| format!("a PDF page needs {name}"))
            };
            let (pg, width, row) = (n("page")?, n("width")?, n("row")?);
            ensure!(
                (1..=gfx::MAX_SIDE).contains(&width) && (1..=512).contains(&row),
                "that PDF page size is not one a cell has"
            );
            let path = core.doc_page(id, pdf::MAX_BYTES)?;
            let key = key(&path, &format!("pdf {pg} {width} {row}"));
            kept(&core.state, &key).map_or_else(
                || {
                    let r = pdf::render(&path, pg, width, row, pdf::Out::Png)?;
                    let c = Carried {
                        png: r.data,
                        px: r.px,
                        pdf: Some((r.page, r.pages)),
                        cut: false,
                    };
                    keep(&core.state, &key, &c);
                    Ok::<_, anyhow::Error>(c)
                },
                Ok,
            )?
        }
        other => bail!("a document of kind {other} is not drawn"),
    };
    ensure!(
        carried.png.len() <= CARRIED,
        "the picture is too large to carry ({} MiB)",
        carried.png.len() >> 20
    );
    Ok(json!({
        "png": term::base64(&carried.png),
        "px": [carried.px.0, carried.px.1],
        "pdf": carried.pdf.map(|(page, pages)| json!([page, pages])),
        "cut": carried.cut,
    }))
}

/// The viewer's side: what the owner carried, checked as a picture of ours would be.
pub fn received(v: &Value) -> Result<Carried> {
    ensure!(
        v["ok"].as_bool() != Some(false),
        "{}",
        v["error"].as_str().unwrap_or("not drawn")
    );
    let png = term::unbase64(v["png"].as_str().context("no picture came")?)
        .context("the picture is not base64")?;
    let px = gfx::png_size(&png).context("not a whole PNG, or too large to draw")?;
    let pdf = match v["pdf"].as_array().map(|a| a.as_slice()) {
        Some([page, pages]) => Some((
            u32::try_from(page.as_u64().unwrap_or(0))?,
            u32::try_from(pages.as_u64().unwrap_or(0))?,
        )),
        _ => None,
    };
    Ok(Carried {
        png,
        px,
        pdf,
        cut: v["cut"] == true,
    })
}

/// The name a drawn picture is kept under: the file (where and which version) and how it was drawn.
fn key(path: &Path, how: &str) -> String {
    let (len, mtime) = fs::metadata(path).map_or((0, 0), |m| {
        (
            m.len(),
            m.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos()),
        )
    });
    let sum = Sha256::digest(format!("{}|{len}|{mtime}|{how}", path.display()));
    sum.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn dir(state: &Path) -> std::path::PathBuf {
    state.join("pictures")
}

fn kept(state: &Path, key: &str) -> Option<Carried> {
    let d = dir(state);
    let png = fs::read(d.join(format!("{key}.png"))).ok()?;
    let meta: Value =
        serde_json::from_slice(&fs::read(d.join(format!("{key}.json"))).ok()?).ok()?;
    let px = gfx::png_size(&png)?;
    let pdf = match meta["pdf"].as_array().map(|a| a.as_slice()) {
        Some([page, pages]) => Some((page.as_u64()? as u32, pages.as_u64()? as u32)),
        _ => None,
    };
    // Looked at again: it stays among the newest.
    let _ = fs::OpenOptions::new()
        .append(true)
        .open(d.join(format!("{key}.json")))
        .and_then(|f| f.set_modified(std::time::SystemTime::now()));
    Some(Carried {
        png,
        px,
        pdf,
        cut: meta["cut"] == true,
    })
}

fn keep(state: &Path, key: &str, c: &Carried) {
    let d = dir(state);
    if crate::private_dir(&d).is_err() {
        return;
    }
    let meta = json!({"pdf": c.pdf.map(|(p, n)| json!([p, n])), "cut": c.cut}).to_string();
    // The meta goes first: a picture without one is not read.
    let _ = crate::atomic::write(
        &d.join(format!("{key}.json")),
        meta.as_bytes(),
        0o666,
        crate::atomic::Flush::No,
    )
    .and_then(|()| {
        crate::atomic::write(
            &d.join(format!("{key}.png")),
            &c.png,
            0o666,
            crate::atomic::Flush::No,
        )
    });
    sweep(&d);
}

/// Keep the newest pictures: at most `KEEP_FILES` and `KEEP_BYTES`.
fn sweep(dir: &Path) {
    let mut pics: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            let json = e.path().with_extension("json");
            let when = fs::metadata(&json).ok()?.modified().ok()?;
            Some((when, e.path(), m.len()))
        })
        .collect();
    pics.sort_by_key(|p| std::cmp::Reverse(p.0));
    let mut bytes = 0;
    for (i, (_, path, len)) in pics.iter().enumerate() {
        bytes += len;
        if i >= KEEP_FILES || bytes > KEEP_BYTES {
            let _ = fs::remove_file(path);
            let _ = fs::remove_file(path.with_extension("json"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        // A whole PNG as far as pctl looks: header, IHDR, IDAT, IEND with real CRCs.
        fn crc(data: &[u8]) -> u32 {
            let mut c = 0xffff_ffffu32;
            for &b in data {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 == 1 {
                        0xedb8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        }
        fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
            let mut c = (data.len() as u32).to_be_bytes().to_vec();
            c.extend_from_slice(kind);
            c.extend_from_slice(data);
            c.extend_from_slice(&crc(&c[4..]).to_be_bytes());
            c
        }
        let mut ihdr = [w.to_be_bytes(), h.to_be_bytes()].concat();
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        [
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..],
            &chunk(b"IHDR", &ihdr),
            &chunk(b"IDAT", b"pixels"),
            &chunk(b"IEND", b""),
        ]
        .concat()
    }

    #[test]
    fn a_page_size_is_six_numbers_a_cell_could_have() {
        let s = page::shot(100, 30, (9, 18)).unwrap();
        assert_eq!(shot_of(&shot_wire(&s)).unwrap(), s);
        for bad in [
            json!(null),
            json!([1, 2, 3]),
            json!([0, 1, 1, 18, 1, 18]),
            json!([9000, 1, 1, 18, 1, 18]),
            json!([900, 900, 9, 18, 100, 18]),
            json!([900, 900, 1, 18, 100, 99999]),
            json!([900, 900, 1, 0, 100, 18]),
        ] {
            assert!(shot_of(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_drawn_picture_is_kept_for_the_same_file_and_size_only() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let file = files.path().join("p.html");
        fs::write(&file, "<h1>x</h1>").unwrap();
        let a = key(&file, "page [1]");
        assert_eq!(a, key(&file, "page [1]"));
        assert_ne!(a, key(&file, "page [2]"), "another size is another picture");
        assert!(kept(state.path(), &a).is_none());
        let drawn = Carried {
            png: png(40, 20),
            px: (40, 20),
            pdf: Some((2, 9)),
            cut: false,
        };
        keep(state.path(), &a, &drawn);
        let back = kept(state.path(), &a).expect("kept");
        assert_eq!(
            (back.px, back.pdf, back.png),
            ((40, 20), Some((2, 9)), drawn.png)
        );
        // The file changed: another version, so another picture.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&file, "<h1>changed, longer</h1>").unwrap();
        assert_ne!(a, key(&file, "page [1]"));
        assert!(kept(state.path(), &key(&file, "page [1]")).is_none());
    }

    #[test]
    fn the_owner_keeps_the_newest_pictures_and_forgets_the_rest() {
        let state = tempfile::tempdir().unwrap();
        let c = Carried {
            png: png(8, 8),
            px: (8, 8),
            pdf: None,
            cut: false,
        };
        for i in 0..KEEP_FILES + 6 {
            keep(state.path(), &format!("k{i:03}"), &c);
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        let left = fs::read_dir(dir(state.path()))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
            .count();
        assert_eq!(left, KEEP_FILES);
        assert!(kept(state.path(), "k000").is_none() && kept(state.path(), "k053").is_some());
    }

    #[test]
    fn what_the_owner_carried_is_checked_like_a_picture_of_ours() {
        let whole = png(30, 12);
        let ok = json!({"ok": true, "png": term::base64(&whole), "px": [30, 12], "pdf": [1, 4]});
        let got = received(&ok).unwrap();
        assert_eq!((got.px, got.pdf, got.png), ((30, 12), Some((1, 4)), whole));
        assert!(received(&json!({"ok": true, "png": term::base64(b"not a png")})).is_err());
        assert!(received(&json!({"ok": true})).is_err());
        let err = received(&json!({"ok": false, "error": "no browser found on this computer"}))
            .err()
            .unwrap();
        assert!(err.to_string().contains("no browser found"), "{err}");
    }
}
