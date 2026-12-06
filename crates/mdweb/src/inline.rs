//! A sealed page (no network, no files) shows its relative images, styles and fonts because they
//! are put into it when it is served: `<img src=rel>` becomes a `data:` URI, `<link rel=stylesheet
//! href=rel>` a `<style>`, and the `url()` of a style (fonts, pictures) a `data:` URI. The page's
//! policy is not loosened; scripts, `@import`, `srcset` and `style=""` attributes are not touched.
//! Only files inside the page's own folder count (no `..`, no link out, nothing the host denies),
//! of an image, font or style type by content, within a size cap per file and per page. What is not
//! put in stays as written and is counted, so the page can say so.
use std::path::{Path, PathBuf};

const FILE_CAP: u64 = 2 * 1024 * 1024;
// The reply goes through the 8 MiB limit of the document bridge, after base64 (4/3 of this).
const PAGE_CAP: u64 = 5 * 1024 * 1024;

pub(crate) struct Inlined {
    pub html: Vec<u8>,
    /// Relative files of the page that were not put in (too big, wrong type, outside, missing).
    pub skipped: usize,
}

struct Page<'a> {
    /// The page's folder, opened once: every read goes from this handle, whatever the name
    /// `folder` comes to mean later.
    root: std::os::fd::OwnedFd,
    /// Where `root` is (asked of the handle), for the host's checks.
    folder: PathBuf,
    may: &'a dyn Fn(&Path) -> bool,
    used: u64,
    skipped: usize,
}

#[derive(PartialEq, Clone, Copy)]
enum Want {
    Image,
    Style,
    /// A `url()` of a style: a picture or a font.
    Asset,
}

pub(crate) fn inline_assets(html: &[u8], folder: &Path, may: &dyn Fn(&Path) -> bool) -> Inlined {
    let (Ok(text), Some(root)) = (std::str::from_utf8(html), open_dir(folder)) else {
        return Inlined {
            html: html.to_vec(),
            skipped: 0,
        };
    };
    let Some(folder) = path_of(&root) else {
        return Inlined {
            html: html.to_vec(),
            skipped: 0,
        };
    };
    let mut page = Page {
        root,
        folder,
        may,
        used: 0,
        skipped: 0,
    };
    let out = page.walk(text);
    Inlined {
        html: out.into_bytes(),
        skipped: page.skipped,
    }
}

/// The page, with a line at its foot when some of its own files could not be put in.
pub(crate) fn with_note(put: Inlined) -> Vec<u8> {
    const NOTE: &str = "<div style=\"position:fixed;left:0;right:0;bottom:0;z-index:2147483647;padding:6px 10px;background:#333;color:#fff;font:12px sans-serif\">Some images, styles or fonts of this page are not shown here; open on a computer for full images.</div>";
    let mut html = put.html;
    if put.skipped > 0 {
        html.extend_from_slice(NOTE.as_bytes());
    }
    html
}

