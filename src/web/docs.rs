//! Document ownership stays on the machine that owns the registered document.
use crate::{Core, app::keys, bridge::Remote};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

pub(crate) const IGNORED_DOCS_TOKEN: &str = "docs_token_file is ignored; use [web] token_file";
pub(super) const MAX_REPLY: usize = 8 * 1024 * 1024;
#[derive(Default)]
pub struct Config {
    pub terminal_listen: Option<String>,
    pub terminal_token_file: Option<PathBuf>,
    pub listen: Option<String>,
    pub ignored_docs_token_file: bool,
    pub converter: Option<PathBuf>,
    /// Legacy setting; tailnet listeners accept resolved peers regardless of this value.
    pub tailnet_owner: Option<bool>,
    /// Remote web shell input requires the owner's explicit opt-in as well as the caller's flag.
    pub allow_shell: bool,
}
impl Config {
    pub fn load() -> Self {
        let text = keys::config_path()
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default();
        let values = keys::section(&text, "web");
        let get = |key: &str| {
            values
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty())
        };
        Self {
            terminal_listen: get("listen"),
            terminal_token_file: get("token_file").map(PathBuf::from),
            listen: get("docs_listen"),
            ignored_docs_token_file: values.iter().any(|(key, _)| key == "docs_token_file"),
            converter: get("converter").map(PathBuf::from),
            tailnet_owner: get("tailnet_owner").map(|v| v != "false"),
            allow_shell: get("allow_shell").as_deref() == Some("true"),
        }
    }
}

pub(super) fn text(status: u16, message: &str) -> mdweb::Reply {
    mdweb::Reply {
        status,
        body: message.as_bytes().to_vec(),
        headers: vec![
            ("Content-Type", "text/plain; charset=utf-8".into()),
            ("Content-Security-Policy", super::CSP.into()),
            ("X-Content-Type-Options", "nosniff".into()),
            ("Referrer-Policy", "no-referrer".into()),
            ("Cache-Control", "no-store".into()),
        ],
    }
}
fn too_large() -> mdweb::Reply {
    text(
        413,
        "This document is too large to relay. Open it on the computer that owns it.",
    )
}
fn cap(reply: mdweb::Reply) -> mdweb::Reply {
    if reply.body.len() > MAX_REPLY {
        too_large()
    } else {
        reply
    }
}

/// A request-local view of the existing copy, with its original format name. It is never a store.
struct RegisteredSource {
    path: PathBuf,
    scratch: Option<PathBuf>,
}
impl Drop for RegisteredSource {
    fn drop(&mut self) {
        if let Some(dir) = &self.scratch {
            let _ = fs::remove_dir_all(dir);
        }
    }
}
fn registered_source(core: &Core, doc: &crate::docs::Doc, home: &Path) -> Result<RegisteredSource> {
    let original = PathBuf::from(&doc.path);
    ensure!(
        !crate::docs::denied(&original, home) && !original.starts_with(&core.state),
        "private document"
    );
    match original.canonicalize() {
        Ok(path) => {
            ensure!(
                !crate::docs::denied(&path, home) && !path.starts_with(&core.state),
                "private document"
            );
            Ok(RegisteredSource {
                path,
                scratch: None,
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A dangling/replaced link is a changed live access path, not missing archived content.
            let mut ancestor = original.as_path();
            while let Err(e) = ancestor.symlink_metadata() {
                ensure!(
                    e.kind() == std::io::ErrorKind::NotFound,
                    "original access denied"
                );
                ancestor = ancestor.parent().context("source unavailable")?;
            }
            ensure!(
                ancestor.canonicalize()? == ancestor && !crate::docs::denied(ancestor, home),
                "original path changed or denied"
            );
            let latest = core.doc_latest(doc)?;
            use std::io::{Read, Write};
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            let mut bytes = Vec::new();
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&latest)?
                .take(crate::docs::MAX_COPY + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= crate::docs::MAX_COPY,
                "retained document too large"
            );
            ensure!(
                crate::docs::kind_from(&original, &bytes) == doc.kind,
                "retained format changed"
            );
            let dir = std::env::temp_dir().join(format!("pctl-retained-{}", crate::id()));
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
            let dir = dir.canonicalize()?;
            let source = RegisteredSource {
                path: dir.join(original.file_name().context("document name")?),
                scratch: Some(dir),
            };
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&source.path)?
                .write_all(&bytes)?;
            Ok(source)
        }
        Err(e) => Err(e).context("original access denied"),
    }
}

