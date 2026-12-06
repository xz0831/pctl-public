use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::str::FromStr;

/// A file's extension class, confirmed by its first 1024 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Document,
    Page,
    Image,
    Pdf,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Page => "page",
            Self::Image => "image",
            Self::Pdf => "pdf",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Kind {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "document" => Ok(Self::Document),
            "page" => Ok(Self::Page),
            "image" => Ok(Self::Image),
            "pdf" => Ok(Self::Pdf),
            "other" => Ok(Self::Other),
            _ => Err("unknown file kind"),
        }
    }
}

/// The element names that may open an HTML fragment (a page without `<!doctype>`/`<html>`, as
/// Claude Artifacts are written: the host adds the skeleton).
const FRAGMENT_TAGS: &[&str] = &[
    "title",
    "style",
    "meta",
    "script",
    "link",
    "base",
    "noscript",
    "template",
    "div",
    "span",
    "header",
    "footer",
    "main",
    "section",
    "article",
    "aside",
    "nav",
    "body",
    "head",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "p",
    "ul",
    "ol",
    "table",
    "form",
    "figure",
    "details",
    "canvas",
    "svg",
    "img",
    "a",
    "button",
    "pre",
    "blockquote",
    "hr",
];

/// Whether the first 1024 bytes carry the page's own wrapper.
fn wrapped(head: &[u8]) -> bool {
    let contains = |tag: &[u8]| head.windows(tag.len()).any(|w| w.eq_ignore_ascii_case(tag));
    contains(b"<!doctype html") || contains(b"<html")
}

/// Whether the first content (after blanks and `<!-- comments -->`) is a known HTML element.
fn opens_with_element(head: &[u8]) -> bool {
    let mut rest = head.trim_ascii_start();
    while let Some(after) = rest.strip_prefix(b"<!--") {
        let Some(end) = after.windows(3).position(|w| w == b"-->") else {
            return false;
        };
        rest = after[end + 3..].trim_ascii_start();
    }
    let Some(tag) = rest.strip_prefix(b"<") else {
        return false;
    };
    let name_len = tag
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-')
        .count();
    tag.get(name_len)
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        && std::str::from_utf8(&tag[..name_len])
            .is_ok_and(|n| FRAGMENT_TAGS.iter().any(|t| n.eq_ignore_ascii_case(t)))
}

/// A page file that has no `<!doctype html>`/`<html>` of its own (its first content is a known
/// element): whoever renders or serves it adds the skeleton, `wrap_fragment`.
pub fn is_fragment(head: &[u8]) -> bool {
    let head = &head[..head.len().min(1024)];
    let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    !wrapped(head) && opens_with_element(head)
}

/// The fragment inside a minimal skeleton, so a browser reads it in standards mode. A copy read
/// from elsewhere than the file's folder says where that folder is with `base` (a URL ending in
/// `/`), so the page's relative images, styles and fonts still resolve. A `<base href>` of the
/// page's own (a real element, not one in a comment, script or style) keeps its meaning: an
/// absolute one stays as it is, a relative one is resolved against the folder first.
pub fn wrap_fragment(bytes: &[u8], base: Option<&str>) -> Vec<u8> {
    const HEAD: &str = "<!doctype html><html><head><meta charset=utf-8><meta name=viewport content='width=device-width, initial-scale=1'>";
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let own = own_base_href(bytes);
    let mut page = bytes.to_vec();
    let mut mine = String::new();
    match (base, own) {
        (Some(folder), Some((at, href))) => {
            if let Some(url) = relocated(&String::from_utf8_lossy(&href), folder) {
                page.splice(at.clone(), url.into_bytes());
            }
        }
        (Some(folder), None) => {
            mine = format!(
                "<base href=\"{}\">",
                folder.replace('&', "&amp;").replace('"', "&quot;")
            );
        }
        _ => {}
    }
    [
        HEAD.as_bytes(),
        mine.as_bytes(),
        b"</head><body>\n",
        &page,
        b"\n</body></html>\n",
    ]
    .concat()
}

