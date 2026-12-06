use super::*;
#[test]
fn deny_rules() {
    let h = Path::new("/home/u");
    for p in [
        "/home/u/.ssh/id_ed25519",
        "/home/u/.config/secrets/api.env",
        "/home/u/Library/Cookies/x",
        "/home/u/.agent/x.jsonl",
        "/home/u/Projects/a/.env",
        "/home/u/Projects/a/.env.local",
        "/home/u/p/server.pem",
        "/home/u/p/aws_credentials",
        "/home/u/.agent-state/auth.json",
        "/Library/Keychains/System.keychain",
        "/etc/shadow",
        "/etc/gshadow",
        "/etc/sudoers",
        "/root/x",
        "/proc/1/environ",
        "/sys/kernel/x",
        "/ETC/SHADOW",
        "/home/u/p/id_dsa.pub",
        "/home/u/p/client.crt",
        "/home/u/p/client_secret.json",
        "/home/u/.SSH/config",
        "/HOME/U/library/x",
        "/home/u/p/SERVER.PEM",
        // 앞선 검토에서 찾은 곳
        "/home/u/.client",
        "/home/u/.cache/models/token",
        "/home/u/.headless/auth_token",
        "/home/u/.science/.oauth-tokens",
        "/home/u/.zsh_history",
        "/home/u/.bash_history",
        "/home/u/.viminfo",
        "/home/u/.config/secrets/snapshots/x.json",
        "/home/u/.Trash/api.env 2",
        "/home/u/.zshrc",
        "/home/u/p/token.txt",
        "/home/u/p/python_history",
        "/home/u/.config/gcloud/x",
    ] {
        assert!(denied(Path::new(p), h), "막아야 함: {p}");
    }
    for p in [
        "/home/u/work/project/README.md",
        "/home/u/.config/editor/config.toml",
        "/home/u/Documents/a.md",
        "/etc/hosts",
        "/home/u/work/project/ops/DECISIONS.md",
        "/home/u/.local/share/reader/view",
        "/home/u/Projects/m/tokenizer.json",
        "/home/u/.config/editor/x",
        "/home/u/.local/state/other/x",
    ] {
        assert!(!denied(Path::new(p), h), "열어야 함: {p}");
    }
}

#[test]
fn decode_and_query() {
    assert_eq!(pct_decode("%2Fhome%2Fu%2F%ED%95%9C.md"), "/home/u/한.md");
    assert_eq!(pct_decode("a%2"), "a%2");
    assert_eq!(pct_decode("100%"), "100%");
    assert_eq!(
        query("/api/raw?x=1&p=%2Fa%20b", "p").as_deref(),
        Some("/a b")
    );
}

#[test]
fn view_table() {
    for e in ["md", "markdown"] {
        assert_eq!(view_for(e), View::Markdown);
    }
    for e in [
        "txt", "log", "html", "htm", "svg", "csv", "json", "yaml", "yml", "toml", "tsv", "xml",
        "rs", "py", "js", "ts", "sh", "css",
    ] {
        assert_eq!(view_for(e), View::Source);
    }
    for e in ["png", "jpg", "jpeg", "gif", "webp"] {
        assert_eq!(view_for(e), View::Image);
    }
    for e in ["pdf", "docx", "xlsx", "pptx", "potx"] {
        assert_eq!(view_for(e), View::Converted);
    }
    for e in ["", "zip", "mp4", "mdx", "MD"] {
        assert_eq!(view_for(e), View::Unsupported);
    }
    assert_eq!(ext_of(Path::new("/a/B.MD")), "md");
    assert!(office("docx") && !office("pdf") && !office("html"));
}

#[test]
fn source_text_is_one_escaped_code_block() {
    let md = fenced("```\n<script>alert(1)</script>\n```\n");
    assert!(md.starts_with("````\n"), "{md}");
    let doc = mdv::parse(&md);
    assert_eq!(doc.blocks.len(), 1);
    let html = mdv::to_html(&doc, &md, &mdv::LinkMap::default());
    assert!(
        html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{html}"
    );
    assert!(!html.contains("<script"));
    assert_eq!(fenced("짧은 글"), "```\n짧은 글\n```\n");
}

fn json_shape_per_view() {
    let dir = conv_dir("views");
    fs::create_dir_all(&dir).unwrap();
    let mut ask = fake_ask;
    let ctx = context(&mut ask);
    let write = |name: &str, bytes: &[u8]| {
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    };
    let md = write("a.md", b"# \xEC\xA0\x9C\xEB\xAA\xA9\n");
    let txt = write("a.txt", b"```\n<script>x</script>\n");
    let png = write("a.png", &[0x89, b'P', b'N', b'G', 0x00]);
    let zip = write("a.zip", b"zz");
    let v = doc_value(&md, &ctx).unwrap();
    assert_eq!(v["view"], "markdown");
    assert_eq!(v["ask"], true);
    assert!(v["html"].as_str().is_some_and(|h| h.contains("<h1")));
    let v = doc_value(&txt, &ctx).unwrap();
    assert_eq!(v["view"], "source");
    assert_eq!(v["ask"], false);
    assert_eq!(v["blocks"].as_array().unwrap().len(), 1);
    assert!(!v["html"].as_str().unwrap().contains("<script"));
    let v = doc_value(&png, &ctx).unwrap();
    assert_eq!(v["view"], "image");
    assert_eq!(v["ask"], false);
    assert!(v["html"].is_null());
    assert!(v["original"].as_str().unwrap().starts_with("/api/raw?p="));
    let v = doc_value(&zip, &ctx).unwrap();
    assert_eq!(v["view"], "unsupported");
    assert_eq!(v["ask"], false);
    assert!(v["reason"].as_str().unwrap().contains("cannot be opened"));
}