pub fn local(core: &Core, id: &str, req: &mdweb::Req<'_>, base: &str) -> Result<mdweb::Reply> {
    local_with_origins(core, id, req, base, &[])
}

fn artifact_recipient(
    core: &Core,
    doc: &crate::docs::Doc,
    req: &mdweb::Req<'_>,
) -> Result<Option<mdv::threads::Recipient>> {
    if !req
        .url
        .split('?')
        .nth(1)
        .is_some_and(|q| q.split('&').any(|v| v.starts_with("artifact=")))
    {
        return Ok(None);
    }
    ensure!(
        super::mobile::parameter(req.url, "artifact").as_deref() == Some("1"),
        "invalid artifact context"
    );
    if req.method == "POST"
        && serde_json::from_slice::<Value>(req.body).is_ok_and(|event| event["kind"] == "comment")
    {
        return Ok(None);
    }
    let agent = super::mobile::parameter(req.url, "recipient")
        .context("Choose the session to receive this artifact question")?;
    let run = super::mobile::parameter(req.url, "run")
        .context("Artifact recipient run is unavailable")?;
    ensure!(
        doc.agents.contains(&agent),
        "Recipient did not show this artifact"
    );
    let registry = core.registry()?;
    let profile = registry
        .agents
        .iter()
        .find(|a| a.id == agent)
        .context("Showing session is unavailable; select another origin")?;
    ensure!(
        registry
            .runs
            .iter()
            .any(|r| r.agent_id == agent && r.id == run),
        "Showing session changed; choose its current run explicitly"
    );
    Ok(Some(mdv::threads::Recipient {
        name: profile.name.clone(),
        agent_id: agent,
        run_id: run,
        project: registry
            .projects
            .iter()
            .find(|p| p.id == profile.project_id)
            .context("recipient project unavailable")?
            .name
            .clone(),
        policy: mdv::threads::RecipientPolicy::ArtifactSession,
    }))
}

