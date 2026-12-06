//! Unified mobile data and content boundaries.
use super::{Request, docs};
use crate::{Core, bridge::Remote};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

pub(crate) const SESSION_ROUTES: &[&str] = &[
    "/api/sessions",
    "/api/screen",
    "/api/conversation",
    "/api/prompt",
    "/api/prompt-status",
    "/api/prompt-key",
    "/api/keys",
    "/api/projects",
    "/api/session-start",
    "/api/session-stop",
    "/api/session-restart",
    "/api/session-end",
    "/api/session-remove",
    "/api/session-shell",
    "/api/project-main",
    "/api/project-remove",
];

/// Only shell addresses are served as HTML; API/raw replies retain their own gate.
pub(super) fn page_route(route: &str) -> bool {
    // A path here, never another host: one leading `/`, and no `\` (browsers read it as `/`).
    if !route.starts_with('/') || route.starts_with("//") || route.contains('\\') {
        return false;
    }
    if route == "/" || route == "/memory" {
        return true;
    }
    let parts: Vec<_> = route.trim_end_matches('/').split('/').skip(1).collect();
    match parts.as_slice() {
        ["p" | "s", name] => !name.is_empty(),
        ["d", id] => valid_id(id),
        ["m", machine, "memory"] => crate::machine::valid_label(machine),
        ["m", machine] => crate::machine::valid_label(machine),
        ["m", machine, "p" | "s", name] => crate::machine::valid_label(machine) && !name.is_empty(),
        ["m", machine, "d", id] => crate::machine::valid_label(machine) && valid_id(id),
        _ => false,
    }
}
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
pub(super) fn redirect(main: Option<&str>, path: &str) -> mdweb::Reply {
    let Some(main) = main else {
        return docs::text(
            503,
            "Configure [web] listen and start the PCTL mobile listener to open documents",
        );
    };
    let mut reply = docs::text(303, "Continue in PCTL mobile");
    reply
        .headers
        .push(("Location", format!("{}{path}", main.trim_end_matches('/'))));
    reply
}