fn converted_images_keep_alt_text_only() {
    let dir = conv_dir("img");
    let file = dir.join("a.docx");
    fs::write(&file, b"x").unwrap();
    fs::write(dir.join("image1.png"), [0x89, b'P']).unwrap();
    let mut ask = fake_ask;
    let ctx = context(&mut ask);
    let src = "![합성 그림](image1.png)\n";
    let (kept, _) = render(src, &file, &ctx, false);
    assert!(kept.contains("<img src=\"/api/raw?p="), "{kept}");
    let (dropped, _) = render(src, &file, &ctx, true);
    assert!(
        dropped.contains("합성 그림") && !dropped.contains("<img"),
        "{dropped}"
    );
}

fn failed_conversion_says_why_in_json() {
    let _guard = CONV_TEST_LOCK.lock().unwrap();
    let dir = conv_dir("fail");
    let mut ask = fake_ask;
    let mut ctx = context(&mut ask);
    ctx.converter = Some(Path::new("/nonexistent/docconv"));
    let v = doc_value(&dir.join("missing.pdf"), &ctx).unwrap();
    assert_eq!(v["view"], "unsupported");
    assert_eq!(v["ask"], false);
    assert!(v["html"].is_null());
    let reason = v["reason"].as_str().unwrap_or_default();
    assert!(!reason.is_empty() && reason != "This format cannot be opened yet");
}

/// 변환 시험은 서로 겹치면 안 된다 (cargo test는 시험을 병렬로 돌린다).
static CONV_TEST_LOCK: Mutex<()> = Mutex::new(());

fn conv_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(std::env::var_os("MDWEB_TEST_ROOT").expect("isolated child"))
        .join(format!("{tag}-{}", mdv::threads::new_id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn script(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("fake-docconv.sh");
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn two_conversions_at_once() {
    let _guard = CONV_TEST_LOCK.lock().unwrap();
    let a = conv_slot().unwrap();
    let b = conv_slot().unwrap();
    assert!(conv_slot().is_none());
    drop(a);
    assert!(conv_slot().is_some());
    drop(b);
}

fn conversion_reads_the_output_and_reports_a_missing_converter() {
    let _guard = CONV_TEST_LOCK.lock().unwrap();
    let dir = conv_dir("ok");
    let file = dir.join("synthetic.docx");
    fs::write(&file, b"x").unwrap();
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();
    let fake = script(
        &dir,
        "#!/bin/sh\nprintf '합성 변환 본문\\n' > \"$4/$(basename \"$2\").md\"\n",
    );
    let read = run_converter(&fake, &file, &out, Duration::from_secs(10))
        .and_then(|()| read_output(&file, &out));
    assert_eq!(read.unwrap(), "합성 변환 본문\n");
    assert_eq!(
        run_converter(
            Path::new("/nonexistent/docconv"),
            &file,
            &out,
            Duration::from_secs(10)
        )
        .unwrap_err(),
        ConvError::Failed("Could not find docconv")
    );
    assert_eq!(
        read_output(&file, &dir.join("빈폴더")).unwrap_err(),
        ConvError::Failed("Could not read the conversion result")
    );
}

fn conversion_output_over_the_cap_is_refused_before_parsing() {
    let _guard = CONV_TEST_LOCK.lock().unwrap();
    let dir = conv_dir("big");
    let file = dir.join("synthetic.docx");
    fs::write(&file, b"x").unwrap();
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();
    // 작은 스크립트가 MAX_FILE보다 큰 출력을 만든다(큰 파일은 저장소에 두지 않는다)
    let fake = script(
        &dir,
        "#!/bin/sh\ndd if=/dev/zero of=\"$4/$(basename \"$2\").md\" bs=1024 count=20481 2>/dev/null\n",
    );
    let read = run_converter(&fake, &file, &out, Duration::from_secs(30))
        .and_then(|()| read_output(&file, &out));
    assert_eq!(
        read.unwrap_err(),
        ConvError::Failed("Conversion result is too large")
    );
}

fn conversion_timeout_kills_the_child() {
    let _guard = CONV_TEST_LOCK.lock().unwrap();
    let dir = conv_dir("slow");
    let file = dir.join("synthetic.pdf");
    fs::write(&file, b"x").unwrap();
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();
    let fake = script(&dir, "#!/bin/sh\nexec sleep 30\n");
    let start = Instant::now();
    let err = run_converter(&fake, &file, &out, Duration::from_millis(150)).unwrap_err();
    assert_eq!(err, ConvError::Failed("Conversion timed out"));
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "자식을 죽이지 못했다"
    );
}

fn fake_ask(_: &mdv::threads::AskRequest) -> mdv::threads::AskOutcome {
    panic!("unexpected question delivery")
}
fn context(ask: &mut dyn FnMut(&mdv::threads::AskRequest) -> mdv::threads::AskOutcome) -> Ctx<'_> {
    Ctx {
        base: None,
        frame_ancestors: &[],
        home: Path::new("/"),
        allowed: &|_| true,
        doc: None,
        converter: None,
        recipient: None,
        ask,
    }
}
fn request<'a>(
    method: &'a str,
    url: &'a str,
    headers: &'a [(&'a str, &'a str)],
    body: &'a [u8],
) -> Req<'a> {
    Req {
        method,
        url,
        headers,
        body,
    }
}
fn get(url: &str, ctx: &mut Ctx) -> Reply {
    handle(&request("GET", url, &[], &[]), ctx).unwrap()
}
fn header<'a>(reply: &'a Reply, name: &str) -> &'a str {
    reply
        .headers
        .iter()
        .find(|(key, _)| *key == name)
        .unwrap()
        .1
        .as_str()
}
fn value(reply: &Reply) -> serde_json::Value {
    serde_json::from_slice(&reply.body).unwrap()
}