fn local_with_origins(
    core: &Core,
    id: &str,
    req: &mdweb::Req<'_>,
    base: &str,
    frame_ancestors: &[&str],
) -> Result<mdweb::Reply> {
    // A document taken off the lists (done) can still be opened from the gallery.
    let doc = core
        .doc_list_with(None, true)
        .into_iter()
        .find(|d| d.id == id)
        .context("unregistered document")?;
    let home =
        PathBuf::from(std::env::var_os("HOME").context("home unavailable")?).canonicalize()?;
    let source = registered_source(core, &doc, &home)
        .context("Source unavailable: no readable original or retained copy")?;
    let path = source.path.clone();
    let retained = source.scratch.is_some();
    if retained && req.method == "POST" {
        return Ok(text(
            409,
            "The original is unavailable. Questions require its current source.",
        ));
    }
    let original = PathBuf::from(&doc.path);
    let requested = super::mobile::parameter(req.url, "p");
    if retained && req.url.starts_with("/api/ls?") {
        ensure!(
            requested.as_deref() == original.parent().and_then(Path::to_str),
            "retained folder unavailable"
        );
        return Ok(super::json_reply(
            200,
            json!({"path":original.parent(),"entries":[{"name":original.file_name().map(|name|name.to_string_lossy()),"dir":false,"size":doc.size,"mtime":doc.mtime}],"retained":true,"truncated":false,"limit":1}),
        ));
    }
    if retained && req.url.starts_with("/api/threads?") {
        ensure!(
            requested.as_deref() == Some(doc.path.as_str()),
            "retained discussion is registration-bound"
        );
        let events = mdv::threads::read(&mdv::threads::store_path())?
            .into_iter()
            .filter(|e| e.path == doc.path)
            .collect::<Vec<_>>();
        return Ok(cap(super::json_reply(200, json!(events))));
    }
    if req.url.starts_with("/api/preview?") {
        ensure!(
            requested.as_deref() == Some(doc.path.as_str()),
            "preview is registration-bound"
        );
        use std::io::Read;
        let mut bytes = Vec::new();
        fs::File::open(&path)?.take(4096).read_to_end(&mut bytes)?;
        let excerpt =
            if doc.kind == "document" && crate::docs::kind_from(&original, &bytes) == "document" {
                String::from_utf8_lossy(&bytes)
                    .chars()
                    .filter(|c| !c.is_control() || c.is_whitespace())
                    .take(240)
                    .collect::<String>()
            } else {
                String::new()
            };
        return Ok(super::json_reply(
            200,
            json!({"excerpt":excerpt,"retained":retained,"kind":doc.kind}),
        ));
    }
    let mapped;
    let req = if retained {
        ensure!(
            requested.as_deref().is_none_or(|p| p == doc.path),
            "retained copy has no surrounding files"
        );
        let url = req.url.replace(
            &crate::memory::encode(&doc.path),
            &crate::memory::encode(&path.to_string_lossy()),
        );
        mapped = mdweb::Req {
            method: req.method,
            url: &url,
            headers: req.headers,
            body: req.body,
        };
        // The URL lives through the handler below.
        return retained_reply(core, &doc, &source, &home, &mapped, base, frame_ancestors);
    } else {
        req
    };
    let root = core
        .registry()?
        .projects
        .iter()
        .filter_map(|p| PathBuf::from(&p.root).canonicalize().ok())
        .filter(|root| path.starts_with(root))
        .max_by_key(|p| p.components().count())
        .or_else(|| path.parent().map(Path::to_path_buf))
        .context("document has no folder")?;
    let allowed = |p: &Path| !crate::docs::denied(p, &home) && (p == path || p.starts_with(&root));
    ensure!(allowed(&path), "private document");
    let config = Config::load();
    let recipient = if req.url.starts_with("/api/thread") {
        artifact_recipient(core, &doc, req)?
    } else {
        None
    };
    let mut ask = crate::view::ask_hook(core);
    let mut ctx = mdweb::Ctx {
        home: &home,
        base: Some(base),
        frame_ancestors,
        allowed: &allowed,
        doc: Some(mdweb::DocMeta {
            title: &doc.title,
            project: &doc.project,
            host: &doc.host,
        }),
        converter: config.converter.as_deref(),
        recipient: recipient.as_ref(),
        ask: &mut ask,
    };
    let reply = if req.url.is_empty() || req.url == "/" {
        mdweb::page(&path, &ctx)
    } else {
        mdweb::handle(req, &mut ctx).unwrap_or_else(|| text(404, "not found"))
    };
    Ok(reply)
}

fn retained_reply(
    core: &Core,
    doc: &crate::docs::Doc,
    source: &RegisteredSource,
    home: &Path,
    req: &mdweb::Req<'_>,
    base: &str,
    ancestors: &[&str],
) -> Result<mdweb::Reply> {
    let allowed = |p: &Path| p == source.path;
    let config = Config::load();
    let mut ask = crate::view::ask_hook(core);
    let mut ctx = mdweb::Ctx {
        home,
        base: Some(base),
        frame_ancestors: ancestors,
        allowed: &allowed,
        doc: Some(mdweb::DocMeta {
            title: &doc.title,
            project: &doc.project,
            host: &doc.host,
        }),
        converter: config.converter.as_deref(),
        recipient: None,
        ask: &mut ask,
    };
    let mut reply =
        mdweb::handle(req, &mut ctx).unwrap_or_else(|| text(404, "retained route unavailable"));
    if reply
        .headers
        .iter()
        .any(|(k, v)| *k == "Content-Type" && v.starts_with("application/json"))
        && let Ok(mut value) = serde_json::from_slice::<Value>(&reply.body)
    {
        if value.is_object() {
            value["retained"] = json!(true);
            value["ask"] = json!(false);
        }
        let physical = crate::memory::encode(&source.path.to_string_lossy());
        let logical = crate::memory::encode(&doc.path);
        if let Some(original) = value["original"].as_str() {
            value["original"] = json!(original.replace(&physical, &logical));
        }
        if let Some(html) = value["html"].as_str() {
            let mut html = html.to_string();
            for (attribute, route) in [
                ("href", "/?p="),
                ("href", "/api/raw?p="),
                ("src", "/api/raw?p="),
            ] {
                html = html.replace(
                    &format!("{attribute}=\"{base}{route}{physical}"),
                    &format!("{attribute}=\"{base}{route}{logical}"),
                );
            }
            value["html"] = json!(html);
        }
        reply.body = serde_json::to_vec(&value)?;
    }
    reply.headers.push(("X-PCTL-Retained", "1".into()));
    Ok(reply)
}

