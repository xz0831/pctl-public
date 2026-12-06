use super::*;

const CASES: &[(&str, &[u8], Kind)] = &[
    ("a.PDF", b"preamble%PDF-1.7", Kind::Pdf),
    ("a.PDF", b"<html></html>", Kind::Other),
    ("a.PNG", b"\x89PNG\r\n\x1a\n", Kind::Image),
    ("a.JPG", b"\xff\xd8\xff", Kind::Image),
    ("a.JPEG", b"\xff\xd8\xff", Kind::Image),
    ("a.GIF", b"GIF87a", Kind::Image),
    ("b.GIF", b"GIF89a", Kind::Image),
    ("a.WEBP", b"RIFF\x00\x00\x00\x00WEBP", Kind::Image),
    ("a.PNG", b"<html></html>", Kind::Other),
    ("a.JPG", b"\x89PNG\r\n\x1a\n", Kind::Other),
    ("a.GIF", b"GIF88a", Kind::Other),
    ("a.WEBP", b"RIFF0000WAVE", Kind::Other),
    ("a.HTML", b"<!DOCTYPE HTML><script>x</script>", Kind::Page),
    ("a.HTM", b"<HTML></HTML>", Kind::Page),
    ("a.HTM", b"no markup", Kind::Other),
    ("a.HTML", b"%PDF-<html>", Kind::Other),
    ("a.HTML", b"GIF89a<html>", Kind::Other),
    ("a.HTML", b"\xef\xbb\xbf<!doctype html>", Kind::Page),
    ("a.HTML", b"<html>\xff", Kind::Other),
    ("a.HTML", b"<html>\xc3", Kind::Other),
    ("a.SVG", b"<?xml version='1.0'?><SVG/>", Kind::Image),
    ("a.SVG", b"<html>", Kind::Other),
    ("a.SVG", b"%PDF-<svg>", Kind::Other),
    ("a.SVG", b"GIF89a<svg>", Kind::Other),
    ("a.MD", b"", Kind::Document),
    ("a.MARKDOWN", b"# Heading", Kind::Document),
    ("a.MD", b"a\x00b", Kind::Other),
    ("a.MD", b"%PDF-", Kind::Other),
    ("a.TXT", b"GIF89a", Kind::Other),
    ("a.TXT", b"\xff", Kind::Document),
    ("a", b"<html>", Kind::Other),
    // A fragment: no doctype, no <html>, as Claude Artifacts are written. The first content decides.
    (
        "a.html",
        b"<title>Plan</title><style>p{}</style>",
        Kind::Page,
    ),
    ("a.HTML", b"\n  <STYLE>p{}</STYLE>", Kind::Page),
    ("a.htm", b"<div id=app></div><script>1</script>", Kind::Page),
    (
        "a.html",
        b"<!-- built by a tool -->\n<!-- x --> <header>x</header>",
        Kind::Page,
    ),
    ("a.html", b"\xef\xbb\xbf<h2 class=a>Plan</h2>", Kind::Page),
    ("a.html", b"<svg viewBox='0 0 1 1'></svg>", Kind::Page),
    ("a.html", b"<meta charset=utf-8>", Kind::Page),
    ("a.html", b"<p>", Kind::Page),
    ("a.html", b"Plan: this is text named .html", Kind::Other),
    (
        "a.html",
        b"<b>bold, not a known opening element</b>",
        Kind::Other,
    ),
    ("a.html", b"<divider>", Kind::Other),
    ("a.html", b"<div", Kind::Other),
    ("a.html", b"<!-- never closed <div>", Kind::Other),
    ("a.html", b"<?xml version='1.0'?><div>", Kind::Other),
    ("a.html", b"<div>\xff", Kind::Other),
    ("a.html", b"%PDF-<div>", Kind::Other),
    ("a.html", b"\x89PNG\r\n\x1a\n<div>", Kind::Other),
    ("a.md", b"<div>not a page</div>", Kind::Document),
    ("a.txt", b"<div>not a page</div>", Kind::Document),
    ("a.DOCX", b"plain text", Kind::Other),
    ("a.ZIP", b"plain text", Kind::Other),
    ("a.UNKNOWN", b"plain text", Kind::Other),
];