impl Page<'_> {
    fn walk(&mut self, text: &str) -> String {
        let (lower, mut out, mut at) = (
            text.to_ascii_lowercase(),
            String::with_capacity(text.len()),
            0,
        );
        while let Some(i) = lower[at..].find('<').map(|i| at + i) {
            out.push_str(&text[at..i]);
            let rest = &lower[i..];
            let end = if rest.starts_with("<!--") {
                let end = lower[i..].find("-->").map_or(text.len(), |e| i + e + 3);
                out.push_str(&text[i..end]);
                end
            } else if let Some(name) = ["script", "style"].into_iter().find(|n| is_tag(rest, n)) {
                let open_end = tag_end(text, i);
                let close = lower[open_end..]
                    .find(&format!("</{name}"))
                    .map_or(text.len(), |c| open_end + c);
                out.push_str(&text[i..open_end]);
                if name == "style" {
                    let css = self.css(&text[open_end..close], Path::new(""));
                    out.push_str(&css);
                } else {
                    out.push_str(&text[open_end..close]);
                }
                close
            } else if is_tag(rest, "img") {
                let end = tag_end(text, i);
                out.push_str(&self.img(&text[i..end]));
                end
            } else if is_tag(rest, "link") {
                let end = tag_end(text, i);
                out.push_str(&self.link(&text[i..end]));
                end
            } else {
                // Not a tag we change: copy the `<` and go on after it.
                out.push('<');
                i + 1
            };
            at = end;
        }
        out.push_str(&text[at..]);
        out
    }

    fn img(&mut self, tag: &str) -> String {
        let Some(src) = attrs(tag).into_iter().find(|a| a.name == "src") else {
            return tag.to_string();
        };
        match self.data_uri(&src.value, Path::new(""), Want::Image) {
            Some(uri) => format!("{}\"{uri}\"{}", &tag[..src.span.0], &tag[src.span.1..]),
            None => tag.to_string(),
        }
    }

    fn link(&mut self, tag: &str) -> String {
        let a = attrs(tag);
        let get = |n: &str| a.iter().find(|x| x.name == n).map(|x| x.value.as_str());
        if !get("rel").is_some_and(|r| {
            r.split_ascii_whitespace()
                .any(|t| t.eq_ignore_ascii_case("stylesheet"))
        }) {
            return tag.to_string();
        }
        let Some(href) = get("href") else {
            return tag.to_string();
        };
        let Some(file) = self.file(href, Path::new(""), Want::Style) else {
            return tag.to_string();
        };
        let dir = file.0.parent().map_or(PathBuf::new(), Path::to_path_buf);
        // A `<` of a style (in a comment, a string) could close the element it is put into.
        let css = self
            .css(&String::from_utf8_lossy(&file.1), &dir)
            .replace('<', "\\3c ");
        let media = get("media").map_or(String::new(), |m| {
            format!(" media=\"{}\"", m.replace('"', "&quot;"))
        });
        format!("<style{media}>{css}</style>")
    }

    /// `url(…)` references of a style, relative to `dir`, put in as `data:` URIs.
    fn css(&mut self, css: &str, dir: &Path) -> String {
        let (lower, mut out, mut at) = (
            css.to_ascii_lowercase(),
            String::with_capacity(css.len()),
            0,
        );
        while let Some(i) = lower[at..].find("url(").map(|i| at + i) {
            let inner = i + 4;
            let Some(close) = css[inner..].find(')').map(|c| inner + c) else {
                break;
            };
            out.push_str(&css[at..i]);
            let value = css[inner..close]
                .trim()
                .trim_matches(|c| c == '"' || c == '\'');
            match self.data_uri(value, dir, Want::Asset) {
                Some(uri) => out.push_str(&format!("url(\"{uri}\")")),
                None => out.push_str(&css[i..=close]),
            }
            at = close + 1;
        }
        out.push_str(&css[at..]);
        out
    }

    fn data_uri(&mut self, reference: &str, dir: &Path, want: Want) -> Option<String> {
        let (path, bytes) = self.file(reference, dir, want)?;
        let mime = sniff(&path, &bytes)?;
        Some(format!("data:{mime};base64,{}", base64(&bytes)))
    }

    /// The file `reference` names beside `dir` (a path inside the folder) when it may be put in:
    /// its path in the folder and its bytes. A relative reference that cannot be put in is counted;
    /// an absolute one (a site, `data:`) is not ours.
    fn file(&mut self, reference: &str, dir: &Path, want: Want) -> Option<(PathBuf, Vec<u8>)> {
        let path = relative(reference)?;
        let got = (|| {
            let rel = within(dir, Path::new(&path))?;
            if !(self.may)(&self.folder.join(&rel)) {
                return None;
            }
            let cap = FILE_CAP.min(PAGE_CAP - self.used);
            let bytes = read_within(&self.root, &rel, cap)?;
            let fits = match (want, sniff(&rel, &bytes)?) {
                (Want::Style, m) => m == "text/css",
                (Want::Image, m) => m.starts_with("image/"),
                (Want::Asset, m) => m != "text/css",
            };
            fits.then(|| {
                self.used += bytes.len() as u64;
                (rel, bytes)
            })
        })();
        if got.is_none() {
            self.skipped += 1;
        }
        got
    }
}

