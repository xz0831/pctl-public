//! Document routes for an authenticated host, with no listener or authentication.
//! The host supplies file ownership, document metadata, converter and question delivery.
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

mod inline;
mod kind;
pub use kind::{Kind, is_fragment, kind_from, kind_of, wrap_fragment};

const INDEX: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const PURIFY_JS: &str = include_str!("../assets/purify.min.js");
/// pele 1.6.0 (MIT), the npm release's `dist/pele.global.js`: Mermaid
/// text to SVG. It runs only inside a sealed diagram page; its notice is in THIRD_PARTY_NOTICES.txt.
const PELE_JS: &str = include_str!("../assets/pele-1.6.0.global.js");
/// What the web's sealed diagram page runs: pele in a Worker, the picture as an image.
const DIAGRAM_JS: &str = include_str!("../assets/diagram.js");
#[cfg(test)]
const PELE_SHA256: &str = "b82d1bcd435302779a945e1e0f4a54ea56fb26e010ce3f2122f4216fcfc095d7";
const MAX_FILE: u64 = 20 * 1024 * 1024;
// Bound parser/renderer work separately from file and response sizes.
const MAX_MARKDOWN: usize = mdv::MAX_RENDER;
const MAX_ENTRIES: usize = 1000;

/// A fully decoded request body; the host rejects invalid HTTP framing before calling.
pub struct Req<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
}
/// Bounded response data, including security headers on errors.
/// `/api/raw` and `/api/page`: 20 MiB; `/api/doc`: 20 MiB including rendered HTML and block JSON;
/// Markdown documents above `mdv::MAX_RENDER` use a bounded source preview.
/// `/api/threads` and `/api/thread`: 20 MiB including serialized events.
/// `/api/ls`: at most 1,000 entries, with `truncated` and `limit`, and 20 MiB JSON.
/// `/` and `page`: 20 MiB including configuration; assets are fixed embedded bytes
/// (each below 64 KiB). Any oversized dynamic response becomes a small 413 reply.
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}
pub struct DocMeta<'a> {
    pub title: &'a str,
    pub project: &'a str,
    pub host: &'a str,
}
/// `allowed` receives canonical paths. The crate's deny list is applied on top.
/// Home aliases are canonicalized once per entry point; unavailable homes are refused.
/// As with the reader, the host sets PCTL_BIN to its own executable for recipient
/// lookup; `ask` delivers only after mdv validates that recipient and run.
/// Served trees are written only by the same user; local writers racing symlinks or making hard links are out of scope.
pub struct Ctx<'a> {
    pub home: &'a Path,
    /// Host-owned URL prefix (no trailing slash); the host strips it before `handle`.
    pub base: Option<&'a str>,
    /// Main-page origins allowed to frame raw content; empty denies all framing.
    pub frame_ancestors: &'a [&'a str],
    pub allowed: &'a dyn Fn(&Path) -> bool,
    pub doc: Option<DocMeta<'a>>,
    pub converter: Option<&'a Path>,
    /// Host-derived artifact target; incoming event JSON never selects this authority.
    pub recipient: Option<&'a mdv::threads::Recipient>,
    pub ask: &'a mut dyn FnMut(&mdv::threads::AskRequest) -> mdv::threads::AskOutcome,
}
const HOME_DOT_ALLOW: &[&str] = &[".config", ".local"];
const DENY_UNDER_HOME: &[&str] = &[
    ".config/secrets",
    ".config/gh",
    ".config/op",
    ".config/gcloud",
    ".config/github-copilot",
    "Library",
];
const DENY_ABS: &[&str] = &[
    "/Library/Keychains",
    "/private/var/db",
    "/private/etc/master.passwd",
    "/private/var/root",
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/root",
    "/proc",
    "/sys",
];

fn deny_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == ".env"
        || n.starts_with(".env.")
        || n.ends_with(".env")
        || n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || n.starts_with("id_ecdsa")
        || n.starts_with("id_dsa")
        || [
            ".pem",
            ".crt",
            ".cer",
            ".der",
            ".key",
            ".p12",
            ".pfx",
            ".keychain",
            ".keychain-db",
            ".kdbx",
        ]
        .iter()
        .any(|s| n.ends_with(s))
        || n.contains("credential")
        || n.contains("secret")
        || n == "auth.json"
        || (n.contains("token") && !n.starts_with("tokenizer"))
        || n.ends_with("_history")
        || n.ends_with(".history")
}

/// 실제 경로(canonicalize 뒤)를 받는다. macOS 디스크는 대소문자를 가리지 않으니 소문자로 비교한다.
fn denied(p: &Path, home: &Path) -> bool {
    let low = |x: &Path| PathBuf::from(x.to_string_lossy().to_lowercase());
    let (p, home) = (low(p), low(home));
    if DENY_ABS.iter().any(|d| p.starts_with(d.to_lowercase())) {
        return true;
    }
    if let Ok(rel) = p.strip_prefix(&home) {
        if let Some(first) = rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            && first.starts_with('.')
            && !HOME_DOT_ALLOW.contains(&first.as_str())
        {
            return true;
        }
        if DENY_UNDER_HOME
            .iter()
            .any(|d| rel.starts_with(d.to_lowercase()))
        {
            return true;
        }
    }
    p.components()
        .any(|c| deny_name(&c.as_os_str().to_string_lossy()))
}

