use super::*;

// Inspect emitted tags, so escaped source text cannot hide a live element or attribute.
fn inert(html: &str, base: &str, strict: bool) {
    let mut rest = html;
    while let Some((_, tag)) = rest.split_once('<') {
        let (tag, tail) = tag.split_once('>').expect("closed tag");
        rest = tail;
        let tag = tag.strip_prefix('/').unwrap_or(tag);
        let end = tag.find(char::is_whitespace).unwrap_or(tag.len());
        let name = &tag[..end];
        assert!(
            [
                "section",
                "p",
                "h1",
                "h2",
                "h3",
                "h4",
                "h5",
                "h6",
                "pre",
                "code",
                "a",
                "img",
                "blockquote",
                "ol",
                "ul",
                "li",
                "em",
                "strong",
                "del",
                "table",
                "thead",
                "tbody",
                "tr",
                "td",
                "th",
                "aside",
                "span",
                "div",
                "br",
                "hr",
                "input",
                "sup"
            ]
            .contains(&name),
            "unexpected element: {tag}"
        );
        let mut attrs = tag[end..].trim();
        let mut remote = false;
        while !attrs.is_empty() {
            let end = attrs.find(['=', ' ']).unwrap_or(attrs.len());
            let key = &attrs[..end];
            assert!(
                [
                    "data-b", "data-src", "id", "class", "href", "src", "title", "alt", "start",
                    "type", "disabled", "checked", "rel", "target"
                ]
                .contains(&key),
                "unexpected attribute: {tag}"
            );
            attrs = &attrs[end..];
            if let Some(value) = attrs.strip_prefix('=') {
                let value = value.strip_prefix('"').expect("quoted attribute");
                let (value, tail) = value.split_once('"').expect("closed attribute");
                assert!(
                    !value.contains(['<', '>', '\'']),
                    "unescaped attribute: {tag}"
                );
                let mut entities = value;
                while let Some((_, after)) = entities.split_once('&') {
                    let (entity, after) = after.split_once(';').expect("escaped ampersand");
                    assert!(
                        ["amp", "lt", "gt", "quot", "#39"].contains(&entity),
                        "{tag}"
                    );
                    entities = after;
                }
                if matches!(key, "href" | "src") {
                    let lower = value.to_ascii_lowercase();
                    let external = lower.starts_with("https://") || lower.starts_with("http://");
                    let own = value.starts_with(&format!("{base}/?p="))
                        || value.starts_with(&format!("{base}/api/raw?p="));
                    let relative = !value.starts_with("//")
                        && !value.contains('\\')
                        && !value.chars().any(char::is_control)
                        && value.find(':').is_none_or(|c| {
                            c >= value.find(['/', '?', '#']).unwrap_or(value.len())
                        });
                    assert!(
                        (!strict && relative)
                            || own
                            || (key == "href"
                                && (value.starts_with('#')
                                    || external
                                    || lower.starts_with("mailto:"))),
                        "unsafe URL: {tag}"
                    );
                    if strict && key == "src" {
                        assert!(value.starts_with(&format!("{base}/api/raw?p=")), "{tag}");
                    }
                    remote |= external;
                }
                attrs = tail;
            } else {
                assert!(
                    ["disabled", "checked"].contains(&key),
                    "missing value: {tag}"
                );
            }
            attrs = attrs.trim_start();
        }
        if remote {
            assert!(tag.contains("rel=\"noopener noreferrer\""), "{tag}");
            assert!(tag.contains("target=\"_blank\""), "{tag}");
        }
    }
}