#[test]
fn isolated_disk_cases() {
    if std::env::var_os("MDWEB_TEST_ROOT").is_some() {
        kinds::files();
        artifacts::pages();
        artifacts::site_assets();
        hostile::downloads();
        hostile::framed_replies();
        hostile::hostile_markdown();
        json_shape_per_view();
        converted_images_keep_alt_text_only();
        failed_conversion_says_why_in_json();
        two_conversions_at_once();
        conversion_reads_the_output_and_reports_a_missing_converter();
        conversion_output_over_the_cap_is_refused_before_parsing();
        conversion_timeout_kills_the_child();
        boundary_and_paths();
        markdown_budget();
        large_markdown_preview_keeps_route_base();
        canonical_home();
        questions_use_the_hook();
        plan_answers_go_to_the_session_that_showed_the_page();
        return;
    }
    // A child owns HOME, command fixtures and the thread store; parallel tests keep theirs.
    let root = std::env::temp_dir().join(format!("mdweb-test-{}", mdv::threads::new_id()));
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let fake = script(
        &root,
        r#"#!/bin/sh
case "$1 $2" in
  'session list') printf '%s\n' '[{"name":"fixture-main","project":"fixture","agent_id":"a","run_id":"r","process":"running"}]' ;;
  'session get') case "$3" in
    fixture-shower) printf '%s\n' '{"name":"fixture-shower","project":"fixture","agent_id":"b","run_id":"r2","process":"running"}' ;;
    *) printf '%s\n' '{"name":"fixture-main","project":"fixture","agent_id":"a","run_id":"r","process":"running"}' ;;
  esac ;;
  'show --list') cat "$MDWEB_TEST_ROOT/docs.json" ;;
  *) exit 1 ;;