/// 요청의 p를 실제 경로로 푼다. 없거나 비밀 위치면 None.
fn resolve(raw: &str, ctx: &Ctx) -> Option<PathBuf> {
    if !raw.starts_with('/') {
        return None;
    }
    let p = fs::canonicalize(raw).ok()?;
    ((ctx.allowed)(&p) && !denied(&p, ctx.home)).then_some(p)
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
                {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == key).then(|| pct_decode(v))
    })
}

fn common(status: u16, body: Vec<u8>, ctype: &str, csp: &str) -> Reply {
    if body.len() as u64 > MAX_FILE {
        return text(413, "response too large");
    }
    Reply {
        status,
        body,
        headers: vec![
            ("Content-Type", ctype.into()),
            ("Content-Security-Policy", csp.into()),
            ("X-Content-Type-Options", "nosniff".into()),
            ("Referrer-Policy", "no-referrer".into()),
            ("Cache-Control", "no-store".into()),
        ],
    }
}
const PAGE_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const RAW_CSP: &str = "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; sandbox";
/// Chrome·Safari는 CSP에 sandbox가 있으면 문서 안에서 PDF를 그리지 않는다. PDF만 sandbox를 뺀다.
const PDF_CSP: &str = "default-src 'none'; frame-ancestors 'none'";
const ARTIFACT_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; \
    style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; \
    connect-src 'none'; form-action 'none'; frame-src 'none'; worker-src 'none'; \
    manifest-src 'none'; object-src 'none'; base-uri 'none'";
const ARTIFACT_PERMISSIONS: &str = "camera=(), microphone=(), geolocation=(), clipboard-read=(), \
    clipboard-write=(), usb=(), serial=(), hid=(), bluetooth=(), payment=(), display-capture=()";

fn frame_origin(origin: &str) -> bool {
    if origin.len() > 255 {
        return false;
    }
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
        let Some((ip, suffix)) = ipv6.split_once(']') else {
            return false;
        };
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        ("ipv6", suffix)
    } else {
        let end = authority.find(':').unwrap_or(authority.len());
        (&authority[..end], &authority[end..])
    };
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && (port.is_empty()
            || port.strip_prefix(':').is_some_and(|p| {
                !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
            }))
}
fn frame_ancestors(origins: &[&str]) -> String {
    let origins: Vec<_> = origins
        .iter()
        .copied()
        .filter(|o| frame_origin(o))
        .collect();
    if origins.is_empty() {
        "'none'".into()
    } else {
        origins.join(" ")
    }
}
fn framed_csp(pdf: bool, origins: &[&str]) -> String {
    let ancestors = frame_ancestors(origins);
    if pdf {
        format!(
            "{}; frame-ancestors {ancestors}",
            PDF_CSP.trim_end_matches("; frame-ancestors 'none'")
        )
    } else {
        format!("frame-ancestors {ancestors}; {RAW_CSP}")
    }
}

fn text(status: u16, body: &str) -> Reply {
    common(
        status,
        body.as_bytes().to_vec(),
        "text/plain; charset=utf-8",
        RAW_CSP,
    )
}
fn json(v: serde_json::Value) -> Reply {
    common(200, v.to_string().into_bytes(), "application/json", RAW_CSP)
}
fn ctype_for(p: &Path) -> &'static str {
    match p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        _ => "text/plain; charset=utf-8",
    }
}

fn list(dir: &Path, ctx: &Ctx) -> serde_json::Value {
    let mut out = vec![];
    let mut truncated = false;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let path = e.path();
            let Ok(real) = fs::canonicalize(&path) else {
                continue;
            };
            if !(ctx.allowed)(&real) || denied(&real, ctx.home) || denied(&path, ctx.home) {
                continue;
            }
            if out.len() == MAX_ENTRIES {
                truncated = true;
                break;
            }
            let Ok(m) = fs::metadata(&real) else { continue };
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push(serde_json::json!({
                "name": e.file_name().to_string_lossy(), "dir": m.is_dir(), "size": m.len(), "mtime": mtime,
            }));
        }
    }
    serde_json::json!({ "path": dir.to_string_lossy(), "entries": out, "truncated": truncated, "limit": MAX_ENTRIES })
}

fn valid_base(base: Option<&str>) -> bool {
    base.is_none_or(|base| {
        base.is_empty()
            || (base.starts_with('/')
                && !base.ends_with('/')
                && base.split('/').skip(1).all(|part| {
                    !part.is_empty()
                        && !matches!(part, "." | "..")
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                }))
    })
}

/// The page opened at `start`, for the host's own document-id route.
pub fn page(start: &Path, ctx: &Ctx) -> Reply {
    if !valid_base(ctx.base) {
        return text(400, "invalid route base");
    }
    let Ok(home) = ctx.home.canonicalize() else {
        return text(404, "unavailable home");
    };
    page_at_home(start, &home, ctx.base)
}