pub(crate) fn documents(core: &Core, all: bool) -> Value {
    json!({"documents":core.doc_list_with(None, all).into_iter().map(|d| json!({
        "id":d.id,"title":d.title,"project":d.project,"path":d.path,
        "kind":d.kind,"rev":d.rev,"agents":d.agents,"host":d.host,"new":d.new,"done":d.done,"shown":d.shown,"size":d.size
    })).collect::<Vec<_>>()})
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ReadAuthority {
    pub principal: String,
    pub scope: String,
}
#[derive(Clone, Copy)]
pub(super) struct ReadAccess<'a> {
    pub connections: &'a ConversationRemotes,
    pub authority: &'a ReadAuthority,
}
#[derive(Clone, PartialEq, Eq)]
struct ReadKey {
    target: String,
    authority: ReadAuthority,
}
type ReadConnection = Arc<Mutex<Option<Arc<Remote>>>>;
struct ReadEntry {
    key: ReadKey,
    connection: ReadConnection,
    used: Instant,
}
#[derive(Default)]
struct ReadEntries {
    entries: VecDeque<ReadEntry>,
    closed: bool,
}
impl ReadEntries {
    const LIMIT: usize = 16;
    const IDLE: Duration = Duration::from_secs(60);
    fn expired(&mut self, now: Instant) -> Vec<ReadEntry> {
        let mut old = Vec::new();
        while self
            .entries
            .front()
            .is_some_and(|e| now.saturating_duration_since(e.used) >= Self::IDLE)
        {
            if let Some(entry) = self.entries.pop_front() {
                old.push(entry);
            }
        }
        old
    }
    fn slot(&mut self, key: ReadKey, now: Instant) -> (ReadConnection, Vec<ReadEntry>) {
        let mut old = self.expired(now);
        if let Some(i) = self.entries.iter().position(|e| e.key == key) {
            let mut entry = self
                .entries
                .remove(i)
                .expect("entry position came from this deque");
            entry.used = now;
            let connection = entry.connection.clone();
            self.entries.push_back(entry);
            return (connection, old);
        }
        if self.entries.len() == Self::LIMIT
            && let Some(entry) = self.entries.pop_front()
        {
            old.push(entry);
        }
        let connection = Arc::new(Mutex::new(None));
        self.entries.push_back(ReadEntry {
            key,
            connection: connection.clone(),
            used: now,
        });
        (connection, old)
    }
}
#[derive(Default)]
struct ReadExpiry {
    state: Mutex<ReadEntries>,
    ready: Condvar,
}
impl ReadExpiry {
    fn run(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let closed = state.closed;
            let old = if closed {
                state.entries.drain(..).collect()
            } else {
                state.expired(Instant::now())
            };
            if !old.is_empty() {
                drop(state);
                drop(old); // Closing a retired bridge never holds the cache lock.
                if closed {
                    return;
                }
                state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if closed {
                return;
            }
            state = if let Some(entry) = state.entries.front() {
                let left = ReadEntries::IDLE.saturating_sub(entry.used.elapsed());
                self.ready
                    .wait_timeout(state, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            } else {
                self.ready.wait(state).unwrap_or_else(|e| e.into_inner())
            };
        }
    }
}
/// Owned by one listener; it neither shares caller authority nor outlives the server.
#[derive(Default)]
pub(super) struct ConversationRemotes {
    expiry: Arc<ReadExpiry>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}
impl ConversationRemotes {
    fn get(&self, key: ReadKey) -> Result<(Arc<Remote>, u64)> {
        {
            let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            if worker.is_none() {
                let expiry = self.expiry.clone();
                *worker = Some(
                    std::thread::Builder::new()
                        .name("conversation expiry".into())
                        .spawn(move || expiry.run())?,
                );
            }
        }
        let (connection, old) = self
            .expiry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slot(key.clone(), Instant::now());
        self.expiry.ready.notify_one();
        drop(old);
        let mut held = connection.lock().unwrap_or_else(|e| e.into_inner());
        let remote = if let Some(remote) = held.as_ref() {
            if matches!(remote.state(), crate::bridge::RemoteState::Down(_)) {
                remote.reconnect()?;
            }
            remote.clone()
        } else {
            let remote = Arc::new(Remote::conversation(&key.target)?);
            *held = Some(remote.clone());
            remote
        };
        let generation = remote.generation();
        Ok((remote, generation))
    }
    fn settle(&self, key: &ReadKey, remote: &Arc<Remote>, generation: u64, healthy: bool) {
        if healthy && read_mode(remote) {
            return;
        }
        let connection = self
            .expiry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .find(|e| &e.key == key)
            .map(|e| e.connection.clone());
        if let Some(connection) = connection {
            let mut held = connection.lock().unwrap_or_else(|e| e.into_inner());
            if held.as_ref().is_some_and(|r| Arc::ptr_eq(r, remote))
                && remote.generation() == generation
            {
                held.take();
            }
        }
    }
}
impl Drop for ConversationRemotes {
    fn drop(&mut self) {
        self.expiry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        self.expiry.ready.notify_one();
        if let Some(worker) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = worker.join();
        }
    }
}
fn read_mode(remote: &Remote) -> bool {
    remote
        .hello()
        .is_some_and(|h| h.caps.iter().any(|c| c == crate::bridge::CONVERSATION_READ))
}

fn remote(machine: &str, request: Value) -> Result<Value> {
    let target = crate::machine::resolve(machine)?;
    let remote = Remote::connect(&target)?;
    let wait = Duration::from_secs(12);
    let value = remote
        .request_within(request, wait)
        .recv_timeout(wait + Duration::from_secs(1))
        .context("document request timeout")??;
    ensure!(value["ok"] == true, "document request refused");
    ensure!(
        value.to_string().len() <= docs::MAX_REPLY,
        "document reply too large"
    );
    Ok(value)
}