/// The original-only service used when the unified shell activates. Legacy pages stay live until then.
pub fn original(
    core: &Core,
    id: &str,
    req: &mdweb::Req<'_>,
    base: &str,
    frame_ancestors: &[&str],
) -> Result<mdweb::Reply> {
    if req.method != "GET" || !matches!(req.url.split('?').next(), Some("/api/raw" | "/api/page")) {
        return Ok(text(405, "original content is GET only"));
    }
    local_with_origins(core, id, req, base, frame_ancestors)
}

/// JSON bridge payload. Bytes are base64, so binary files never pass through lossy UTF-8.
pub fn bridge(core: &Core, v: &Value) -> Result<Value> {
    let headers: Vec<(String, String)> = serde_json::from_value(v["headers"].clone())?;
    let borrowed: Vec<_> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let body =
        crate::app::term::unbase64(v["body"].as_str().context("body")?).context("invalid body")?;
    ensure!(body.len() <= super::MAX_BODY, "body too large");
    let req = mdweb::Req {
        method: v["method"].as_str().context("method")?,
        url: v["url"].as_str().context("url")?,
        headers: &borrowed,
        body: &body,
    };
    let origins: Vec<&str> = v["frame_ancestors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(16)
        .collect();
    let reply = local_with_origins(
        core,
        v["doc"].as_str().context("doc")?,
        &req,
        v["base"].as_str().context("base")?,
        &origins,
    )?;
    let reply = cap(reply);
    Ok(
        json!({"status": reply.status, "headers": reply.headers, "body": crate::app::term::base64(&reply.body)}),
    )
}

pub(crate) fn summaries(core: &Core) -> Value {
    json!({"documents":core.doc_list(None).into_iter().map(|d| json!({"id":d.id,"title":d.title,"project":d.project})).collect::<Vec<_>>()})
}
pub(super) fn framed_route(core: &Core, req: &super::Request, origins: &[&str]) -> mdweb::Reply {
    let result = (|| -> Result<mdweb::Reply> {
        let (machine, path) = if let Some(rest) = req.path.strip_prefix("/m/") {
            let (machine, path) = rest.split_once('/').context("document route")?;
            ensure!(crate::machine::valid_label(machine), "machine label");
            (Some(machine), format!("/{path}"))
        } else {
            (None, req.path.clone())
        };
        let rest = path.strip_prefix("/d/").context("document route")?;
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let id = &rest[..end];
        ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "document id"
        );
        let suffix = &rest[end..];
        let base = match machine {
            Some(m) => format!("/m/{m}/d/{id}"),
            None => format!("/d/{id}"),
        };
        let headers: Vec<_> = req
            .headers
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "cookie" | "authorization"))
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let request = mdweb::Req {
            method: &req.method,
            url: suffix,
            headers: &headers,
            body: &req.body,
        };
        if let Some(machine) = machine {
            let target = crate::machine::resolve(machine)?;
            let remote = Remote::connect(&target)?;
            if req.method == "POST"
                && suffix
                    .split('?')
                    .nth(1)
                    .is_some_and(|q| q.split('&').any(|v| v.starts_with("artifact=")))
            {
                remote.wait_ready(Duration::from_secs(6));
                if !remote
                    .hello()
                    .is_some_and(|h| h.caps.iter().any(|c| c == "artifact_recipient"))
                {
                    return Ok(text(
                        409,
                        "Artifact questions are unavailable on this device version",
                    ));
                }
            }
            let wait = Duration::from_secs(40);
            let v = remote
                .request_within(
                    json!({"op":"doc_web", "doc":id, "base":base, "method": req.method,
                "url":suffix, "headers":headers, "body":crate::app::term::base64(&req.body), "frame_ancestors":origins}),
                    wait,
                )
                .recv_timeout(wait + Duration::from_secs(1))
                .context("document bridge timeout")??;
            ensure!(v["ok"] == true, "document bridge refused");
            let encoded = v["body"].as_str().context("reply body")?;
            if encoded.len() > MAX_REPLY.div_ceil(3) * 4 {
                return Ok(too_large());
            }
            let body = crate::app::term::unbase64(encoded).context("reply body encoding")?;
            let headers: Vec<(String, String)> = serde_json::from_value(v["headers"].clone())?;
            // Only the crate's response headers cross the transport; never forward cookies.
            let mut safe = Vec::new();
            for (k, v) in headers {
                let key = match k.as_str() {
                    "Content-Type" => "Content-Type",
                    "Content-Disposition" => "Content-Disposition",
                    "X-MDV-View" => "X-MDV-View",
                    "Content-Security-Policy" => "Content-Security-Policy",
                    "X-Content-Type-Options" => "X-Content-Type-Options",
                    "Referrer-Policy" => "Referrer-Policy",
                    "Permissions-Policy" => "Permissions-Policy",
                    "X-MDV-Kind" => "X-MDV-Kind",
                    "Cache-Control" => "Cache-Control",
                    _ => continue,
                };
                ensure!(!v.contains(['\r', '\n']), "invalid reply header");
                safe.push((key, v));
            }
            Ok(cap(mdweb::Reply {
                status: v["status"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .context("reply status")?,
                headers: safe,
                body,
            }))
        } else {
            local_with_origins(core, id, &request, &base, origins)
        }
    })();
    result.unwrap_or_else(|_| text(404, "document unavailable"))
}