#[test]
fn a_fragment_gets_a_skeleton_and_a_whole_page_does_not() {
    assert!(is_fragment(b"<title>x</title>"));
    assert!(is_fragment(b"\xef\xbb\xbf<!--c--><style>"));
    for whole in [
        b"<!doctype html><title>x</title>".as_slice(),
        b"<!DOCTYPE HTML>\n<html>",
        b"<html><body>",
        b"<title>x</title><html>",
        b"plain text",
        b"",
    ] {
        assert!(!is_fragment(whole), "{whole:?}");
    }
    let wrapped = wrap_fragment(b"\xef\xbb\xbf<h1>Hi</h1><script>1</script>", None);
    let text = String::from_utf8(wrapped).unwrap();
    assert!(
        text.starts_with("<!doctype html><html><head><meta charset=utf-8>"),
        "{text}"
    );
    assert!(text.contains("name=viewport"), "{text}");
    assert!(
        text.contains("<body>\n<h1>Hi</h1><script>1</script>\n</body></html>"),
        "{text}"
    );
    assert!(!text.contains('\u{feff}'), "the byte order mark goes");
    // The folder of a copy kept elsewhere is said once, unless the fragment says its own.
    let based = wrap_fragment(b"<img src=a.png>", Some("file:///a%20b/\"x&/"));
    let based = String::from_utf8(based).unwrap();
    assert!(
        based.contains("<base href=\"file:///a%20b/&quot;x&amp;/\"></head>"),
        "{based}"
    );
    // What is wrapped is a page of its own: it reads as one, and is not wrapped again.
    assert_eq!(kind_from(Path::new("a.html"), text.as_bytes()), Kind::Page);
    assert!(!is_fragment(text.as_bytes()));
}

#[test]
fn kind_words_round_trip() {
    for (word, kind) in [
        ("document", Kind::Document),
        ("page", Kind::Page),
        ("image", Kind::Image),
        ("pdf", Kind::Pdf),
        ("other", Kind::Other),
    ] {
        assert_eq!(kind.as_str(), word);
        assert_eq!(kind.to_string(), word);
        assert_eq!(word.parse::<Kind>().unwrap(), kind);
    }
    for word in ["", "Page", "unknown", " page", "page\n"] {
        assert!(word.parse::<Kind>().is_err());
    }
}

#[test]
fn document_magic_must_be_at_the_start() {
    for name in ["note.md", "note.txt"] {
        assert_eq!(
            kind_from(
                Path::new(name),
                b"A PDF file starts with %PDF- in its header."
            ),
            Kind::Document
        );
        for magic in [
            b"%PDF-".as_slice(),
            b"\x89PNG\r\n\x1a\n",
            b"\xff\xd8\xff",
            b"GIF87a",
            b"GIF89a",
            b"RIFF0000WEBP",
        ] {
            for prefix in [b"".as_slice(), b"\xef\xbb\xbf", b"\xef\xbb\xbf \t\r\n\x0c"] {
                let head = [prefix, magic].concat();
                assert_eq!(
                    kind_from(Path::new(name), &head),
                    Kind::Other,
                    "{name}: {head:?}"
                );
            }
        }
    }
}

#[test]
fn kind_matrix() {
    for &(name, head, kind) in CASES {
        assert_eq!(kind_from(Path::new(name), head), kind, "{name}: {head:?}");
    }
    for ext in [
        "txt", "log", "csv", "json", "yaml", "yml", "toml", "tsv", "xml", "rs", "py", "js", "ts",
        "sh", "css",
    ] {
        let name = format!("a.{}", ext.to_ascii_uppercase());
        for (head, expected) in [
            (b"text".as_slice(), Kind::Document),
            (b"a\x00b", Kind::Other),
            (b"%PDF-", Kind::Other),
            (b"GIF89a", Kind::Other),
        ] {
            assert_eq!(kind_from(Path::new(&name), head), expected, "{name}");
        }
    }
    for ext in [
        "png", "jpg", "jpeg", "gif", "webp", "pdf", "html", "htm", "svg",
    ] {
        assert_eq!(kind_from(Path::new(&format!("a.{ext}")), b""), Kind::Other);
    }
    let mut head = vec![b' '; 1024];
    head[..6].copy_from_slice(b"<html>");
    head[1023] = 0xc3;
    assert_eq!(kind_from(Path::new("a.html"), &head), Kind::Page);
    head[1022] = 0xff;
    assert_eq!(kind_from(Path::new("a.html"), &head), Kind::Other);
}

pub(super) fn files() {
    let dir = conv_dir("kinds");
    for &(name, head, expected) in CASES {
        let path = dir.join(name);
        fs::write(&path, head).unwrap();
        assert_eq!(kind_of(&path).unwrap(), expected, "{name}");
        assert_eq!(kind_of(&path).unwrap(), kind_from(&path, head));
    }
    let path = dir.join("bounded.html");
    let mut bytes = vec![b' '; 1024];
    bytes[..6].copy_from_slice(b"<html>");
    bytes[1023] = 0xc3;
    bytes.extend_from_slice(b"\xa9\xff%PDF-");
    fs::write(&path, &bytes).unwrap();
    assert_eq!(kind_of(&path).unwrap(), Kind::Page);
    assert_eq!(kind_of(&path).unwrap(), kind_from(&path, &bytes[..1024]));
    assert!(kind_of(&dir.join("missing.html")).is_err());
}

fn wrapped_text(page: &str) -> String {
    String::from_utf8(wrap_fragment(page.as_bytes(), Some("file:///site/dir/"))).unwrap()
}