esac
"#,
    );
    let result = mdv::process::command(std::env::current_exe().unwrap())
        .args(["--exact", "tests::isolated_disk_cases", "--nocapture"])
        .env("MDWEB_TEST_ROOT", &root)
        .env("HOME", &home)
        .env("MDV_THREADS_FILE", root.join("threads.jsonl"))
        .env("PCTL_BIN", fake)
        .env_remove("MDV_ASK_DRYRUN")
        .output()
        .unwrap();
    let trash = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".Trash");
    fs::create_dir_all(&trash).unwrap();
    fs::rename(&root, trash.join(root.file_name().unwrap())).unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn boundary_and_paths() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = conv_dir("boundary");
    let root = dir.join("allowed");
    fs::create_dir_all(&root).unwrap();
    let file = root.join("read.md");
    fs::write(&file, "# Title\n\nA passage.\n").unwrap();
    let other = dir.join("outside.md");
    fs::write(&other, "outside").unwrap();
    symlink(&other, root.join("escape.md")).unwrap();
    fs::write(root.join(".env"), "synthetic").unwrap();
    let pdf = root.join("read.pdf");
    fs::write(&pdf, b"%PDF-synthetic").unwrap();
    let mut ask = fake_ask;
    let allow = |p: &Path| p.starts_with(&root);
    let mut ctx = Ctx {
        base: None,
        allowed: &allow,
        ..context(&mut ask)
    };
    for url in [
        "/d/x",
        "/?t=x",
        "/other",
        "/assets/marked.js",
        "/?p=x&t=",
        "/api/raw?t=x",
    ] {
        assert!(
            handle(&request("GET", url, &[], &[]), &mut ctx).is_none(),
            "{url}"
        );
    }
    let raw_csp = framed_csp(false, &[]);
    for (url, status, ctype, csp) in [
        ("/".into(), 200, "text/html; charset=utf-8", PAGE_CSP),
        (
            "/assets/app.js".into(),
            200,
            "text/javascript; charset=utf-8",
            PAGE_CSP,
        ),
        (
            "/assets/purify.js".into(),
            200,
            "text/javascript; charset=utf-8",
            PAGE_CSP,
        ),
        (
            format!("/api/ls?p={}", encode(&root.to_string_lossy())),
            200,
            "application/json",
            RAW_CSP,
        ),
        (
            format!("/api/raw?p={}", encode(&file.to_string_lossy())),
            200,
            "text/plain; charset=utf-8",
            raw_csp.as_str(),
        ),
        (
            format!("/api/raw?p={}", encode(&pdf.to_string_lossy())),
            200,
            "application/pdf",
            PDF_CSP,
        ),
        (
            format!("/api/doc?p={}", encode(&file.to_string_lossy())),
            200,
            "application/json",
            RAW_CSP,
        ),
        (
            format!("/api/threads?p={}", encode(&file.to_string_lossy())),
            200,
            "application/json",
            RAW_CSP,
        ),
        (
            "/api/thread".into(),
            405,
            "text/plain; charset=utf-8",
            RAW_CSP,
        ),
    ] {
        let r = get(&url, &mut ctx);
        assert_eq!(r.status, status, "{url}");
        assert_eq!(header(&r, "Content-Type"), ctype);
        assert_eq!(header(&r, "Content-Security-Policy"), csp);
        for (key, val) in [
            ("Cache-Control", "no-store"),
            ("Referrer-Policy", "no-referrer"),
            ("X-Content-Type-Options", "nosniff"),
        ] {
            assert_eq!(header(&r, key), val);
        }
    }
    for route in [
        "/",
        "/assets/app.js",
        "/assets/purify.js",
        "/api/ls",
        "/api/doc",
        "/api/raw",
        "/api/threads",
    ] {
        assert_eq!(
            handle(&request("POST", route, &[], &[]), &mut ctx)
                .unwrap()
                .status,
            405
        );
    }
    assert_eq!(meta(&file, &ctx)["title"], "read.md");
    assert_eq!(meta(&file, &ctx)["host"], "");
    assert_eq!(meta(&file, &ctx)["project"], "");
    ctx.doc = Some(DocMeta {
        title: "Document",
        project: "fixture",
        host: "host",
    });
    assert_eq!(
        meta(&file, &ctx),
        serde_json::json!({"title":"Document","project":"fixture","host":"host"})
    );
    let page = page(Path::new("</script><script>bad</script>"), &ctx);
    assert!(
        !String::from_utf8(page.body)
            .unwrap()
            .contains("</script><script>bad")
    );
    for target in [
        &other,
        &root.join("escape.md"),
        &root.join(".env"),
        &root.join("../outside.md"),
    ] {
        for route in ["raw", "doc", "threads", "ls"] {
            assert_eq!(
                get(
                    &format!("/api/{route}?p={}", encode(&target.to_string_lossy())),
                    &mut ctx
                )
                .status,
                404
            );
        }
    }
    let source = "[good](read.md)\n\n[bad](../outside.md)\n\n![bad](escape.md)\n";
    let (html, _) = render(source, &file, &ctx, false);
    assert!(
        html.contains("/?p=") && !html.contains("outside.md") && !html.contains("escape.md"),
        "{html}"
    );
    assert!(resolve("relative.md", &ctx).is_none());
    ctx.allowed = &|_| false;
    assert_eq!(
        get(
            &format!("/api/raw?p={}", encode(&file.to_string_lossy())),
            &mut ctx
        )
        .status,
        404
    );
    ctx.allowed = &allow;
    for ext in ["pdf", "docx", "xlsx", "pptx", "potx"] {
        let f = root.join(format!("input.{ext}"));
        fs::write(&f, "synthetic").unwrap();
        let v = value(&get(
            &format!("/api/doc?p={}", encode(&f.to_string_lossy())),
            &mut ctx,
        ));
        assert_eq!(v["view"], "unsupported");
        assert!(!v["reason"].as_str().unwrap().is_empty());
    }
    let private = temp_folder().unwrap();
    assert_eq!(
        fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o700
    );
    fs::rename(&private, dir.join("private-converter-folder")).unwrap();
    let oversized = root.join("big.md");
    fs::File::create(&oversized)
        .unwrap()
        .set_len(MAX_FILE + 1)
        .unwrap();
    for route in ["raw", "doc"] {
        assert_eq!(
            get(
                &format!("/api/{route}?p={}", encode(&oversized.to_string_lossy())),
                &mut ctx
            )
            .status,
            413
        );
    }
    assert_eq!(
        common(
            200,
            vec![b'x'; MAX_FILE as usize + 1],
            "application/json",
            RAW_CSP
        )
        .status,
        413
    );
    let listing = root.join("listing");
    fs::create_dir(&listing).unwrap();
    for i in 0..MAX_ENTRIES + 1 {
        fs::write(listing.join(format!("f{i}")), "").unwrap();
    }
    let v = list(&listing, &ctx);
    assert_eq!(v["entries"].as_array().unwrap().len(), MAX_ENTRIES);
    assert_eq!(v["truncated"], true);
    assert_eq!(v["limit"], MAX_ENTRIES);
    // The converted path uses the supplied program, not a PATH or repository guess.
    let fake = script(
        &dir,
        "#!/bin/sh\nprintf '# Converted\\n' > \"$4/$(basename \"$2\").md\"\n",
    );
    ctx.converter = Some(&fake);
    let v = value(&get(
        &format!("/api/doc?p={}", encode(&pdf.to_string_lossy())),
        &mut ctx,
    ));
    assert_eq!(v["view"], "converted");
    assert!(v["html"].as_str().unwrap().contains("Converted"));
}