pub(super) fn hostile_markdown() {
    let dir = conv_dir("hostile");
    let project = dir.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(dir.join(".ssh")).unwrap();
    fs::write(dir.join(".ssh/hidden.md"), "synthetic private").unwrap();
    for name in ["ok.md", "pixel.png", "vector.svg", "no-extension"] {
        fs::write(project.join(name), "synthetic").unwrap();
    }
    fs::write(dir.join("outside.md"), "outside").unwrap();
    let mut raster = String::new();
    for ext in ["png", "jpg", "jpeg", "gif", "webp", "PNG"] {
        fs::write(project.join(format!("pixel.{ext}")), "synthetic").unwrap();
        raster.push_str(&format!("![raster](pixel.{ext}) "));
    }
    let file = project.join("hostile.md");
    let base = "/d/fixture";
    let allowed = |p: &Path| p.starts_with(&project);
    let mut cases: Vec<(String, String)> = vec![
        ("raster extensions".into(), raster),
        ("raw block".into(), "<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n<svg onload=x></svg>\n\n<iframe srcdoc=\"<script>x</script>\"></iframe>\n\n<style>body{display:none}</style>\n\n<base href=\"https://example.com/\">\n\n<meta http-equiv=refresh content=0>\n\n<object data=x></object><embed src=x><math></math><form><link href=x></form>".into()),
        ("raw inline".into(), "Text <a href=\"javascript:x\" onclick=\"x\" style=\"color:red\">x</a><svg xlink:href=x></svg>".into()),
        ("reference".into(), "[bad][x] ![bad][y] [good][z]\n\n[x]: javascript:alert%281%29\n[y]: data:image/svg+xml,x\n[z]: https://example.com/".into()),
        ("autolinks".into(), "<javascript:alert%281%29> <https://example.com/> <mailto:a@example.com>".into()),
        ("title".into(), "[title](https://example.com/ 'a\" > & b') ![alt](pixel.png 'a\" > & b')".into()),
        ("alt HTML".into(), "![<img src=x onerror=x> & \" >](pixel.png)".into()),
        ("fence language".into(), "```a\"onmouseover=x\n<script>x</script>\n```".into()),
        ("heading HTML".into(), "# <svg onload=x>Title</svg>".into()),
        ("footnote".into(), "foot[^a\"b]\n\n[^a\"b]: <img src=x onerror=x>".into()),
        ("task list".into(), "- [x] <img src=x onerror=x>\n- [ ] <iframe srcdoc=x>".into()),
        ("table".into(), "| A | B |\n|---|---|\n| <svg onload=x> | <script>x</script> |".into()),
        ("mermaid".into(), "```mermaid\nA[<script>x</script>] --> B\n```".into()),
        ("math".into(), "```math\n<svg onload=x>\n```\n\n$x < y$\n\n$$<script>x</script>$$".into()),
        ("long URL".into(), format!("[long](https://example.com/{})", "a".repeat(65536))),
        ("allowed file".into(), "[allowed](ok.md) ![raster](pixel.png)".into()),
        ("denied files".into(), "[private](../.ssh/hidden.md) [outside](../outside.md) ![private](../.ssh/hidden.md)".into()),
        ("svg image".into(), "![vector](vector.svg)".into()),
        ("extensionless image".into(), "![extensionless](no-extension)".into()),
        ("anchor".into(), "[anchor](#heading)".into()),
    ];
    for dest in [
        "javascript:alert%281%29",
        "JaVaScRiPt:alert%281%29",
        "java\tscript:x",
        " javascript:x",
        "\u{1}javascript:x",
        "&#106;avascript:x",
        "javascript&colon;x",
        "%6Aavascript:x",
        "vbscript:x",
        "data:text/html,x",
        "data:image/svg+xml,x",
        "file:///etc/passwd",
        "blob:https://example.com/x",
        "//example.com/x",
        "\\\\example.com\\x",
        "https://example.com/x?a=1&b=2",
        "http://example.test/x",
        "https:x",
        "http:x",
        "https:///example.com/x",
        "mailto:a@example.com",
    ] {
        cases.push((
            format!("destination {dest:?}"),
            format!("[link](<{dest}>) ![image](<{dest}>)"),
        ));
    }
    for (label, src) in &cases {
        fs::write(&file, src).unwrap();
        let response = get(
            &format!("/api/doc?p={}", encode(&file.to_string_lossy())),
            &mut Ctx {
                base: Some(base),
                home: &dir,
                allowed: &allowed,
                ..context(&mut fake_ask)
            },
        );
        assert_eq!(response.status, 200, "{label}");
        let data = value(&response);
        let web = data["html"].as_str().unwrap();
        let direct = mdv::to_html(&mdv::parse(src), src, &mdv::LinkMap::default());
        for (renderer, html) in [("mdweb", web), ("mdv", direct.as_str())] {
            eprintln!("hostile case: {label} ({renderer})");
            inert(html, base, renderer == "mdweb");
        }
        if matches!(label.as_str(), "svg image" | "extensionless image") {
            assert!(!web.contains("<img "), "{label}: {web}");
            assert!(
                web.contains(&format!("href=\"{base}/?p=")),
                "{label}: {web}"
            );
        }
        if label == "raster extensions" {
            assert_eq!(web.matches("<img ").count(), 6, "{web}");
        }
        if label == "allowed file" {
            assert!(web.contains(&format!("src=\"{base}/api/raw?p=")), "{web}");
        }
        if label == "denied files" {
            assert!(!web.contains(" href=") && !web.contains("<img "), "{web}");
        }
    }
    // Check the default renderer independently of the host's rewrite seam.
    let html = mdv::to_html(
        &mdv::parse("![remote](https://example.com/x)"),
        "",
        &mdv::LinkMap::default(),
    );
    inert(&html, base, false);
}