/// What to set up on a computer with no primary listener, in one line.
pub const NO_LISTENER: &str =
    "no PCTL mobile listener: set [web] listen = \"<tailnet IP>:8080\" there and run pctl web";

/// The address a browser opens for a document: this computer's primary listener, which relays a
/// document of another machine through `/m/<machine>`. The listener must be running.
pub fn url(machine: &str, id: &str) -> Result<String> {
    url_at(listener()?, machine, id)
}

/// This computer's primary listener, once it answers.
pub fn listener() -> Result<SocketAddr> {
    let listen = Config::load().terminal_listen.context(NO_LISTENER)?;
    let addr: SocketAddr = listen.parse().context("invalid PCTL mobile listener")?;
    ensure!(
        super::listen_allowed(addr.ip()),
        "invalid PCTL mobile listener"
    );
    TcpStream::connect_timeout(&addr, Duration::from_millis(300))
        .context("no PCTL mobile listener running; start pctl web")?;
    Ok(addr)
}

pub fn url_at(addr: SocketAddr, machine: &str, id: &str) -> Result<String> {
    let prefix = if machine.is_empty() {
        String::new()
    } else {
        ensure!(crate::machine::valid_label(machine), "machine label");
        format!("/m/{machine}")
    };
    ensure!(
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "document id"
    );
    Ok(format!("http://{addr}{prefix}/d/{id}"))
}

/// The address a person's Enter opens: `/login?n=<page>#c=<code>`, a one-use login code, so the browser
/// lands signed in. Never the token; an agent, or a listener with no token set up here, gets the
/// plain address (the browser then asks to sign in).
pub fn signed_url(machine: &str, id: &str) -> Result<String> {
    let addr = listener()?;
    let plain = url_at(addr, machine, id)?;
    if crate::agent_is_calling() {
        return Ok(plain);
    }
    let Ok((code, _)) = super::qr::login_code(addr) else {
        return Ok(plain);
    };
    let page = &plain[format!("http://{addr}").len()..];
    Ok(format!("http://{addr}/login?n={page}#c={code}"))
}