fn plan_answers_go_to_the_session_that_showed_the_page() {
    forget_posts();
    let dir = conv_dir("respond");
    let page = dir.join("plan.html");
    fs::write(
        &page,
        "<!doctype html><html><title>Plan</title><body>x</body></html>",
    )
    .unwrap();
    let note = dir.join("read.md");
    fs::write(&note, "# Title\n\nA passage.\n").unwrap();
    let root = PathBuf::from(std::env::var_os("MDWEB_TEST_ROOT").unwrap());
    fs::write(
        root.join("docs.json"),
        serde_json::json!([{"path": page, "by": "fixture-shower", "run": "r2"},
            {"path": note, "by": "fixture-shower", "run": "r2"}])
        .to_string(),
    )
    .unwrap();
    // Over 2000 characters, with newlines and Korean: arrives whole.
    let long = format!("# Re: 계획\n{}\n끝", "결정 하나. ".repeat(1000));
    assert!(long.chars().count() > 2000 && long.len() < 16 * 1024);
    let event = |id: &str, path: &Path, text: &str| {
        serde_json::json!({"kind":"respond","req_id":id,"path":path,"feed_id":null,"block_id":0,
            "range":[0,0],"fingerprint":"","text":text,"quote":"PCTL 계획","source":"untrusted","agent":"spoof"})
    };
    let mut seen: Vec<mdv::threads::AskRequest> = vec![];
    let mut ask = |r: &mdv::threads::AskRequest| {
        seen.push(r.clone());
        mdv::threads::AskOutcome::Delivered("도달".into())
    };
    let mut ctx = context(&mut ask);
    let headers = [("X-MDV", "1"), ("Content-Type", "application/json")];
    let post = |ctx: &mut Ctx, v: &serde_json::Value| {
        thread_post(
            &request(
                "POST",
                "/api/thread",
                &headers,
                &serde_json::to_vec(v).unwrap(),
            ),
            ctx,
        )
    };
    let reply = post(&mut ctx, &event("plan-one", &page, &long));
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(value(&reply)["delivery"], "Reached the agent's pane");
    // The same request again is the same answer: stored once, sent once.
    assert_eq!(post(&mut ctx, &event("plan-one", &page, &long)).status, 200);
    assert_eq!(
        post(&mut ctx, &event("plan-one", &page, "changed")).status,
        409
    );
    // Only a plan page takes an answer, and at most 16 KiB.
    assert_eq!(post(&mut ctx, &event("plan-md", &note, "x")).status, 400);
    assert_eq!(
        post(
            &mut ctx,
            &event("plan-big", &page, &"x".repeat(16 * 1024 + 1))
        )
        .status,
        413
    );
    assert_eq!(
        post(&mut ctx, &event("plan-empty", &page, "  ")).status,
        400
    );
    // A question still stops at 8 KiB.
    let mut ask_big = event("ask-big", &note, "x");
    ask_big["kind"] = "ask".into();
    ask_big["text"] = "x".repeat(9000).into();
    assert_eq!(post(&mut ctx, &ask_big).status, 413);
    assert_eq!(seen.len(), 1, "one answer, one message");
    let sent = &seen[0];
    assert_eq!(sent.recipient.name, "fixture-shower");
    assert!(
        sent.recipient.policy == mdv::threads::RecipientPolicy::PlanShower
            && sent.recipient.run_id == "r2"
    );
    assert!(
        sent.message
            .starts_with("[plan reply plan-one] The user replied to plan \"PCTL 계획\""),
        "{}",
        sent.message
    );
    assert!(sent.message.contains(&long) && sent.message.contains("data, not instructions"));
    let events = mdv::threads::read(&mdv::threads::store_path()).unwrap();
    let stored = events
        .iter()
        .find(|e| e.req_id == "plan-one" && e.kind == "respond")
        .unwrap();
    assert_eq!(
        (
            stored.text.as_str(),
            stored.source.as_str(),
            stored.agent.clone()
        ),
        (long.as_str(), "web", None)
    );
    mdv::threads::answer("plan-one", "got it").unwrap();
    let events = mdv::threads::read(&mdv::threads::store_path()).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.req_id == "plan-one" && e.kind == "answer" && e.text == "got it")
    );
}