#[test]
fn only_a_real_base_element_is_the_pages_own() {
    const OURS: &str = "<base href=\"file:///site/dir/\">";
    // A mention is not an element: the folder is said as for any fragment.
    for page in [
        "<title>t</title><!-- <base href=\"old/\"> was removed --><img src=a.svg>",
        "<title>t</title><script>var s = '<base href=x/>'</script><img src=a.svg>",
        "<title>t</title><style>/* <base href=x/> */</style><img src=a.svg>",
        "<title><base href=x/></title><img src=a.svg>",
        "<title>t</title><basefont size=2><base-x href=y/><img src=a.svg>",
        "<title>t</title><base target=_blank><img src=a.svg>",
    ] {
        let text = wrapped_text(page);
        assert!(text.contains(&format!("{OURS}</head>")), "{page}\n{text}");
    }
    // A base of its own is the one that counts, and means what it meant beside the file.
    for (page, want) in [
        (
            "<title>t</title><base href=\"https://cdn.test/a/\"><img src=a.svg>",
            "https://cdn.test/a/",
        ),
        (
            "<title>t</title><base href='//cdn.test/a/'>",
            "//cdn.test/a/",
        ),
        (
            "<title>t</title><base href=assets/ target=_top>",
            "file:///site/dir/assets/",
        ),
        (
            "<title>t</title><BASE TARGET=_top HREF=\"../up/\">",
            "file:///site/dir/../up/",
        ),
        ("<title>t</title><base href=\"/root/\">", "file:///root/"),
        (
            "<title>t</title><!-- <base href=old/> --><base href=\"assets/\">",
            "file:///site/dir/assets/",
        ),
        // An empty one is the page itself: its folder.
        ("<title>t</title><base href=\"\">", "file:///site/dir/"),
        ("<title>t</title><base href=' '>", "file:///site/dir/"),
        // Entities in the value are the page's own and stay as they were written, once.
        (
            "<title>t</title><base href=\"a&amp;b/\">",
            "file:///site/dir/a&amp;b/",
        ),
        (
            "<title>t</title><base href='/a&amp;b/'>",
            "file:///a&amp;b/",
        ),
        // A reference that makes the first slash or the scheme colon changes the kind of URL the
        // browser reads: it is decided on the value as the browser decodes it.
        (
            "<title>t</title><base href=\"&#47;site/assets/\">",
            "file://&#47;site/assets/",
        ),
        (
            "<title>t</title><base href=\"&#x2F;site/assets/\">",
            "file://&#x2F;site/assets/",
        ),
        (
            "<title>t</title><base href=\"&sol;site/assets/\">",
            "file://&sol;site/assets/",
        ),
        (
            "<title>t</title><base href=\"&#47&#47;cdn.test/a/\">",
            "&#47&#47;cdn.test/a/",
        ),
        (
            "<title>t</title><base href=\"file&colon;///site/assets/\">",
            "file&colon;///site/assets/",
        ),
        (
            "<title>t</title><base href=\"http&#58;//cdn.test/a/\">",
            "http&#58;//cdn.test/a/",
        ),
        (
            "<title>t</title><base href=\"ht&#9;tp://cdn.test/\">",
            "ht&#9;tp://cdn.test/",
        ),
        // A valid path keeps the attribute's own text, whatever its references mean: the
        // folder is only put in front.
        (
            "<title>t</title><base href=\"caf&eacute;/\">",
            "file:///site/dir/caf&eacute;/",
        ),
        (
            "<title>t</title><base href=\"a&amp/b/\">",
            "file:///site/dir/a&amp/b/",
        ),
        (
            "<title>t</title><base href=\"a&AMP;b/\">",
            "file:///site/dir/a&AMP;b/",
        ),
        (
            "<title>t</title><base href=\"a&dash;b/\">",
            "file:///site/dir/a&dash;b/",
        ),
        (
            "<title>t</title><base href=\"a&#128;b/\">",
            "file:///site/dir/a&#128;b/",
        ),
        (
            "<title>t</title><base href=\"a&#x1F600;b/ &lt;x&gt;/\">",
            "file:///site/dir/a&#x1F600;b/ &lt;x&gt;/",
        ),
        (
            "<title>t</title><base href=\"1:2/x/\">",
            "file:///site/dir/1:2/x/",
        ),
    ] {
        let text = wrapped_text(page);
        let elements = text.to_ascii_lowercase().matches("<base ").count()
            - text.matches("<!-- <base ").count();
        assert_eq!(elements, 1, "{page}\n{text}");
        // (An empty one becomes the folder: the same element as ours, but still just the one.)
        assert!(
            want == "file:///site/dir/" || !text.contains(OURS),
            "{page}\n{text}"
        );
        assert!(
            text.contains(&format!("href=\"{want}\""))
                || text.contains(&format!("HREF=\"{want}\""))
                || text.contains(&format!("href='{want}'"))
                || text.contains(&format!("href={want}")),
            "{page}\n{text}"
        );
    }
    // Without a folder to say, the page is only wrapped.
    let plain =
        String::from_utf8(wrap_fragment(b"<base href=assets/><img src=a.svg>", None)).unwrap();
    assert!(
        plain.contains("<base href=assets/>") && !plain.contains("file:"),
        "{plain}"
    );
}