pub(super) fn framed_replies() {
    let dir = conv_dir("frames");
    let html = dir.join("active.html");
    let svg = dir.join("active.svg");
    let pdf = dir.join("real.pdf");
    let disguised = dir.join("disguised.pdf");
    let late = dir.join("late.pdf");
    fs::write(&html, "<script>x</script>").unwrap();
    fs::write(&svg, "<svg onload=x></svg>").unwrap();
    fs::write(&pdf, [b"preamble".as_slice(), b"%PDF-synthetic"].concat()).unwrap();
    fs::write(&disguised, "<script>x</script>").unwrap();
    fs::write(
        &late,
        [vec![b' '; 1024], b"%PDF-synthetic".to_vec()].concat(),
    )
    .unwrap();
    let mut ask = fake_ask;
    let mut ctx = Ctx {
        home: &dir,
        ..context(&mut ask)
    };
    for (name, expected) in [
        ("file.md", "markdown"),
        ("active.html", "source"),
        ("file.png", "image"),
        ("real.pdf", "converted"),
        ("file.zip", "unsupported"),
        ("upper.MD", "markdown"),
    ] {
        let file = dir.join(name);
        if !file.exists() {
            fs::write(&file, "synthetic").unwrap();
        }
        let url = format!("/api/raw?p={}", encode(&file.to_string_lossy()));
        let doc_before = doc_json(&file, &ctx).unwrap();
        assert_eq!(view_for(&ext_of(&file)).name(), expected);
        if expected != "converted" {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&doc_before).unwrap()["view"],
                expected
            );
        }
        for suffix in ["", "&download=1"] {
            let response = get(&format!("{url}{suffix}"), &mut ctx);
            assert_eq!(response.status, 200);
            assert_eq!(header(&response, "X-MDV-View"), expected);
        }
        let doc = get(&url.replace("/api/raw", "/api/doc"), &mut ctx);
        assert_eq!(doc.body, doc_before);
        assert!(!doc.headers.iter().any(|(k, _)| *k == "X-MDV-View"));
    }
    for allowed in [true, false] {
        ctx.allowed = if allowed { &|_| true } else { &|_| false };
        let response = get(
            &format!(
                "/api/raw?p={}",
                encode(&dir.join("missing.md").to_string_lossy())
            ),
            &mut ctx,
        );
        assert_eq!(response.status, 404);
        assert!(!response.headers.iter().any(|(k, _)| *k == "X-MDV-View"));
    }
    #[cfg(unix)]
    {
        let alias = dir.join("alias.md");
        std::os::unix::fs::symlink(&html, &alias).unwrap();
    }
    for (origins, expected) in [
        (vec![], "'none'"),
        (
            vec!["https://example.com", "http://[::1]:8080"],
            "https://example.com http://[::1]:8080",
        ),
        (
            vec!["https://example.com;script-src", "https://example.com/path"],
            "'none'",
        ),
        (
            vec!["https://example.com", "https://example.test/path"],
            "https://example.com",
        ),
    ] {
        let mut ask = fake_ask;
        let mut ctx = Ctx {
            home: &dir,
            frame_ancestors: &origins,
            ..context(&mut ask)
        };
        for (file, sandboxed) in [
            (&html, true),
            (&svg, true),
            (&pdf, false),
            (&disguised, true),
            (&late, true),
            #[cfg(unix)]
            (&dir.join("alias.md"), true),
        ] {
            let response = get(
                &format!("/api/raw?p={}", encode(&file.to_string_lossy())),
                &mut ctx,
            );
            assert_eq!(response.status, 200);
            let csp = header(&response, "Content-Security-Policy");
            assert!(
                csp.contains(&format!("frame-ancestors {expected}")),
                "{csp}"
            );
            assert_eq!(csp.contains("sandbox"), sandboxed, "{csp}");
            if file.extension().unwrap() == "pdf" {
                assert_eq!(header(&response, "Content-Type"), "application/pdf");
            } else if file == &html || file.extension().unwrap() == "md" {
                assert_eq!(header(&response, "X-MDV-View"), "source");
                assert_eq!(
                    header(&response, "Content-Type"),
                    "text/html; charset=utf-8"
                );
            }
        }
        assert_eq!(
            header(&get("/", &mut ctx), "Content-Security-Policy"),
            PAGE_CSP
        );
        let doc = get(
            &format!("/api/doc?p={}", encode(&html.to_string_lossy())),
            &mut ctx,
        );
        assert_eq!(header(&doc, "Content-Security-Policy"), RAW_CSP);
    }
    assert_eq!(
        PAGE_CSP,
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    );
}