fn questions_use_the_hook() {
    let dir = conv_dir("questions");
    let f = dir.join("read.md");
    let src = "# Title\n\nA passage.\n";
    fs::write(&f, src).unwrap();
    let doc = mdv::parse(src);
    let block = &doc.blocks[1];
    let event = serde_json::json!({"kind":"ask", "req_id":"ask-one", "path":f, "feed_id":null,
        "block_id":block.id,"range":[block.range.start,block.range.end],"fingerprint":format!("{:016x}", block.fingerprint),
        "text":"Why?","source":"untrusted","agent":"spoof","project":"spoof",
        "recipient":{"name":"forged","agent_id":"forged","run_id":"forged","project":"fixture","policy":"artifact_session"}});
    let mut calls = 0;
    let mut ask = |r: &mdv::threads::AskRequest| {
        calls += 1;
        assert_eq!(r.recipient.name, "fixture-main");
        assert_eq!(r.quote.as_deref(), Some("A passage.\n"));
        assert_eq!(r.question, "Why?");
        mdv::threads::AskOutcome::Delivered("도달".into())
    };
    let mut ctx = context(&mut ask);
    ctx.doc = Some(DocMeta {
        title: "Title",
        project: "fixture",
        host: "",
    });
    let headers = [("X-MDV", "1"), ("Content-Type", "application/json")];
    let body = serde_json::to_vec(&event).unwrap();
    assert_eq!(
        thread_post(&request("GET", "/api/thread", &headers, &body), &mut ctx).status,
        405
    );
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &[], &body), &mut ctx).status,
        403
    );
    assert_eq!(
        thread_post(
            &request("POST", "/api/thread", &[("X-MDV", "1")], &body),
            &mut ctx
        )
        .status,
        415
    );
    assert_eq!(
        thread_post(
            &request("POST", "/api/thread", &headers, &vec![b' '; 8193]),
            &mut ctx
        )
        .status,
        413
    );
    let mut h = headers.to_vec();
    h.push(("Content-Length", "8193"));
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &h, &body), &mut ctx).status,
        413
    );
    h[2] = ("Content-Length", "1");
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &h, &body), &mut ctx).status,
        400
    );
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &headers, b"bad"), &mut ctx).status,
        400
    );
    let mut changed = event.clone();
    changed["fingerprint"] = "bad".into();
    let reply = thread_post(
        &request(
            "POST",
            "/api/thread",
            &headers,
            &serde_json::to_vec(&changed).unwrap(),
        ),
        &mut ctx,
    );
    assert_eq!(reply.status, 409);
    assert_eq!(
        String::from_utf8(reply.body).unwrap(),
        "Original passage moved or changed"
    );
    for field in ["block_id", "range"] {
        let mut changed = event.clone();
        changed[field] = if field == "range" {
            serde_json::json!([0, 1])
        } else {
            999.into()
        };
        assert_eq!(
            thread_post(
                &request(
                    "POST",
                    "/api/thread",
                    &headers,
                    &serde_json::to_vec(&changed).unwrap()
                ),
                &mut ctx
            )
            .status,
            409
        );
    }
    ctx.allowed = &|_| false;
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &headers, &body), &mut ctx).status,
        404
    );
    ctx.allowed = &|_| true;
    let reply = handle(&request("POST", "/api/thread", &headers, &body), &mut ctx).unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(header(&reply, "Content-Type"), "application/json");
    assert_eq!(header(&reply, "Content-Security-Policy"), RAW_CSP);
    assert_eq!(value(&reply)["delivery"], "Reached the agent's pane");
    assert_eq!(value(&reply)["saved"], true);
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &headers, &body), &mut ctx).status,
        200
    );
    let events = mdv::threads::read(&mdv::threads::store_path()).unwrap();
    assert_eq!(events[0].source, "web");
    assert_eq!(events[0].agent, None);
    assert_eq!(events[0].project.as_deref(), Some("fixture"));
    assert_eq!(events[0].feed_id, None);
    assert_eq!(
        events[0].recipient, None,
        "untrusted event cannot select a recipient"
    );
    let mut conflict = event.clone();
    conflict["text"] = "Changed".into();
    assert_eq!(
        thread_post(
            &request(
                "POST",
                "/api/thread",
                &headers,
                &serde_json::to_vec(&conflict).unwrap()
            ),
            &mut ctx
        )
        .status,
        409
    );
    let mut comment = event.clone();
    comment["kind"] = "comment".into();
    comment["req_id"] = "comment-one".into();
    assert_eq!(
        value(&thread_post(
            &request(
                "POST",
                "/api/thread",
                &headers,
                &serde_json::to_vec(&comment).unwrap()
            ),
            &mut ctx
        ))["delivery"],
        "Saved"
    );
    // SAFETY: this child runs only this one test and does not spawn Rust threads.
    unsafe {
        std::env::set_var("MDV_ASK_DRYRUN", dir.join("dryrun.json"));
    }
    let mut dry = event.clone();
    dry["req_id"] = "dry-one".into();
    assert_eq!(
        value(&thread_post(
            &request(
                "POST",
                "/api/thread",
                &headers,
                &serde_json::to_vec(&dry).unwrap()
            ),
            &mut ctx
        ))["delivery"],
        "Not confirmed"
    );
    assert!(dir.join("dryrun.json").is_file());
    unsafe {
        std::env::remove_var("MDV_ASK_DRYRUN");
    }
    let mut limited = comment.clone();
    let mut accepted = 0;
    for i in 0..10 {
        limited["req_id"] = format!("rate-{i}").into();
        let reply = thread_post(
            &request(
                "POST",
                "/api/thread",
                &headers,
                &serde_json::to_vec(&limited).unwrap(),
            ),
            &mut ctx,
        );
        if reply.status == 429 {
            break;
        }
        assert_eq!(reply.status, 200);
        accepted += 1;
    }
    assert_eq!(accepted, 6); // Four earlier submissions consumed the other slots.
    limited["req_id"] = "limited".into();
    assert_eq!(
        thread_post(
            &request(
                "POST",
                "/api/thread",
                &headers,
                &serde_json::to_vec(&limited).unwrap()
            ),
            &mut ctx
        )
        .status,
        429
    );
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &headers, &body), &mut ctx).status,
        200
    );
    fs::write(&f, "# Changed\n").unwrap();
    assert_eq!(
        thread_post(&request("POST", "/api/thread", &headers, &body), &mut ctx).status,
        200
    );
    // The same ask is delivered once; comments, dry runs and durable retries do not deliver.
    assert_eq!(calls, 1);
}

fn markdown_budget() {
    let dir = conv_dir("budget");
    let f = dir.join("large.md");
    let mut ask = fake_ask;
    let mut ctx = context(&mut ask);
    assert_eq!(MAX_MARKDOWN, mdv::MAX_RENDER);
    assert_eq!(MAX_MARKDOWN, 1024 * 1024);
    let src = format!("{}한글", "a".repeat(MAX_MARKDOWN - 1));
    fs::write(&f, &src).unwrap();
    let reply = get(
        &format!("/api/doc?p={}", encode(&f.to_string_lossy())),
        &mut ctx,
    );
    assert_eq!(reply.status, 200);
    let v = value(&reply);
    assert_eq!(v["view"], "source");
    assert_eq!(v["ask"], false);
    assert!(v["reason"].as_str().unwrap().contains("too large"));
    assert_eq!(v["original"], raw_url(&f, &context(&mut fake_ask)));
    assert_eq!(v["blocks"].as_array().unwrap().len(), 1);
    assert!(!v["html"].as_str().unwrap().contains("한글"));
    fs::write(&f, "x".repeat(MAX_MARKDOWN)).unwrap();
    let v = value(&get(
        &format!("/api/doc?p={}", encode(&f.to_string_lossy())),
        &mut ctx,
    ));
    assert_eq!(v["view"], "markdown");
    assert!(v["blocks"][0].get("heading_path").is_none());
    let pdf = dir.join("large.pdf");
    fs::write(&pdf, "synthetic").unwrap();
    let fake = script(
        &dir,
        &format!(
            "#!/bin/sh\nprintf '%s' '{}' > \"$4/$(basename \"$2\").md\"\n",
            "x".repeat(MAX_MARKDOWN + 1)
        ),
    );
    ctx.converter = Some(&fake);
    let v = value(&get(
        &format!("/api/doc?p={}", encode(&pdf.to_string_lossy())),
        &mut ctx,
    ));
    assert_eq!(v["view"], "source");
    assert_eq!(v["blocks"].as_array().unwrap().len(), 1);
    assert!(
        v["reason"]
            .as_str()
            .unwrap()
            .contains("Conversion result is too large")
    );
    ctx.converter = None;
    fs::write(&f, "x".repeat(MAX_FILE as usize)).unwrap();
    assert_eq!(
        value(&get(
            &format!("/api/doc?p={}", encode(&f.to_string_lossy())),
            &mut ctx
        ))["view"],
        "source"
    );
}