pub(super) fn session_remote(
    route: &str,
    value: &Value,
    allow_shell: bool,
    device: &str,
    reads: Option<ReadAccess<'_>>,
) -> Result<(u16, Value)> {
    ensure!(SESSION_ROUTES.contains(&route), "unsupported session route");
    let machine = value["machine"]
        .as_str()
        .filter(|s| crate::machine::valid_label(s))
        .context("invalid machine")?;
    let mut body = value.clone();
    body.as_object_mut()
        .context("request must be an object")?
        .remove("machine");
    let target = crate::machine::resolve(machine)?;
    let reads = reads.filter(|_| route == "/api/conversation");
    let key = reads.map(|a| ReadKey {
        target: target.clone(),
        authority: a.authority.clone(),
    });
    let (mut remote, mut generation) = if let (Some(access), Some(key)) = (reads, key.as_ref()) {
        access.connections.get(key.clone())?
    } else {
        (Arc::new(Remote::connect(&target)?), 0)
    };
    let result = (|| {
        if value.get("expected").is_some() {
            remote.wait_ready(Duration::from_secs(6));
            ensure!(
                remote
                    .hello()
                    .is_some_and(|h| h.caps.iter().any(|c| c == "expected_session")),
                "This device needs expected-session support before opening or sending to this session"
            );
        }
        if matches!(route, "/api/prompt-status" | "/api/prompt-key")
            || route == "/api/prompt" && value.get("request_id").is_some()
        {
            remote.wait_ready(Duration::from_secs(6));
            ensure!(
                remote.hello().is_some_and(|h| h
                    .caps
                    .iter()
                    .any(|c| c == crate::web::prompt_receipts::CAPABILITY)),
                "This device needs send-receipt support before sending this message. Your draft is kept."
            );
        }
        let reading = matches!(
            route,
            "/api/sessions"
                | "/api/screen"
                | "/api/conversation"
                | "/api/projects"
                | "/api/prompt-status"
                | "/api/prompt-key"
        );
        let wait = Duration::from_secs(if route == "/api/prompt" { 60 } else { 12 });
        let failure = if reading {
            "session request timeout"
        } else {
            "outcome_unknown: The session may have received your request. Do not resend; check the session."
        };
        let request = json!({"op":"web_session","route":route,"body":body,
            "allow_shell":allow_shell,"device":device});
        let established = matches!(remote.state(), crate::bridge::RemoteState::Up);
        let ask = |remote: &Remote| -> Result<Value> {
            remote
                .request_within(request.clone(), wait)
                .recv_timeout(wait + Duration::from_secs(1))
                .context(failure)?
                .context(failure)
        };
        let mut response = ask(&remote);
        // An upgraded owner retires a retained bridge at its next read. Only this idempotent
        // route, on an established pooled transport, can retry that exact EOF once.
        if established
            && read_mode(&remote)
            && response
                .as_ref()
                .is_err_and(|e| e.chain().any(|e| e.to_string() == "down: eof"))
            && let (Some(access), Some(key)) = (reads, key.as_ref())
        {
            (remote, generation) = access.connections.get(key.clone())?;
            if value.get("expected").is_some() {
                remote.wait_ready(Duration::from_secs(6));
                ensure!(
                    remote
                        .hello()
                        .is_some_and(|h| h.caps.iter().any(|c| c == "expected_session")),
                    "This device needs expected-session support before opening or sending to this session"
                );
            }
            response = ask(&remote);
        }
        let reply = response?;
        ensure!(
            reply["ok"] == true,
            "session request refused: {}",
            reply["error"]
        );
        ensure!(
            reply.to_string().len() <= docs::MAX_REPLY,
            "session reply too large"
        );
        let status = reply["status"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .context("invalid session reply")?;
        ensure!((200..600).contains(&status), "invalid session reply status");
        let mut body = reply["body"].clone();
        if route == "/api/conversation"
            && !read_mode(&remote)
            && let Some(body) = body.as_object_mut()
        {
            body.remove("generation");
        }
        Ok((status, body))
    })();
    if let (Some(access), Some(key)) = (reads, key.as_ref()) {
        access
            .connections
            .settle(key, &remote, generation, result.is_ok());
    }
    result
}

pub(super) fn upload(core: &Core, value: &Value) -> Result<Value> {
    let machine = value["machine"].as_str().filter(|m| !m.is_empty());
    ensure!(
        value
            .get("machine")
            .is_none_or(|v| v.is_null() || v.is_string())
            && machine.is_none_or(crate::machine::valid_label),
        "invalid machine"
    );
    let remote = machine
        .map(crate::machine::resolve)
        .transpose()?
        .map(|target| Remote::connect(&target))
        .transpose()?;
    let reading = matches!(value["action"].as_str(), Some("inspect" | "read"));
    if reading && let Some(remote) = &remote {
        remote.wait_ready(Duration::from_secs(6));
        ensure!(
            remote
                .hello()
                .is_some_and(|h| h.caps.iter().any(|c| c == "attachment_read_v1")),
            "Device needs attachment-read support for previews"
        );
    }
    let ask = |mut req: Value| -> Result<Value> {
        req["op"] = json!("file_upload");
        req["agent"] = value["name"].clone();
        req["run"] = value["run"].clone();
        if let Some(expected) = value.get("expected") {
            req["expected"] = expected.clone();
        }
        if value.get("expected").is_some()
            && let Some(remote) = &remote
        {
            remote.wait_ready(Duration::from_secs(6));
            ensure!(
                remote
                    .hello()
                    .is_some_and(|h| h.caps.iter().any(|c| c == "expected_session")),
                "Device needs expected-session support for attachments"
            );
        }
        match &remote {
            None => crate::bridge::file_upload(core, &req),
            Some(remote) => {
                let reply = remote
                    .request(req)
                    .recv_timeout(Duration::from_secs(6))
                    .context("attachment transfer timeout")??;
                ensure!(
                    reply["ok"] == true,
                    "{}",
                    reply["error"].as_str().unwrap_or("attachment refused")
                );
                Ok(reply)
            }
        }
    };
    if reading {
        return ask(
            json!({"action":value["action"],"reference":value["reference"],"turn":value["turn"],"part":value["part"],"revision":value["revision"],"offset":value["offset"]}),
        );
    }
    if value["action"] == "remove" {
        return ask(json!({"action":"remove","upload":value["upload"]}));
    }
    ensure!(value["action"] == "upload", "unknown attachment action");
    let data = value["data"].as_str().context("file data required")?;
    ensure!(
        data.len() <= crate::bridge::MAX_UPLOAD.div_ceil(3) * 4,
        "Files must be 20 MiB or smaller"
    );
    let data = crate::app::term::unbase64(data).context("file data is not base64")?;
    ensure!(
        data.len() <= crate::bridge::MAX_UPLOAD,
        "Files must be 20 MiB or smaller"
    );
    let begun = ask(json!({"action":"begin","filename":value["filename"],"bytes":data.len()}))?;
    let id = begun["upload"].as_str().context("attachment id missing")?;
    let result = (|| {
        for (seq, piece) in data.chunks(crate::bridge::CLIP_PIECE).enumerate() {
            ask(
                json!({"action":"put","upload":id,"offset":seq * crate::bridge::CLIP_PIECE,
                "data":crate::app::term::base64(piece)}),
            )?;
        }
        ask(json!({"action":"finish","upload":id,"bytes":data.len()}))
    })();
    if result.is_err() {
        let _ = ask(json!({"action":"remove","upload":id}));
    }
    result
}
pub(super) fn api(core: &Core, route: &str, value: &Value) -> Result<Value> {
    ensure!(
        value
            .get("machine")
            .is_none_or(|v| v.is_null() || v.is_string()),
        "invalid machine"
    );
    let machine = value["machine"].as_str().filter(|m| !m.is_empty());
    ensure!(
        machine.is_none_or(crate::machine::valid_label),
        "invalid machine"
    );
    match route {
        "/api/memory" => {
            let snapshot = match machine {
                Some(machine) => remote(machine, json!({"op":"memory_view","path":value["path"]}))?,
                None => crate::memory::request(value)?,
            };
            let snapshot: crate::memory::View = serde_json::from_value(snapshot)?;
            ensure!(
                snapshot.text.len() <= crate::memory::MAX_FILE as usize
                    && snapshot.files.len() <= crate::memory::MAX_FILES,
                "memory reply too large"
            );
            let text = snapshot.text.clone();
            let html = mdv::to_html_with_image_policy(
                &mdv::parse(&text),
                &text,
                &mdv::LinkMap::default(),
                &|_| mdv::ImageDest::Text,
            );
            ensure!(html.len() <= 1024 * 1024, "memory render too large");
            let mut out = serde_json::to_value(snapshot)?;
            out["html"] = json!(html);
            Ok(out)
        }
        "/api/projects" => {
            let r = core.registry()?;
            let documents = core.doc_list(None);
            Ok(json!({"projects":r.projects.iter().map(|p| json!({
                "id":p.id,"name":p.name,"gone":r.project_gone(p),
                "document_count":documents.iter().filter(|d|d.project==p.name).count()
            })).collect::<Vec<_>>()}))
        }
        "/api/documents" => match machine {
            Some(machine) => {
                let reply = remote(
                    machine,
                    json!({"op":"doc_list","details":true,"all":value["all"]==true}),
                )?;
                ensure!(
                    reply["documents"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().all(|d| d["id"].is_string()
                            && d["path"].is_string()
                            && d["new"].is_boolean()
                            && d["done"].is_boolean())),
                    "update PCTL on {machine} for mobile document metadata"
                );
                Ok(json!({"documents":reply["documents"]}))
            }
            None => Ok(documents(core, value["all"] == true)),
        },
        "/api/document-machines" => Ok(json!(
            crate::machine::load()?
                .into_iter()
                .filter(|m| m.enabled)
                .map(|m| m.label)
                .collect::<Vec<_>>()
        )),
        "/api/document-read" | "/api/document-done" => {
            let id = value["id"].as_str().context("document id required")?;
            ensure!(
                !id.is_empty()
                    && id.len() <= 128
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "invalid document id"
            );
            match machine {
                Some(machine) => remote(
                    machine,
                    json!({"op":"act","action":if route.ends_with("-read") {"doc_read"} else {"doc_done"},"doc":id}),
                ),
                None if route.ends_with("-read") => crate::bridge::act(
                    core,
                    &json!({"action": "doc_read", "doc": id, "device": "phone"}),
                ),
                None => {
                    let gone = crate::bridge::act(
                        core,
                        &json!({"action": "doc_done", "doc": id, "device": "phone"}),
                    )?;
                    Ok(
                        json!({"done": gone["done"].as_array().into_iter().flatten().map(|d| d[0].clone()).collect::<Vec<_>>()}),
                    )
                }
            }
        }
        "/api/themes" => themes(core),
        // The app's shortcuts with the person's own keys, for the wide page and its help.
        "/api/shortcuts" => Ok(crate::app::keys::Keymap::load().0.table()),
        _ => anyhow::bail!("unknown mobile API"),
    }
}

/// Shared with doc_list's gallery form, so local and remote use the same Core DTO.
pub(crate) fn gallery_local(core: &Core, value: &Value) -> Result<Value> {
    for key in ["project", "kind"] {
        ensure!(
            value.get(key).is_none_or(|v| v.is_null() || v.is_string()),
            "invalid gallery {key}"
        );
    }
    ensure!(
        value.get("all").is_none_or(Value::is_boolean),
        "invalid gallery all"
    );
    let project = value["project"].as_str();
    let registry = core.registry()?;
    let project = project.map(|wanted| {
        registry
            .projects
            .iter()
            .find(|p| p.id == wanted || p.name == wanted)
            .map_or(wanted, |p| p.name.as_str())
    });
    let kind = value["kind"].as_str();
    ensure!(
        kind.is_none_or(|k| matches!(k, "document" | "page" | "image" | "pdf" | "other")),
        "invalid gallery kind"
    );
    Ok(core.gallery(project, kind, value["all"] == true))
}
fn gallery_parameter(url: &str, name: &str) -> Result<Option<String>> {
    let present = url.split_once('?').is_some_and(|(_, q)| {
        q.split('&')
            .any(|part| part.split('=').next() == Some(name))
    });
    if present {
        Ok(Some(parameter(url, name).context("invalid gallery query")?))
    } else {
        Ok(None)
    }
}
pub(super) fn gallery(core: &Core, req: &Request) -> Result<mdweb::Reply> {
    let project = gallery_parameter(&req.path, "project")?;
    let kind = gallery_parameter(&req.path, "kind")?;
    let done = gallery_parameter(&req.path, "done")?;
    ensure!(
        done.as_deref().is_none_or(|v| v == "1"),
        "invalid gallery done filter"
    );
    let machine = gallery_parameter(&req.path, "machine")?;
    let request =
        json!({"op":"doc_list","gallery":true,"project":project,"kind":kind,"all":done.is_some()});
    // Validate filters before either local or remote dispatch, without an owner-side state change.
    ensure!(
        kind.as_deref()
            .is_none_or(|k| matches!(k, "document" | "page" | "image" | "pdf" | "other")),
        "invalid gallery kind"
    );
    let result = if let Some(machine) = machine.as_deref().filter(|m| !m.is_empty()) {
        ensure!(crate::machine::valid_label(machine), "invalid machine");
        let mut value = remote(machine, request)?;
        let items = value["items"]
            .as_array_mut()
            .context("update remote PCTL for the gallery")?;
        for item in items.iter_mut() {
            let id = item["id"].as_str().context("gallery id")?;
            ensure!(valid_id(id), "gallery id");
            let view = item["view"].as_str().context("gallery view")?;
            ensure!(
                view.starts_with(&format!("/d/{id}/")),
                "gallery view must be relative and scoped"
            );
            let view = format!("/m/{machine}{view}");
            item["machine"] = json!(machine);
            item["view"] = json!(view);
        }
        json!({"items":items})
    } else {
        gallery_local(core, &request)?
    };
    Ok(super::json_reply(200, result))
}

fn themes(_core: &Core) -> Result<Value> {
    Ok(json!({"selected":null,"app":"auto","themes":[
        {"name":"auto","label":"Automatic"},
        {"name":"light","label":"Light"},
        {"name":"dark","label":"Dark"}
    ]}))
}
pub(super) fn theme_css(_core: &Core) -> Result<mdweb::Reply> {
    let mut reply = docs::text(200, include_str!("stone.css"));
    reply.headers[0].1 = "text/css; charset=utf-8".into();
    Ok(reply)
}

pub(super) fn document_api(path: &str) -> bool {
    let route = path.split('?').next().unwrap_or("");
    (route.starts_with("/d/") || route.starts_with("/m/")) && route.contains("/api/")
}
pub(super) fn parameter(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    let mut values = query
        .split('&')
        .filter_map(|v| v.split_once('='))
        .filter(|(k, _)| *k == name);
    let raw = values.next()?.1;
    if values.next().is_some() {
        return None;
    }
    let mut decoded = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        decoded.push(match b {
            b'+' => b' ',
            b'%' => {
                let high = bytes.next()?;
                let low = bytes.next()?;
                u8::from_str_radix(std::str::from_utf8(&[high, low]).ok()?, 16).ok()?
            }
            _ => b,
        });
    }
    String::from_utf8(decoded).ok()
}
fn raster(path: &str) -> Option<&'static str> {
    match Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}