fn page_at_home(start: &Path, home: &Path, base: Option<&str>) -> Reply {
    let mut cfg =
        serde_json::json!({"home": home.to_string_lossy(), "start": start.to_string_lossy()});
    if let Some(base) = base.filter(|b| !b.is_empty()) {
        cfg["base"] = base.into();
    }
    let cfg = cfg.to_string().replace('<', "\\u003c");
    common(
        200,
        INDEX
            .replace("__MDWEB_CFG__", &cfg)
            .replace(
                r#"src="/assets/"#,
                &format!(r#"src="{}/assets/"#, base.unwrap_or("")),
            )
            .into_bytes(),
        "text/html; charset=utf-8",
        PAGE_CSP,
    )
}
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn attachment(path: &Path) -> String {
    let name: String = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\"' | '\\' | '/' | '\''))
        .collect();
    let name = if name.is_empty() { "download" } else { &name };
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii() { c } else { '_' })
        .collect();
    format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        encode(name)
    )
}

/// 확장자마다 사용할 렌더링 모드.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Markdown,
    Source,
    Image,
    Converted,
    Unsupported,
}

impl View {
    fn name(self) -> &'static str {
        match self {
            View::Markdown => "markdown",
            View::Source => "source",
            View::Image => "image",
            View::Converted => "converted",
            View::Unsupported => "unsupported",
        }
    }
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn view_for(ext: &str) -> View {
    match ext {
        "md" | "markdown" => View::Markdown,
        "txt" | "log" | "html" | "htm" | "svg" | "csv" | "json" | "yaml" | "yml" | "toml"
        | "tsv" | "xml" | "rs" | "py" | "js" | "ts" | "sh" | "css" => View::Source,
        "png" | "jpg" | "jpeg" | "gif" | "webp" => View::Image,
        "pdf" | "docx" | "xlsx" | "pptx" | "potx" => View::Converted,
        _ => View::Unsupported,
    }
}

fn office(ext: &str) -> bool {
    matches!(ext, "docx" | "xlsx" | "pptx" | "potx")
}

fn raw_url(f: &Path, ctx: &Ctx) -> String {
    format!(
        "{}/api/raw?p={}",
        ctx.base.unwrap_or(""),
        encode(&f.to_string_lossy())
    )
}