#[test]
fn frame_origin_validation() {
    for origin in [
        "http://example.com",
        "https://example.test:443",
        "http://[::1]",
        "https://[2001:db8::1]:8443",
        "http://127.0.0.1:0",
    ] {
        assert!(frame_origin(origin), "{origin}");
    }
    for origin in [
        "http://",
        "https://example.com/",
        "https://example.com?q=x",
        "https://example.com#x",
        "https://example.com;",
        "https://example.com,https://example.test",
        "https://example.com\"",
        "https://example.com'",
        "https://example.com ",
        "https://example.com\r\nX:x",
        "ftp://example.com",
        "HTTPS://example.com",
        "https://user@example.com",
        "http://::1",
        "http://[bad]",
        "http://[::1]/x",
        "http://[::1]:",
        "http://example.com:",
        "http://example.com:65536",
        "http://example.com:-1",
    ] {
        assert!(!frame_origin(origin), "{origin}");
    }
    assert!(frame_origin(&format!("https://{}", "a".repeat(247))));
    assert!(!frame_origin(&format!("https://{}", "a".repeat(248))));
}

pub(super) fn downloads() {
    let dir = conv_dir("downloads");
    let files = [
        "한글 문서.pdf",
        "odd\"\r\n;name\\.pdf",
        "\"\r\n\\",
        "active.html",
        "active.HTM",
    ];
    for name in files {
        let file = dir.join(name);
        let bytes = b"%PDF-synthetic";
        fs::write(&file, bytes).unwrap();
        let mut ask = fake_ask;
        let mut ctx = Ctx {
            home: &dir,
            frame_ancestors: &["https://example.com"],
            ..context(&mut ask)
        };
        let url = format!("/api/raw?p={}", encode(&file.to_string_lossy()));
        let normal = get(&url, &mut ctx);
        assert_eq!(normal.status, 200);
        if matches!(ext_of(&file).as_str(), "html" | "htm") {
            assert_eq!(header(&normal, "Content-Type"), "text/html; charset=utf-8");
            assert_eq!(header(&normal, "X-MDV-View"), "source");
        }
        for suffix in [
            "",
            "&download=",
            "&download=0",
            "&download=true",
            "&download=2",
        ] {
            let response = get(&format!("{url}{suffix}"), &mut ctx);
            assert_eq!(response.body, bytes);
            assert_eq!(response.headers, normal.headers, "{suffix}");
            assert!(
                !response
                    .headers
                    .iter()
                    .any(|(k, _)| *k == "Content-Disposition")
            );
        }
        let response = get(&format!("{url}&download=1"), &mut ctx);
        assert_eq!(response.status, 200);
        assert_eq!(response.body, normal.body);
        assert_eq!(
            header(&response, "Content-Type"),
            header(&normal, "Content-Type")
        );
        assert_eq!(
            header(&response, "Content-Security-Policy"),
            framed_csp(false, ctx.frame_ancestors)
        );
        let disposition = header(&response, "Content-Disposition");
        let (fallback, encoded) = match name {
            "한글 문서.pdf" => ("__ __.pdf", "%ED%95%9C%EA%B8%80%20%EB%AC%B8%EC%84%9C.pdf"),
            "odd\"\r\n;name\\.pdf" => ("odd;name.pdf", "odd%3Bname.pdf"),
            "active.html" => ("active.html", "active.html"),
            "active.HTM" => ("active.HTM", "active.HTM"),
            _ => ("download", "download"),
        };
        assert_eq!(
            disposition,
            format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
        );
        assert!(disposition.is_ascii());
        assert!(!disposition.chars().any(char::is_control));
        ctx.allowed = &|_| false;
        assert_eq!(get(&format!("{url}&download=1"), &mut ctx).status, 404);
    }
    let large = dir.join("large.pdf");
    fs::File::create(&large)
        .unwrap()
        .set_len(MAX_FILE + 1)
        .unwrap();
    let mut ask = fake_ask;
    let mut ctx = Ctx {
        home: &dir,
        ..context(&mut ask)
    };
    assert_eq!(
        get(
            &format!("/api/raw?p={}&download=1", encode(&large.to_string_lossy())),
            &mut ctx
        )
        .status,
        413
    );
}

#[test]
fn attachment_uses_only_a_sanitized_file_name() {
    assert_eq!(
        attachment(Path::new("/untrusted/folder/a'\"\u{85}\\b; c.txt")),
        "attachment; filename=\"ab; c.txt\"; filename*=UTF-8''ab%3B%20c.txt"
    );
    assert_eq!(
        attachment(Path::new("/")),
        "attachment; filename=\"download\"; filename*=UTF-8''download"
    );
}