/// `href` (the attribute's own text) as a URL that means the same when the page is read from
/// elsewhere than `folder`. The kind of URL is decided on a decoded copy, the way the browser reads
/// the attribute (references decoded, tabs and line breaks dropped, the ends trimmed, `\` a `/`):
/// empty is the page itself, so its folder; relative gets the folder in front; root-relative gets
/// that folder's own scheme and host in front. The attribute's own text is kept as written (a path
/// with references in it means what it meant), and only what is put in front is escaped. None when
/// it already stands alone (a scheme, `//host`): the attribute is left as it is.
fn relocated(href: &str, folder: &str) -> Option<String> {
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    };
    let seen: String = decode_for_kind(href)
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .map(|c| if c == '\\' { '/' } else { c })
        .collect();
    let seen = seen.trim_matches(|c: char| c <= ' ');
    let scheme = seen.split_once(':').is_some_and(|(s, _)| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    if seen.starts_with("//") || scheme {
        return None;
    }
    let own = href.trim_matches(|c: char| c <= ' ');
    Some(if seen.is_empty() {
        escape(folder)
    } else if seen.starts_with('/') {
        let at = folder.find("://").map_or(0, |i| i + 3);
        let host_end = folder[at..].find('/').map_or(folder.len(), |i| at + i);
        format!("{}{own}", escape(&folder[..host_end]))
    } else {
        format!("{}{own}", escape(folder))
    })
}

/// An attribute value with the character references that can change what kind of URL it is
/// decoded: the numeric ones (the closing `;` may be missing, as the browser allows) and the named
/// ones for a slash, a colon, a tab and a line break. Anything else stays as it is: the result only
/// tells relative from root-relative from absolute, never what is put in the page.
fn decode_for_kind(s: &str) -> String {
    const NAMED: &[(&str, char)] = &[
        ("sol", '/'),
        ("bsol", '\\'),
        ("colon", ':'),
        ("Tab", '\t'),
        ("NewLine", '\n'),
    ];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let (decoded, used) = if let Some(num) = rest.strip_prefix('#') {
            let (hex, digits) = match num.strip_prefix(['x', 'X']) {
                Some(h) => (true, h),
                None => (false, num),
            };
            let len = digits
                .find(|c: char| {
                    !(if hex {
                        c.is_ascii_hexdigit()
                    } else {
                        c.is_ascii_digit()
                    })
                })
                .unwrap_or(digits.len());
            let code = u32::from_str_radix(&digits[..len], if hex { 16 } else { 10 }).ok();
            let end = 1 + usize::from(hex) + len + usize::from(digits[len..].starts_with(';'));
            (code.and_then(char::from_u32), end)
        } else {
            let len = rest
                .find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(rest.len());
            let hit = rest[len..]
                .starts_with(';')
                .then(|| NAMED.iter().find(|(n, _)| *n == &rest[..len]))
                .flatten();
            (hit.map(|(_, c)| *c), len + 1)
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => out.push('&'),
        }
    }
    out.push_str(rest);
    out
}

/// Where the value of the `href` of the first real `<base>` element is (the bytes it replaces,
/// without quotes), and the value. Comments and the text of `script`, `style`, `textarea` and
/// `title` hold no elements; `<basefont>` and the like are not `<base>`.
fn own_base_href(b: &[u8]) -> Option<(std::ops::Range<usize>, Vec<u8>)> {
    let lower = b.to_ascii_lowercase();
    let at = |i: usize, pat: &[u8]| lower[i..].starts_with(pat);
    let mut i = 0;
    while let Some(p) = lower[i..].iter().position(|&c| c == b'<') {
        i += p;
        if at(i, b"<!--") {
            i = lower[i + 4..]
                .windows(3)
                .position(|w| w == b"-->")
                .map_or(b.len(), |e| i + 4 + e + 3);
            continue;
        }
        let name_end = lower[i + 1..]
            .iter()
            .position(|c| !c.is_ascii_alphanumeric())
            .map_or(b.len(), |n| i + 1 + n);
        let name = &lower[i + 1..name_end];
        let open_end = tag_end(b, i);
        if matches!(name, b"script" | b"style" | b"textarea" | b"title") {
            let close = format!("</{}", String::from_utf8_lossy(name));
            i = lower[open_end..]
                .windows(close.len())
                .position(|w| w == close.as_bytes())
                .map_or(b.len(), |c| open_end + c);
            continue;
        }
        if name == b"base"
            && lower
                .get(name_end)
                .is_some_and(|c| c.is_ascii_whitespace() || matches!(c, b'>' | b'/'))
        {
            return href_value(b, name_end, open_end);
        }
        i = open_end.max(i + 1);
    }
    None
}