fn meta(f: &Path, ctx: &Ctx) -> serde_json::Value {
    let name = f.file_name().unwrap_or_default().to_string_lossy();
    serde_json::json!({
        "title": ctx.doc.as_ref().map_or(name.as_ref(), |d| d.title),
        "project": ctx.doc.as_ref().map_or("", |d| d.project),
        "host": ctx.doc.as_ref().map_or("", |d| d.host),
    })
}
/// Markdown을 단말과 같은 경로로 HTML까지 그린다. `drop_images`면 그림 자리는 alt 글자만 남는다.
fn render(src: &str, f: &Path, ctx: &Ctx, drop_images: bool) -> (String, String) {
    let doc = mdv::parse(src);
    let rewrite = |s: &str, image: bool| {
        let (p, fragment) = s.split_once('#').unwrap_or((s, ""));
        let p = pct_decode(p.split('?').next().unwrap_or(p));
        let joined = f.parent().unwrap_or(Path::new("/")).join(p);
        match resolve(&joined.to_string_lossy(), ctx) {
            Some(p) => format!(
                "{}{}{}{}",
                ctx.base.unwrap_or(""),
                if image { "/api/raw?p=" } else { "/?p=" },
                encode(&p.to_string_lossy()),
                if fragment.is_empty() {
                    String::new()
                } else {
                    format!("#{}", encode(fragment))
                }
            ),
            None => "denied:".into(),
        }
    };
    let links = |s: &str| rewrite(s, false);
    let images = |s: &str| {
        if drop_images
            || s.starts_with('#')
            || s.starts_with("//")
            || s.chars().any(char::is_control)
            || s.trim() != s
            || s.contains('\\')
            || s.find(':')
                .is_some_and(|c| c < s.find(['/', '?', '#']).unwrap_or(s.len()))
        {
            return mdv::ImageDest::Text;
        }
        let (path, _) = s.split_once('#').unwrap_or((s, ""));
        let path = pct_decode(path.split('?').next().unwrap_or(path));
        let joined = f.parent().unwrap_or(Path::new("/")).join(path);
        let Some(path) = resolve(&joined.to_string_lossy(), ctx) else {
            return mdv::ImageDest::Text;
        };
        if !path.is_file() {
            return mdv::ImageDest::Text;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(view_for(&ext), View::Image) {
            mdv::ImageDest::Img(rewrite(s, true))
        } else {
            mdv::ImageDest::Link(rewrite(s, false))
        }
    };
    let html = mdv::to_html_with_image_policy(
        &doc,
        src,
        &mdv::LinkMap {
            rewrite: &links,
            ..mdv::LinkMap::default()
        },
        &images,
    );
    // Serialize each block immediately instead of retaining a JSON tree per block.
    let mut blocks = String::from("[");
    for b in &doc.blocks {
        if b.id != 0 {
            blocks.push(',');
        }
        write!(
            blocks,
            "{{\"fingerprint\":\"{:016x}\",\"id\":{},\"kind\":{},\"range\":[{},{}]}}",
            b.fingerprint,
            b.id,
            serde_json::to_string(&format!("{:?}", b.kind)).unwrap(),
            b.range.start,
            b.range.end,
        )
        .unwrap();
    }
    blocks.push(']');
    (html, blocks)
}

/// 원문을 코드 울타리 하나에 넣는다. 울타리는 본문에서 가장 긴 backtick 줄보다 길어서 일찍 닫히지 않는다.
fn truncate_preview(src: &mut String) {
    let mut end = MAX_MARKDOWN;
    while !src.is_char_boundary(end) {
        end -= 1;
    }
    src.truncate(end);
}

fn fenced(text: &str) -> String {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{text}\n{fence}\n")
}

/// 변환 실패의 뜻. Busy는 HTTP 503, Failed는 JSON의 unsupported 사유가 된다.
#[derive(Debug, PartialEq, Eq)]
enum ConvError {
    Busy,
    Failed(&'static str),
}

const CONVERT_TIMEOUT: Duration = Duration::from_secs(30);
const CONVERT_SLOTS: usize = 2;
static RUNNING: Mutex<usize> = Mutex::new(0);

/// 동시 변환은 2개까지. 자리가 없으면 None.
fn conv_slot() -> Option<ConvSlot> {
    let mut running = RUNNING.lock().unwrap();
    (*running < CONVERT_SLOTS).then(|| {
        *running += 1;
        ConvSlot
    })
}

/// 자리를 반납한다 (일찍 돌아가도, panic에도 풀린다).
struct ConvSlot;

impl Drop for ConvSlot {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap() -= 1;
    }
}

fn temp_folder() -> std::io::Result<PathBuf> {
    let mut b = [0u8; 12];
    getrandom::fill(&mut b).expect("random");
    let name = b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let dir = std::env::temp_dir().join(format!("mdweb-conv-{name}"));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

/// 비공개 임시 폴더(0700) 하나에서 변환하고 Markdown만 읽은 뒤 폴더째 지운다.
fn convert(f: &Path, program: &Path) -> Result<String, ConvError> {
    let Ok(folder) = temp_folder() else {
        return Err(ConvError::Failed(
            "Could not create a temporary folder for conversion",
        ));
    };
    let out =
        run_converter(program, f, &folder, CONVERT_TIMEOUT).and_then(|()| read_output(f, &folder));
    let _ = fs::remove_dir_all(&folder);
    out
}

/// docconv는 `<이름>.<확장자>.md`로 쓴다(단말과 같다).
/// 변환 결과도 원문과 같은 MAX_FILE까지만 읽는다(압축 입력이 제한을 우회해 큰 응답·메모리를 만들지 못하게).
fn read_output(f: &Path, folder: &Path) -> Result<String, ConvError> {
    let name = f.file_name().unwrap_or_default().to_string_lossy();
    let mut file = fs::File::open(folder.join(format!("{name}.md")))
        .map_err(|_| ConvError::Failed("Could not read the conversion result"))?;
    let mut buf = Vec::new();
    (&mut file)
        .take(MAX_FILE + 1)
        .read_to_end(&mut buf)
        .map_err(|_| ConvError::Failed("Could not read the conversion result"))?;
    if buf.len() as u64 > MAX_FILE {
        return Err(ConvError::Failed("Conversion result is too large"));
    }
    String::from_utf8(buf).map_err(|_| ConvError::Failed("Could not read the conversion result"))
}

/// 셸을 거치지 않고 docconv를 돌린다. 제한 시간을 넘기면 자식을 죽이고 사유를 돌려준다.
fn run_converter(
    program: &Path,
    f: &Path,
    folder: &Path,
    limit: Duration,
) -> Result<(), ConvError> {
    let _slot = conv_slot().ok_or(ConvError::Busy)?;
    let mut child = mdv::process::command(program)
        .arg("convert")
        .arg(f)
        .arg("-o")
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ConvError::Failed("Could not find docconv"))?;
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ConvError::Failed("Conversion timed out"));
            }
            Err(_) => return Err(ConvError::Failed("Conversion failed")),
        }
    };
    if status.success() {
        Ok(())
    } else {
        Err(ConvError::Failed("docconv could not convert the file"))
    }
}