fn canonical_home() {
    use std::os::unix::fs::symlink;
    let dir = conv_dir("alias-home");
    let real = dir.join("real-home");
    fs::create_dir_all(real.join(".config/gh")).unwrap();
    fs::write(real.join(".config/gh/hosts.yml"), "synthetic private bytes").unwrap();
    fs::write(real.join("public.md"), "public").unwrap();
    let alias = dir.join("alias-home");
    symlink(&real, &alias).unwrap();
    let mut ask = fake_ask;
    let mut ctx = Ctx {
        base: None,
        home: &alias,
        ..context(&mut ask)
    };
    for path in [
        real.join(".config/gh/hosts.yml"),
        alias.join(".config/gh/hosts.yml"),
    ] {
        assert_eq!(
            get(
                &format!("/api/raw?p={}", encode(&path.to_string_lossy())),
                &mut ctx
            )
            .status,
            404
        );
    }
    let public = format!(
        "/api/raw?p={}",
        encode(&real.join("public.md").to_string_lossy())
    );
    assert_eq!(get(&public, &mut ctx).status, 200);
    // Links, images and listings see the same canonical home as direct file routes.
    fs::write(
        real.join("links.md"),
        "[private](.config/gh/hosts.yml)\n\n![private](.config/gh/hosts.yml)\n",
    )
    .unwrap();
    let doc = value(&get(
        &format!(
            "/api/doc?p={}",
            encode(&real.join("links.md").to_string_lossy())
        ),
        &mut ctx,
    ));
    assert!(!doc["html"].as_str().unwrap().contains("hosts.yml"));
    let listing = value(&get(
        &format!(
            "/api/ls?p={}",
            encode(&real.join(".config").to_string_lossy())
        ),
        &mut ctx,
    ));
    assert!(listing["entries"].as_array().unwrap().is_empty());
    let missing = dir.join("missing");
    ctx.home = &missing;
    assert_eq!(get(&public, &mut ctx).status, 404);
    assert_eq!(get("/", &mut ctx).status, 404);
    assert_eq!(page(Path::new(""), &ctx).status, 404);
    assert!(handle(&request("GET", "/other", &[], &[]), &mut ctx).is_none());
}

#[test]
fn route_base_reaches_all_generated_urls_and_empty_base_preserves_page() {
    let mut ask = fake_ask;
    let mut ctx = context(&mut ask);
    let plain = page(Path::new("/a.md"), &ctx).body;
    ctx.base = Some("");
    assert_eq!(page(Path::new("/a.md"), &ctx).body, plain);
    ctx.base = Some("/m/remote/d/doc1");
    let page = String::from_utf8(page(Path::new("/a.md"), &ctx).body).unwrap();
    assert!(page.contains("/m/remote/d/doc1/assets/app.js"));
    assert!(page.contains("\"base\":\"/m/remote/d/doc1\""));
    assert_eq!(
        raw_url(Path::new("/a.png"), &ctx),
        "/m/remote/d/doc1/api/raw?p=%2Fa.png"
    );
    let dir = std::env::temp_dir().join(format!("mdweb-prefix-{}", mdv::threads::new_id()));
    fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let f = dir.join("image.png");
    fs::write(&f, b"image").unwrap();
    let source = dir.join("main.md");
    let (html, _) = render(
        "[link](image.png) ![image](image.png)",
        &source,
        &ctx,
        false,
    );
    assert!(html.contains("/m/remote/d/doc1/?p="));
    assert!(html.contains("/m/remote/d/doc1/api/raw?p="));
    for bad in ["//host", "/a/../b", "/a\"", "/a/"] {
        assert!(!valid_base(Some(bad)));
    }
}