/// `path` beside `dir`, both inside the folder, without `.`/`..`: None when it climbs out.
fn within(dir: &Path, path: &Path) -> Option<PathBuf> {
    use std::path::Component::{CurDir, Normal, ParentDir};
    let mut parts: Vec<&std::ffi::OsStr> = vec![];
    for c in dir.components().chain(path.components()) {
        match c {
            Normal(n) => parts.push(n),
            CurDir => {}
            ParentDir => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.into_iter().collect())
}

/// The directory at `path`, opened (a link in `path` is followed here, once, and never again).
fn open_dir(path: &Path) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: a NUL-terminated string that lives for the call; a returned descriptor is ours.
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Where an open directory is, as the system says it now.
fn path_of(dir: &std::os::fd::OwnedFd) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut buf = [0 as libc::c_char; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH fills `buf`, which is PATH_MAX long, with a NUL-terminated path.
        if unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } < 0 {
            return None;
        }
        let path = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).ok()
    }
}

/// The bytes of the regular file `rel` under the open folder `root`, at most `cap` of them. Every
/// part of the path is opened from the one before it without following a link, and what was opened
/// is what is read: there is no name left to swap between a check and the read. None for a link
/// anywhere in the path, anything but a regular file, or more than `cap` bytes.
fn read_within(root: &std::os::fd::OwnedFd, rel: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let open = |at: libc::c_int, name: &std::ffi::OsStr, flags: libc::c_int| {
        let name = std::ffi::CString::new(name.as_bytes()).ok()?;
        // SAFETY: `name` is a NUL-terminated string that lives for the call; `at` is an open
        // directory. A returned descriptor is ours, owned at once.
        let fd = unsafe { libc::openat(at, name.as_ptr(), flags | libc::O_CLOEXEC) };
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    };
    let names: Vec<_> = rel.iter().collect();
    let mut cur: Option<OwnedFd> = None;
    for (k, name) in names.iter().enumerate() {
        let last = k + 1 == names.len();
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | if last {
                libc::O_NONBLOCK
            } else {
                libc::O_DIRECTORY
            };
        let at = cur.as_ref().map_or(root.as_raw_fd(), AsRawFd::as_raw_fd);
        cur = Some(open(at, name, flags)?);
    }
    let file = std::fs::File::from(cur?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = vec![];
    file.take(cap + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= cap).then_some(bytes)
}

/// The path a reference means, when it is a relative one (no scheme, no `//`, no leading `/`).
fn relative(reference: &str) -> Option<String> {
    let r = reference.trim();
    let r = r.split(['#', '?']).next().unwrap_or("");
    let scheme = r.find([':', '/']).is_some_and(|i| r.as_bytes()[i] == b':');
    (!r.is_empty() && !r.starts_with(['/', '\\']) && !scheme).then(|| unescape(r))
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| {
                std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
            })
            .flatten();
        match hex {
            Some(v) => (out.push(v), i += 3),
            None => (out.push(b[i]), i += 1),
        };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The media type of what the bytes are, for the kinds a sealed page may show: pictures, fonts and
/// styles. A style cannot be told by its bytes, so it must be named `.css` and be text.
fn sniff(path: &Path, b: &[u8]) -> Option<&'static str> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    Some(match b {
        _ if b.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
        _ if b.starts_with(b"\xff\xd8\xff") => "image/jpeg",
        _ if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") => "image/gif",
        _ if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") => "image/webp",
        _ if b.starts_with(b"wOF2") => "font/woff2",
        _ if b.starts_with(b"wOFF") => "font/woff",
        _ if b.starts_with(b"OTTO") => "font/otf",
        _ if b.starts_with(b"\0\x01\0\0") || b.starts_with(b"true") => "font/ttf",
        _ if b.starts_with(b"ttcf") => "font/collection",
        _ if ext == "svg" && String::from_utf8_lossy(&b[..b.len().min(1024)]).contains("<svg") => {
            "image/svg+xml"
        }
        _ if ext == "css" && !b.contains(&0) && std::str::from_utf8(b).is_ok() => "text/css",
        _ => return None,
    })
}