fn read_bytes(f: &Path) -> Result<Vec<u8>, (u16, &'static str)> {
    let mut bytes = Vec::new();
    fs::File::open(f)
        .and_then(|file| file.take(MAX_FILE + 1).read_to_end(&mut bytes))
        .map_err(|_| (403, "Cannot read file"))?;
    if bytes.len() as u64 > MAX_FILE {
        return Err((413, "document too large"));
    }
    Ok(bytes)
}
fn read_text(f: &Path) -> Result<String, (u16, &'static str)> {
    String::from_utf8(read_bytes(f)?).map_err(|_| (403, "Cannot read file"))
}
/// `/api/doc`의 본문. 그릴 수 있는 것만 그리고, 나머지는 왜 못 여는지 말한다.
fn doc_json(f: &Path, ctx: &Ctx) -> Result<Vec<u8>, (u16, &'static str)> {
    let mut block_json = String::new();
    let ext = ext_of(f);
    let mut view = view_for(&ext);
    let mut v = meta(f, ctx);
    v["view"] = view.name().into();
    // 물음·수정은 원문 자리(byte range)가 필요한데 변환본·원문보기에는 그 자리가 없다.
    v["ask"] = (view == View::Markdown).into();
    match view {
        View::Markdown | View::Source => {
            let mut src = read_text(f)?;
            if view == View::Markdown && src.len() > MAX_MARKDOWN {
                view = View::Source;
                v["view"] = view.name().into();
                v["ask"] = false.into();
                v["reason"] = "File is too large to render as Markdown. Showing the beginning; the full original is available.".into();
                v["original"] = raw_url(f, ctx).into();
                truncate_preview(&mut src);
            }
            let src = if view == View::Source {
                fenced(&src)
            } else {
                src
            };
            let (html, blocks) = render(&src, f, ctx, false);
            v["html"] = html.into();
            v["blocks"] = serde_json::Value::Null;
            block_json = blocks;
        }
        View::Image => v["original"] = raw_url(f, ctx).into(),
        View::Converted => {
            match ctx.converter.map_or(
                Err(ConvError::Failed(
                    "No converter is available for this format",
                )),
                |program| convert(f, program),
            ) {
                // shortcut: converted images are dropped, serve _assets when docconv output is cached
                Ok(md) => {
                    let preview;
                    let text = if md.len() > MAX_MARKDOWN {
                        let mut src = md;
                        truncate_preview(&mut src);
                        preview = fenced(&src);
                        v["view"] = View::Source.name().into();
                        v["reason"] = "Conversion result is too large to render as Markdown. Showing the beginning of the original.".into();
                        &preview
                    } else {
                        &md
                    };
                    let (html, blocks) = render(text, f, ctx, true);
                    v["html"] = html.into();
                    v["blocks"] = serde_json::Value::Null;
                    block_json = blocks;
                    if office(&ext) {
                        v["original"] = serde_json::Value::Null;
                        v["original_note"] =
                            "Open the file in its original application to see its original layout"
                                .into();
                    } else {
                        v["original"] = raw_url(f, ctx).into();
                    }
                }
                Err(ConvError::Busy) => return Err((503, "Try again shortly")),
                Err(ConvError::Failed(reason)) => {
                    v["view"] = View::Unsupported.name().into();
                    v["reason"] = reason.into();
                }
            }
        }
        View::Unsupported => v["reason"] = "This format cannot be opened yet".into(),
    }
    let mut out = Vec::new();
    out.push(b'{');
    for (i, (key, value)) in v.as_object().unwrap().iter().enumerate() {
        if i != 0 {
            out.push(b',');
        }
        serde_json::to_writer(&mut out, key).unwrap();
        out.push(b':');
        if key == "blocks" {
            out.extend_from_slice(block_json.as_bytes());
        } else {
            serde_json::to_writer(&mut out, value).unwrap();
        }
        if out.len() as u64 > MAX_FILE {
            return Err((413, "response too large"));
        }
    }
    out.push(b'}');
    Ok(out)
}