/// Past the `>` of the tag that starts at `from`; a quoted value may hold one.
fn tag_end(b: &[u8], from: usize) -> usize {
    let mut quote = None;
    for (k, &c) in b[from..].iter().enumerate() {
        match (quote, c) {
            (None, b'"' | b'\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, b'>') => return from + k + 1,
            _ => {}
        }
    }
    b.len()
}

fn href_value(b: &[u8], from: usize, end: usize) -> Option<(std::ops::Range<usize>, Vec<u8>)> {
    let mut i = from;
    while i < end {
        while i < end && (b[i].is_ascii_whitespace() || b[i] == b'/' || b[i] == b'>') {
            i += 1;
        }
        let s = i;
        while i < end && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        if s == i {
            break;
        }
        let name = b[s..i].to_ascii_lowercase();
        while i < end && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= end || b[i] != b'=' {
            continue;
        }
        i += 1;
        while i < end && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let (vs, ve) = match b.get(i) {
            Some(&q @ (b'"' | b'\'')) => {
                let close = b[i + 1..end]
                    .iter()
                    .position(|&c| c == q)
                    .map_or(end, |c| i + 1 + c);
                (i + 1, close)
            }
            _ => {
                let mut k = i;
                while k < end && !b[k].is_ascii_whitespace() && b[k] != b'>' {
                    k += 1;
                }
                (i, k)
            }
        };
        i = if matches!(b.get(i), Some(b'"' | b'\'')) {
            ve + 1
        } else {
            ve
        };
        if name == b"href" {
            return Some((vs..ve, b[vs..ve].to_vec()));
        }
    }
    None
}

/// Classify a name and at most the first 1024 bytes; mismatches are `Other`.
pub fn kind_from(name: &Path, head: &[u8]) -> Kind {
    let head = &head[..head.len().min(1024)];
    let at_limit = head.len() == 1024;
    let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    let pdf = head.windows(5).any(|w| w == b"%PDF-");
    let png = head.starts_with(b"\x89PNG\r\n\x1a\n");
    let jpeg = head.starts_with(b"\xff\xd8\xff");
    let gif = head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a");
    let webp = head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP");
    let binary = pdf || png || jpeg || gif || webp;
    let contains = |tag: &[u8]| head.windows(tag.len()).any(|w| w.eq_ignore_ascii_case(tag));
    match super::ext_of(name).as_str() {
        "pdf" if pdf => Kind::Pdf,
        "png" if png => Kind::Image,
        "jpg" | "jpeg" if jpeg => Kind::Image,
        "gif" if gif => Kind::Image,
        "webp" if webp => Kind::Image,
        "svg" if !binary && contains(b"<svg") => Kind::Image,
        "html" | "htm"
            if !binary
                && (wrapped(head) || opens_with_element(head))
                && std::str::from_utf8(head)
                    .map_or_else(|e| at_limit && e.error_len().is_none(), |_| true) =>
        {
            Kind::Page
        }
        "html" | "htm" | "svg" => Kind::Other,
        ext if matches!(
            super::view_for(ext),
            super::View::Markdown | super::View::Source
        ) && !head.contains(&0) =>
        {
            let start = head.trim_ascii_start();
            if start.starts_with(b"%PDF-")
                || start.starts_with(b"\x89PNG\r\n\x1a\n")
                || start.starts_with(b"\xff\xd8\xff")
                || start.starts_with(b"GIF87a")
                || start.starts_with(b"GIF89a")
                || (start.starts_with(b"RIFF") && start.get(8..12) == Some(b"WEBP"))
            {
                Kind::Other
            } else {
                Kind::Document
            }
        }
        _ => Kind::Other,
    }
}

/// Read no more than 1024 bytes and classify the supplied path.
pub fn kind_of(path: &Path) -> io::Result<Kind> {
    let mut head = Vec::new();
    File::open(path)?.take(1024).read_to_end(&mut head)?;
    Ok(kind_from(path, &head))
}