fn main_reply(mut reply: mdweb::Reply, ctype: &str) -> mdweb::Reply {
    reply.headers.clear();
    reply.headers.extend([
        ("Content-Type", ctype.into()),
        (
            "Content-Security-Policy",
            if ctype.starts_with("image/") {
                format!("{}; sandbox", super::CSP)
            } else {
                super::CSP.into()
            },
        ),
        ("X-Content-Type-Options", "nosniff".into()),
        ("Cache-Control", "no-store".into()),
        ("Referrer-Policy", "no-referrer".into()),
    ]);
    reply
}
pub(super) fn document(core: &Core, req: &Request) -> mdweb::Reply {
    let route = req.path.split('?').next().unwrap_or("");
    let action = route.rsplit('/').next().unwrap_or("");
    if (req.method == "POST" && action != "thread")
        || (req.method == "GET"
            && !matches!(
                action,
                "doc" | "ls" | "threads" | "raw" | "source" | "preview"
            ))
        || !matches!(req.method.as_str(), "GET" | "POST")
    {
        return docs::text(405, "document API method refused");
    }
    let source = action == "source";
    let path = parameter(&req.path, "p");
    if action == "raw" && path.as_deref().and_then(raster).is_none() {
        return docs::text(404, "only raster images are served here");
    }
    if source
        && path
            .as_deref()
            .and_then(|p| Path::new(p).extension())
            .and_then(|e| e.to_str())
            .is_none_or(|e| !matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown"))
    {
        return docs::text(404, "only original Markdown has copy bytes");
    }
    let mut request = req.clone();
    if source {
        request.path = request.path.replacen("/api/source", "/api/raw", 1);
    }
    let reply = docs::framed_route(core, &request, &[]);
    if reply.status != 200 {
        return main_reply(reply, "text/plain; charset=utf-8");
    }
    let ctype = reply
        .headers
        .iter()
        .find(|(k, _)| *k == "Content-Type")
        .map(|(_, v)| v.as_str());
    let view = reply
        .headers
        .iter()
        .find(|(k, _)| *k == "X-MDV-View")
        .map(|(_, v)| v.as_str());
    if action == "raw" {
        let Some(expected) = path.as_deref().and_then(raster) else {
            return docs::text(404, "only raster images are served here");
        };
        if ctype != Some(expected) || view != Some("image") {
            return docs::text(404, "only raster images are served here");
        }
        return main_reply(reply, expected);
    }
    if source {
        if ctype != Some("text/plain; charset=utf-8") || view != Some("markdown") {
            return docs::text(404, "only original Markdown has copy bytes");
        }
        if reply.body.len() > mdv::MAX_RENDER {
            return docs::text(
                413,
                "Markdown copy is unavailable above the render budget; text copy is still available",
            );
        }
        return super::json_reply(200, json!({"bytes":crate::app::term::base64(&reply.body)}));
    }
    if ctype.and_then(|v| v.split(';').next()) != Some("application/json") {
        return docs::text(502, "document JSON unavailable");
    }
    main_reply(reply, "application/json; charset=utf-8")
}

#[cfg(test)]
mod tests {
    fn read_key(principal: &str, scope: &str) -> super::ReadKey {
        super::ReadKey {
            target: "host-a".into(),
            authority: super::ReadAuthority {
                principal: principal.into(),
                scope: scope.into(),
            },
        }
    }
    #[test]
    fn conversation_connections_are_scoped_bounded_and_retired() {
        use super::{ReadEntries, ReadKey};
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };
        let mut pool = ReadEntries::default();
        let now = Instant::now();
        let (a, old) = pool.slot(read_key("device-a", "read"), now);
        drop(old);
        let weak_a = Arc::downgrade(&a);
        let (same, old) = pool.slot(read_key("device-a", "read"), now);
        drop(old);
        assert!(Arc::ptr_eq(&a, &same));
        drop(same);
        let (b, old) = pool.slot(read_key("device-b", "read"), now);
        drop(old);
        assert!(!Arc::ptr_eq(&a, &b));
        let weak_b = Arc::downgrade(&b);
        drop(b);
        let (scope, old) = pool.slot(read_key("device-a", "other"), now);
        drop(old);
        assert!(!Arc::ptr_eq(&a, &scope));
        drop(scope);
        let (host, old) = pool.slot(
            ReadKey {
                target: "host-b".into(),
                ..read_key("device-a", "read")
            },
            now,
        );
        drop(old);
        assert!(!Arc::ptr_eq(&a, &host));
        drop(host);
        pool.slot(read_key("device-a", "read"), now);
        drop(a);
        for i in 0..13 {
            let (slot, old) = pool.slot(read_key(&format!("device-{i}"), "read"), now);
            drop(slot);
            drop(old);
        }
        assert_eq!(pool.entries.len(), ReadEntries::LIMIT);
        assert!(
            weak_b.upgrade().is_none(),
            "least-recent caller and value were removed"
        );
        assert!(
            weak_a.upgrade().is_some(),
            "touching a caller keeps its slot"
        );
        let retired = pool.expired(now + Duration::from_secs(120));
        assert!(pool.entries.is_empty());
        assert!(
            weak_a.upgrade().is_some(),
            "retired values close outside the cache lock"
        );
        drop(retired);
        assert!(
            weak_a.upgrade().is_none(),
            "idle retirement drops the value"
        );
    }
    #[test]
    fn conversation_listener_drop_wakes_expiry_and_releases_slots() {
        use super::ConversationRemotes;
        use std::{sync::Arc, time::Instant};
        let cache = ConversationRemotes::default();
        let (slot, old) = cache
            .expiry
            .state
            .lock()
            .unwrap()
            .slot(read_key("device", "read"), Instant::now());
        drop(old);
        let weak = Arc::downgrade(&slot);
        drop(slot);
        let expiry = cache.expiry.clone();
        *cache.worker.lock().unwrap() = Some(std::thread::spawn(move || expiry.run()));
        assert_eq!(cache.expiry.state.lock().unwrap().entries.len(), 1);
        drop(cache);
        assert!(
            weak.upgrade().is_none(),
            "the listener does not leave a connection ledger alive"
        );
    }
    /// After a login code, the browser lands only on a page of this listener: never another host.
    #[test]
    fn a_login_lands_only_on_a_page_of_this_listener() {
        assert!(super::page_route("/d/0b1c-2d"));
        assert!(super::page_route("/m/host-a/d/0b1c-2d"));
        for elsewhere in [
            "//evil.example/d/x",
            "https://evil.example/d/x",
            "/d/../../x",
            "/d/x?y=1",
            "",
            "\\\\evil.example/d/x",
            "/\\evil.example/d/x",
            "http:/d/x",
            "https:/p/anything",
            "\\\\evil.invalid/p/anything",
            "d/x",
        ] {
            assert!(!super::page_route(elsewhere), "{elsewhere}");
        }
    }

    use super::*;
    #[test]
    fn decoded_paths_and_raster_allowlist_fail_closed() {
        assert_eq!(
            parameter("/api/raw?p=%2Ftmp%2Fspace+name.PNG", "p").as_deref(),
            Some("/tmp/space name.PNG")
        );
        for query in ["p=%ff", "p=%zz", "p=x&p=y", "p=%0", "other=x"] {
            assert!(parameter(&format!("/?{query}"), "p").is_none());
        }
        for path in ["x.html", "x.svg", "x.pdf", "x.md", "x.png.html"] {
            assert!(raster(path).is_none());
        }
        assert_eq!(raster("x.PNG"), Some("image/png"));
    }
    #[test]
    fn forwarded_headers_cannot_turn_main_data_into_html() {
        let reply = mdweb::Reply {
            status: 200,
            body: b"<script>unsafe()</script>".to_vec(),
            headers: vec![
                ("Content-Type", "image/png".into()),
                ("Content-Type", "text/html".into()),
                (
                    "Content-Security-Policy",
                    "script-src * 'unsafe-inline'".into(),
                ),
                (
                    "Content-Disposition",
                    "attachment; filename=bad.html".into(),
                ),
                ("X-MDV-View", "source".into()),
            ],
        };
        let safe = main_reply(reply, "application/json; charset=utf-8");
        assert_eq!(
            safe.headers
                .iter()
                .filter(|(k, _)| *k == "Content-Type")
                .count(),
            1
        );
        assert_eq!(safe.headers[0].1, "application/json; charset=utf-8");
        assert!(
            safe.headers
                .iter()
                .any(|(k, v)| *k == "X-Content-Type-Options" && v == "nosniff")
        );
        assert!(
            safe.headers
                .iter()
                .all(|(_, v)| !v.contains("unsafe-inline"))
        );
        assert!(
            !safe
                .headers
                .iter()
                .any(|(k, _)| matches!(*k, "X-MDV-View" | "Content-Disposition"))
        );
    }
}