/// The browser belongs to this desktop, even when the document belongs to another machine.
pub fn open(machine: &str, id: &str) -> Result<()> {
    open_url(&signed_url(machine, id)?)
}

/// Opens an address another computer gave (its own listener) once this computer can reach it.
pub fn open_url(url: &str) -> Result<()> {
    let command = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    launch_browser(command, url)
}

/// Whether this computer reaches the listener of `url` (`http://<ip:port>/…`).
pub fn reachable(url: &str) -> bool {
    url.strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .and_then(|host| host.parse::<SocketAddr>().ok())
        .is_some_and(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok())
}

/// The program to run for a browser or a desktop viewer. In a test (`testing()`) it is only
/// the test's own fake, in a temp folder: never the desktop's `open` or `xdg-open`, which would open
/// a window in front of the person who uses this computer.
pub fn opener(program: &str) -> Result<PathBuf> {
    if !testing() {
        return Ok(program.into());
    }
    let found = if program.contains('/') {
        Some(PathBuf::from(program))
    } else {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(program))
                .find(|p| p.is_file())
        })
    };
    // Not found anywhere: running it fails the same way, and opens nothing.
    let Some(found) = found.filter(|p| p.exists()) else {
        return Ok(program.into());
    };
    let temps = [
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        std::env::temp_dir(),
    ];
    ensure!(
        in_temp(&found, &temps),
        "test mode: {program} is not the test's own opener in a temp folder; nothing opened"
    );
    Ok(found)
}

/// A unit test, or a pctl a test harness started (`TESTING_PCTL=1`, set only by the suites; not
/// `PCTL_STANDALONE`, which a person may use to start a server).
pub fn testing() -> bool {
    cfg!(test) || std::env::var_os("TESTING_PCTL").is_some_and(|v| v == "1")
}

/// Whether a program, links followed, lives in one of the temp folders.
fn in_temp(program: &Path, temps: &[PathBuf]) -> bool {
    fs::canonicalize(program).is_ok_and(|p| {
        temps
            .iter()
            .filter_map(|t| fs::canonicalize(t).ok())
            .any(|t| p.starts_with(t))
    })
}

/// A path inside a page's own folder: no scheme, not absolute, no `..`, `.` or `\\`.
pub fn plain_ref(r: &str) -> bool {
    !r.is_empty()
        && !r.contains(':')
        && !r.starts_with('/')
        && !r.contains('\\')
        && r.split('/')
            .all(|part| !part.is_empty() && part != ".." && part != ".")
}

/// The relative files an HTML page names (`src=`, `href=`), as written (`plain_ref`), without `?`
/// and `#`.
fn page_refs(html: &str) -> Vec<String> {
    let mut found = Vec::new();
    let lower = html.to_ascii_lowercase();
    for attr in ["src=", "href="] {
        let mut at = 0;
        while let Some(i) = lower[at..].find(attr).map(|i| at + i + attr.len()) {
            at = i;
            let Some(quote) = html[i..].chars().next().filter(|c| matches!(c, '"' | '\'')) else {
                continue;
            };
            let Some(end) = html[i + 1..].find(quote) else {
                break;
            };
            let raw = &html[i + 1..i + 1 + end];
            let r = raw.split(['?', '#']).next().unwrap_or_default();
            if plain_ref(r) && !found.iter().any(|f| f == r) {
                found.push(r.to_string());
            }
        }
    }
    found
}

