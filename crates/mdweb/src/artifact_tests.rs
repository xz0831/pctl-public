use super::*;

const ARTIFACT_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; connect-src 'none'; form-action 'none'; frame-src 'none'; worker-src 'none'; manifest-src 'none'; object-src 'none'; base-uri 'none'; frame-ancestors ";
const PERMISSIONS: &str = "camera=(), microphone=(), geolocation=(), clipboard-read=(), clipboard-write=(), usb=(), serial=(), hid=(), bluetooth=(), payment=(), display-capture=()";

fn same_reply(left: &Reply, right: &Reply) {
    assert_eq!(left.status, right.status);
    assert_eq!(left.headers, right.headers);
    assert_eq!(left.body, right.body);
}

fn sealed(reply: &Reply) {
    for forbidden in [
        "allow-same-origin",
        "allow-forms",
        "allow-popups",
        "allow-top-navigation",
        "allow-modals",
        "allow-downloads",
    ] {
        assert!(!header(reply, "Content-Security-Policy").contains(forbidden));
    }
}

pub(super) fn pages() {
    let dir = conv_dir("artifacts");
    let allowed = |p: &Path| p.starts_with(&dir);
    let path = dir.join("sealed.HTML");
    let bytes = b"\xef\xbb\xbf<!doctype html><script>document.body.textContent='ok'</script>";
    fs::write(&path, bytes).unwrap();
    let url = format!("/api/page?p={}", encode(&path.to_string_lossy()));
    for (origins, ancestors) in [
        (vec![], "'none'"),
        (
            vec![
                "https://example.com",
                "http://[::1]:8080",
                "https://example.test/path",
            ],
            "https://example.com http://[::1]:8080",
        ),
        (vec!["https://example.com;script-src"], "'none'"),
    ] {
        let mut ask = fake_ask;
        let mut ctx = Ctx {
            home: &dir,
            allowed: &allowed,
            frame_ancestors: &origins,
            ..context(&mut ask)
        };
        let response = get(&url, &mut ctx);
        assert_eq!(response.status, 200);
        assert_eq!(response.body, bytes);
        let expected = format!("{ARTIFACT_CSP}{ancestors}");
        let mut reply = common(200, bytes.to_vec(), "text/html; charset=utf-8", &expected);
        reply.headers.extend([
            ("X-MDV-View", "source".into()),
            ("X-MDV-Kind", "page".into()),
            ("Permissions-Policy", PERMISSIONS.into()),
        ]);
        same_reply(&response, &reply);
        sealed(&response);
        let raw = get(&url.replace("/api/page", "/api/raw"), &mut ctx);
        assert!(!header(&raw, "Content-Security-Policy").contains("allow-scripts"));
        sealed(&raw);
    }
    let mut ask = fake_ask;
    let mut ctx = Ctx {
        home: &dir,
        allowed: &allowed,
        ..context(&mut ask)
    };
    for (name, bytes, kind) in [
        (
            "active.html",
            b"<html><script>x</script>".as_slice(),
            "page",
        ),
        ("pdf.html", b"%PDF-<html>", "other"),
        ("html.pdf", b"<html>", "other"),
        ("html.png", b"<html>", "other"),
        ("png.jpg", b"\x89PNG\r\n\x1a\n", "other"),
        ("plain.htm", b"no markup", "other"),
        ("invalid.html", b"<html>\xff", "other"),
        ("image.svg", b"<svg onload='x'/>", "image"),
        ("image.gif", b"GIF89a", "image"),
        ("real.pdf", b"%PDF-1.7", "pdf"),
        ("empty.md", b"", "document"),
        ("nul.md", b"a\0b", "other"),
        ("other.zip", b"PK", "other"),
    ] {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        let query = format!("?p={}", encode(&path.to_string_lossy()));
        for download in [false, true] {
            let suffix = if download { "&download=1" } else { "" };
            let raw = get(&format!("/api/raw{query}{suffix}"), &mut ctx);
            let mut expected = common(
                200,
                bytes.to_vec(),
                ctype_for(&path),
                &framed_csp(!download && name == "real.pdf", &[]),
            );
            expected
                .headers
                .push(("X-MDV-View", view_for(&ext_of(&path)).name().into()));
            if download {
                expected
                    .headers
                    .push(("Content-Disposition", attachment(&path)));
            }
            let without_kind = Reply {
                status: raw.status,
                headers: raw
                    .headers
                    .iter()
                    .filter(|(k, _)| *k != "X-MDV-Kind")
                    .cloned()
                    .collect(),
                body: raw.body.clone(),
            };
            same_reply(&without_kind, &expected);
            assert_eq!(header(&raw, "X-MDV-Kind"), kind);
            let page = get(&format!("/api/page{query}{suffix}"), &mut ctx);
            sealed(&page);
            sealed(&raw);
            if kind != "page" || download {
                same_reply(&page, &raw);
                assert!(!header(&page, "Content-Security-Policy").contains("allow-scripts"));
            }
            // JSON and the reader page keep their original headers.
            let doc = get(&format!("/api/doc{query}"), &mut ctx);
            let expected_doc = match doc_json(&path, &ctx) {
                Ok(body) => common(200, body, "application/json", RAW_CSP),
                Err((status, reason)) => text(status, reason),
            };
            same_reply(&doc, &expected_doc);
            assert_eq!(
                header(&get("/", &mut ctx), "Content-Security-Policy"),
                PAGE_CSP
            );
        }
    }
    // A previously valid page must not retain script permission after replacement.
    fs::write(&path, b"%PDF-<html>").unwrap();
    let changed = get(&url, &mut ctx);
    same_reply(
        &changed,
        &get(&url.replace("/api/page", "/api/raw"), &mut ctx),
    );
    assert_eq!(header(&changed, "X-MDV-Kind"), "other");
    assert!(!header(&changed, "Content-Security-Policy").contains("allow-scripts"));

    let denied = dir.join(".env.html");
    fs::write(&denied, b"<html>").unwrap();
    let outside = dir.parent().unwrap().join("outside.html");
    fs::write(&outside, b"<html>").unwrap();
    for path in [denied, outside, dir.join("missing.html")] {
        let query = format!("?p={}", encode(&path.to_string_lossy()));
        let page = get(&format!("/api/page{query}"), &mut ctx);
        assert_eq!(page.status, 404);
        same_reply(&page, &get(&format!("/api/raw{query}"), &mut ctx));
    }
    let large = dir.join("large.html");
    fs::File::create(&large)
        .unwrap()
        .set_len(MAX_FILE + 1)
        .unwrap();
    let query = format!("?p={}", encode(&large.to_string_lossy()));
    let page = get(&format!("/api/page{query}"), &mut ctx);
    assert_eq!(page.status, 413);
    same_reply(&page, &get(&format!("/api/raw{query}"), &mut ctx));
    for method in ["POST", "HEAD"] {
        let page = handle(&request(method, &url, &[], &[]), &mut ctx).unwrap();
        let raw = handle(
            &request(method, &url.replace("/api/page", "/api/raw"), &[], &[]),
            &mut ctx,
        )
        .unwrap();
        assert_eq!(page.status, 405);
        same_reply(&page, &raw);
    }
    // A fragment (no doctype, as Claude Artifacts are written) is served inside a skeleton under the
    // same sealed CSP; the download and a whole page are the file's own bytes.
    let fragment = dir.join("fragment.html");
    let body = b"<title>Plan</title><style>p{}</style><h1>Plan</h1><script>1</script>";
    fs::write(&fragment, body).unwrap();
    let query = format!("?p={}", encode(&fragment.to_string_lossy()));
    let served = get(&format!("/api/page{query}"), &mut ctx);
    assert_eq!(served.status, 200);
    let text = String::from_utf8(served.body.clone()).unwrap();
    assert!(
        text.starts_with("<!doctype html><html><head><meta charset=utf-8>"),
        "{text}"
    );
    assert!(text.contains("name=viewport") && text.contains(std::str::from_utf8(body).unwrap()));
    assert_eq!(header(&served, "X-MDV-Kind"), "page");
    assert!(header(&served, "Content-Security-Policy").starts_with(&ARTIFACT_CSP[..40]));
    sealed(&served);
    assert_eq!(header(&served, "Permissions-Policy"), PERMISSIONS);
    assert_eq!(
        get(&format!("/api/page{query}&download=1"), &mut ctx).body,
        body
    );
    assert_eq!(
        get(&format!("/api/raw{query}"), &mut ctx).body,
        body,
        "the raw route is the file"
    );
    let whole = dir.join("whole.html");
    fs::write(&whole, b"<!doctype html><title>x</title><h1>x</h1>").unwrap();
    let whole = get(
        &format!("/api/page?p={}", encode(&whole.to_string_lossy())),
        &mut ctx,
    );
    assert_eq!(
        whole.body, b"<!doctype html><title>x</title><h1>x</h1>",
        "a page with a doctype is not wrapped again"
    );
}