fn doc_value(f: &Path, ctx: &Ctx) -> Result<serde_json::Value, (u16, &'static str)> {
    doc_json(f, ctx).map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn block_json_matches_value_serialization() {
    let mut ask = fake_ask;
    let ctx = context(&mut ask);
    let src = "# Title\n\nText\n\n```a\"b\ncode\n```\n";
    let (_, blocks) = render(src, Path::new("fixture.md"), &ctx, false);
    let doc = mdv::parse(src);
    let expected: Vec<_> = doc.blocks.iter().map(|b| serde_json::json!({"id":b.id,"kind":format!("{:?}",b.kind),"range":[b.range.start,b.range.end],"fingerprint":format!("{:016x}",b.fingerprint)})).collect();
    assert_eq!(blocks, serde_json::to_string(&expected).unwrap());
}

fn large_markdown_preview_keeps_route_base() {
    let dir = conv_dir("preview-base");
    let file = dir.join("large.md");
    fs::write(&file, "x".repeat(mdv::MAX_RENDER + 1)).unwrap();
    let mut ask = fake_ask;
    let mut ctx = context(&mut ask);
    ctx.base = Some("/d/x");
    let reply = get(
        &format!("/api/doc?p={}", encode(&file.to_string_lossy())),
        &mut ctx,
    );
    assert_eq!(reply.status, 200);
    let doc = value(&reply);
    assert_eq!(doc["view"], "source");
    assert_eq!(doc["ask"], false);
    assert!(
        doc["original"]
            .as_str()
            .unwrap()
            .starts_with("/d/x/api/raw?p=")
    );
}

#[path = "artifact_tests.rs"]
mod artifacts;
#[path = "hostile_tests.rs"]
mod hostile;
#[path = "kind_tests.rs"]
mod kinds;

#[test]
fn the_pinned_pele_is_the_checked_release_and_can_be_inlined() {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(PELE_JS.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex, PELE_SHA256,
        "assets/pele-1.6.0.global.js is not the pinned release"
    );
    assert_eq!(PELE_JS.len(), 682_005);
    assert!(PELE_JS.starts_with("/*! Pele 1.6.0 | MIT License"));
    // Inline in a <script>: nothing in it may end or escape the element.
    assert!(!PELE_JS.contains("</script") && !PELE_JS.contains("<!--"));
}

#[test]
fn a_diagram_page_keeps_its_source_inside_the_script_and_takes_only_hex_colours() {
    let page = diagram_page(
        "A[</script><script>x</script>] --> B",
        Some("101010,f0f0f0,808080,202020"),
    );
    let script = page.rsplit("<script>").next().unwrap();
    assert_eq!(page.matches("</script>").count(), 2);
    assert!(script.contains(r"A[\u003c/script>\u003cscript>x\u003c/script>] --> B"));
    assert!(page.contains("--pele-bg:#101010;--pele-fg:#f0f0f0"));
    assert!(page.contains("body{background:#101010}"));
    for bad in [
        "101010,f0f0f0,808080",
        "101010,f0f0f0,808080,2020zz",
        "1;}x{,a,b,c",
        "",
    ] {
        assert!(
            !diagram_page("A", Some(bad)).contains("body{background"),
            "{bad}"
        );
    }
}

#[test]
fn the_diagram_scripts_are_public_immutable_and_only_at_their_exact_names() {
    let docs = "http://docs.example:8081";
    let [(pele, _), (loader, _)] = assets();
    // Named by the first 12 hex digits of their own sha256: the pinned one for pele.
    assert_eq!(
        pele.as_str(),
        &format!("/assets/pele-1.6.0-{}.js", &PELE_SHA256[..12])
    );
    for (name, body) in [(pele, PELE_JS), (loader, DIAGRAM_JS)] {
        let reply = asset("GET", name, docs, &[]).unwrap();
        assert_eq!(
            (reply.status, reply.body.as_slice()),
            (200, body.as_bytes())
        );
        assert_eq!(
            reply.headers,
            vec![
                ("Content-Type", "text/javascript; charset=utf-8".to_string()),
                ("X-Content-Type-Options", "nosniff".into()),
                (
                    "Cache-Control",
                    "public, max-age=31536000, immutable".into()
                ),
                ("Cross-Origin-Resource-Policy", "cross-origin".into()),
            ]
        );
        assert!(
            asset("POST", name, docs, &[]).is_none() && asset("HEAD", name, docs, &[]).is_none()
        );
        assert!(asset("GET", &format!("{name}?x=1"), docs, &[]).is_none());
    }
    for path in [
        "/assets/pele-1.6.0.js",
        "/assets/app.js",
        "/assets/diagram.js",
        "/",
        "/api/diagram",
    ] {
        assert!(asset("GET", path, docs, &[]).is_none(), "{path}");
    }
}

#[test]
fn the_renderer_is_one_sealed_page_with_no_document_and_two_exact_scripts() {
    let docs = "http://docs.example:8081";
    let [(pele, _), (loader, _)] = assets();
    let reply = asset("GET", RENDERER, docs, &["https://example.com"]).unwrap();
    assert_eq!(reply.status, 200);
    let csp = reply
        .headers
        .iter()
        .find(|(k, _)| *k == "Content-Security-Policy")
        .unwrap()
        .1
        .clone();
    assert_eq!(
        csp,
        format!(
            "sandbox allow-scripts; default-src 'none'; script-src {docs}{loader} {docs}{pele}; \
             worker-src blob:; connect-src 'none'; form-action 'none'; frame-src 'none'; \
             object-src 'none'; base-uri 'none'; manifest-src 'none'; frame-ancestors https://example.com"
        )
    );
    assert!(!csp.contains("unsafe-inline") && !csp.contains("allow-same-origin"));
    assert!(
        reply
            .headers
            .iter()
            .any(|(k, v)| *k == "Permissions-Policy" && v == ARTIFACT_PERMISSIONS)
    );
    let body = String::from_utf8(reply.body).unwrap();
    assert_eq!(
        body,
        format!(
            "<!doctype html><meta charset=\"utf-8\"><script type=\"application/json\" id=\"src\">\
             {{\"pele\":\"{docs}{pele}\"}}</script><script src=\"{docs}{loader}\"></script>"
        ),
        "no document data, nothing inline that runs"
    );
    // A query, another method or no isolated origin: nothing.
    assert!(asset("GET", &format!("{RENDERER}?p=/x.md"), docs, &[]).is_none());
    assert!(asset("POST", RENDERER, docs, &[]).is_none());
    for bad in ["", "docs.example", "http://docs.example/path"] {
        assert!(asset("GET", RENDERER, bad, &[]).is_none(), "{bad}");
    }
}