/// A page and the relative files it names, read where the page lives with the same checks as the
/// reader (the project, the denied places), for another computer to open in its own browser:
/// a style, a script or a picture beside it keeps working there. Within the bridge's reply limit.
pub fn page_files(core: &Core, id: &str) -> Result<Value> {
    let doc = core
        .doc_list_with(None, true)
        .into_iter()
        .find(|d| d.id == id)
        .context("unregistered document")?;
    ensure!(doc.kind == "page", "not an HTML page");
    let page = PathBuf::from(&doc.path);
    let folder = page.parent().context("page folder")?;
    let base = format!("/d/{id}");
    let read = |path: &Path| -> Option<Vec<u8>> {
        let url = format!(
            "/api/raw?p={}",
            crate::memory::encode(&path.to_string_lossy())
        );
        let req = mdweb::Req {
            method: "GET",
            url: &url,
            headers: &[],
            body: &[],
        };
        local_with_origins(core, id, &req, &base, &[])
            .ok()
            .filter(|r| r.status == 200)
            .map(|r| r.body)
    };
    let html = read(&page)
        .filter(|h| h.len() <= MAX_REPLY / 2)
        .context("page unreadable or too large")?;
    let name = page.file_name().context("page name")?.to_string_lossy();
    let mut used = html.len();
    let mut files = vec![json!({"path": name, "body": crate::app::term::base64(&html)})];
    let mut skipped = 0;
    for r in page_refs(&String::from_utf8_lossy(&html))
        .into_iter()
        .take(64)
    {
        match read(&folder.join(&r)).filter(|b| used + b.len() <= MAX_REPLY / 2) {
            Some(body) => {
                used += body.len();
                files.push(json!({"path": r, "body": crate::app::term::base64(&body)}));
            }
            None => skipped += 1,
        }
    }
    Ok(json!({"files": files, "skipped": skipped}))
}

/// How `[browser] open` opens a page: the program, its arguments before the page, whether its
/// exit says it worked (macOS `open` returns at once; a browser run directly stays up until it
/// quits, so it is not waited for), and the name a note gives when it is missing. None is the
/// system default: `default`, an unset or unknown value, and `ego` off macOS (ego lite is a Mac app).
fn browser_plan(choice: &str, macos: bool) -> Option<(String, Vec<String>, bool, String)> {
    let app = |app: &str, name: &str| {
        let args = vec!["-a".to_string(), app.to_string()];
        ("open".to_string(), args, true, name.to_string())
    };
    let run = |program: &str, name: &str| (program.to_string(), vec![], false, name.to_string());
    Some(match (choice, macos) {
        ("chrome", true) => app("Google Chrome", "Chrome"),
        ("chrome", false) => run("google-chrome", "Chrome"),
        ("firefox", true) => app("Firefox", "Firefox"),
        ("firefox", false) => run("firefox", "Firefox"),
        ("ego", true) => app("ego lite", "ego lite"),
        (path, _) if path.starts_with('/') => run(path, path),
        _ => return None,
    })
}

/// The name of the browser `[browser] open` names, as the status line says it.
pub fn browser_name() -> String {
    browser_plan(&browser_choice(), cfg!(target_os = "macos"))
        .map_or_else(|| "the default browser".into(), |(.., name)| name)
}

/// `[browser] open` in config.toml: default (the system's default browser, also when unset), chrome,
/// firefox, ego or a program's path.
fn browser_choice() -> String {
    keys::config_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|text| {
            keys::section(&text, "browser")
                .into_iter()
                .rev()
                .find(|(k, _)| k == "open")
                .map(|(_, v)| v)
        })
        .unwrap_or_else(|| "default".into())
}

/// Open an HTML page in the browser `[browser] open` names (the system's default browser unless
/// set); when that browser is missing, in the default one, and the note says so.
pub fn open_page(path: &Path) -> Result<String> {
    let file = path.to_string_lossy().into_owned();
    let macos = cfg!(target_os = "macos");
    let default = if macos { "open" } else { "xdg-open" };
    let Some((program, mut args, wait, name)) = browser_plan(&browser_choice(), macos) else {
        launch(default, &[&file], macos)?;
        return Ok("Opened the page in the default browser".into());
    };
    args.push(file.clone());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if launch(&program, &args, wait).is_ok() {
        return Ok(format!("Opened the page in {name}"));
    }
    launch(default, &[&file], macos)?;
    Ok(format!("{name} not found: opened in the default browser"))
}

fn launch(command: &str, args: &[&str], wait: bool) -> Result<()> {
    let mut child = crate::child_command(opener(command)?)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if wait {
        ensure!(child.wait()?.success(), "{command} failed");
    } else {
        std::thread::spawn(move || child.wait());
    }
    Ok(())
}