/// A sealed page shows the relative pictures, styles and fonts of its folder: they are in the
/// served page as `data:` URIs, the policy is the same as before, and the raw file and the
/// download are the file.
pub(super) fn site_assets() {
    let dir = conv_dir("site");
    let allowed = |p: &Path| p.starts_with(&dir);
    let png: &[u8] = b"\x89PNG\r\n\x1a\n0123456789";
    fs::create_dir_all(dir.join("img")).unwrap();
    for n in ["a", "b", "c"] {
        fs::write(dir.join(format!("img/{n}.png")), png).unwrap();
    }
    fs::write(dir.join("f.woff2"), b"wOF2....").unwrap();
    fs::write(
        dir.join("s.css"),
        "@font-face{font-family:P;src:url(f.woff2)}body{background:#123}",
    )
    .unwrap();
    let body = "<link rel=stylesheet href=s.css><p>text</p><img src=img/a.png><img src='img/b.png'><img src=img/c.png>";
    let fragment = dir.join("index.html");
    fs::write(&fragment, format!("<title>t</title>{body}")).unwrap();
    let whole = dir.join("whole.html");
    fs::write(&whole, format!("<!doctype html><title>t</title>{body}")).unwrap();
    let mut ask = fake_ask;
    let mut ctx = Ctx {
        home: &dir,
        allowed: &allowed,
        ..context(&mut ask)
    };
    for page in [&fragment, &whole] {
        let q = format!("?p={}", encode(&page.to_string_lossy()));
        let served = get(&format!("/api/page{q}"), &mut ctx);
        let text = String::from_utf8(served.body.clone()).unwrap();
        assert_eq!(text.matches("data:image/png;base64,").count(), 3, "{text}");
        assert!(
            text.contains("data:font/woff2;base64,") && text.contains("<style>"),
            "{text}"
        );
        assert!(
            !text.contains("img/a.png") && !text.contains("<link"),
            "{text}"
        );
        assert!(
            !text.contains("open on a computer"),
            "nothing was left out: {text}"
        );
        let expected = format!("{ARTIFACT_CSP}'none'");
        assert_eq!(header(&served, "Content-Security-Policy"), expected);
        sealed(&served);
        for route in ["/api/raw", "/api/page"] {
            let suffix = if route == "/api/page" {
                "&download=1"
            } else {
                ""
            };
            let file = get(&format!("{route}{q}{suffix}"), &mut ctx);
            assert_eq!(file.body, fs::read(page).unwrap(), "{route} is the file");
        }
    }
    // A picture that cannot be put in stays as written, and the page says so.
    fs::write(dir.join("img/huge.png"), [png, &vec![0; 2 << 20]].concat()).unwrap();
    let big = dir.join("big.html");
    fs::write(
        &big,
        "<!doctype html><img src=img/huge.png alt=big><img src=img/a.png>",
    )
    .unwrap();
    let served = get(
        &format!("/api/page?p={}", encode(&big.to_string_lossy())),
        &mut ctx,
    );
    let text = String::from_utf8(served.body).unwrap();
    assert!(
        text.contains("src=img/huge.png alt=big") && text.contains("data:image/png"),
        "{text}"
    );
    assert!(
        text.contains("open on a computer for full images"),
        "{text}"
    );
}