/// The path of the web reader's diagram renderer (`renderer`), on the isolated listener.
pub const RENDERER: &str = "/diagram-renderer";
/// The renderer's scripts, by exact path: named by their content.
fn assets() -> &'static [(String, &'static str); 2] {
    static NAMES: OnceLock<[(String, &'static str); 2]> = OnceLock::new();
    NAMES.get_or_init(|| {
        use sha2::{Digest, Sha256};
        let name = |prefix: &str, body: &str| {
            let sha: String = Sha256::digest(body.as_bytes())[..6]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("/assets/{prefix}-{sha}.js")
        };
        [
            (name("pele-1.6.0", PELE_JS), PELE_JS),
            (name("diagram", DIAGRAM_JS), DIAGRAM_JS),
        ]
    })
}
/// The web reader's diagram renderer and its two scripts, for a GET of their exact paths (no
/// query). Public and cookie-free: they hold no document (the reader posts each diagram's text),
/// and a sealed frame has no origin to send credentials from. The host calls it before
/// authentication; `origin` is its own isolated origin and `frame_ancestors` the reader's.
pub fn asset(method: &str, path: &str, origin: &str, frame_ancestors: &[&str]) -> Option<Reply> {
    if method != "GET" {
        return None;
    }
    if path == RENDERER {
        return frame_origin(origin).then(|| renderer(origin, frame_ancestors));
    }
    let (_, body) = assets().iter().find(|(name, _)| name == path)?;
    Some(Reply {
        status: 200,
        body: body.as_bytes().to_vec(),
        headers: vec![
            ("Content-Type", "text/javascript; charset=utf-8".into()),
            ("X-Content-Type-Options", "nosniff".into()),
            (
                "Cache-Control",
                "public, max-age=31536000, immutable".into(),
            ),
            ("Cross-Origin-Resource-Policy", "cross-origin".into()),
        ],
    })
}
/// One sealed page per reader: scripts only from the two exact asset URLs and a blob Worker; no
/// network, no same-origin, no inline script.
fn renderer(origin: &str, frame_ancestors: &[&str]) -> Reply {
    let [(pele, _), (loader, _)] = assets();
    let data = serde_json::json!({"pele": format!("{origin}{pele}")}).to_string();
    let page = format!(
        "<!doctype html><meta charset=\"utf-8\"><script type=\"application/json\" id=\"src\">\
         {data}</script><script src=\"{origin}{loader}\"></script>"
    );
    let csp = format!(
        "sandbox allow-scripts; default-src 'none'; script-src {origin}{loader} {origin}{pele}; \
         worker-src blob:; connect-src 'none'; form-action 'none'; frame-src 'none'; \
         object-src 'none'; base-uri 'none'; manifest-src 'none'; frame-ancestors {}",
        self::frame_ancestors(frame_ancestors)
    );
    let mut reply = common(200, page.into_bytes(), "text/html; charset=utf-8", &csp);
    reply
        .headers
        .push(("Permissions-Policy", ARTIFACT_PERMISSIONS.into()));
    reply
}

/// `bg,fg,line,surface` as six hex digits each (the reader's colours, or the cell's); anything
/// else is none.
fn theme(colors: Option<&str>) -> Option<Vec<&str>> {
    let hex = |c: &&str| c.len() == 6 && c.bytes().all(|b| b.is_ascii_hexdigit());
    colors
        .map(|c| c.split(',').collect::<Vec<_>>())
        .filter(|c| c.len() == 4 && c.iter().all(hex))
}
fn vars(c: &[&str]) -> String {
    format!(
        "--pele-bg:#{0};--pele-fg:#{1};--pele-line:#{1};--pele-muted:#{2};\
         --pele-border:#{2};--pele-surface:#{3};--pele-surface-alt:#{3}",
        c[0], c[1], c[2], c[3]
    )
}

/// A page that draws one diagram and nothing else, with pele and the source inline, for the
/// app's headless render and the file Enter opens (no listener there, and the render limit
/// bounds the time): it reaches nothing (its own policy says so too), and tells its parent its
/// height (`{pele: px}`) and the body its state (`data-state` `drawn` or `failed`). `colors` as
/// `theme` takes them.
pub fn diagram_page(source: &str, colors: Option<&str>) -> String {
    let theme = theme(colors).map_or_else(String::new, |c| {
        format!(":root{{{}}}body{{background:#{}}}", vars(&c), c[0])
    });
    // `<` never reaches the script as itself, so the source cannot close it.
    let source = serde_json::to_string(source)
        .unwrap_or_default()
        .replace('<', "\\u003c");
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'none'; \
         form-action 'none'; base-uri 'none'\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <style>:root{{color-scheme:light dark;--pele-font:system-ui,sans-serif}}\
         @media(prefers-color-scheme:dark){{:root{{--pele-bg:#1e1e1e;--pele-fg:#e6e6e6;\
         --pele-line:#e6e6e6;--pele-muted:#a0a0a0;--pele-border:#555;--pele-surface:#2a2a2a;\
         --pele-surface-alt:#333}}}}\
         body{{margin:0;padding:8px;font:14px system-ui,sans-serif}}\
         #d svg{{display:block;max-width:100%;height:auto;margin:0 auto}}\
         .failed{{white-space:pre-wrap;font:13px ui-monospace,monospace}}{theme}</style></head>\
         <body><div id=\"d\"></div><script>{PELE_JS}</script><script>(()=>{{\
         const d=document.getElementById('d');let state='drawn';\
         try{{d.innerHTML=pele.render({source},{{links:false,images:false}}).svg;}}\
         catch(e){{state='failed';d.className='failed';\
         d.textContent='The diagram could not be drawn: '+((e&&e.message)||e);}}\
         document.body.dataset.state=state;\
         const tell=()=>parent.postMessage({{pele:Math.ceil(document.body.getBoundingClientRect().height)}},'*');\
         tell();addEventListener('resize',tell);}})();</script></body></html>"
    )
}

static POSTS: OnceLock<Mutex<Vec<Instant>>> = OnceLock::new();
/// A test starts a case with an empty window.
#[cfg(test)]
fn forget_posts() {
    POSTS
        .get_or_init(|| Mutex::new(vec![]))
        .lock()
        .unwrap()
        .clear();
}
fn post_slot() -> bool {
    let mut posts = POSTS.get_or_init(|| Mutex::new(vec![])).lock().unwrap();
    posts.retain(|t| t.elapsed() < Duration::from_secs(60));
    if posts.len() >= 10 {
        return false;
    }
    posts.push(Instant::now());
    true
}
const RESPOND_BODY: usize = 40 * 1024;
fn is_respond(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|v| v["kind"] == "respond")
}
/// A plan page's answer: stored and sent to the session that showed the page. There is no passage
/// to match or quote, so nothing is read of the page beyond its kind.
fn respond_post(mut event: mdv::threads::Event, path: &Path, ctx: &mut Ctx) -> Reply {
    let bytes = match read_bytes(path) {
        Ok(bytes) => bytes,
        Err((code, reason)) => return text(code, reason),
    };
    if kind_from(path, &bytes) != Kind::Page {
        return text(400, "an answer belongs to a plan page");
    }
    if let Err(error) = mdv::threads::clean_respond(&event.text) {
        return text(if error.contains("long") { 413 } else { 400 }, &error);
    }
    (event.block_id, event.range, event.fingerprint) = (0, [0, 0], String::new());
    event.path = path.to_string_lossy().into_owned();
    if !post_slot() {
        return text(429, "rate limited");
    }
    let binary = match std::env::current_exe() {
        Ok(binary) => binary,
        Err(_) => return text(500, "answer command unavailable"),
    };
    match mdv::threads::submit_with_hook(event, &binary, ctx.ask) {
        Ok(state) => json(serde_json::json!({"saved": true, "delivery": state})),
        Err(error) if error == "request id conflict" => text(409, &error),
        Err(error) => text(400, &error),
    }
}
fn thread_post(req: &Req, ctx: &mut Ctx) -> Reply {
    if req.method != "POST" {
        return text(405, "POST required");
    }
    if !req
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("X-MDV") && *v == "1")
    {
        return text(403, "X-MDV required");
    }
    if !req.headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("Content-Type") && v.split(';').next() == Some("application/json")
    }) {
        return text(415, "JSON required");
    }
    // A plan's answer may carry 16 KiB of text; every other kind stays at 8 KiB.
    let limit = if req.body.len() > 8192 && is_respond(req.body) {
        RESPOND_BODY
    } else {
        8192
    };
    if req.body.len() > limit {
        return text(413, "body too large");
    }
    for (key, value) in req.headers {
        if key.eq_ignore_ascii_case("Content-Length") {
            let Ok(length) = value.parse::<usize>() else {
                return text(400, "invalid body length");
            };
            if length > limit {
                return text(413, "body too large");
            }
            if length != req.body.len() {
                return text(400, "incomplete body");
            }
        }
    }
    let mut event: mdv::threads::Event = match serde_json::from_slice(req.body) {
        Ok(event) => event,
        Err(_) => return text(400, "invalid event"),
    };
    event.source = "web".into();
    event.agent = None;
    event.recipient = ctx.recipient.cloned();
    event.feed_id = None;
    event.project = ctx.doc.as_ref().map(|d| d.project.to_string());
    // Resolve durable retries before consulting the current passage or rate window.
    match mdv::threads::read(&mdv::threads::store_path()) {
        Ok(events) => {
            if let Some(old) = events.iter().find(|old| {
                old.req_id == event.req_id
                    && ["ask", "comment", "respond"].contains(&old.kind.as_str())
            }) {
                let same_path =
                    resolve(&event.path, ctx).is_some_and(|p| p.to_string_lossy() == old.path);
                if !same_path
                    || old.kind != event.kind
                    || old.block_id != event.block_id
                    || old.range != event.range
                    || old.fingerprint != event.fingerprint
                    || old.text
                        != if event.kind == "respond" {
                            mdv::threads::clean_respond(&event.text)
                        } else {
                            mdv::threads::clean(&event.text)
                        }
                        .unwrap_or_default()
                    || old.selected != event.selected.as_deref().map(mdv::threads::excerpt)
                    || old.source != event.source
                    || old.project != event.project
                    || old.recipient != event.recipient
                {
                    return text(409, "request id conflict");
                }
                let _ = post_slot();
                let delivery = events
                    .iter()
                    .rev()
                    .find(|e| e.req_id == event.req_id && e.kind == "delivery")
                    .map_or("Saved", |e| mdv::threads::state(&e.text));
                return json(serde_json::json!({"saved": true, "delivery": delivery}));
            }
        }
        Err(_) => return text(500, "thread store unavailable"),
    }
    let Some(path) = resolve(&event.path, ctx).filter(|p| p.is_file()) else {
        return text(404, "unavailable document");
    };
    if event.kind == "respond" {
        return respond_post(event, &path, ctx);
    }
    let src = match read_text(&path) {
        Ok(src) => src,
        Err((code, reason)) => return text(code, reason),
    };
    let doc = mdv::parse(&src);
    if !doc.blocks.iter().any(|b| {
        b.id == event.block_id
            && [b.range.start, b.range.end] == event.range
            && format!("{:016x}", b.fingerprint) == event.fingerprint
    }) {
        return text(409, "Original passage moved or changed");
    }
    event.path = path.to_string_lossy().into_owned();
    if let Err(error) = mdv::threads::capture(&mut event, &src, &doc) {
        return text(400, &error);
    }
    if !post_slot() {
        return text(429, "rate limited");
    }
    let binary = match std::env::current_exe() {
        Ok(binary) => binary,
        Err(_) => return text(500, "answer command unavailable"),
    };
    match mdv::threads::submit_with_hook(event, &binary, ctx.ask) {
        Ok(state) => json(serde_json::json!({"saved": true, "delivery": state})),
        Err(error) if error == "request id conflict" => text(409, &error),
        Err(error) => text(400, &error),
    }
}

/// None means this is not a document route; the host answers it itself.
pub fn handle(req: &Req, ctx: &mut Ctx) -> Option<Reply> {
    if !valid_base(ctx.base) {
        return Some(text(400, "invalid route base"));
    }
    if query(req.url, "t").is_some() {
        return None;
    }
    let route = req.url.split('?').next().unwrap_or("/");
    if !matches!(
        route,
        "/" | "/assets/app.js"
            | "/assets/purify.js"
            | "/api/ls"
            | "/api/raw"
            | "/api/page"
            | "/api/doc"
            | "/api/threads"
            | "/api/thread"
    ) {
        return None;
    }
    let Ok(home) = ctx.home.canonicalize() else {
        return Some(text(404, "unavailable home"));
    };
    let ctx = &mut Ctx {
        home: &home,
        base: ctx.base,
        frame_ancestors: ctx.frame_ancestors,
        allowed: ctx.allowed,
        doc: ctx.doc.as_ref().map(|d| DocMeta {
            title: d.title,
            project: d.project,
            host: d.host,
        }),
        converter: ctx.converter,
        recipient: ctx.recipient,
        ask: &mut *ctx.ask,
    };
    if route == "/api/thread" {
        return Some(thread_post(req, ctx));
    }
    if req.method != "GET" {
        return Some(text(405, "GET required"));
    }
    Some(match route {
        "/" => page_at_home(
            Path::new(&query(req.url, "p").unwrap_or_default()),
            ctx.home,
            ctx.base,
        ),
        "/assets/app.js" => common(
            200,
            APP_JS.as_bytes().to_vec(),
            "text/javascript; charset=utf-8",
            PAGE_CSP,
        ),
        "/assets/purify.js" => common(
            200,
            PURIFY_JS.as_bytes().to_vec(),
            "text/javascript; charset=utf-8",
            PAGE_CSP,
        ),
        _ => {
            let Some(p) = query(req.url, "p").and_then(|p| resolve(&p, ctx)) else {
                return Some(text(404, "unavailable document"));
            };
            if route == "/api/ls" {
                if p.is_dir() {
                    json(list(&p, ctx))
                } else {
                    text(404, "unavailable folder")
                }
            } else if !p.is_file() {
                text(404, "unavailable document")
            } else if matches!(route, "/api/raw" | "/api/page" | "/api/doc")
                && fs::metadata(&p).map_or(true, |m| m.len() > MAX_FILE)
            {
                text(413, "document too large")
            } else {
                match route {
                    "/api/threads" => match mdv::threads::read(&mdv::threads::store_path()) {
                        Ok(events) => json(serde_json::json!(
                            events
                                .into_iter()
                                .filter(|e| e.path == p.to_string_lossy())
                                .collect::<Vec<_>>()
                        )),
                        Err(_) => text(500, "thread store unavailable"),
                    },
                    "/api/raw" | "/api/page" => match read_bytes(&p) {
                        Ok(bytes) => {
                            let ctype = ctype_for(&p);
                            let kind = kind_from(&p, &bytes);
                            let download = query(req.url, "download").as_deref() == Some("1");
                            let artifact = route == "/api/page" && kind == Kind::Page && !download;
                            let pdf = !download
                                && ctype == "application/pdf"
                                && bytes[..bytes.len().min(1024)]
                                    .windows(5)
                                    .any(|w| w == b"%PDF-");
                            let csp = if artifact {
                                format!(
                                    "{ARTIFACT_CSP}; frame-ancestors {}",
                                    frame_ancestors(ctx.frame_ancestors)
                                )
                            } else {
                                framed_csp(pdf, ctx.frame_ancestors)
                            };
                            // A page written as a fragment (no doctype, as Claude Artifacts are) is read
                            // in standards mode inside a minimal skeleton; the download is the file.
                            let bytes = if artifact && is_fragment(&bytes) {
                                wrap_fragment(&bytes, None)
                            } else {
                                bytes
                            };
                            // The page's policy stays sealed (no files, no network): what it
                            // shows of its own folder is put into it.
                            let bytes = match p.parent().filter(|_| artifact) {
                                Some(folder) => {
                                    let put = inline::inline_assets(&bytes, folder, &|f| {
                                        (ctx.allowed)(f) && !denied(f, ctx.home)
                                    });
                                    inline::with_note(put)
                                }
                                None => bytes,
                            };
                            let mut reply = common(200, bytes, ctype, &csp);
                            reply
                                .headers
                                .push(("X-MDV-View", view_for(&ext_of(&p)).name().into()));
                            reply.headers.push(("X-MDV-Kind", kind.as_str().into()));
                            if artifact {
                                reply
                                    .headers
                                    .push(("Permissions-Policy", ARTIFACT_PERMISSIONS.into()));
                            }
                            if download {
                                reply.headers.push(("Content-Disposition", attachment(&p)));
                            }
                            reply
                        }
                        Err((code, reason)) => text(code, reason),
                    },
                    "/api/doc" => match doc_json(&p, ctx) {
                        Ok(bytes) => common(200, bytes, "application/json", RAW_CSP),
                        Err((code, reason)) => text(code, reason),
                    },
                    _ => unreachable!(),
                }
            }
        }
    })
}

#[cfg(test)]
mod tests;