pub(crate) fn launch_browser(command: &str, url: &str) -> Result<()> {
    let status = crate::child_command(opener(command)?)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("cannot run {command}: not found; open {url} yourself")
            } else {
                anyhow::anyhow!("cannot run {command}: {error}; open {url} yourself")
            }
        })?;
    ensure!(status.success(), "{command} failed; open {url} yourself");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn each_browser_setting_runs_its_browser() {
        let plan = |choice, macos| {
            super::browser_plan(choice, macos)
                .map(|(program, args, wait, name)| (program, args.join(" "), wait, name))
        };
        let some =
            |p: &str, a: &str, w, n: &str| Some((p.to_string(), a.to_string(), w, n.to_string()));
        assert_eq!(
            plan("chrome", true),
            some("open", "-a Google Chrome", true, "Chrome")
        );
        assert_eq!(
            plan("chrome", false),
            some("google-chrome", "", false, "Chrome")
        );
        assert_eq!(
            plan("firefox", true),
            some("open", "-a Firefox", true, "Firefox")
        );
        assert_eq!(
            plan("firefox", false),
            some("firefox", "", false, "Firefox")
        );
        assert_eq!(
            plan("/opt/b/brave", true),
            some("/opt/b/brave", "", false, "/opt/b/brave")
        );
        assert_eq!(
            plan("/opt/b/brave", false),
            some("/opt/b/brave", "", false, "/opt/b/brave")
        );
        assert_eq!(
            plan("ego", true),
            some("open", "-a ego lite", true, "ego lite")
        );
        assert_eq!(plan("ego", false), None, "ego lite is a Mac app");
        assert_eq!(plan("default", true), None);
        assert_eq!(plan("default", false), None);
        assert_eq!(
            plan("netscape", true),
            None,
            "an unknown value is the default"
        );
        assert_eq!(
            plan("netscape", false),
            None,
            "an unknown value is the default"
        );
    }
    #[test]
    fn a_page_names_only_its_own_relative_files() {
        let html = r##"<link href="style.css"><script src='js/app.js?v=2'></script><img src="pic.png#x">
            <a href="https://example.com/x"><img src="/abs.png"><img src="../up.png"><img src="data:image/png;base64,x">
            <img src="pic.png"><a href="#top"><img src="a\\b.png">"##;
        assert_eq!(
            super::page_refs(html),
            ["js/app.js", "pic.png", "style.css"]
        );
    }
    #[test]
    fn missing_browser_opener_names_the_command_and_manual_url() {
        let dir = tempfile::tempdir().unwrap();
        let command = dir.path().join("missing-opener");
        let command = command.to_str().unwrap();
        let url = "http://127.0.0.1:8081/d/document";
        assert_eq!(
            super::launch_browser(command, url).unwrap_err().to_string(),
            format!("cannot run {command}: not found; open {url} yourself")
        );
    }

    #[test]
    fn a_test_opener_is_one_in_a_temp_folder_and_never_a_link_out_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let temps = [dir.path().to_path_buf()];
        let fake = dir.path().join("open");
        std::fs::write(&fake, "#!/bin/sh\n").unwrap();
        assert!(super::in_temp(&fake, &temps));
        let link = dir.path().join("xdg-open");
        std::os::unix::fs::symlink("/bin/sh", &link).unwrap();
        assert!(!super::in_temp(&link, &temps), "a link to a system program");
        assert!(!super::in_temp(std::path::Path::new("/bin/sh"), &temps));
    }
}

#[cfg(test)]
mod mobile_tests {
    use super::*;
    #[test]
    fn prepared_original_service_refuses_every_post_and_page() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("s"), "tmux".into()).unwrap();
        for (method, url) in [
            ("POST", "/api/raw?p=x.pdf"),
            ("POST", "/api/thread"),
            ("POST", "/api/login"),
            ("GET", "/"),
            ("GET", "/api/doc?p=x.md"),
        ] {
            let req = mdweb::Req {
                method,
                url,
                headers: &[],
                body: b"{}",
            };
            assert_eq!(
                original(&core, "unregistered", &req, "/d/test", &[])
                    .unwrap()
                    .status,
                405
            );
        }
        assert!(!core.state.join("docs.json").exists());
    }
}