fn is_tag(lower_rest: &str, name: &str) -> bool {
    lower_rest
        .strip_prefix('<')
        .and_then(|r| r.strip_prefix(name))
        .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/'))
}

/// Where the tag that starts at `from` (a `<`) ends, past the `>`; quoted values may hold one.
fn tag_end(text: &str, from: usize) -> usize {
    let mut quote = None;
    for (i, c) in text[from..].char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return from + i + 1,
            _ => {}
        }
    }
    text.len()
}

struct Attr {
    name: String,
    value: String,
    /// Where the value is in the tag, quotes included.
    span: (usize, usize),
}

fn attrs(tag: &str) -> Vec<Attr> {
    let b = tag.as_bytes();
    let mut out = vec![];
    let mut i = tag
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(b.len());
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/' || b[i] == b'>') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        if start == i {
            break;
        }
        let name = tag[start..i].to_ascii_lowercase();
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= b.len() || b[j] != b'=' {
            continue;
        }
        j += 1;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let (vs, ve, next) = match b.get(j) {
            Some(&q @ (b'"' | b'\'')) => {
                let close = tag[j + 1..].find(q as char).map_or(b.len(), |c| j + 1 + c);
                (j + 1, close, (close + 1).min(b.len()))
            }
            _ => {
                let mut k = j;
                while k < b.len() && !b[k].is_ascii_whitespace() && b[k] != b'>' {
                    k += 1;
                }
                (j, k, k)
            }
        };
        let quoted = matches!(b.get(j), Some(b'"' | b'\''));
        let span = if quoted { (j, next) } else { (j, ve) };
        out.push(Attr {
            name,
            value: tag[vs..ve].to_string(),
            span,
        });
        i = next;
    }
    out
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            if k <= c.len() {
                out.push(T[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n0123456789";
    const FONT: &[u8] = b"wOF2....";

    fn site() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let w = |name: &str, bytes: &[u8]| {
            let p = d.path().join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        };
        w("img/3d/a.png", PNG);
        w("img/b c.png", PNG);
        w("f.woff2", FONT);
        w("s.css", b"@font-face{font-family:P;src:url(f.woff2)} .x{background:url('img/3d/a.png')} .y{background:url(\"https://x.test/o.png\")}");
        w("notes.txt", b"not a picture");
        w("fake.png", b"text pretending");
        w("pic.css", PNG);
        d
    }
    fn run(d: &Path, html: &str) -> (String, usize) {
        let r = inline_assets(html.as_bytes(), d, &|_| true);
        (String::from_utf8(r.html).unwrap(), r.skipped)
    }

    #[test]
    fn relative_pictures_styles_and_the_fonts_of_a_style_are_put_in() {
        let d = site();
        let html = "<title>t</title><link rel=stylesheet href=s.css media=print>\n<style>@font-face{src:url(f.woff2)}</style>\
            <img src=\"img/3d/a.png\" alt=A><IMG ALT='b' SRC='img/b%20c.png'><img src=img/3d/a.png?v=2#x>";
        let (out, skipped) = run(d.path(), html);
        assert_eq!(skipped, 0, "{out}");
        assert!(
            !out.contains("<link") && out.contains("<style media=\"print\">"),
            "{out}"
        );
        assert_eq!(
            out.matches("data:image/png;base64,").count(),
            3 + 1,
            "three pictures and the style's own: {out}"
        );
        assert_eq!(out.matches("data:font/woff2;base64,").count(), 2, "{out}");
        assert!(out.contains("alt=A") && out.contains("ALT='b'"), "{out}");
        assert!(
            out.contains("url(\"https://x.test/o.png\")"),
            "a site is not ours: {out}"
        );
        assert!(!out.contains("src=img") && !out.contains("img/3d"), "{out}");
    }

    #[test]
    fn only_files_inside_the_folder_of_the_right_type_are_put_in() {
        let d = site();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("o.png"), PNG).unwrap();
        std::os::unix::fs::symlink(outside.path().join("o.png"), d.path().join("link.png"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("out")).unwrap();
        let up = format!(
            "../{}/o.png",
            outside.path().file_name().unwrap().to_string_lossy()
        );
        let html = format!(
            "<img src=link.png><img src=out/o.png><img src=\"{up}\"><img src=/etc/hosts><img src=file:///etc/hosts>\
             <img src=notes.txt><img src=fake.png><img src=missing.png><link rel=stylesheet href=pic.css>\
             <img src=data:image/png;base64,AAAA><img src=http://x.test/a.png><img src=//x.test/a.png>"
        );
        let (out, skipped) = run(&d.path().join("img/.."), &html);
        assert_eq!(out, html, "nothing was put in");
        // Counted: the four that point at what cannot be put in, the type mismatches and the missing.
        assert_eq!(
            skipped, 7,
            "links, outside, ../, notes, fake, missing, pic.css"
        );
    }

    #[test]
    fn what_the_host_denies_is_not_put_in() {
        let d = site();
        let html = "<img src=img/3d/a.png><img src=img/b%20c.png>";
        let r = inline_assets(html.as_bytes(), d.path(), &|p| !p.ends_with("a.png"));
        let out = String::from_utf8(r.html).unwrap();
        assert!(
            out.starts_with("<img src=img/3d/a.png>") && out.contains("data:image/png"),
            "{out}"
        );
        assert_eq!(r.skipped, 1);
    }

    #[test]
    fn a_file_over_the_cap_and_a_page_over_the_cap_keep_the_element() {
        let d = site();
        fs::write(
            d.path().join("big.png"),
            [PNG, &vec![0; FILE_CAP as usize]].concat(),
        )
        .unwrap();
        let (out, skipped) = run(d.path(), "<img src=big.png alt=big>");
        assert_eq!((out.as_str(), skipped), ("<img src=big.png alt=big>", 1));
        let page: Vec<u8> = [PNG, &vec![0; FILE_CAP as usize - 100]].concat();
        for n in 0..4 {
            fs::write(d.path().join(format!("m{n}.png")), &page).unwrap();
        }
        let html: String = (0..4).map(|n| format!("<img src=m{n}.png>")).collect();
        let (out, skipped) = run(d.path(), &html);
        assert_eq!(
            out.matches("data:image/png").count(),
            2,
            "5 MiB holds two of these"
        );
        assert_eq!(skipped, 2);
    }

    #[test]
    fn scripts_comments_and_other_attributes_are_left_alone() {
        let d = site();
        let html = "<!-- <img src=img/3d/a.png> --><script>var h='<img src=img/3d/a.png>'; fetch('s.css')</script>\
            <img data-src=img/3d/a.png><a href=img/3d/a.png>x</a><link rel=icon href=img/3d/a.png><img alt=none>";
        let (out, skipped) = run(d.path(), html);
        assert_eq!((out.as_str(), skipped), (html, 0));
    }

    #[test]
    fn base64_is_standard() {
        for (raw, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(raw.as_bytes()), want);
        }
    }

    #[test]
    fn a_file_swapped_for_a_link_after_it_was_checked_is_not_read() {
        let d = site();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.css"), "OUTSIDE_SENTINEL{}").unwrap();
        fs::write(outside.path().join("secret.png"), PNG).unwrap();
        fs::write(d.path().join("safe.css"), "body{color:red}").unwrap();
        fs::create_dir(d.path().join("sub")).unwrap();
        fs::write(d.path().join("sub/a.png"), PNG).unwrap();
        // The swap happens in the check, between it and the read: the file, then its folder.
        let swap = |p: &Path| {
            if p.ends_with("safe.css") {
                let _ = fs::remove_file(p);
                let _ = std::os::unix::fs::symlink(outside.path().join("secret.css"), p);
            }
            if p.ends_with("sub/a.png") {
                let dir = p.parent().unwrap();
                let _ = fs::remove_dir_all(dir);
                let _ = std::os::unix::fs::symlink(outside.path(), dir);
                let _ = fs::copy(
                    outside.path().join("secret.png"),
                    outside.path().join("a.png"),
                );
            }
            true
        };
        let r = inline_assets(
            b"<link rel=stylesheet href=safe.css><img src=sub/a.png>",
            d.path(),
            &swap,
        );
        let out = String::from_utf8(r.html).unwrap();
        assert!(
            !out.contains("OUTSIDE_SENTINEL") && !out.contains("data:image"),
            "{out}"
        );
        assert_eq!(r.skipped, 2, "{out}");
    }

    #[test]
    fn a_link_inside_the_folder_is_not_followed_either() {
        let d = site();
        std::os::unix::fs::symlink(d.path().join("img/3d/a.png"), d.path().join("inner.png"))
            .unwrap();
        let (out, skipped) = run(d.path(), "<img src=inner.png>");
        assert_eq!((out.as_str(), skipped), ("<img src=inner.png>", 1));
    }

    #[test]
    fn a_style_cannot_close_its_element_and_start_a_script() {
        let d = site();
        for evil in [
            "/* </style><script>document.body.dataset.injected='yes'</script><style> */ body{color:red}",
            "a{content:\"</STYLE ><ScRiPt>x</ScRiPt>\"} <!-- </Style>",
        ] {
            fs::write(d.path().join("evil.css"), evil).unwrap();
            let (out, skipped) = run(d.path(), "<link rel=stylesheet href=evil.css><p>t</p>");
            assert_eq!(skipped, 0, "{out}");
            let lower = out.to_ascii_lowercase();
            assert_eq!(lower.matches("<style").count(), 1, "{out}");
            assert_eq!(lower.matches("</style").count(), 1, "{out}");
            assert!(!lower.contains("<script"), "{out}");
            // The style still says what it said: a comment stays a comment, a string a string.
            assert!(
                out.contains("body{color:red}") || out.contains("content:"),
                "{out}"
            );
        }
    }

    #[test]
    fn the_page_folder_itself_swapped_for_a_link_is_not_read_through() {
        let d = tempfile::tempdir().unwrap();
        let site = d.path().join("site");
        let outside = d.path().join("outside");
        fs::create_dir(&site).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(site.join("s.css"), "body{color:red}").unwrap();
        fs::write(outside.join("s.css"), "OUTSIDE_SENTINEL{}").unwrap();
        // In the check the folder is moved away and a link to another folder takes its name.
        let moved = d.path().join("site.moved");
        let swap = |_: &Path| {
            if !moved.exists() {
                fs::rename(&site, &moved).unwrap();
                std::os::unix::fs::symlink(&outside, &site).unwrap();
            }
            true
        };
        let r = inline_assets(b"<link rel=stylesheet href=s.css>", &site, &swap);
        let out = String::from_utf8(r.html).unwrap();
        assert!(!out.contains("OUTSIDE_SENTINEL"), "{out}");
        assert!(
            out.contains("body{color:red}"),
            "the folder that was checked is the one read: {out}"
        );
    }

    #[test]
    fn a_folder_that_is_a_link_is_judged_by_where_it_really_is() {
        let d = tempfile::tempdir().unwrap();
        let (site, outside) = (d.path().join("site"), d.path().join("outside"));
        fs::create_dir(&site).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("s.css"), "OUTSIDE_SENTINEL{}").unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let root = fs::canonicalize(&site).unwrap();
        let r = inline_assets(b"<link rel=stylesheet href=s.css>", &link, &|p| {
            p.starts_with(&root)
        });
        let out = String::from_utf8(r.html).unwrap();
        assert!(!out.contains("OUTSIDE_SENTINEL") && r.skipped == 1, "{out}");
    }
}
