//! One session's conversation as the phone reads it: the harness's own transcript, as turns. A
//! turn is one person message, or the agent's whole stretch to the next one (its text, its tool
//! calls and their results); a compaction is a note. Appends keep turn indices; a rewrite changes
//! the generation so a reader can discard its old indices.
use crate::find::transcripts::{content_text, timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{borrow::Cow, path::Path};
pub(crate) mod attachments;
mod generation;
mod hermes_materializer;
mod hermes_resolver;
mod hermes_sql;
mod usage;

/// Turns sent when the page asks for the newest ones.
pub(crate) const WINDOW: usize = 60;
/// Parts of one turn sent in one reply: a long agent stretch comes in pieces, the newest first.
pub(crate) const PARTS: usize = 40;
const PAGE_PARTS: usize = 200;
/// What one reply carries of rendered parts, in bytes.
const BUDGET: usize = 1024 * 1024;
/// A tool's one-line summary and the shown part of its result, in characters.
const SUMMARY: usize = 200;
const RESULT: usize = 2000;
/// One text block, in characters: a pasted log is cut, the pane has the rest.
const TEXT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    Person,
    Agent,
    Note,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Detail {
    Reasoning,
    Plan,
    Diff,
    Question,
}
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(crate) enum StatusScope {
    Current,
    Next,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RecordedStatus {
    pub(crate) fields: Vec<(String, String)>,
    pub(crate) at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reply: Option<ReplyMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<ContextStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) limits: Option<Vec<UsageLimit>>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ReplyMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ContextStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    used_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    percent_used: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct UsageLimit {
    label: String,
    remaining_percent: f64,
    observed_at: u64,
}
impl RecordedStatus {
    fn merge(&mut self, update: &Self) -> bool {
        let mut changed = false;
        if let Some(reply) = &update.reply {
            changed |= self.reply.as_ref() != Some(reply);
            self.reply = Some(reply.clone());
            self.fields.retain(|(key, _)| {
                !matches!(key.as_str(), "Model" | "Effort" | "Variant")
                    || update.fields.iter().any(|(next, _)| next == key)
            });
        }
        if let Some(context) = &update.context {
            changed |= self.context.as_ref() != Some(context);
            self.context = Some(context.clone());
        }
        if let Some(limits) = &update.limits {
            changed |= self.limits.as_ref() != Some(limits);
            self.limits = Some(limits.clone());
        }
        for (key, value) in &update.fields {
            if let Some((_, old)) = self.fields.iter_mut().find(|(k, _)| k == key) {
                if old != value {
                    *old = value.clone();
                    changed = true;
                }
            } else {
                self.fields.push((key.clone(), value.clone()));
                changed = true;
            }
        }
        if changed {
            self.at = update.at;
        }
        changed
    }
    fn bytes(&self) -> usize {
        self.reply.as_ref().map_or(0, |reply| {
            reply.model.as_ref().map_or(0, String::capacity)
                + reply.effort.as_ref().map_or(0, String::capacity)
        }) + self.limits.as_ref().map_or(0, |limits| {
            limits.capacity() * std::mem::size_of::<UsageLimit>()
                + limits
                    .iter()
                    .map(|limit| limit.label.capacity())
                    .sum::<usize>()
        }) + self.fields.capacity() * std::mem::size_of::<(String, String)>()
            + self
                .fields
                .iter()
                .map(|(k, v)| k.capacity() + v.capacity())
                .sum::<usize>()
    }
}
#[derive(Clone, Default)]
struct StatusState {
    latest: RecordedStatus,
    applied: Option<RecordedStatus>,
    pending: bool,
    await_part: bool,
}
impl StatusState {
    fn observe(&mut self, scope: StatusScope, status: &RecordedStatus) {
        self.pending |= self.latest.merge(status);
        self.pending |= status.reply.is_some();
        if scope == StatusScope::Next {
            self.await_part = true;
        }
    }
    fn advance(&mut self, part: bool) -> bool {
        if part {
            self.await_part = false;
        }
        if !self.pending || self.await_part {
            return false;
        }
        self.pending = false;
        self.applied = Some(self.latest.clone());
        true
    }
    fn take(&mut self, part: bool) -> Option<RecordedStatus> {
        self.advance(part).then(|| self.latest.clone())
    }
}
#[derive(Clone, Copy)]
pub(crate) enum InputMode {
    Presence,
    Full,
}
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) enum RecordedInput {
    None,
    Present,
    Json(Value),
    Text(String),
}
impl RecordedInput {
    fn present(&self) -> bool {
        match self {
            Self::None => false,
            Self::Present => true,
            Self::Text(text) => !text.is_empty(),
            Self::Json(_) => true,
        }
    }
    fn display(&self) -> Option<String> {
        let text = match self {
            Self::None | Self::Present => return None,
            Self::Text(text) => mask(text),
            Self::Json(value) => {
                mask(&serde_json::to_string_pretty(&masked_json(value)).unwrap_or_default())
            }
        };
        Some(cap(&text, TEXT).0)
    }
    fn bytes(&self) -> usize {
        fn allocated(value: &Value) -> usize {
            match value {
                Value::String(text) => text.capacity(),
                Value::Array(values) => {
                    values.capacity() * std::mem::size_of::<Value>()
                        + values.iter().map(allocated).sum::<usize>()
                }
                Value::Object(fields) => {
                    // A B-tree node can have eleven entries and twelve child pointers; sparse
                    // nodes still allocate their full storage. Bound that allocation too.
                    let node = 11 * std::mem::size_of::<(String, Value)>()
                        + 14 * std::mem::size_of::<usize>();
                    fields.len().div_ceil(5) * node
                        + fields
                            .iter()
                            .map(|(key, value)| key.capacity() + allocated(value))
                            .sum::<usize>()
                }
                _ => 0,
            }
        }
        match self {
            Self::None | Self::Present => 0,
            Self::Text(text) => text.capacity(),
            Self::Json(value) => allocated(value),
        }
    }
}
/// What a transcript said, in order. Turns are built from these on each request.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) enum Entry {
    Person(String, Option<u64>),
    Agent(String, Option<u64>),
    Detail(Detail, String, Option<u64>),
    Status(StatusScope, RecordedStatus),
    Tool {
        id: String,
        name: String,
        summary: String,
        input: RecordedInput,
        at: Option<u64>,
    },
    Result {
        id: String,
        text: String,
        failed: bool,
    },
    Note(String, Option<u64>),
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Part {
    Text(String),
    Detail(Detail, String, Option<u64>),
    Tool {
        id: String,
        name: String,
        summary: String,
        input: RecordedInput,
        result: Option<String>,
        failed: bool,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Raw {
    pub(crate) role: Role,
    pub(crate) at: Option<u64>,
    pub(crate) parts: Vec<Part>,
    pub(crate) status: Option<RecordedStatus>,
}
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Block {
    Text {
        html: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<attachments::Display>,
    },
    Detail {
        detail: Detail,
        text: String,
        at: Option<u64>,
        more: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
    },
    Tool {
        id: String,
        name: String,
        summary: String,
        input: bool,
        result: Option<String>,
        more: bool,
        failed: bool,
    },
}
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Turn {
    pub(crate) index: usize,
    pub(crate) role: Role,
    pub(crate) at: Option<u64>,
    /// The part the blocks begin at, and how many parts the turn has.
    pub(crate) first: usize,
    pub(crate) parts: usize,
    pub(crate) blocks: Vec<Block>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<RecordedStatus>,
    /// Person turns only: whether the owner counts it as a request (see `is_person_request`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) request: Option<bool>,
}

fn native_paste_text(text: &str) -> Cow<'_, str> {
    let mut tags = Vec::<(std::ops::Range<usize>, bool)>::new();
    let mut opens: Vec<(&str, usize)> = Vec::new();
    for (start, _) in text.match_indices('<') {
        let tail = &text[start..];
        let (prefix, closing) = if tail.starts_with("<pasted_content id=\"") {
            ("<pasted_content id=\"", false)
        } else if tail.starts_with("</pasted_content id=\"") {
            ("</pasted_content id=\"", true)
        } else {
            continue;
        };
        let Some((id, after)) = tail[prefix.len()..].split_once('"') else {
            continue;
        };
        if id.is_empty() || id.contains(['<', '>', '\r', '\n']) || !after.starts_with('>') {
            continue;
        }
        let end = start + prefix.len() + id.len() + 2;
        let mut tag = start..end;
        if closing {
            if let Some(&(open_id, index)) = opens.last()
                && id == open_id
            {
                opens.pop();
                tags[index].1 = true;
                if text[..start].ends_with('\n') {
                    tag.start -= 1;
                }
                if &text[end..] == "\n" {
                    tag.end += 1;
                }
                tags.push((tag, true));
            }
        } else {
            if &text[..start] == "\n\n" {
                tag.start = 0;
            }
            if text[end..].starts_with('\n') {
                tag.end += 1;
            }
            opens.push((id, tags.len()));
            tags.push((tag, false));
        }
    }
    if !tags.iter().any(|(_, matched)| *matched) {
        return Cow::Borrowed(text);
    }
    let mut shown = String::with_capacity(text.len());
    let mut copied = 0;
    for (tag, matched) in tags {
        if matched {
            shown.push_str(&text[copied..tag.start.max(copied)]);
            copied = tag.end.max(copied);
        }
    }
    shown.push_str(&text[copied..]);
    Cow::Owned(shown)
}

/// A compaction's summary is the agent's own working notes; the person sees only that it happened.
const COMPACTED: &str = "Earlier turns summarized.";

/// One Claude Code record (`~/.claude/projects/<slug>/<conversation>.jsonl`).
#[cfg(test)]
pub(crate) fn claude(v: &Value, conversation: &str, out: &mut Vec<Entry>) {
    claude_with_inputs(v, conversation, out, InputMode::Full);
}
/// A background task's notice, which Claude Code records in the person's place. Transcripts from
/// before `origin` existed have only the tag; with `origin`, the same text from a person stays.
fn background_notice(v: &Value) -> bool {
    match v["origin"]["kind"].as_str() {
        Some(kind) => kind == "task-notification",
        None => v["message"]["content"]
            .as_str()
            .is_some_and(|t| t.starts_with("<task-notification>")),
    }
}
fn claude_with_inputs(v: &Value, conversation: &str, out: &mut Vec<Entry>, inputs: InputMode) {
    if v["sessionId"].as_str().is_some_and(|id| id != conversation)
        || v["isSidechain"] == true
        || v["isMeta"] == true
        || background_notice(v)
    {
        return;
    }
    let at = timestamp(&v["timestamp"]);
    let content = &v["message"]["content"];
    let said = |text: &str, out: &mut Vec<Entry>| {
        if v["isCompactSummary"] == true {
            out.push(Entry::Note(COMPACTED.into(), at));
        } else if !injected(text) {
            out.push(Entry::Person(native_paste_text(text).into_owned(), at));
        }
    };
    match v["type"].as_str() {
        Some("user") if content.is_string() => said(content.as_str().unwrap_or(""), out),
        Some("user") => {
            for b in content.as_array().into_iter().flatten() {
                match b["type"].as_str() {
                    Some("text") => said(b["text"].as_str().unwrap_or(""), out),
                    Some("tool_result") => out.push(Entry::Result {
                        id: b["tool_use_id"].as_str().unwrap_or("").into(),
                        text: content_text(&b["content"]),
                        failed: b["is_error"] == true,
                    }),
                    _ => {}
                }
            }
        }
        // Input sent while the harness is working is recorded only as this attachment.
        Some("attachment")
            if v["attachment"]["type"] == "queued_command"
                && v["attachment"]["commandMode"] == "prompt" =>
        {
            let prompt = &v["attachment"]["prompt"];
            if let Some(text) = prompt.as_str() {
                said(text, out);
            }
            for b in prompt.as_array().into_iter().flatten() {
                if b["type"] == "text" {
                    said(b["text"].as_str().unwrap_or(""), out);
                }
            }
        }
        Some("assistant") => {
            for b in content.as_array().into_iter().flatten() {
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                            out.push(Entry::Agent(t.into(), at));
                        }
                    }
                    Some("thinking") => detail(
                        Detail::Reasoning,
                        b["thinking"].as_str().unwrap_or(""),
                        at,
                        out,
                    ),
                    Some("tool_use") => tool(
                        b["id"].as_str().unwrap_or(""),
                        b["name"].as_str().unwrap_or("Tool"),
                        &b["input"],
                        at,
                        out,
                        inputs,
                    ),
                    _ => {}
                }
            }
            let message = &v["message"];
            let recorded = serde_json::json!({
                "model": message["model"], "usage": message["usage"],
                "effort": v["perTurnEffort"].as_str().or_else(|| v["effort"].as_str()),
                "context_window": v["context_window"]
            });
            status(&recorded, at, StatusScope::Current, true, out);
        }
        _ => {}
    }
}
/// One Codex rollout record, after its `session_meta` named the conversation.
#[cfg(test)]
pub(crate) fn codex(v: &Value, out: &mut Vec<Entry>) {
    codex_with_inputs(v, out, InputMode::Full);
}
fn codex_with_inputs(v: &Value, out: &mut Vec<Entry>, inputs: InputMode) {
    let at = timestamp(&v["timestamp"]);
    let p = &v["payload"];
    if v["type"] == "turn_context" {
        status(p, at, StatusScope::Next, true, out);
        return;
    }
    if v["type"] == "event_msg" && p["type"] == "token_count" {
        status(p, at, StatusScope::Current, false, out);
        return;
    }
    if v["type"] == "compacted" {
        out.push(Entry::Note(COMPACTED.into(), at));
        return;
    }
    if v["type"] != "response_item" {
        return;
    }
    let id = || p["call_id"].as_str().unwrap_or("").to_string();
    match p["type"].as_str() {
        Some("reasoning") => {
            let text = p["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            detail(Detail::Reasoning, &text, at, out);
        }
        Some("message") => {
            let text = content_text(&p["content"]);
            if text.trim().is_empty() {
                return;
            }
            match p["role"].as_str() {
                Some("user") if !injected(&text) => out.push(Entry::Person(text, at)),
                Some("assistant") => out.push(Entry::Agent(text, at)),
                _ => {}
            }
        }
        Some("function_call") => {
            let args =
                serde_json::from_str(p["arguments"].as_str().unwrap_or("")).unwrap_or(Value::Null);
            tool(
                &id(),
                p["name"].as_str().unwrap_or("tool"),
                &args,
                at,
                out,
                inputs,
            );
        }
        Some("custom_tool_call") => {
            let script = p["input"].as_str().unwrap_or("");
            let name = p["name"].as_str().unwrap_or("tool");
            let (name, summary) = (name.rsplit('.').next() == Some("exec"))
                .then(|| code_mode_summary(script))
                .flatten()
                .unwrap_or_else(|| (name.into(), script.lines().next().unwrap_or("").into()));
            out.push(Entry::Tool {
                id: id(),
                name,
                summary,
                input: match inputs {
                    InputMode::Presence => RecordedInput::Present,
                    InputMode::Full => {
                        RecordedInput::Text(p["input"].as_str().unwrap_or("").into())
                    }
                },
                at,
            });
            if p["name"]
                .as_str()
                .is_some_and(|n| n.ends_with("apply_patch"))
            {
                detail(Detail::Diff, p["input"].as_str().unwrap_or(""), at, out);
            }
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            // Older rollouts wrap the output and its exit code in a JSON string.
            let wrapped = p["output"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .filter(|w| w["output"].is_string());
            let (text, failed) = match wrapped {
                Some(w) => (
                    content_text(&w["output"]),
                    w["metadata"]["exit_code"].as_i64().is_some_and(|c| c != 0),
                ),
                None => (content_text(&p["output"]), false),
            };
            out.push(Entry::Result {
                id: id(),
                text,
                failed,
            });
        }
        _ => {}
    }
}
/// One OpenCode message part.
pub(crate) fn opencode(role: &str, at: Option<u64>, part: &Value, out: &mut Vec<Entry>) {
    match part["type"].as_str() {
        Some("text") if part["synthetic"] != true => {
            let text = part["text"].as_str().unwrap_or("");
            if text.trim().is_empty() {
                return;
            }
            out.push(if role == "user" {
                Entry::Person(text.into(), at)
            } else {
                Entry::Agent(text.into(), at)
            });
        }
        Some("tool") => {
            let id = part["callID"]
                .as_str()
                .or_else(|| part["id"].as_str())
                .unwrap_or("");
            let state = &part["state"];
            tool(
                id,
                part["tool"]
                    .as_str()
                    .or_else(|| part["name"].as_str())
                    .unwrap_or("tool"),
                &state["input"],
                at,
                out,
                InputMode::Full,
            );
            // Modern stores carry a tool's result as content blocks, including an empty result.
            if state["output"].is_string()
                || state["error"].is_string()
                || state["error"]["message"].is_string()
                || state["content"].is_array()
                    && matches!(state["status"].as_str(), Some("completed" | "error"))
            {
                let text = state["output"]
                    .as_str()
                    .or_else(|| state["error"].as_str())
                    .or_else(|| state["error"]["message"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| content_text(&state["content"]));
                out.push(Entry::Result {
                    id: id.into(),
                    text,
                    failed: state["status"] == "error",
                });
            }
            if !has_input_diff(&state["input"]) {
                let m = &state["metadata"];
                if let Some(diff) = m["diff"].as_str() {
                    detail(Detail::Diff, diff, at, out);
                } else if m["filediff"].is_object() {
                    let d = &m["filediff"];
                    detail(
                        Detail::Diff,
                        &edit_diff(
                            d["file"].as_str().unwrap_or(""),
                            d["before"].as_str().unwrap_or(""),
                            d["after"].as_str().unwrap_or(""),
                        ),
                        at,
                        out,
                    );
                }
            }
        }
        Some("reasoning") => detail(
            Detail::Reasoning,
            part["text"].as_str().unwrap_or(""),
            at,
            out,
        ),
        Some("step-finish") => status(part, at, StatusScope::Current, false, out),
        Some("compaction") => out.push(Entry::Note(COMPACTED.into(), at)),
        _ => {}
    }
}
fn detail(kind: Detail, text: &str, at: Option<u64>, out: &mut Vec<Entry>) {
    if !text.trim().is_empty() {
        out.push(Entry::Detail(kind, text.into(), at));
    }
}
fn has_input_diff(input: &Value) -> bool {
    input["old_string"].is_string()
        || input["oldString"].is_string()
        || input["patch"].is_string()
        || input["patchText"].is_string()
}
fn edit_diff(path: &str, before: &str, after: &str) -> String {
    let mut text = format!("--- {path}\n+++ {path}\n");
    for (prefix, value) in [("-", before), ("+", after)] {
        for line in value.lines() {
            text.push_str(prefix);
            text.push_str(line);
            text.push('\n');
        }
    }
    text
}
fn tool(
    id: &str,
    name: &str,
    input: &Value,
    at: Option<u64>,
    out: &mut Vec<Entry>,
    inputs: InputMode,
) {
    out.push(Entry::Tool {
        id: id.into(),
        name: name.into(),
        summary: summary(input),
        input: if input.is_null() {
            RecordedInput::None
        } else {
            match inputs {
                InputMode::Presence => RecordedInput::Present,
                InputMode::Full => RecordedInput::Json(input.clone()),
            }
        },
        at,
    });
    let plan = input["todos"]
        .as_array()
        .or_else(|| input["plan"].as_array());
    if let Some(plan) = plan {
        let text = plan
            .iter()
            .filter_map(|item| {
                let text = item["content"].as_str().or_else(|| item["step"].as_str())?;
                let status = item["status"].as_str().unwrap_or("pending");
                Some(format!("[{status}] {text}"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        detail(Detail::Plan, &text, at, out);
    }
    if let Some(questions) = input["questions"].as_array() {
        let text = questions
            .iter()
            .filter_map(|q| {
                let question = q["question"].as_str()?;
                let mut text = question.to_owned();
                for option in q["options"].as_array().into_iter().flatten() {
                    if let Some(label) = option["label"].as_str() {
                        text.push_str(&format!("\n- {label}"));
                        if let Some(description) = option["description"].as_str() {
                            text.push_str(&format!(": {description}"));
                        }
                    }
                }
                Some(text)
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        detail(Detail::Question, &text, at, out);
    }
    if let Some(patch) = input["patch"]
        .as_str()
        .or_else(|| input["patchText"].as_str())
    {
        detail(Detail::Diff, patch, at, out);
    } else if let Some(before) = input["old_string"]
        .as_str()
        .or_else(|| input["oldString"].as_str())
    {
        let after = input["new_string"]
            .as_str()
            .or_else(|| input["newString"].as_str())
            .unwrap_or("");
        let path = input["file_path"]
            .as_str()
            .or_else(|| input["filePath"].as_str())
            .unwrap_or("");
        detail(Detail::Diff, &edit_diff(path, before, after), at, out);
    } else if name.eq_ignore_ascii_case("write")
        && let Some(content) = input["content"].as_str()
    {
        let path = input["file_path"]
            .as_str()
            .or_else(|| input["filePath"].as_str())
            .unwrap_or("");
        detail(Detail::Diff, &edit_diff(path, "", content), at, out);
    }
}
/// Only recorded public fields: no inferred current status or decrypted reasoning.
fn status(
    v: &Value,
    at: Option<u64>,
    scope: StatusScope,
    reply_record: bool,
    out: &mut Vec<Entry>,
) {
    let mut fields = vec![];
    if let Some(model) = v["model"].as_str().or_else(|| v["model"]["id"].as_str()) {
        fields.push(("Model".into(), cap(&mask(model), SUMMARY).0));
    }
    if let Some(effort) = v["effort"]
        .as_str()
        .or_else(|| v["collaboration_mode"]["settings"]["reasoning_effort"].as_str())
    {
        fields.push(("Effort".into(), cap(&mask(effort), SUMMARY).0));
    }
    if let Some(variant) = v["model"]["variant"].as_str() {
        fields.push(("Variant".into(), cap(&mask(variant), SUMMARY).0));
    }
    for (usage, names) in [
        (
            &v["usage"],
            &[
                ("input_tokens", "Input"),
                ("output_tokens", "Output"),
                ("cache_read_input_tokens", "Cache read"),
                ("cache_creation_input_tokens", "Cache write"),
            ][..],
        ),
        (
            &v["tokens"],
            &[
                ("input", "Input"),
                ("output", "Output"),
                ("reasoning", "Reasoning"),
            ][..],
        ),
        (
            &v["info"]["last_token_usage"],
            &[
                ("input_tokens", "Input"),
                ("output_tokens", "Output"),
                ("reasoning_output_tokens", "Reasoning"),
                ("cached_input_tokens", "Cache read"),
            ][..],
        ),
    ] {
        for (key, label) in names {
            if let Some(n) = usage[key].as_u64() {
                fields.push((label.to_string(), format!("{n} tokens")));
            }
        }
    }
    if let Some(n) = v["info"]["model_context_window"].as_u64() {
        fields.push(("Context window".into(), format!("{n} tokens")));
    }
    for (key, label) in [
        ("primary", "Primary limit"),
        ("secondary", "Secondary limit"),
    ] {
        let limit = &v["rate_limits"][key];
        if let Some(n) = limit["used_percent"].as_f64() {
            let window = limit["window_minutes"]
                .as_u64()
                .map(|m| format!(" ({m} min window)"))
                .unwrap_or_default();
            fields.push((label.into(), format!("{n}% used{window}")));
        }
    }
    let public = |value: &Value| {
        value
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| cap(&mask(s), SUMMARY).0)
    };
    let reply = reply_record.then(|| ReplyMetadata {
        model: public(&v["model"]).or_else(|| public(&v["model"]["id"])),
        effort: public(&v["effort"])
            .or_else(|| public(&v["collaboration_mode"]["settings"]["reasoning_effort"]))
            .or_else(|| public(&v["model"]["variant"])),
    });
    let claude_tokens = v["usage"]["input_tokens"].as_u64().and_then(|input| {
        input
            .checked_add(v["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0))?
            .checked_add(
                v["usage"]["cache_creation_input_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            )
    });
    let used_tokens =
        claude_tokens.or_else(|| v["info"]["last_token_usage"]["total_tokens"].as_u64());
    let window_tokens = v["info"]["model_context_window"]
        .as_u64()
        .or_else(|| v["context_window"]["context_window_size"].as_u64())
        .filter(|n| *n > 0);
    let context = (reply_record || used_tokens.is_some() || window_tokens.is_some()).then_some(
        ContextStatus {
            used_tokens,
            window_tokens,
            percent_used: used_tokens
                .zip(window_tokens)
                .filter(|_| v["info"].is_object())
                .map(|(used, window)| codex_context_used(used, window)),
            observed_at: at,
        },
    );
    let limits = v["rate_limits"]
        .is_object()
        .then(|| usage::codex_limits(&v["rate_limits"], at));
    if !fields.is_empty() || reply.is_some() || context.is_some() || limits.is_some() {
        out.push(Entry::Status(
            scope,
            RecordedStatus {
                fields,
                at,
                reply,
                context,
                limits,
            },
        ));
    }
}
// Match Codex 0.167.0 TokenUsage::percent_of_context_window_remaining, including its baseline:
// https://github.com/openai/codex/blob/rust-v0.167.0/codex-rs/protocol/src/protocol.rs#L2479-L2521
fn codex_context_used(tokens: u64, window: u64) -> u8 {
    let baseline = 12_000;
    if window <= baseline {
        return 100;
    }
    let effective = window - baseline;
    let remaining = effective.saturating_sub(tokens.saturating_sub(baseline));
    100 - (remaining as f64 / effective as f64 * 100.0)
        .clamp(0.0, 100.0)
        .round() as u8
}
fn opencode_message(kind: &str, at: Option<u64>, v: &Value, out: &mut Vec<Entry>) {
    match kind {
        "user" => {
            if let Some(text) = v["text"].as_str().filter(|t| !injected(t)) {
                out.push(Entry::Person(text.into(), at));
            }
        }
        "assistant" => {
            for part in v["content"].as_array().into_iter().flatten() {
                opencode("assistant", at, part, out);
            }
            status(v, at, StatusScope::Current, true, out);
        }
        "compaction" => out.push(Entry::Note(COMPACTED.into(), at)),
        "model-switched" => status(v, at, StatusScope::Next, true, out),
        "idle" if v["error"]["message"].is_string() => out.push(Entry::Note(
            format!("Error: {}", v["error"]["message"].as_str().unwrap_or("")),
            at,
        )),
        _ => {}
    }
}
/// Text a harness puts in the person's place that the person did not write.
fn injected(text: &str) -> bool {
    let t = text.trim_start();
    t.is_empty()
        || [
            "<local-command",
            "<command-",
            "<system-reminder",
            "<INSTRUCTIONS>",
            "<environment_context>",
            "<user_instructions>",
            "# AGENTS.md instructions",
        ]
        .iter()
        .any(|p| t.starts_with(p))
}
/// A tool call in one line: its command, file or pattern, as the harness's own screen names it.
fn summary(input: &Value) -> String {
    for key in [
        "command",
        "cmd",
        "file_path",
        "filePath",
        "path",
        "pattern",
        "url",
        "query",
        "description",
        "prompt",
    ] {
        match &input[key] {
            Value::String(s) => return s.lines().next().unwrap_or("").into(),
            // Codex's shell takes an argv; the last word is the command line.
            Value::Array(a) => {
                if let Some(s) = a.last().and_then(Value::as_str) {
                    return s.lines().next().unwrap_or("").into();
                }
            }
            _ => {}
        }
    }
    String::new()
}

#[derive(PartialEq)]
enum CodeToken<'a> {
    Word(&'a str),
    Literal(Option<String>),
    Punct(u8),
}

// This is a display hint, not JavaScript evaluation. Dynamic values stay undisclosed.
fn code_mode_summary(script: &str) -> Option<(String, String)> {
    let mut tokens = Vec::new();
    let b = script.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && &b[i..i + 2] != b"*/" {
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            b'/' => {
                // Treat an ambiguous slash conservatively as a regex, never as tool code.
                i += 1;
                let mut class = false;
                while i < b.len() && b[i] != b'\n' {
                    match b[i] {
                        b'\\' => i += 1,
                        b'[' => class = true,
                        b']' => class = false,
                        b'/' if !class => {
                            i += 1;
                            break;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                tokens.push(CodeToken::Literal(None));
            }
            quote @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != quote {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                if i >= b.len() {
                    break;
                }
                tokens.push(CodeToken::Literal(code_literal(
                    &script[start + 1..i],
                    quote,
                )));
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => {
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'$')) {
                    i += 1;
                }
                tokens.push(CodeToken::Word(&script[start..i]));
            }
            c => {
                if !c.is_ascii_whitespace() {
                    tokens.push(CodeToken::Punct(c));
                }
                i += 1;
            }
        }
    }
    let calls = tokens
        .windows(4)
        .enumerate()
        .filter_map(|(i, t)| match t {
            [
                CodeToken::Word("tools"),
                CodeToken::Punct(b'.'),
                CodeToken::Word(name),
                CodeToken::Punct(b'('),
            ] => Some((i + 4, *name)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let &(arg, name) = calls.first()?;
    let mut input = serde_json::Map::new();
    if tokens.get(arg) == Some(&CodeToken::Punct(b'{')) {
        let mut depth = 0usize;
        for i in arg..tokens.len() {
            match &tokens[i] {
                CodeToken::Punct(b'{' | b'[' | b'(') => depth += 1,
                CodeToken::Punct(b'}' | b']' | b')') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                key if depth == 1 => {
                    let key = match key {
                        CodeToken::Word(k) => Some(*k),
                        CodeToken::Literal(Some(k)) => Some(k.as_str()),
                        _ => None,
                    };
                    if let (
                        Some(key),
                        Some(
                            [
                                CodeToken::Punct(b':'),
                                CodeToken::Literal(Some(value)),
                                CodeToken::Punct(b',' | b'}'),
                            ],
                        ),
                    ) = (key, tokens.get(i + 1..i + 4))
                    {
                        input.insert(key.into(), Value::String(value.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    let mut text = match tokens.get(arg) {
        Some(CodeToken::Literal(Some(s))) => s.lines().next().unwrap_or("").into(),
        _ => summary(&Value::Object(input)),
    };
    if calls.len() > 1 {
        text.push_str(&format!(" (+{} calls)", calls.len() - 1));
    }
    Some((name.into(), text))
}

fn code_literal(raw: &str, quote: u8) -> Option<String> {
    if quote == b'`' && raw.contains("${") {
        return None;
    }
    let mut json = String::from("\"");
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                '\'' => json.push('\''),
                '`' => json.push('`'),
                '\n' => {}
                c => {
                    json.push('\\');
                    json.push(c);
                }
            },
            '"' => json.push_str("\\\""),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            c => json.push(c),
        }
    }
    json.push('"');
    serde_json::from_str(&json).ok()
}
fn masked_json(value: &Value) -> Value {
    let raw = serde_json::to_string(value).expect("JSON value serialization");
    let mut spans = Vec::new();
    mask_spans(&raw, |span| spans.push(span));
    let b = raw.as_bytes();
    let (mut at, mut copied, mut span) = (0, 0, 0);
    let mut out = String::with_capacity(raw.len());
    // Mask complete JSON scalars so a key spanning array elements cannot leave its body
    // behind, while the disclosure remains valid JSON with its original structure.
    while at < b.len() {
        if matches!(b[at], b'{' | b'}' | b'[' | b']' | b',' | b':' | b' ') {
            at += 1;
            continue;
        }
        let start = at;
        if b[at] == b'"' {
            at += 1;
            while at < b.len() {
                match b[at] {
                    b'\\' => at += 2,
                    b'"' => {
                        at += 1;
                        break;
                    }
                    _ => at += 1,
                }
            }
        } else {
            while at < b.len() && !matches!(b[at], b',' | b'}' | b']') {
                at += 1;
            }
        }
        while spans.get(span).is_some_and(|s| s.end <= start) {
            span += 1;
        }
        if spans.get(span).is_some_and(|s| s.start < at) {
            out.push_str(&raw[copied..start]);
            out.push_str("\"…[masked]\"");
            copied = at;
        }
    }
    out.push_str(&raw[copied..]);
    masked_json_strings(&serde_json::from_str(&out).expect("masked JSON scalars"))
}
fn masked_json_strings(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(mask(s)),
        Value::Array(values) => Value::Array(values.iter().map(masked_json_strings).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (mask(k), masked_json_strings(v)))
                .collect(),
        ),
        _ => value.clone(),
    }
}
/// Key-shaped values hidden before text leaves the server, with no way to show them (the pane
/// is where raw output is read): known token prefixes, private key blocks, and a long value given
/// to a name that ends in key, token, secret or password.
#[derive(Clone, Copy)]
enum MaskKind {
    Token(usize),
    Jwt,
    Pem,
    Bearer,
    Authorization,
    Url,
    Named,
}
struct MaskRule {
    prefix: &'static [u8],
    fold: bool,
    kind: MaskKind,
}
const MASK_RULES: &[MaskRule] = &[
    MaskRule {
        prefix: b"sk-ant-",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"sk-proj-",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"github_pat_",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"ghp_",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"gho_",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"ghs_",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"ghu_",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"xoxb-",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"xoxp-",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"xoxa-",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"xoxs-",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"AKIA",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"AIza",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"sk_live_",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"glpat-",
        fold: false,
        kind: MaskKind::Token(16),
    },
    MaskRule {
        prefix: b"sk-",
        fold: false,
        kind: MaskKind::Token(20),
    },
    MaskRule {
        prefix: b"eyJ",
        fold: false,
        kind: MaskKind::Jwt,
    },
    MaskRule {
        prefix: b"BEGIN ",
        fold: true,
        kind: MaskKind::Pem,
    },
    MaskRule {
        prefix: b"Bearer ",
        fold: true,
        kind: MaskKind::Bearer,
    },
    MaskRule {
        prefix: b"Basic ",
        fold: true,
        kind: MaskKind::Bearer,
    },
    MaskRule {
        prefix: b"Authorization:",
        fold: true,
        kind: MaskKind::Authorization,
    },
    MaskRule {
        prefix: b"://",
        fold: false,
        kind: MaskKind::Url,
    },
    MaskRule {
        prefix: b"=",
        fold: false,
        kind: MaskKind::Named,
    },
    MaskRule {
        prefix: b":",
        fold: false,
        kind: MaskKind::Named,
    },
];
const fn mask_buckets() -> [u64; 256] {
    assert!(MASK_RULES.len() <= 64);
    let mut buckets = [0; 256];
    let mut i = 0;
    while i < MASK_RULES.len() {
        let first = MASK_RULES[i].prefix[0];
        buckets[first as usize] |= 1 << i;
        if MASK_RULES[i].fold {
            buckets[first.to_ascii_lowercase() as usize] |= 1 << i;
            buckets[first.to_ascii_uppercase() as usize] |= 1 << i;
        }
        i += 1;
    }
    buckets
}
const MASK_BUCKETS: [u64; 256] = mask_buckets();
#[derive(Clone, Copy)]
enum MaskRun {
    Word,
    Value,
    Bearer,
    Jwt,
}
fn mask_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')
}
fn mask_run_byte(c: u8, kind: MaskRun) -> bool {
    mask_word(c)
        || match kind {
            MaskRun::Word => false,
            MaskRun::Value => matches!(c, b'+' | b'/' | b'=' | b'.'),
            MaskRun::Bearer => matches!(c, b'+' | b'/' | b'=' | b'.' | b'~'),
            MaskRun::Jwt => c == b'.',
        }
}
#[derive(Default)]
struct MaskRunCache {
    start: usize,
    end: usize,
}
impl MaskRunCache {
    fn end(&mut self, b: &[u8], from: usize, kind: MaskRun) -> usize {
        if from < self.start || from >= self.end {
            self.start = from;
            self.end = from;
            while self.end < b.len() && mask_run_byte(b[self.end], kind) {
                self.end += 1;
            }
        }
        self.end
    }
}
#[derive(Default)]
struct MaskJwtCache {
    start: usize,
    end: usize,
    first: Option<usize>,
    second: Option<usize>,
}
impl MaskJwtCache {
    fn dot(b: &[u8], from: usize, end: usize) -> Option<usize> {
        b[from..end]
            .iter()
            .position(|c| *c == b'.')
            .map(|n| from + n)
    }
    fn end(&mut self, b: &[u8], from: usize) -> Option<usize> {
        if from < self.start || from >= self.end {
            self.start = from;
            self.end = from;
            while self.end < b.len() && mask_run_byte(b[self.end], MaskRun::Jwt) {
                self.end += 1;
            }
            self.first = Self::dot(b, from, self.end);
            self.second = self.first.and_then(|dot| Self::dot(b, dot + 1, self.end));
        }
        while self.first.is_some_and(|dot| dot < from) {
            self.first = self.second;
            self.second = self.first.and_then(|dot| Self::dot(b, dot + 1, self.end));
        }
        (self.end - from >= 30 && self.second.is_some()).then_some(self.end)
    }
}
fn mask_boundary(b: &[u8], at: usize) -> bool {
    at == 0
        || !b[at - 1].is_ascii_alphanumeric()
        || at >= 2 && b[at - 2] == b'\\' && matches!(b[at - 1], b'n' | b'r' | b't')
}
fn private_key_word(b: &[u8], from: usize) -> Option<usize> {
    let mut end = (from + 64).min(b.len());
    for i in from..end {
        if matches!(b[i], b'\r' | b'\n')
            || b[i..].starts_with(b"\\n")
            || b[i..].starts_with(b"\\r")
            || b[i..].starts_with(b"-----")
        {
            end = i;
            break;
        }
    }
    b[from..end]
        .windows(b"PRIVATE KEY".len())
        .position(|word| word.eq_ignore_ascii_case(b"PRIVATE KEY"))
        .map(|n| from + n + b"PRIVATE KEY".len())
}
fn private_key_end(text: &str, from: usize) -> Option<(usize, usize)> {
    let b = text.as_bytes();
    let mut cursor = from;
    while let Some(offset) = b[cursor..].iter().position(|c| matches!(c, b'E' | b'e')) {
        let at = cursor + offset;
        cursor = at + 1;
        if mask_boundary(b, at)
            && b.get(at..at + 4)
                .is_some_and(|word| word.eq_ignore_ascii_case(b"END "))
            && let Some(mut end) = private_key_word(b, at + 4)
        {
            if b.get(end..end + 6)
                .is_some_and(|word| word.eq_ignore_ascii_case(b" BLOCK"))
            {
                end += 6;
            }
            while end < b.len() && b[end] == b'-' {
                end += 1;
            }
            return Some((at, end));
        }
    }
    None
}
#[derive(Default)]
struct MaskEndCache {
    valid: bool,
    marker: usize,
    end: usize,
}
impl MaskEndCache {
    fn get(
        &mut self,
        from: usize,
        len: usize,
        find: impl FnOnce(usize) -> Option<(usize, usize)>,
    ) -> usize {
        if !self.valid || from > self.marker {
            let (marker, end) = find(from).unwrap_or((len, len));
            self.valid = true;
            self.marker = marker;
            self.end = end;
        }
        self.end
    }
}
#[derive(Default)]
struct MaskLegacyLine {
    valid: bool,
    end: usize,
    last_key: Option<usize>,
}
impl MaskLegacyLine {
    fn end(&mut self, text: &str, at: usize, ends: &mut MaskEndCache) -> Option<usize> {
        let b = text.as_bytes();
        if at < 5 || &b[at - 5..at] != b"-----" || !b[at..].starts_with(b"BEGIN ") {
            return None;
        }
        if !self.valid || at >= self.end {
            self.valid = true;
            self.end = text[at..].find('\n').map_or(text.len(), |n| at + n);
            self.last_key = text[at..self.end].rfind("PRIVATE KEY").map(|n| at + n);
        }
        if self.end == text.len() || !self.last_key.is_some_and(|key| key >= at) {
            return None;
        }
        let end = ends.get(at, text.len(), |from| {
            text[from..].find("-----END ").map(|n| {
                let marker = from + n;
                (
                    marker,
                    text[marker..].find('\n').map_or(text.len(), |n| marker + n),
                )
            })
        });
        (end > self.end).then_some(end)
    }
}
fn mask_value_start(b: &[u8], mut from: usize) -> usize {
    while from < b.len() && matches!(b[from], b' ' | b'\t' | b'"' | b'\'' | b'\\') {
        from += 1;
    }
    from
}
fn mask_spans(text: &str, mut hide: impl FnMut(std::ops::Range<usize>)) {
    let b = text.as_bytes();
    let mut cursor = 0;
    let (mut word, mut value, mut bearer, mut jwt) = (
        MaskRunCache::default(),
        MaskRunCache::default(),
        MaskRunCache::default(),
        MaskJwtCache::default(),
    );
    let (mut pem_end, mut legacy_end, mut legacy_line) = (
        MaskEndCache::default(),
        MaskEndCache::default(),
        MaskLegacyLine::default(),
    );
    let mut pending: Option<std::ops::Range<usize>> = None;
    while let Some(offset) = b[cursor..]
        .iter()
        .position(|c| MASK_BUCKETS[*c as usize] != 0)
    {
        let at = cursor + offset;
        cursor = at + 1;
        let mut rules = MASK_BUCKETS[b[at] as usize];
        while rules != 0 {
            let rule = &MASK_RULES[rules.trailing_zeros() as usize];
            rules &= rules - 1;
            let from = at + rule.prefix.len();
            if !b.get(at..from).is_some_and(|got| {
                if rule.fold {
                    got.eq_ignore_ascii_case(rule.prefix)
                } else {
                    got == rule.prefix
                }
            }) {
                continue;
            }
            cursor = cursor.max(from);
            let span = match rule.kind {
                MaskKind::Token(min) => {
                    let end = word.end(b, from, MaskRun::Word);
                    (end - from >= min).then_some(from..end)
                }
                MaskKind::Jwt => jwt.end(b, at).map(|end| at + 3..end),
                MaskKind::Bearer => {
                    let from = mask_value_start(b, from);
                    let end = bearer.end(b, from, MaskRun::Bearer);
                    (end - from >= 16).then_some(from..end)
                }
                MaskKind::Authorization => {
                    let mut from = mask_value_start(b, from);
                    for scheme in [b"Bearer ".as_slice(), b"Basic ".as_slice()] {
                        if b.get(from..from + scheme.len())
                            .is_some_and(|got| got.eq_ignore_ascii_case(scheme))
                        {
                            from = mask_value_start(b, from + scheme.len());
                            break;
                        }
                    }
                    let end = bearer.end(b, from, MaskRun::Bearer);
                    (end - from >= 16).then_some(from..end)
                }
                MaskKind::Url => {
                    let stop = b[from..]
                        .iter()
                        .position(|c| matches!(c, b'/' | b'@' | b' ' | b'\n' | b'"' | b'\''))
                        .map_or(b.len(), |n| from + n);
                    // Hide the user-info together so spans remain ordered even when its user
                    // name contains another secret pattern. Main already hides its password.
                    (stop < b.len()
                        && b[stop] == b'@'
                        && b[from..stop]
                            .iter()
                            .position(|c| *c == b':')
                            .is_some_and(|colon| from + colon + 1 < stop))
                    .then_some(from..stop)
                }
                MaskKind::Named => {
                    let mut end_name = at;
                    while end_name > 0 && matches!(b[end_name - 1], b' ' | b'"' | b'\'' | b'\\') {
                        end_name -= 1;
                    }
                    let start = (0..end_name)
                        .rev()
                        .find(|i| !mask_word(b[*i]))
                        .map_or(0, |i| i + 1);
                    let name = &b[start..end_name];
                    if [
                        b"key".as_slice(),
                        b"token",
                        b"secret",
                        b"password",
                        b"passwd",
                        b"pwd",
                    ]
                    .iter()
                    .any(|suffix| {
                        name.len() >= suffix.len()
                            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
                    }) {
                        let from = mask_value_start(b, from);
                        let end = value.end(b, from, MaskRun::Value);
                        (end - from >= 16).then_some(from..end)
                    } else {
                        None
                    }
                }
                MaskKind::Pem => {
                    if !mask_boundary(b, at) {
                        None
                    } else {
                        // The bounded prefix handles malformed and escaped headers. The cached
                        // compatibility span retains every byte hidden by main's older reader.
                        let old_end = legacy_line.end(text, at, &mut legacy_end);
                        let new_end = private_key_word(b, from).map(|_| {
                            pem_end.get(from, b.len(), |from| private_key_end(text, from))
                        });
                        old_end.into_iter().chain(new_end).max().map(|end| at..end)
                    }
                }
            };
            if let Some(span) = span {
                if let Some(old) = pending.take() {
                    if span.start <= old.end {
                        pending = Some(old.start.min(span.start)..old.end.max(span.end));
                    } else {
                        hide(old);
                        pending = Some(span);
                    }
                } else {
                    pending = Some(span);
                }
                break;
            }
        }
    }
    if let Some(span) = pending {
        hide(span);
    }
}
pub(crate) fn mask(text: &str) -> String {
    let (mut out, mut copied) = (String::with_capacity(text.len()), 0);
    mask_spans(text, |span| {
        out.push_str(&text[copied..span.start]);
        out.push_str("…[masked]");
        copied = span.end;
    });
    out.push_str(&text[copied..]);
    out
}
type Shared = std::sync::Arc<std::sync::Mutex<Read>>;
/// Transcripts read so far, shared by every page that reads them. Each has its own lock, so a long
/// first read holds up only pages of that transcript; past `max_bytes` or `max_count` the least
/// recently used are dropped, never the one just read.
pub(crate) struct Cache {
    slots: std::collections::HashMap<String, (Shared, u64, usize)>,
    tick: u64,
    max_bytes: usize,
    max_count: usize,
}
impl Cache {
    pub(crate) fn new(max_bytes: usize, max_count: usize) -> Self {
        Cache {
            slots: Default::default(),
            tick: 0,
            max_bytes,
            max_count,
        }
    }
    pub(crate) fn slot(&mut self, key: &str) -> Shared {
        if !self.slots.contains_key(key)
            && self.slots.len() >= self.max_count
            && let Some(oldest) = self
                .slots
                .iter()
                .min_by_key(|(_, slot)| slot.1)
                .map(|(key, _)| key.clone())
        {
            self.slots.remove(&oldest);
        }
        self.tick += 1;
        let slot = self
            .slots
            .entry(key.into())
            .or_insert_with(|| (Shared::default(), 0, 0));
        slot.1 = self.tick;
        slot.0.clone()
    }
    /// The transcript read under `key` now holds about `bytes`; drop others past the bounds.
    pub(crate) fn settle(&mut self, key: &str, bytes: usize) {
        if let Some(slot) = self.slots.get_mut(key) {
            slot.2 = bytes;
        }
        while self.slots.len() > self.max_count
            || self.slots.values().map(|s| s.2).sum::<usize>() > self.max_bytes
        {
            let Some(oldest) = self
                .slots
                .iter()
                .filter(|(k, _)| k.as_str() != key)
                .min_by_key(|(_, s)| s.1)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.slots.remove(&oldest);
        }
    }
    #[cfg(test)]
    fn keys(&self) -> Vec<String> {
        self.slots.keys().cloned().collect()
    }
}
fn entry_bytes(e: &Entry) -> usize {
    match e {
        Entry::Status(_, status) => status.bytes(),
        Entry::Person(t, _) | Entry::Agent(t, _) | Entry::Note(t, _) | Entry::Detail(_, t, _) => {
            t.len()
        }
        Entry::Tool {
            id,
            name,
            summary,
            input,
            ..
        } => id.len() + name.len() + summary.len() + input.bytes(),
        Entry::Result { id, text, .. } => id.len() + text.len().min(KEEP),
    }
}
/// Entries into turns: a person message or a note each start one; the agent's text and tool calls
/// gather into one turn until the next; a result goes to its call in that turn.
pub(crate) fn turns(entries: &[Entry]) -> Vec<Raw> {
    let mut raws: Vec<Raw> = vec![];
    let mut status = StatusState::default();
    let agent = |raws: &mut Vec<Raw>, at: Option<u64>| {
        if raws.last().is_none_or(|r| r.role != Role::Agent) {
            raws.push(Raw {
                role: Role::Agent,
                at,
                parts: vec![],
                status: None,
            });
        }
    };
    for e in entries {
        match e {
            Entry::Person(t, at) => raws.push(Raw {
                role: Role::Person,
                at: *at,
                parts: vec![Part::Text(t.clone())],
                status: None,
            }),
            Entry::Note(t, at) => raws.push(Raw {
                role: Role::Note,
                at: *at,
                parts: vec![Part::Text(t.clone())],
                status: None,
            }),
            Entry::Status(scope, update) => {
                status.observe(*scope, update);
                if *scope == StatusScope::Current
                    && let Some(raw) = raws.last_mut().filter(|r| r.role == Role::Agent)
                    && let Some(footer) = status.take(false)
                {
                    raw.status = Some(footer);
                }
            }
            Entry::Agent(t, at) => {
                agent(&mut raws, *at);
                if let Some(footer) = status.take(true) {
                    raws.last_mut().unwrap().status = Some(footer);
                }
                raws.last_mut().unwrap().parts.push(Part::Text(t.clone()));
            }
            Entry::Detail(kind, text, at) => {
                agent(&mut raws, *at);
                if let Some(footer) = status.take(true) {
                    raws.last_mut().unwrap().status = Some(footer);
                }
                raws.last_mut()
                    .unwrap()
                    .parts
                    .push(Part::Detail(*kind, text.clone(), *at));
            }
            Entry::Tool {
                id,
                name,
                summary,
                input,
                at,
            } => {
                agent(&mut raws, *at);
                if let Some(footer) = status.take(true) {
                    raws.last_mut().unwrap().status = Some(footer);
                }
                raws.last_mut().unwrap().parts.push(Part::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: summary.clone(),
                    input: input.clone(),
                    result: None,
                    failed: false,
                });
            }
            Entry::Result { id, text, failed } => {
                if let Some(Part::Tool {
                    result, failed: f, ..
                }) = raws
                    .last_mut()
                    .filter(|r| r.role == Role::Agent)
                    .and_then(|r| {
                        r.parts
                            .iter_mut()
                            .rev()
                            .find(|p| matches!(p, Part::Tool { id: i, .. } if i == id))
                    })
                {
                    *result = Some(text.clone());
                    *f = *failed;
                }
            }
        }
    }
    raws
}
fn cap(s: &str, n: usize) -> (String, bool) {
    if s.chars().count() <= n {
        (s.into(), false)
    } else {
        (s.chars().take(n).collect::<String>() + "…", true)
    }
}
fn result_preview(text: &str) -> (String, bool) {
    let end = text
        .char_indices()
        .nth(RESULT + 4096)
        .map_or(text.len(), |(at, _)| at);
    let truncated = end < text.len();
    let (text, more) = cap(&mask(&text[..end]), RESULT);
    (text, more || truncated)
}
/// A part as the page gets it: Markdown rendered as the memory page renders it (raw HTML and
/// images become text; the page sanitizes again), tool output capped.
fn block(p: &Part) -> Block {
    match p {
        Part::Detail(detail, text, at) => {
            let lazy = *detail == Detail::Reasoning;
            Block::Detail {
                detail: *detail,
                text: if lazy {
                    String::new()
                } else {
                    cap(&mask(text), TEXT).0
                },
                at: *at,
                more: lazy,
                revision: lazy.then(|| reasoning_revision(text)),
            }
        }
        Part::Text(t) => {
            let t = cap(&mask(t), TEXT).0;
            Block::Text {
                attachments: vec![],
                html: mdv::to_html_with_image_policy(
                    &mdv::parse(&t),
                    &t,
                    &mdv::LinkMap {
                        file_paths: true,
                        rewrite: &|dest| {
                            let local = dest
                                .get(..5)
                                .is_some_and(|s| s.eq_ignore_ascii_case("file:"));
                            if local {
                                let path = &dest[5..];
                                let path = path
                                    .strip_prefix("//localhost/")
                                    .map(|p| format!("/{p}"))
                                    .or_else(|| path.strip_prefix("///").map(|p| format!("/{p}")))
                                    .or_else(|| {
                                        (path.starts_with('/') && !path.starts_with("//"))
                                            .then(|| path.to_owned())
                                    });
                                return path.unwrap_or_else(|| dest.to_owned());
                            }
                            dest.to_owned()
                        },
                    },
                    &|_| mdv::ImageDest::Text,
                ),
            }
        }
        Part::Tool {
            id,
            name,
            summary,
            input,
            result,
            failed,
        } => {
            let (result, more) = result.as_deref().map_or((None, false), |r| {
                let (r, more) = result_preview(r);
                (Some(r), more)
            });
            Block::Tool {
                id: id.clone(),
                name: name.clone(),
                summary: cap(&mask(summary), SUMMARY).0,
                input: input.present(),
                result,
                more,
                failed: *failed,
            }
        }
    }
}
/// The turns between two places, a place being a turn and a part of it: from `low` up to `high`
/// (its parts before `high.1`, or none), filled from the newest end with at most `most` parts of
/// a turn and a megabyte in all. With `most: None`, keep whole turns for callers without part
/// cursors, allowing one oversized turn. A turn cut short is the oldest one sent; the place the
/// reply begins at comes back with it, for the page to ask for what is before.
pub(crate) fn window(
    raws: &[Raw],
    low: (usize, usize),
    high: (usize, usize),
    most: Option<usize>,
) -> (Vec<Turn>, (usize, usize)) {
    window_from(
        raws.len(),
        low,
        high,
        most,
        |index| {
            let raw = &raws[index];
            Ok((raw.role, raw.at, raw.parts.len(), raw.status.clone()))
        },
        |index, part| Ok(block(&raws[index].parts[part])),
    )
    .expect("rendering resident turns performs no I/O")
}
fn window_from(
    total: usize,
    low: (usize, usize),
    high: (usize, usize),
    most: Option<usize>,
    mut meta: impl FnMut(usize) -> anyhow::Result<(Role, Option<u64>, usize, Option<RecordedStatus>)>,
    mut render: impl FnMut(usize, usize) -> anyhow::Result<Block>,
) -> anyhow::Result<(Vec<Turn>, (usize, usize))> {
    let (mut turns, mut used, mut count, mut start) = (vec![], 0, 0, high);
    let top = high.0.saturating_add(usize::from(high.1 > 0)).min(total);
    for index in (low.0..top).rev() {
        let (role, at, parts, status) = meta(index)?;
        let end = if index == high.0 { high.1 } else { parts }.min(parts);
        let floor = if index == low.0 { low.1.min(end) } else { 0 };
        let (mut first, mut blocks, mut bytes, mut base_parts) = (
            end,
            vec![],
            status
                .as_ref()
                .map_or(0, |s| serde_json::to_vec(s).map_or(0, |v| v.len())),
            0,
        );
        while first > floor {
            let b = render(index, first - 1)?;
            let base = !matches!(b, Block::Detail { .. });
            if base && base_parts >= most.unwrap_or(usize::MAX)
                || most.is_some() && count + blocks.len() >= PAGE_PARTS
            {
                break;
            }
            let size = serde_json::to_vec(&b).map_or(0, |v| v.len());
            if most.is_some() && used + bytes > 0 && used + bytes + size > BUDGET {
                break;
            }
            (bytes, first) = (bytes + size, first - 1);
            base_parts += usize::from(base);
            blocks.push(b);
        }
        if first == end && end > floor {
            break;
        }
        if most.is_none() && !turns.is_empty() && used + bytes > BUDGET {
            break;
        }
        used += bytes;
        count += blocks.len();
        blocks.reverse();
        turns.push(Turn {
            index,
            role,
            at,
            first,
            parts,
            blocks,
            status,
            request: None,
        });
        start = (index, first);
        if first > floor || most.is_some() && count >= PAGE_PARTS {
            break;
        }
    }
    turns.reverse();
    Ok((turns, start))
}
/// Read forward from an exact turn/part cursor, including the beginning of a long first answer.
fn window_after(
    total: usize,
    low: (usize, usize),
    limit: usize,
    most: Option<usize>,
    mut meta: impl FnMut(usize) -> anyhow::Result<(Role, Option<u64>, usize, Option<RecordedStatus>)>,
    mut render: impl FnMut(usize, usize) -> anyhow::Result<Block>,
) -> anyhow::Result<(Vec<Turn>, (usize, usize))> {
    let (mut turns, mut used, mut count) = (vec![], 0, 0);
    let start = (low.0.min(total), low.1);
    for index in start.0..start.0.saturating_add(limit).min(total) {
        let (role, at, parts, status) = meta(index)?;
        let first = if index == start.0 {
            start.1.min(parts)
        } else {
            0
        };
        let (mut blocks, mut base_parts, mut bytes) = (
            vec![],
            0,
            status
                .as_ref()
                .map_or(0, |s| serde_json::to_vec(s).map_or(0, |v| v.len())),
        );
        for part in first..parts {
            let b = render(index, part)?;
            let base = !matches!(b, Block::Detail { .. });
            let size = serde_json::to_vec(&b).map_or(0, |v| v.len());
            if base && base_parts >= most.unwrap_or(usize::MAX)
                || most.is_some() && count + blocks.len() >= PAGE_PARTS
                || most.is_some() && used + bytes > 0 && used + bytes + size > BUDGET
            {
                break;
            }
            bytes += size;
            base_parts += usize::from(base);
            blocks.push(b);
        }
        let complete = first + blocks.len() == parts;
        if blocks.is_empty() && first < parts {
            break;
        }
        if most.is_none() && !turns.is_empty() && used + bytes > BUDGET {
            break;
        }
        used += bytes;
        count += blocks.len();
        turns.push(Turn {
            index,
            role,
            at,
            first,
            parts,
            blocks,
            status,
            request: None,
        });
        if !complete || most.is_some() && count >= PAGE_PARTS {
            break;
        }
    }
    Ok((turns, start))
}
/// A person turn is a request unless its first text, as the page shows it, begins with a relayed
/// `[from …]` header. The owner decides this once and sends it with each person turn (`request`);
/// the page and the lookup below both use that answer. Rendering decides, not the raw prefix:
/// `[from scratch](url) explain` shows as a link, `**[from helper]**` shows the header.
fn is_person_request(first_text: Option<&str>) -> bool {
    let Some(text) = first_text else {
        return false;
    };
    let text = text.trim_start();
    // Only text that can show the marker once rendered is worth rendering.
    let head = text
        .char_indices()
        .nth(64)
        .map_or(text, |(end, _)| &text[..end]);
    if !head.contains("[from ") {
        return true;
    }
    match block(&Part::Text(text.to_owned())) {
        Block::Text { html, .. } => !rendered_head(&html).trim_start().starts_with("[from "),
        _ => true,
    }
}
/// The first characters a browser would show for rendered Markdown: tags dropped, entities decoded.
fn rendered_head(html: &str) -> String {
    const HEAD: usize = 96;
    let (mut out, mut chars) = (String::new(), html.chars());
    while out.chars().count() < HEAD {
        match chars.next() {
            None => break,
            Some('<') => {
                for c in chars.by_ref() {
                    if c == '>' {
                        break;
                    }
                }
            }
            Some('&') => {
                let mut name = String::new();
                for c in chars.by_ref() {
                    if c == ';' || name.len() > 8 {
                        break;
                    }
                    name.push(c);
                }
                out.push(match name.as_str() {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => '\u{a0}',
                    n => n
                        .strip_prefix("#x")
                        .or_else(|| n.strip_prefix("#X"))
                        .and_then(|h| u32::from_str_radix(h, 16).ok())
                        .or_else(|| n.strip_prefix('#').and_then(|d| d.parse().ok()))
                        .and_then(char::from_u32)
                        .unwrap_or('\u{fffd}'),
                });
            }
            Some(c) => out.push(c),
        }
    }
    out
}
/// The nearest person request before (`previous`) or after a place, a place being a turn and a
/// part of it. A turn is before the place when its first part is: any earlier turn, or the place's
/// own turn once part `place.1 > 0` has started. A turn is after it when none of it is before.
/// The cost is the turns passed over, one metadata row each, never their parts.
fn nearest_request(
    total: usize,
    place: (usize, usize),
    previous: bool,
    mut role: impl FnMut(usize) -> anyhow::Result<Role>,
    mut first_text: impl FnMut(usize) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Option<usize>> {
    let mut candidate = |index: usize| -> anyhow::Result<bool> {
        Ok(role(index)? == Role::Person && is_person_request(first_text(index)?.as_deref()))
    };
    if previous {
        let end = place.0.saturating_add(usize::from(place.1 > 0)).min(total);
        for index in (0..end).rev() {
            if candidate(index)? {
                return Ok(Some(index));
            }
        }
    } else {
        // The place's own turn is next only when none of it is before the place.
        let from = place.0.saturating_add(usize::from(place.1 > 0));
        for index in from..total {
            if candidate(index)? {
                return Ok(Some(index));
            }
        }
    }
    Ok(None)
}
fn reasoning_revision(text: &str) -> String {
    format!("{:016x}", Indexed::tool_hash(&mask(text)))
}
fn reasoning_text(part: &Part, revision: &str) -> Option<String> {
    match part {
        Part::Detail(Detail::Reasoning, text, _) if reasoning_revision(text) == revision => {
            Some(cap(&mask(text), TEXT).0)
        }
        _ => None,
    }
}
/// The whole of one tool's result, for the page's "more".
#[cfg(test)]
pub(crate) fn tool_result(raws: &[Raw], turn: usize, id: &str) -> Option<String> {
    raws.get(turn)?
        .parts
        .iter()
        .find_map(|p| result_text(p, id))
}
fn result_text(part: &Part, id: &str) -> Option<String> {
    match part {
        Part::Tool { id: i, result, .. } if i == id => result.as_deref().map(mask),
        _ => None,
    }
}
/// The longest record parsed, the most of one tool result kept (what "more" can show), and the
/// most one OpenCode query may print.
const MAX_LINE: usize = 1024 * 1024;
const KEEP: usize = 64 * 1024;
const MAX_READ: u64 = 64 * 1024 * 1024;
/// Offsets live on disk too: a conversation with millions of tiny parts must not grow the heap.
/// The anonymous files disappear when the last cache reader drops them. Plain transcripts remain
/// the source; compressed transcripts retain only a bounded window of normalized records.
const ROLE_MASK: u64 = 0b11;
const HAS_TIMESTAMP: u64 = 1 << 2;
const HOT_BYTES: usize = 16 * 1024 * 1024;
struct IndexLease;
static INDEX_READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
impl IndexLease {
    fn acquire() -> anyhow::Result<Self> {
        use std::sync::atomic::Ordering;
        INDEX_READERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < 32).then_some(n + 1)
            })
            .map_err(|_| anyhow::anyhow!("too many live transcript indexes (32)"))?;
        Ok(Self)
    }
}
impl Drop for IndexLease {
    fn drop(&mut self) {
        INDEX_READERS.fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

struct Indexed {
    _lease: IndexLease,
    source: std::fs::File,
    compressed: bool,
    snapshot: Option<std::sync::Arc<storage::Snapshot>>,
    hot: std::sync::Mutex<Hot>,
    turns: Rows<4>,
    parts: Rows<7>,
    footers: Rows<2>,
    status_file: std::fs::File,
    status_len: u64,
    footer_dirty: bool,
    status: StatusState,
    last_tool: Option<(u64, String)>,
    total: usize,
    count: u64,
    last: [u64; 4],
    _directory: std::sync::Arc<storage::Directory>,
}

mod storage {
    use std::{
        collections::VecDeque,
        fs::File,
        io::{self, BufWriter, Write},
        path::{Path, PathBuf},
        sync::{
            Arc, LazyLock, Mutex, Weak,
            atomic::{AtomicU64, Ordering},
        },
    };

    const GIB: u64 = 1024 * 1024 * 1024;
    const MAX_BYTES: u64 = 2 * GIB;
    const MAX_FILES: usize = 2;

    pub(super) struct Directory {
        path: PathBuf,
        owned: bool,
    }
    impl Directory {
        pub(super) fn new(state: &Path) -> io::Result<Arc<Self>> {
            Self::select(
                state,
                std::env::var_os("PCTL_TRANSCRIPT_SCRATCH_DIR")
                    .map(PathBuf::from)
                    .as_deref(),
            )
        }
        fn select(state: &Path, configured: Option<&Path>) -> io::Result<Arc<Self>> {
            let network = filesystem(state)?.1;
            let temporary = std::env::temp_dir();
            let candidates = [
                configured,
                network.then_some(temporary.as_path()),
                network.then_some(Path::new("/tmp")),
            ];
            for root in candidates.into_iter().flatten() {
                if let Some(directory) = Self::local(root) {
                    return Ok(directory);
                }
            }
            Ok(Arc::new(Self {
                path: state.into(),
                owned: false,
            }))
        }
        fn local(root: &Path) -> Option<Arc<Self>> {
            use std::os::unix::fs::DirBuilderExt;
            if !filesystem(root).is_ok_and(|(_, nfs)| !nfs) {
                return None;
            }
            let path = root.join(format!("pctl-transcript-{}", uuid::Uuid::new_v4()));
            std::fs::DirBuilder::new().mode(0o700).create(&path).ok()?;
            Some(Arc::new(Self { path, owned: true }))
        }
        pub(super) fn for_anonymous() -> Option<Arc<Self>> {
            [std::env::temp_dir(), PathBuf::from("/tmp")]
                .into_iter()
                .find(|root| filesystem(root).is_ok_and(|(_, network)| !network))
                .map(|path| Arc::new(Self { path, owned: false }))
        }
        pub(super) fn for_full_index() -> Option<Arc<Self>> {
            Self::local(&std::env::temp_dir()).or_else(|| Self::local(Path::new("/tmp")))
        }
        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            if self.owned {
                let _ = std::fs::remove_dir(&self.path);
            }
        }
    }

    fn filesystem(path: &Path) -> io::Result<(u64, bool)> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let mut space = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        let mut kind = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the path is NUL-terminated and both output pointers refer to writable structs.
        if unsafe { libc::statvfs(path.as_ptr(), space.as_mut_ptr()) } != 0
            // SAFETY: as above; statfs writes the filesystem information only on success.
            || unsafe { libc::statfs(path.as_ptr(), kind.as_mut_ptr()) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both calls above succeeded and initialized their output structs.
        let (space, kind) = unsafe { (space.assume_init(), kind.assume_init()) };
        #[cfg(target_os = "linux")]
        let nfs = kind.f_type == 0x6969;
        #[cfg(target_os = "macos")]
        let nfs = kind
            .f_fstypename
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .eq(b"nfs".iter().copied());
        #[cfg(target_os = "macos")]
        let available = u64::from(space.f_bavail);
        #[cfg(target_os = "linux")]
        let available = space.f_bavail;
        Ok((available.saturating_mul(space.f_frsize), nfs))
    }

    fn room(available: u64, written: u64, decoded: u64) -> bool {
        available.saturating_sub(decoded.saturating_sub(written))
            > GIB.max(decoded.saturating_mul(2))
    }

    pub(super) struct Snapshot {
        file: Mutex<Option<File>>,
        bytes: AtomicU64,
        // Files are unlinked immediately; retain the private local directory through the last reader.
        directory: Arc<Directory>,
    }
    impl Snapshot {
        fn close(&self) {
            self.file.lock().unwrap_or_else(|e| e.into_inner()).take();
            self.bytes.store(0, Ordering::Release);
        }
        pub(super) fn read(&self, bytes: &mut [u8], offset: u64) -> bool {
            use std::os::unix::fs::FileExt;
            self.file
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|file| file.read_exact_at(bytes, offset).is_ok())
        }
    }

    #[derive(Default)]
    struct Pool {
        oldest: VecDeque<Weak<Snapshot>>,
    }
    impl Pool {
        fn reserve(&mut self, current: &Arc<Snapshot>, size: u64) -> bool {
            if size > MAX_BYTES {
                return false;
            }
            self.oldest.retain(|weak| {
                weak.upgrade()
                    .is_some_and(|s| s.file.lock().unwrap_or_else(|e| e.into_inner()).is_some())
            });
            let registered = self
                .oldest
                .iter()
                .any(|weak| weak.ptr_eq(&Arc::downgrade(current)));
            let mut total = size;
            let mut count = 1;
            for other in self
                .oldest
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|s| !Arc::ptr_eq(s, current))
            {
                total += other.bytes.load(Ordering::Acquire);
                count += 1;
            }
            while count > MAX_FILES || total > MAX_BYTES {
                let Some(at) = self
                    .oldest
                    .iter()
                    .position(|weak| !weak.ptr_eq(&Arc::downgrade(current)))
                else {
                    return false;
                };
                if let Some(old) = self.oldest.remove(at).and_then(|weak| weak.upgrade()) {
                    total -= old.bytes.load(Ordering::Acquire);
                    count -= 1;
                    old.close();
                }
            }
            if !registered {
                self.oldest.push_back(Arc::downgrade(current));
            }
            true
        }
    }
    static POOL: LazyLock<Mutex<Pool>> = LazyLock::new(|| Mutex::new(Pool::default()));

    pub(super) struct Writer {
        snapshot: Arc<Snapshot>,
        expected: u64,
    }
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let snapshot = &self.snapshot;
            let written = snapshot.bytes.load(Ordering::Acquire);
            let size = written.saturating_add(bytes.len() as u64);
            // A frame can omit its decoded size or be followed by another frame. Check actual growth
            // before each buffered write, preserving the reserve even when the final size is unknown.
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            let (free, nfs) = filesystem(snapshot.directory.path())?;
            if nfs || !room(free, written, size.max(self.expected)) {
                return Err(io::Error::other("snapshot space reserve"));
            }
            if !pool.reserve(snapshot, size) {
                return Err(io::Error::other("snapshot storage limit"));
            }
            let mut file = snapshot.file.lock().unwrap_or_else(|e| e.into_inner());
            file.as_mut()
                .ok_or_else(|| io::Error::other("snapshot evicted"))?
                .write_all(bytes)?;
            snapshot.bytes.store(size, Ordering::Release);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(super) fn start(directory: Arc<Directory>, expected: u64) -> Option<BufWriter<Writer>> {
        let (free, nfs) = filesystem(directory.path()).ok()?;
        if nfs || !room(free, 0, expected) || expected > MAX_BYTES {
            return None;
        }
        let file = super::anonymous(directory.path()).ok()?;
        let snapshot = Arc::new(Snapshot {
            file: Mutex::new(Some(file)),
            bytes: AtomicU64::new(0),
            directory,
        });
        if !POOL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve(&snapshot, 0)
        {
            return None;
        }
        Some(BufWriter::with_capacity(
            1 << 20,
            Writer { snapshot, expected },
        ))
    }

    pub(super) fn abort(writer: BufWriter<Writer>) {
        let (writer, _) = writer.into_parts();
        writer.snapshot.close();
    }

    pub(super) fn finish(mut writer: BufWriter<Writer>) -> Option<Arc<Snapshot>> {
        if writer.flush().is_err() {
            abort(writer);
            return None;
        }
        let (writer, _) = writer.into_parts();
        let snapshot = writer.snapshot;
        let size = snapshot.bytes.load(Ordering::Acquire);
        if !filesystem(snapshot.directory.path())
            .is_ok_and(|(free, nfs)| !nfs && room(free, size, size))
        {
            snapshot.close();
            return None;
        }
        Some(snapshot)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn capacity_reserves_final_decoded_space_and_headroom() {
            assert!(!room(GIB, 0, 1));
            assert!(!room(3 * GIB, 0, GIB));
            assert!(room(3 * GIB + 1, 0, GIB));
            assert!(!room(2 * GIB, GIB, GIB));
            assert!(room(2 * GIB + 1, GIB, GIB));
        }
        #[test]
        fn eviction_closes_files_even_with_live_readers_and_bounds_bytes() {
            let dir = tempfile::tempdir().unwrap();
            let directory = Directory::select(dir.path(), None).unwrap();
            let make = |bytes| {
                Arc::new(Snapshot {
                    file: Mutex::new(Some(super::super::anonymous(dir.path()).unwrap())),
                    bytes: AtomicU64::new(bytes),
                    directory: directory.clone(),
                })
            };
            let (a, b, c) = (make(GIB), make(GIB), make(GIB + 1));
            let mut pool = Pool::default();
            assert!(pool.reserve(&a, GIB));
            assert!(pool.reserve(&b, GIB));
            assert!(pool.reserve(&c, GIB + 1));
            assert!(a.file.lock().unwrap().is_none());
            assert!(b.file.lock().unwrap().is_none());
            assert!(c.file.lock().unwrap().is_some());
            assert!(!pool.reserve(&c, MAX_BYTES + 1));
            let (d, e) = (make(0), make(0));
            assert!(pool.reserve(&d, 0));
            assert!(pool.reserve(&e, 0));
            assert!(c.file.lock().unwrap().is_none());
            assert_eq!(pool.oldest.len(), MAX_FILES);
        }
        #[test]
        fn configured_local_scratch_is_private_and_removed_after_last_reader() {
            use std::os::unix::fs::PermissionsExt;
            let state = tempfile::tempdir().unwrap();
            let local = tempfile::tempdir().unwrap();
            let directory = Directory::select(state.path(), Some(local.path())).unwrap();
            let path = directory.path().to_owned();
            assert!(path.starts_with(local.path()));
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o700
            );
            drop(directory);
            assert!(!path.exists());
        }

        #[test]
        fn evicted_snapshot_and_cloned_view_render_from_original_compressed_source() {
            use super::super::{Entry, Hot, InputMode, Read, claude_with_inputs};
            use serde_json::{Value, json};
            let dir = tempfile::tempdir().unwrap();
            let rows = [
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}),
                json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"original result"},{"type":"text","text":"next question"}]}}),
            ].map(|v| v.to_string() + "\n").concat();
            let path = dir.path().join("transcript.jsonl.zst");
            std::fs::write(
                &path,
                ruzstd::encoding::compress_to_vec(
                    rows.as_bytes(),
                    ruzstd::encoding::CompressionLevel::Fastest,
                ),
            )
            .unwrap();
            let mut read = Read {
                windowed: true,
                index_dir: Some(dir.path().into()),
                ..Default::default()
            };
            let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
                claude_with_inputs(v, "s", out, mode)
            };
            read.update(&path, &mut parse).unwrap();
            let indexed = read.indexed.as_mut().unwrap();
            let mut file = super::super::anonymous(dir.path()).unwrap();
            file.write_all(rows.as_bytes()).unwrap();
            let snapshot = Arc::new(Snapshot {
                file: Mutex::new(Some(file)),
                bytes: AtomicU64::new(rows.len() as u64),
                directory: indexed._directory.clone(),
            });
            indexed.snapshot = Some(snapshot.clone());
            *indexed.hot.lock().unwrap() = Hot::default();
            let cloned = indexed.try_clone().unwrap();
            assert!(Arc::ptr_eq(
                indexed.snapshot.as_ref().unwrap(),
                cloned.snapshot.as_ref().unwrap()
            ));
            let expected = serde_json::to_value(
                indexed
                    .window((0, 0), (indexed.total, 0), None, &mut parse)
                    .unwrap()
                    .0,
            )
            .unwrap();
            snapshot.close();
            for view in [&*indexed, &cloned] {
                assert_eq!(
                    serde_json::to_value(
                        view.window((0, 0), (view.total, 0), None, &mut parse)
                            .unwrap()
                            .0
                    )
                    .unwrap(),
                    expected
                );
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn full_device_write_is_discarded_without_retaining_snapshot() {
            let dir = tempfile::tempdir().unwrap();
            let snapshot = Arc::new(Snapshot {
                file: Mutex::new(Some(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open("/dev/full")
                        .unwrap(),
                )),
                bytes: AtomicU64::new(0),
                directory: Directory::select(dir.path(), None).unwrap(),
            });
            let mut writer = BufWriter::with_capacity(
                1,
                Writer {
                    snapshot: snapshot.clone(),
                    expected: 0,
                },
            );
            // The VM's filesystem has ample space; the actual write reports ENOSPC.
            assert_eq!(
                writer
                    .write_all(b"decoded transcript")
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::ENOSPC)
            );
            abort(writer);
            assert!(snapshot.file.lock().unwrap().is_none());
        }
    }
}

fn anonymous(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(format!("transcript-{}", uuid::Uuid::new_v4()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(path)?;
    Ok(file)
}

fn row<const N: usize>(file: &std::fs::File, offset: u64) -> std::io::Result<[u64; N]> {
    use std::os::unix::fs::FileExt;
    let mut bytes = vec![0; N * 8];
    file.read_exact_at(&mut bytes, offset)?;
    let mut values = [0; N];
    for (i, value) in values.iter_mut().enumerate() {
        let mut word = [0; 8];
        word.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
        *value = u64::from_le_bytes(word);
    }
    Ok(values)
}

fn put<const N: usize>(file: &std::fs::File, offset: u64, values: [u64; N]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let bytes: Vec<_> = values.into_iter().flat_map(u64::to_le_bytes).collect();
    file.write_all_at(&bytes, offset)
}

type Record<'a> = dyn FnMut(&Value, &mut bool, &mut Vec<Entry>, InputMode) + 'a;

fn index_results(v: &mut Value) {
    if v["type"] == "response_item"
        && matches!(
            v["payload"]["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        )
    {
        v["payload"]["output"] = Value::Null;
    } else if v["type"] == "user"
        && let Some(blocks) = v
            .get_mut("message")
            .and_then(|message| message.get_mut("content"))
            .and_then(Value::as_array_mut)
    {
        for block in blocks {
            if block["type"] == "tool_result" {
                block["content"] = Value::Null;
            }
        }
    }
}

fn trim_result(entries: &mut [Entry]) {
    for entry in entries {
        if let Entry::Result { text, .. } = entry
            && text.len() > KEEP
        {
            let cut = (0..=KEEP)
                .rev()
                .find(|&i| text.is_char_boundary(i))
                .unwrap_or(0);
            text.truncate(cut);
        }
    }
}

/// A fixed-size write window coalesces index I/O without retaining older offsets in memory.
struct Rows<const N: usize> {
    file: std::fs::File,
    start: u64,
    window: Vec<[u64; N]>,
}
impl<const N: usize> Rows<N> {
    fn new(dir: &Path) -> std::io::Result<Self> {
        Ok(Self {
            file: anonymous(dir)?,
            start: 0,
            window: Vec::new(),
        })
    }
    fn try_clone(&self) -> std::io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            start: self.start,
            window: self.window.clone(),
        })
    }
    fn get(&self, index: u64) -> std::io::Result<[u64; N]> {
        if index >= self.start {
            Ok(self.window[(index - self.start) as usize])
        } else {
            row(&self.file, index * N as u64 * 8)
        }
    }
    fn set(&mut self, index: u64, value: [u64; N]) -> std::io::Result<()> {
        if index >= self.start {
            self.window[(index - self.start) as usize] = value;
            Ok(())
        } else {
            put(&self.file, index * N as u64 * 8, value)
        }
    }
    fn push(&mut self, value: [u64; N]) -> std::io::Result<()> {
        use std::os::unix::fs::FileExt;
        if self.window.len() == 1024 {
            let bytes: Vec<_> = self
                .window
                .iter()
                .flat_map(|r| r.iter().flat_map(|v| v.to_le_bytes()))
                .collect();
            self.file.write_all_at(&bytes, self.start * N as u64 * 8)?;
            self.start += self.window.len() as u64;
            self.window.clear();
        }
        self.window.push(value);
        Ok(())
    }
}

/// Only normalized records near the requested window stay resident for compressed sources.
/// An older window is recovered by one bounded streaming pass, never a full decoded allocation.
#[derive(Default)]
struct Hot {
    scan: Option<Scan>,
    records: std::collections::HashMap<u64, Vec<Entry>>,
    order: std::collections::VecDeque<u64>,
    bytes: usize,
}
impl Clone for Hot {
    fn clone(&self) -> Self {
        Self {
            records: self.records.clone(),
            order: self.order.clone(),
            bytes: self.bytes,
            scan: None,
        }
    }
}
struct Scan {
    input: std::io::BufReader<Box<dyn std::io::Read + Send>>,
    offset: u64,
}
impl Hot {
    fn insert(&mut self, offset: u64, mut entries: Vec<Entry>) {
        if entries.is_empty() {
            return;
        }
        trim_result(&mut entries);
        if let Some(old) = self.records.remove(&offset) {
            self.bytes -= old.iter().map(resident_bytes).sum::<usize>()
                + old.capacity() * std::mem::size_of::<Entry>();
            self.order.retain(|key| *key != offset);
        }
        for entry in &mut entries {
            if let Entry::Result { text, .. } = entry
                && text.capacity() > KEEP
            {
                text.shrink_to_fit();
            }
        }
        self.bytes += entries.iter().map(resident_bytes).sum::<usize>()
            + entries.capacity() * std::mem::size_of::<Entry>();
        self.records.insert(offset, entries);
        self.order.push_back(offset);
        while self.bytes > HOT_BYTES || self.records.len() > 4096 {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(entries) = self.records.remove(&oldest) {
                self.bytes -= entries.iter().map(resident_bytes).sum::<usize>()
                    + entries.capacity() * std::mem::size_of::<Entry>();
            }
        }
    }
}
fn resident_bytes(entry: &Entry) -> usize {
    match entry {
        Entry::Status(_, status) => status.bytes(),
        Entry::Person(text, _)
        | Entry::Agent(text, _)
        | Entry::Note(text, _)
        | Entry::Detail(_, text, _) => text.capacity(),
        Entry::Tool {
            id,
            name,
            summary,
            input,
            ..
        } => id.capacity() + name.capacity() + summary.capacity() + input.bytes(),
        Entry::Result { id, text, .. } => id.capacity() + text.capacity(),
    }
}
struct AtRead {
    file: std::fs::File,
    offset: u64,
}
impl std::io::Read for AtRead {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        let n = self.file.read_at(bytes, self.offset)?;
        self.offset += n as u64;
        Ok(n)
    }
}

impl Indexed {
    fn new(
        source: std::fs::File,
        compressed: bool,
        directory: std::sync::Arc<storage::Directory>,
    ) -> anyhow::Result<Self> {
        let lease = IndexLease::acquire()?;
        Ok(Self {
            _lease: lease,
            source,
            compressed,
            snapshot: None,
            hot: Default::default(),
            turns: Rows::new(directory.path())?,
            parts: Rows::new(directory.path())?,
            footers: Rows::new(directory.path())?,
            status_file: anonymous(directory.path())?,
            status_len: 0,
            footer_dirty: false,
            status: StatusState::default(),
            last_tool: None,
            total: 0,
            count: 0,
            last: [0; 4],
            _directory: directory,
        })
    }
    fn try_clone(&self) -> anyhow::Result<Self> {
        let lease = IndexLease::acquire()?;
        Ok(Self {
            _lease: lease,
            source: self.source.try_clone()?,
            compressed: self.compressed,
            snapshot: self.snapshot.clone(),
            hot: std::sync::Mutex::new(self.hot.lock().unwrap_or_else(|e| e.into_inner()).clone()),
            turns: self.turns.try_clone()?,
            parts: self.parts.try_clone()?,
            footers: self.footers.try_clone()?,
            status_file: self.status_file.try_clone()?,
            status_len: self.status_len,
            footer_dirty: self.footer_dirty,
            status: self.status.clone(),
            last_tool: self.last_tool.clone(),
            total: self.total,
            count: self.count,
            last: self.last,
            _directory: self._directory.clone(),
        })
    }
    fn tool_hash(id: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        id.hash(&mut hash);
        hash.finish().max(1)
    }
    fn flush_footer(&mut self) -> anyhow::Result<()> {
        use std::os::unix::fs::FileExt;
        if !self.footer_dirty {
            return Ok(());
        }
        let status = self
            .status
            .applied
            .as_ref()
            .expect("dirty footer has an applied snapshot");
        let bytes = serde_json::to_vec(status)?;
        let next = self
            .status_len
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("status index too large"))?;
        self.status_file.write_all_at(&bytes, self.status_len)?;
        self.footers
            .set(self.total as u64 - 1, [self.status_len, bytes.len() as u64])?;
        self.status_len = next;
        self.footer_dirty = false;
        Ok(())
    }
    fn footer(&self, index: usize) -> anyhow::Result<Option<RecordedStatus>> {
        use std::os::unix::fs::FileExt;
        if self.footer_dirty && index + 1 == self.total {
            return Ok(self.status.applied.clone());
        }
        let [offset, len] = self.footers.get(index as u64)?;
        if len == 0 {
            return Ok(None);
        }
        let mut bytes = vec![0; len as usize];
        self.status_file.read_exact_at(&mut bytes, offset)?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
    fn entry(&self, span: [u64; 3], record: &mut Record<'_>) -> anyhow::Result<Entry> {
        use std::os::unix::fs::FileExt;
        let mut line = vec![0; span[1] as usize];
        let snapshot = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.read(&mut line, span[0]));
        if self.compressed && !snapshot {
            let mut hot = self.hot.lock().unwrap_or_else(|e| e.into_inner());
            if !hot.records.contains_key(&span[0]) {
                self.refill(span, record, &mut hot)?;
            }
            return hot
                .records
                .get(&span[0])
                .and_then(|entries| entries.get(span[2] as usize))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("transcript record changed"));
        }
        if !snapshot {
            self.source.read_exact_at(&mut line, span[0])?;
        }
        let mut entries = vec![];
        record(
            &serde_json::from_slice(&line)?,
            &mut true,
            &mut entries,
            InputMode::Full,
        );
        trim_result(&mut entries);
        anyhow::ensure!(
            (span[2] as usize) < entries.len(),
            "transcript record changed"
        );
        Ok(entries.swap_remove(span[2] as usize))
    }
    fn refill(&self, span: [u64; 3], record: &mut Record<'_>, hot: &mut Hot) -> anyhow::Result<()> {
        use std::io::{BufRead, Read};
        let mut scan = if let Some(scan) = hot.scan.take().filter(|scan| scan.offset <= span[0]) {
            scan
        } else {
            let mut source = crate::rollout::reader(
                Path::new("snapshot.jsonl.zst"),
                AtRead {
                    file: self.source.try_clone()?,
                    offset: 0,
                },
            )?;
            let start = span[0].saturating_sub(HOT_BYTES as u64);
            anyhow::ensure!(
                std::io::copy(&mut source.by_ref().take(start), &mut std::io::sink())? == start,
                "transcript record changed"
            );
            let mut input = std::io::BufReader::with_capacity(1 << 20, source);
            let offset = start
                + if start > 0 {
                    input.skip_until(b'\n')? as u64
                } else {
                    0
                };
            Scan { input, offset }
        };
        let (mut line, mut oversized, mut pending) = (Vec::new(), false, 0u64);
        while scan.offset < span[0] + span[1] {
            let chunk = scan.input.fill_buf()?;
            anyhow::ensure!(!chunk.is_empty(), "transcript record changed");
            let end = chunk.iter().position(|b| *b == b'\n');
            let n = end.map_or(chunk.len(), |i| i + 1);
            if !oversized && line.len() + n <= MAX_LINE {
                line.extend_from_slice(&chunk[..n]);
            } else {
                oversized = true;
                line.clear();
            }
            scan.input.consume(n);
            pending += n as u64;
            if end.is_some() {
                if !oversized && let Ok(v) = serde_json::from_slice::<Value>(&line) {
                    let mut entries = vec![];
                    record(&v, &mut true, &mut entries, InputMode::Full);
                    hot.insert(scan.offset, entries);
                }
                scan.offset += pending;
                (pending, oversized) = (0, false);
                line.clear();
            }
        }
        hot.scan = Some(scan);
        Ok(())
    }
    fn add(
        &mut self,
        entries: &[Entry],
        offset: u64,
        len: u64,
        record: &mut Record<'_>,
    ) -> anyhow::Result<()> {
        for (ordinal, entry) in entries.iter().enumerate() {
            let (role, at) = match entry {
                Entry::Status(scope, status) => {
                    self.status.observe(*scope, status);
                    if *scope == StatusScope::Current
                        && self.total > 0
                        && self.last[0] & ROLE_MASK == 1
                        && self.status.advance(false)
                    {
                        self.footer_dirty = true;
                    }
                    continue;
                }
                Entry::Person(_, at) => (0, *at),
                Entry::Agent(_, at) | Entry::Tool { at, .. } | Entry::Detail(_, _, at) => (1, *at),
                Entry::Note(_, at) => (2, *at),
                Entry::Result { id, .. } => {
                    if self.total > 0 && (self.last[0] & ROLE_MASK) == 1 {
                        let hash = Self::tool_hash(id);
                        for part in (self.last[2]..self.count).rev() {
                            let mut reference = self.parts.get(part)?;
                            if reference[6] == hash
                                && (self
                                    .last_tool
                                    .as_ref()
                                    .is_some_and(|(index, found)| *index == part && found == id)
                                    || matches!(self.entry([reference[0], reference[1], reference[2]], record)?, Entry::Tool { id: found, .. } if found == *id))
                            {
                                reference[3..6].copy_from_slice(&[offset, len, ordinal as u64]);
                                self.parts.set(part, reference)?;
                                break;
                            }
                        }
                    }
                    continue;
                }
            };
            if role != 1 || self.total == 0 || (self.last[0] & ROLE_MASK) != 1 {
                self.flush_footer()?;
                self.last = [
                    role | if at.is_some() { HAS_TIMESTAMP } else { 0 },
                    at.unwrap_or(0),
                    self.count,
                    0,
                ];
                self.total += 1;
                self.turns.push(self.last)?;
                self.footers.push([0, 0])?;
                self.last_tool = None;
            }
            if role == 1 && self.status.advance(true) {
                self.footer_dirty = true;
            }
            let hash = match entry {
                Entry::Tool { id, .. } => {
                    self.last_tool = Some((self.count, id.clone()));
                    Self::tool_hash(id)
                }
                _ => 0,
            };
            self.parts
                .push([offset, len, ordinal as u64, 0, 0, 0, hash])?;
            self.count += 1;
            self.last[3] += 1;
            self.turns.set(self.total as u64 - 1, self.last)?;
        }
        Ok(())
    }
    fn meta(&self, index: usize) -> anyhow::Result<(Role, Option<u64>, u64, usize)> {
        let r = self.turns.get(index as u64)?;
        let role = match r[0] & ROLE_MASK {
            0 => Role::Person,
            1 => Role::Agent,
            _ => Role::Note,
        };
        Ok((
            role,
            (r[0] & HAS_TIMESTAMP != 0).then_some(r[1]),
            r[2],
            r[3] as usize,
        ))
    }
    fn part(&self, index: u64, record: &mut Record<'_>) -> anyhow::Result<Part> {
        let r = self.parts.get(index)?;
        Ok(match self.entry([r[0], r[1], r[2]], record)? {
            Entry::Person(text, _) | Entry::Agent(text, _) | Entry::Note(text, _) => {
                Part::Text(text)
            }
            Entry::Detail(kind, text, at) => Part::Detail(kind, text, at),
            Entry::Tool {
                id,
                name,
                summary,
                input,
                ..
            } => {
                let (result, failed) = if r[4] > 0 {
                    match self.entry([r[3], r[4], r[5]], record)? {
                        Entry::Result { text, failed, .. } => (Some(text), failed),
                        _ => anyhow::bail!("transcript result changed"),
                    }
                } else {
                    (None, false)
                };
                Part::Tool {
                    id,
                    name,
                    summary,
                    input,
                    result,
                    failed,
                }
            }
            _ => anyhow::bail!("transcript part changed"),
        })
    }
    fn window(
        &self,
        low: (usize, usize),
        high: (usize, usize),
        most: Option<usize>,
        record: &mut Record<'_>,
    ) -> anyhow::Result<(Vec<Turn>, (usize, usize))> {
        window_from(
            self.total,
            low,
            high,
            most,
            |index| {
                let (role, at, _, parts) = self.meta(index)?;
                Ok((role, at, parts, self.footer(index)?))
            },
            |index, part| {
                let (_, _, base, _) = self.meta(index)?;
                Ok(block(&self.part(base + part as u64, record)?))
            },
        )
    }
}

// The normal poll re-sends the last agent part and its pending tools. OpenCode revises those
// in place; other edits invalidate the page's retained rows instead.
fn continues(previous: &[Entry], current: &[Entry]) -> bool {
    generation::Continuity::new(previous).accepts(current)
}

/// A JSONL transcript read so far: which file (device, inode, length, mtime), where it was read
/// to, the last bytes read (a rewrite that grew shows there), and what it said. `identity` is the
/// record parser's own flag (Codex's `session_meta`). OpenCode's store is read whole instead, at
/// a `revision`.
#[derive(Default)]
pub(crate) struct Read {
    indexed: Option<Indexed>,
    index_dir: Option<std::path::PathBuf>,
    windowed: bool,
    reuse_only: bool,
    pub(crate) entries: Vec<Entry>,
    file: Option<(u64, u64, u64, std::time::SystemTime)>,
    offset: u64,
    tail: Vec<u8>,
    identity: bool,
    /// About how much the entries hold, for the cache's bound.
    bytes: usize,
    revision: String,
    generation: String,
    digest: u64,
    checkpoint: Option<generation::Checkpoint>,
    generation_fallback: bool,
    verified: Option<u64>,
    #[cfg(test)]
    hashed_bytes: u64,
    hermes: Option<hermes_materializer::Source>,
}
#[derive(Clone, Copy)]
enum TranscriptSource<'a> {
    Path(&'a Path),
    Derived(&'a std::fs::File),
}
impl TranscriptSource<'_> {
    fn open(self) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        match self {
            Self::Path(path) => std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path),
            Self::Derived(file) => file.try_clone(),
        }
    }
    fn compressed(self) -> bool {
        matches!(self, Self::Path(path) if crate::rollout::compressed(path))
    }
    fn limit(self) -> usize {
        if matches!(self, Self::Derived(_)) {
            32 * MAX_LINE
        } else {
            MAX_LINE
        }
    }
    fn reader(self, file: std::fs::File) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        match self {
            Self::Path(path) => crate::rollout::reader(path, file),
            Self::Derived(_) => Ok(Box::new(file)),
        }
    }
}
impl Read {
    fn with_generation(
        &mut self,
        state: Option<&Path>,
        key: &str,
        update: impl FnOnce(&mut Self) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let fallback = self.generation_fallback;
        let Some(state) = state.filter(|_| !fallback) else {
            let updated = update(self);
            self.generation_fallback = fallback;
            return updated;
        };
        let epoch = generation::Store::open(state, key);
        if let Ok(epoch) = &epoch {
            epoch.prepare(self);
        }
        let updated = update(self);
        match epoch {
            Ok(epoch) => {
                updated?;
                if let Err(error) = epoch.settle(self) {
                    self.generation_store_failed(state, error);
                }
            }
            Err(error) => {
                self.generation_store_failed(state, error);
                updated?;
            }
        }
        Ok(())
    }
    fn generation_store_failed(&mut self, state: &Path, error: std::io::Error) {
        if self.generation_fallback {
            return;
        }
        self.generation_fallback = true;
        let reason: String = error
            .to_string()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(256)
            .collect();
        // Owner-side diagnostics survive the pooled bridge's suppressed SSH stderr.
        crate::append_capped(
            &state.join("conversation.log"),
            &format!(
                "{} generation_store_unavailable: using in-process generation ({reason})",
                crate::now()
            ),
            64 * 1024,
        );
    }
    fn resident_bytes(&self) -> usize {
        let mut bytes = self
            .hermes
            .as_ref()
            .map_or(0, |source| source.resident_bytes())
            + self.generation.capacity()
            + self.tail.capacity()
            + self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.entries.iter().map(resident_bytes).sum::<usize>();
        if let Some(indexed) = &self.indexed {
            let hot = indexed.hot.lock().unwrap_or_else(|e| e.into_inner());
            bytes += hot.bytes
                + hot.records.capacity() * std::mem::size_of::<(u64, Vec<Entry>)>()
                + hot.order.capacity() * std::mem::size_of::<u64>()
                + indexed.turns.window.capacity() * std::mem::size_of::<[u64; 4]>()
                + indexed.parts.window.capacity() * std::mem::size_of::<[u64; 7]>()
                + indexed.footers.window.capacity() * std::mem::size_of::<[u64; 2]>()
                + indexed.status.latest.bytes()
                + indexed
                    .status
                    .applied
                    .as_ref()
                    .map_or(0, RecordedStatus::bytes)
                + indexed
                    .last_tool
                    .as_ref()
                    .map_or(0, |(_, id)| id.capacity());
        }
        bytes
    }
    /// Adds what one record says, counted for the cache's bound, a tool result cut to `KEEP`.
    fn add(&mut self, record: impl FnOnce(&mut bool, &mut Vec<Entry>)) {
        let before = self.entries.len();
        record(&mut self.identity, &mut self.entries);
        self.bytes += self.entries[before..]
            .iter()
            .map(entry_bytes)
            .sum::<usize>();
        trim_result(&mut self.entries[before..]);
    }
    /// OpenCode's parts at `revision`, one JSON row each, in place of what was read before.
    fn opencode(&mut self, revision: &str, rows: &str) {
        let previous = std::mem::take(&mut self.entries);
        let generation = std::mem::take(&mut self.generation);
        *self = Read {
            revision: revision.into(),
            ..Read::default()
        };
        for row in rows
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        {
            self.add(|_, out| {
                let at = row["time"].as_u64().map(|ms| ms / 1000);
                if row["message"].is_object() {
                    opencode_message(row["type"].as_str().unwrap_or(""), at, &row["message"], out);
                } else {
                    opencode(row["role"].as_str().unwrap_or(""), at, &row["part"], out);
                }
            });
        }
        self.generation = if !generation.is_empty() && continues(&previous, &self.entries) {
            generation
        } else {
            crate::id()
        };
    }
    /// Reads what was appended since the last call, to the end however long the file is; a
    /// different file, or one that shrank or was rewritten, is read again from the start. A
    /// record still being written waits for its newline; a record over `MAX_LINE` is skipped.
    pub(crate) fn update(&mut self, path: &Path, record: &mut Record<'_>) -> anyhow::Result<()> {
        self.update_source(TranscriptSource::Path(path), record)
    }
    fn update_source(
        &mut self,
        source: TranscriptSource<'_>,
        record: &mut Record<'_>,
    ) -> anyhow::Result<()> {
        let windowed = self.windowed;
        let index_dir = self.index_dir.clone();
        let reuse_only = self.reuse_only;
        let checkpoint = self.checkpoint;
        let mut result = self.update_inner(source, record, None);
        if result.is_err() {
            // A disk write may have indexed only part of a record; retries rebuild from the source.
            *self = Read {
                index_dir,
                windowed,
                reuse_only,
                checkpoint,
                ..Read::default()
            };
            let full = result.as_ref().unwrap_err().chain().any(|error| {
                error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(error.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT))
                })
            });
            if windowed
                && full
                && let Some(directory) = storage::Directory::for_full_index()
            {
                // Only capacity failures may move indexes to local scratch; permission errors
                // still identify the unwritable private directory. This retry never spools.
                self.reuse_only = true;
                result = self.update_inner(source, record, Some(directory));
                if result.is_err() {
                    *self = Read {
                        windowed,
                        index_dir: self.index_dir.clone(),
                        reuse_only,
                        checkpoint,
                        ..Read::default()
                    };
                }
            }
        }
        result
    }
    fn update_inner(
        &mut self,
        source: TranscriptSource<'_>,
        record: &mut Record<'_>,
        scratch: Option<std::sync::Arc<storage::Directory>>,
    ) -> anyhow::Result<()> {
        use std::hash::Hasher;
        use std::io::{BufRead, Seek, SeekFrom, Write};
        use std::os::unix::fs::MetadataExt;
        let mut f = source.open()?;
        let line_limit = source.limit();
        let m = f.metadata()?;
        anyhow::ensure!(m.is_file(), "transcript is not a file");
        let now = (m.dev(), m.ino(), m.len(), m.modified()?);
        let compressed = source.compressed();
        self.verified = self
            .checkpoint
            .filter(|p| p.offset == self.offset)
            .map(|_| self.digest);
        if compressed && self.file == Some(now) {
            return Ok(());
        }
        let grown = !compressed
            && self.file.is_some_and(|(dev, ino, len, at)| {
                (dev, ino) == (now.0, now.1) && (now.2 > len || (now.2 == len && now.3 == at))
            });
        let mut same = vec![0; self.tail.len()];
        let kept = grown && {
            use std::os::unix::fs::FileExt;
            f.read_exact_at(&mut same, self.offset - self.tail.len() as u64)
                .is_ok()
                && same == self.tail
        };
        if !kept {
            *self = Read {
                generation: crate::id(),
                checkpoint: self.checkpoint,
                windowed: self.windowed,
                index_dir: self.index_dir.clone(),
                reuse_only: self.reuse_only,
                ..Read::default()
            };
        }
        self.verified = self
            .checkpoint
            .filter(|p| p.offset == self.offset)
            .map(|_| self.digest);
        if self.windowed && self.indexed.is_none() {
            use anyhow::Context;
            let index_dir = self
                .index_dir
                .as_deref()
                .context("private state directory required for transcript index")?;
            self.indexed = Some(
                (|| {
                    let directory = match scratch {
                        Some(directory) => directory,
                        None => storage::Directory::new(index_dir)?,
                    };
                    Indexed::new(f.try_clone()?, compressed, directory)
                })()
                .with_context(|| {
                    format!(
                        "cannot create transcript index in private state {}",
                        index_dir.display()
                    )
                })?,
            );
        }
        // Encoded sources larger than the resident record budget cannot be re-decoded cheaply for every older page.
        let mut decoded =
            if !self.reuse_only && self.windowed && compressed && m.len() > HOT_BYTES as u64 {
                let expected = f
                    .try_clone()
                    .ok()
                    .and_then(|file| {
                        let mut header = ruzstd::decoding::FrameDecoder::new();
                        header
                            .init(AtRead { file, offset: 0 })
                            .ok()
                            .map(|_| header.content_size())
                    })
                    .unwrap_or(0);
                storage::start(self.indexed.as_ref().unwrap()._directory.clone(), expected)
            } else {
                None
            };
        f.seek(SeekFrom::Start(self.offset))?;
        let stream = source.reader(f)?;
        let mut input = std::io::BufReader::with_capacity(1 << 20, stream);
        let (mut line, mut oversized, mut pending) = (Vec::new(), false, 0u64);
        let mut record_hash = twox_hash::XxHash3_64::default();
        loop {
            let chunk = input.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            let end = chunk.iter().position(|b| *b == b'\n');
            let n = end.map_or(chunk.len(), |i| i + 1);
            record_hash.write(&chunk[..n]);
            #[cfg(test)]
            {
                self.hashed_bytes += n as u64;
            }
            if !oversized && line.len() + n <= line_limit {
                line.extend_from_slice(&chunk[..n]);
            } else {
                oversized = true;
                line.clear();
            }
            if let Some(writer) = &mut decoded
                && writer.write_all(&chunk[..n]).is_err()
            {
                storage::abort(decoded.take().unwrap());
            }
            input.consume(n);
            pending += n as u64;
            if end.is_some() {
                if !oversized && let Ok(mut v) = serde_json::from_slice::<Value>(&line) {
                    if let Some(indexed) = &mut self.indexed {
                        if !compressed || decoded.is_some() {
                            index_results(&mut v);
                        }
                        let mut entries = vec![];
                        record(
                            &v,
                            &mut self.identity,
                            &mut entries,
                            if compressed {
                                InputMode::Full
                            } else {
                                InputMode::Presence
                            },
                        );
                        indexed.add(&entries, self.offset, pending, record)?;
                        if compressed
                            && (decoded.is_none()
                                || !entries
                                    .iter()
                                    .any(|entry| matches!(entry, Entry::Result { .. })))
                        {
                            indexed
                                .hot
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(self.offset, entries);
                        }
                    } else {
                        self.add(|identity, out| record(&v, identity, out, InputMode::Full));
                    }
                }
                self.offset += pending;
                self.digest = generation::append(self.digest, record_hash.finish());
                record_hash = twox_hash::XxHash3_64::default();
                if self.checkpoint.is_some_and(|p| p.offset == self.offset) {
                    self.verified = Some(self.digest);
                }
                // A skipped record leaves nothing to compare: the next update trusts the length.
                self.tail = if oversized {
                    vec![]
                } else {
                    line[line.len().saturating_sub(64)..].to_vec()
                };
                (pending, oversized) = (0, false);
                line.clear();
            }
        }
        if let Some(decoded) = decoded {
            let indexed = self
                .indexed
                .as_mut()
                .expect("only indexed reads spool decoded bytes");
            indexed.snapshot = storage::finish(decoded);
            if indexed.snapshot.is_some() {
                indexed.hot = Default::default();
            }
        }
        self.file = Some(now);
        Ok(())
    }
}
/// Transcripts read so far, shared by every page that reads them (key: the file or conversation).
static READS: std::sync::LazyLock<std::sync::Mutex<Cache>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Cache::new(256 * 1024 * 1024, 16)));
/// A dedicated read bridge releases its private indexes before exiting.
pub(crate) fn clear_cache() {
    let slots = std::mem::take(&mut READS.lock().unwrap_or_else(|e| e.into_inner()).slots);
    drop(slots);
}
fn dir(var: &str, home: &Path, default: &str) -> std::path::PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(Into::into)
        .unwrap_or_else(|| home.join(default))
}
/// A session's whole conversation as turns, or None when its harness keeps no transcript PCTL
/// reads (the page then shows the pane). The paths are the ones `pctl find` searches.
#[cfg(test)]
pub(crate) fn read(
    harness: &str,
    conversation: Option<&str>,
    cwd: &str,
    argv: &[String],
) -> anyhow::Result<Option<Vec<Raw>>> {
    read_with(
        harness,
        conversation,
        cwd,
        argv,
        false,
        None,
        &mut |read, _| Ok(turns(&read.entries)),
    )
}
/// A fresh attachment check resolves one person turn, without loading the rest of its history.
pub(crate) struct Fresh {
    indexed: Option<Indexed>,
    raws: Vec<Raw>,
    harness: String,
    conversation: String,
}
impl Fresh {
    pub(crate) fn get(&self, index: usize) -> Option<Raw> {
        let Some(indexed) = &self.indexed else {
            return self.raws.get(index).cloned();
        };
        if index >= indexed.total {
            return None;
        }
        let (role, at, base, count) = indexed.meta(index).ok()?;
        let mut parts = vec![];
        // Attachment authority belongs to a person message. Rejected agent turns can be huge.
        if role == Role::Person {
            let mut record = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
                if self.harness == "claude" {
                    claude_with_inputs(v, &self.conversation, out, mode);
                } else {
                    codex_with_inputs(v, out, mode);
                }
            };
            for part in 0..count {
                parts.push(indexed.part(base + part as u64, &mut record).ok()?);
            }
        }
        Some(Raw {
            role,
            at,
            parts,
            status: None,
        })
    }
}
pub(crate) fn read_fresh(
    state: &Path,
    harness: &str,
    conversation: Option<&str>,
    cwd: &str,
    argv: &[String],
) -> anyhow::Result<Option<Fresh>> {
    read_with(
        harness,
        conversation,
        cwd,
        argv,
        true,
        Some(state),
        &mut |read, _| {
            Ok(Fresh {
                indexed: read.indexed.as_ref().map(Indexed::try_clone).transpose()?,
                raws: if read.indexed.is_none() {
                    turns(&read.entries)
                } else {
                    vec![]
                },
                harness: harness.into(),
                conversation: conversation.unwrap_or_default().into(),
            })
        },
    )
}
/// Read and render only the requested source window. Cursors still name the original turn and
/// part indexes, including when an earlier page has already fallen out of the resident window.
pub(crate) fn page(
    harness: &str,
    conversation: Option<&str>,
    cwd: &str,
    argv: &[String],
    request: &Value,
    core: &crate::Core,
    agent: &str,
) -> anyhow::Result<Option<Value>> {
    let mut result = read_with(
        harness,
        conversation,
        cwd,
        argv,
        false,
        Some(&core.state),
        &mut |read, record| {
            let raws = read.indexed.is_none().then(|| turns(&read.entries));
            let total = read
                .indexed
                .as_ref()
                .map_or_else(|| raws.as_ref().map_or(0, Vec::len), |i| i.total);
            let part_at =
                |turn: usize, part: usize, record: &mut Record<'_>| -> anyhow::Result<Part> {
                    if let Some(indexed) = &read.indexed {
                        let (_, _, base, _) = indexed.meta(turn)?;
                        indexed.part(base + part as u64, record)
                    } else {
                        Ok(
                            raws.as_ref().expect("non-indexed source has turns")[turn].parts[part]
                                .clone(),
                        )
                    }
                };
            let turn_parts = |index: usize| -> anyhow::Result<usize> {
                Ok(if let Some(indexed) = &read.indexed {
                    indexed.meta(index)?.3
                } else {
                    raws.as_ref().expect("non-indexed source has turns")[index]
                        .parts
                        .len()
                })
            };
            if request["tool"].is_object() {
                let turn = request["tool"]["turn"].as_u64().unwrap_or(u64::MAX) as usize;
                let id = request["tool"]["id"].as_str().unwrap_or("");
                let input = request["tool"]["input"] == true;
                let mut result = None;
                if turn < total {
                    let count = if let Some(indexed) = &read.indexed {
                        indexed.meta(turn)?.3
                    } else {
                        raws.as_ref().expect("non-indexed source has turns")[turn]
                            .parts
                            .len()
                    };
                    let wanted_hash = Indexed::tool_hash(id);
                    for p in 0..count {
                        if input
                            && request["tool"]["part"]
                                .as_u64()
                                .is_some_and(|part| part != p as u64)
                        {
                            continue;
                        }
                        if let Some(indexed) = &read.indexed {
                            let (_, _, base, _) = indexed.meta(turn)?;
                            if indexed.parts.get(base + p as u64)?[6] != wanted_hash {
                                continue;
                            }
                        }
                        let part = part_at(turn, p, record)?;
                        let text = if input {
                            match &part {
                                Part::Tool {
                                    id: found, input, ..
                                } if found == id => input.display(),
                                _ => None,
                            }
                        } else {
                            result_text(&part, id)
                        };
                        if let Some(text) = text {
                            result = Some(text);
                            break;
                        }
                    }
                }
                return Ok(if input {
                    serde_json::json!({"input": result,"generation":read.generation})
                } else {
                    serde_json::json!({"result": result,"generation":read.generation})
                });
            }
            if request["detail"].is_object() {
                let turn = request["detail"]["turn"].as_u64().unwrap_or(u64::MAX) as usize;
                let part = request["detail"]["part"].as_u64().unwrap_or(u64::MAX) as usize;
                let mut text = None;
                if turn < total {
                    let count = if let Some(indexed) = &read.indexed {
                        indexed.meta(turn)?.3
                    } else {
                        raws.as_ref().expect("non-indexed source has turns")[turn]
                            .parts
                            .len()
                    };
                    if part < count
                        && let Some(revision) = request["detail"]["revision"].as_str()
                    {
                        text = reasoning_text(&part_at(turn, part, record)?, revision);
                    }
                }
                return Ok(serde_json::json!({"text":text,"generation":read.generation}));
            }
            let limit = request["limit"]
                .as_u64()
                .map_or(WINDOW, |n| n.clamp(1, 200) as usize);
            let parts = (request["part_windows"] == true).then_some(PARTS);
            // The first text of a turn, for deciding whether a person turn is a request.
            let first_text =
                |index: usize, record: &mut Record<'_>| -> anyhow::Result<Option<String>> {
                    for part in 0..turn_parts(index)?.min(PARTS) {
                        if let Part::Text(text) = part_at(index, part, record)? {
                            return Ok(Some(text));
                        }
                    }
                    Ok(None)
                };
            // `request: "previous"` (from the place `before`/`part`) or `"next"` (from `after`/`part`)
            // answers with the window that starts at that person request, and `request` names its
            // turn; `null` when there is none. Older owners ignore the field and send no `request`.
            // Anything else in these fields is refused, as other bad parameters are.
            let located;
            let (request, found) = if request["request"].is_null() {
                (request, None)
            } else {
                let which = request["request"].as_str().unwrap_or("");
                anyhow::ensure!(
                    parts.is_some() && matches!(which, "previous" | "next"),
                    "request: expected \"previous\" or \"next\" with part_windows"
                );
                let previous = which == "previous";
                let key = if previous { "before" } else { "after" };
                let number = |name: &str| -> anyhow::Result<Option<usize>> {
                    match &request[name] {
                        Value::Null => Ok(None),
                        v => v
                            .as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .map(Some)
                            .ok_or_else(|| anyhow::anyhow!("{name}: expected a whole number")),
                    }
                };
                let place = number(key)?.unwrap_or(total);
                let part = number("part")?.unwrap_or(0);
                anyhow::ensure!(place <= total, "{key}: past the end of the conversation");
                anyhow::ensure!(
                    part <= if place < total { turn_parts(place)? } else { 0 },
                    "part: past the end of the turn"
                );
                let target = nearest_request(
                    total,
                    (place, part),
                    previous,
                    |index| {
                        Ok(if let Some(indexed) = &read.indexed {
                            indexed.meta(index)?.0
                        } else {
                            raws.as_ref().expect("non-indexed source has turns")[index].role
                        })
                    },
                    |index| first_text(index, record),
                )?;
                located = serde_json::json!({
                    "limit": request["limit"],
                    "after": target.unwrap_or(total),
                    "part": 0,
                    "part_windows": true,
                    "attachment_descriptors": request["attachment_descriptors"],
                });
                (&located, Some(target))
            };
            let part = if parts.is_some() {
                request["part"].as_u64().unwrap_or(0) as usize
            } else {
                0
            };
            let (low, high, most) = match (request["before"].as_u64(), request["since"].as_u64()) {
                (Some(before), _) => {
                    let end = (before as usize).min(total);
                    (
                        (end.saturating_sub(limit), 0),
                        (end, if end == before as usize { part } else { 0 }),
                        parts,
                    )
                }
                (None, Some(since)) => {
                    let from = (since as usize).saturating_sub(1);
                    let low = from.max(total.saturating_sub(200)).min(total);
                    (
                        (low, if low == from { part } else { 0 }),
                        (total, 0),
                        parts.map(|_| usize::MAX),
                    )
                }
                (None, None) => ((total.saturating_sub(limit), 0), (total, 0), parts),
            };
            let (mut turns, start) = if let Some(after) = request["after"].as_u64() {
                window_after(
                    total,
                    (usize::try_from(after).unwrap_or(usize::MAX), part),
                    limit,
                    parts,
                    |index| {
                        if let Some(indexed) = &read.indexed {
                            let (role, at, _, parts) = indexed.meta(index)?;
                            Ok((role, at, parts, indexed.footer(index)?))
                        } else {
                            let raw = &raws.as_ref().expect("non-indexed source has turns")[index];
                            Ok((raw.role, raw.at, raw.parts.len(), raw.status.clone()))
                        }
                    },
                    |index, part| Ok(block(&part_at(index, part, record)?)),
                )?
            } else if let Some(indexed) = &read.indexed {
                indexed.window(low, high, most, record)?
            } else {
                window(raws.as_deref().unwrap_or_default(), low, high, most)
            };
            for turn in turns.iter_mut().filter(|t| t.role == Role::Person) {
                turn.request = Some(is_person_request(
                    first_text(turn.index, record)?.as_deref(),
                ));
            }
            // Unchanged usage can coalesce before this window. Pending next-turn
            // metadata belongs only to telemetry until an agent part applies it.
            if request["before"].is_null()
                && request["after"].is_null()
                && let Some(turn) = turns.iter_mut().rev().find(|t| t.role == Role::Agent)
                && turn.status.is_none()
            {
                turn.status = if let Some(indexed) = &read.indexed {
                    indexed.status.applied.clone()
                } else {
                    raws.as_ref()
                        .and_then(|raws| raws.iter().rev().find_map(|raw| raw.status.clone()))
                };
            }
            let mut telemetry = if let Some(indexed) = &read.indexed {
                indexed.status.latest.clone()
            } else {
                let mut latest = RecordedStatus::default();
                for entry in &read.entries {
                    if let Entry::Status(_, update) = entry {
                        latest.merge(update);
                    }
                }
                latest
            };
            if let Some(limits) = &mut telemetry.limits {
                limits.retain(|limit| usage::fresh(limit.observed_at, crate::now()));
            }
            if request["attachment_descriptors"] == true {
                let mut selected = Vec::with_capacity(turns.len());
                let mut places = Vec::with_capacity(turns.len());
                for (local, turn) in turns.iter_mut().enumerate() {
                    let mut parts = vec![];
                    if turn.role == Role::Person {
                        for p in turn.first..turn.first + turn.blocks.len() {
                            parts.push(part_at(turn.index, p, record)?);
                        }
                    }
                    selected.push(Raw {
                        role: turn.role,
                        at: turn.at,
                        parts,
                        status: None,
                    });
                    places.push((turn.index, turn.first));
                    turn.index = local;
                    turn.first = 0;
                }
                attachments::decorate(core, agent, &selected, &mut turns);
                for (turn, (index, first)) in turns.iter_mut().zip(places) {
                    turn.index = index;
                    turn.first = first;
                }
            }
            let mut page = serde_json::json!({"start":start.0,"first":start.1,"total":total,"turns":turns,"generation":read.generation,"forward":true,"telemetry":telemetry});
            if let Some(target) = found {
                page["request"] = serde_json::json!(target);
            }
            Ok(page)
        },
    )?;
    if let Some(page) = &mut result
        && !request["tool"].is_object()
        && !request["detail"].is_object()
    {
        usage::enrich(&mut page["telemetry"], harness, conversation);
    }
    Ok(result)
}

fn read_with<T>(
    harness: &str,
    conversation: Option<&str>,
    cwd: &str,
    argv: &[String],
    fresh: bool,
    state: Option<&Path>,
    select: &mut dyn FnMut(&Read, &mut Record<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    let windowed = state.is_some();
    let Some(id) = conversation.filter(|c| crate::find::transcripts::valid_id(c)) else {
        return Ok(None);
    };
    let cwd = crate::session::effective_cwd(argv, cwd)?;
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    // The cache's lock is held only to find or settle a slot, never while a store is read.
    let mut cached = |key: String,
                      update: &mut dyn FnMut(&mut Read, &mut Record<'_>) -> anyhow::Result<()>,
                      record: &mut Record<'_>|
     -> anyhow::Result<T> {
        let key = format!(
            "{key}:{windowed}:{}",
            state.map_or_else(String::new, |p| p.to_string_lossy().into_owned())
        );
        let slot = READS.lock().unwrap_or_else(|e| e.into_inner()).slot(&key);
        let (raws, bytes) = {
            let mut read = slot.lock().unwrap_or_else(|e| e.into_inner());
            read.windowed = windowed;
            read.index_dir = state.map(Path::to_path_buf);
            read.reuse_only = fresh;
            read.with_generation(state, &key, |read| update(read, record))?;
            let selected = select(&read, record);
            if let Some(indexed) = &read.indexed {
                indexed.hot.lock().unwrap_or_else(|e| e.into_inner()).scan = None;
            }
            (selected?, read.resident_bytes())
        };
        READS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settle(&key, bytes);
        Ok(raws)
    };
    match harness {
        "hermes" => {
            let db = hermes_db(argv);
            if !db.exists() {
                return Ok(None);
            }
            let Some(stamp) = hermes_resolver::probe(id, |sql| hermes_query(&db, sql))? else {
                return Ok(None);
            };
            cached(
                format!("hermes:{}:{id}", db.display()),
                &mut |read, record| {
                    let mut source = match read.hermes.take() {
                        Some(source) => source,
                        None => hermes_materializer::Source::new()?,
                    };
                    let done = (|| {
                        source.refresh(id, stamp.clone(), |sql| hermes_query(&db, sql))?;
                        // Even an unchanged source must verify the saved generation checkpoint.
                        read.update_source(TranscriptSource::Derived(source.file()), record)?;
                        Ok(())
                    })();
                    read.hermes = Some(source);
                    done
                },
                &mut |row, _, out, mode| hermes_message(row, out, mode),
            )
            .map(Some)
        }
        "claude" => {
            let path = crate::session::claude_home(argv)
                .join("projects")
                .join(crate::find::transcripts::slug(&cwd))
                .join(format!("{id}.jsonl"));
            if !path.exists() {
                return Ok(None);
            }
            cached(
                format!("claude:{}", path.display()),
                &mut |read, record| read.update(&path, record),
                &mut |v, _, out, mode| claude_with_inputs(v, id, out, mode),
            )
            .map(Some)
        }
        "codex" => {
            let path = if crate::session::is_agent_on(argv) {
                crate::session::launcher_rollout_path(argv, id)?
            } else {
                crate::session::codex_home(argv, Some(id))?.and_then(|root| {
                    rollout_roots(&[root.join("sessions"), root.join("archived_sessions")], id)
                })
            };
            let Some(path) = path else {
                return Ok(None);
            };
            cached(
                format!("codex:{}", path.display()),
                &mut |read, record| read.update(&path, record),
                &mut |v, identity, out, mode| {
                    if v["type"] == "session_meta" {
                        *identity = v["payload"]["id"] == id;
                    } else if *identity {
                        codex_with_inputs(v, out, mode);
                    }
                },
            )
            .map(Some)
        }
        "opencode" => {
            let setting = |key: &str| {
                argv.iter()
                    .skip(1)
                    .take_while(|a| a.contains('='))
                    .filter_map(|a| a.split_once('='))
                    .find(|(k, v)| *k == key && !v.is_empty())
                    .map(|(_, v)| std::path::PathBuf::from(v))
            };
            let home = setting("HOME").unwrap_or(home);
            let db = setting("XDG_DATA_HOME")
                .unwrap_or_else(|| dir("XDG_DATA_HOME", &home, ".local/share"))
                .join("opencode/opencode.db");
            if !db.exists() {
                return Ok(None);
            }
            let modern = sqlite(
                &db,
                "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='session_message';",
            )? == "1";
            let modern_revision = if modern {
                sqlite(
                    &db,
                    &format!(
                        "SELECT coalesce(max(time_updated),0)||':'||count(*) FROM session_message WHERE session_id='{id}';"
                    ),
                )?
            } else {
                "0:0".into()
            };
            let modern = modern && modern_revision != "0:0";
            let revision = if modern {
                format!("v2:{modern_revision}")
            } else {
                format!(
                    "v1:{}",
                    sqlite(
                        &db,
                        &format!(
                            "SELECT coalesce(max(time_updated),0)||':'||count(*) FROM part WHERE session_id='{id}';"
                        ),
                    )?
                )
            };
            // The store changes parts in place: read again whole when its revision moves.
            cached(format!("opencode:{}:{id}", db.display()), &mut |read, _| {
                if read.revision == revision {
                    return Ok(());
                }
                let query = if modern {
                    format!("SELECT json_object('type',type,'time',time_created,'message',json(data)) FROM session_message WHERE session_id='{id}' AND length(data) <= {MAX_LINE} AND json_valid(data) ORDER BY seq;")
                } else {
                    format!(
                        "SELECT json_object('role',json_extract(m.data,'$.role'),'time',m.time_created,'part',json(p.data)) FROM part p JOIN message m ON m.id=p.message_id WHERE p.session_id='{id}' AND length(p.data) <= {MAX_LINE} AND json_valid(p.data) AND json_valid(m.data) ORDER BY m.time_created, m.id, p.id;"
                    )
                };
                let rows = sqlite(&db, &query)?;
                read.opencode(&revision, &rows);
                Ok(())
            }, &mut |_, _, _, _| {})
            .map(Some)
        }
        _ => Ok(None),
    }
}
#[cfg(test)]
fn rollout(sessions: &Path, id: &str) -> Option<std::path::PathBuf> {
    rollout_roots(&[sessions.to_path_buf()], id)
}

#[derive(Clone, PartialEq, Eq)]
struct RolloutStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: std::time::SystemTime,
}

fn rollout_stamp(path: &Path) -> Option<RolloutStamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some(RolloutStamp {
        device: m.dev(),
        inode: m.ino(),
        size: m.len(),
        modified: m.modified().ok()?,
    })
}

#[derive(Clone)]
struct RolloutPaths {
    dirs: Vec<(std::path::PathBuf, Option<RolloutStamp>)>,
    files: Vec<(std::path::PathBuf, Option<RolloutStamp>)>,
    selected: Option<std::path::PathBuf>,
}

fn rollout_roots(roots: &[std::path::PathBuf], id: &str) -> Option<std::path::PathBuf> {
    type Key = (Vec<std::path::PathBuf>, String);
    static FOUND: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<Key, RolloutPaths>>,
    > = std::sync::LazyLock::new(Default::default);
    let key = (roots.to_vec(), id.to_string());
    let cached = FOUND
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned();
    if let Some(mut cached) = cached
        && cached
            .dirs
            .iter()
            .all(|(path, old)| rollout_stamp(path) == *old)
    {
        if cached
            .files
            .iter()
            .all(|(path, old)| rollout_stamp(path) == *old)
        {
            return cached.selected;
        }
        let paths: Vec<_> = cached.files.iter().map(|(path, _)| path.clone()).collect();
        cached.selected = crate::rollout::choose_best(&paths, None);
        for (path, stamp) in &mut cached.files {
            *stamp = rollout_stamp(path);
        }
        let selected = cached.selected.clone();
        FOUND
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, cached);
        return selected;
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut stack: Vec<_> = roots.iter().cloned().map(|root| (root, 0)).collect();
    while let Some((at, depth)) = stack.pop() {
        dirs.push((at.clone(), rollout_stamp(&at)));
        for entry in std::fs::read_dir(&at).into_iter().flatten().flatten() {
            let (path, kind) = (entry.path(), entry.file_type().ok()?);
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() && depth < 4 {
                stack.push((path, depth + 1));
            } else if kind.is_file() && crate::rollout::matches(&name, id) {
                files.push((path.clone(), rollout_stamp(&path)));
            }
        }
    }
    let paths: Vec<_> = files.iter().map(|(path, _)| path.clone()).collect();
    let selected = crate::rollout::choose_best(&paths, None);
    let entry = RolloutPaths {
        dirs,
        files,
        selected: selected.clone(),
    };
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    if found.len() >= 256 {
        found.clear();
    }
    found.insert(key, entry);
    selected
}
pub(crate) fn hermes_db(argv: &[String]) -> std::path::PathBuf {
    let setting = |name: &str| {
        argv.iter()
            .take_while(|a| *a == "env" || a.contains('='))
            .filter_map(|a| a.strip_prefix(name)?.strip_prefix('='))
            .filter(|v| !v.is_empty())
            .last()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os(name)
                    .filter(|v| !v.is_empty())
                    .map(Into::into)
            })
    };
    setting("HERMES_HOME")
        .unwrap_or_else(|| setting("HOME").unwrap_or_default().join(".hermes"))
        .join("state.db")
}
fn hermes_query(db: &Path, sql: &str) -> anyhow::Result<String> {
    #[cfg(test)]
    SQL_READS.with_borrow_mut(|reads| reads.push((db.to_string_lossy().into(), sql.into())));
    hermes_sql::query(db, sql)
}

/// A per-turn id must be the same active local continuation native resume selects.
pub(crate) fn hermes_caller(argv: &[String], id: &str, title: &str) -> bool {
    if !crate::find::transcripts::valid_id(id) || !crate::find::transcripts::valid_id(title) {
        return false;
    }
    hermes_resolver::probe(title, |sql| hermes_query(&hermes_db(argv), sql))
        .is_ok_and(|stamp| stamp.is_some_and(|stamp| stamp.tip == id && stamp.active))
}

fn json_key(values: &[&Value]) -> String {
    serde_json::to_string(values).expect("JSON values serialize")
}

fn hermes_display_key(row: &Value) -> String {
    json_key(&[
        &row["role"],
        &row["content"],
        &row["time"],
        &row["callid"],
        &row["calls"],
        &row["name"],
    ])
}

fn hermes_text(row: &Value) -> String {
    let stored = row["content"].as_str().unwrap_or_default();
    let content = stored
        .strip_prefix("\0json:")
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| Value::String(stored.to_string()));
    content_text(&masked_json(&content))
}

fn hermes_carrier_text(text: &str) -> Option<&str> {
    const PRIOR: &str = "[PRIOR CONTEXT — for reference only; not a new message]";
    const SPLIT: &str = "[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]";
    const END: &str =
        "--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---";
    if let Some((prior, _)) = text.split_once(SPLIT) {
        let prior = prior.trim();
        Some(prior.strip_prefix(PRIOR).unwrap_or(prior).trim())
    } else {
        text.split_once(END).map(|(_, prior)| prior.trim())
    }
}

fn hermes_message(row: &Value, out: &mut Vec<Entry>, mode: InputMode) {
    let at = row["time"]
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n as u64);
    let text = hermes_text(row);
    let text = if row["summary"] == 1 || row["kind"] == "compression_summary" {
        out.push(Entry::Note(COMPACTED.into(), at));
        let Some(prior) = hermes_carrier_text(&text) else {
            return;
        };
        prior.to_string()
    } else {
        text
    };
    match row["role"].as_str().unwrap_or_default() {
        "user" if !text.is_empty() => out.push(Entry::Person(text, at)),
        "assistant" => {
            if !text.is_empty() {
                out.push(Entry::Agent(text, at));
            }
            if let Some(calls) = row["calls"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            {
                for call in calls.as_array().into_iter().flatten() {
                    let name = call["function"]["name"].as_str().unwrap_or("tool");
                    let id = call["id"]
                        .as_str()
                        .or_else(|| call["call_id"].as_str())
                        .unwrap_or_default();
                    let input = call["function"]["arguments"]
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_else(|| call["function"]["arguments"].clone());
                    tool(id, name, &input, at, out, mode);
                }
            }
        }
        "tool" => out.push(Entry::Result {
            id: row["callid"].as_str().unwrap_or_default().into(),
            failed: serde_json::from_str::<Value>(&text)
                .ok()
                .is_some_and(|v| v["error"].is_string() || v["is_error"] == true),
            text,
        }),
        _ => {}
    }
}

#[cfg(test)]
thread_local! {
    static SQL_READS: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}
fn sqlite(db: &Path, query: &str) -> anyhow::Result<String> {
    #[cfg(test)]
    SQL_READS.with_borrow_mut(|reads| reads.push((db.to_string_lossy().into(), query.into())));
    let out = crate::child_command("sqlite3")
        .args([
            "-batch",
            "-readonly",
            "-init",
            "/dev/null",
            "-cmd",
            ".timeout 100",
        ])
        .arg(db)
        .arg(query)
        .stdin(std::process::Stdio::null())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()?;
    anyhow::ensure!(
        out.status.success() && out.stdout.len() as u64 <= MAX_READ,
        "OpenCode store unreadable"
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn forward_pages_reach_every_part_of_a_long_first_answer_in_order() {
        let raws = [
            Raw {
                role: Role::Person,
                at: None,
                status: None,
                parts: vec![Part::Text("first question".into())],
            },
            Raw {
                role: Role::Agent,
                at: None,
                status: None,
                parts: (0..101)
                    .map(|i| Part::Text(format!("paragraph {i}")))
                    .collect(),
            },
            Raw {
                role: Role::Person,
                at: None,
                status: None,
                parts: vec![Part::Text("next question".into())],
            },
        ];
        let mut cursor = (0, 0);
        let mut seen = vec![];
        while cursor.0 < raws.len() {
            let (page, start) = window_after(
                raws.len(),
                cursor,
                WINDOW,
                Some(PARTS),
                |i| Ok((raws[i].role, raws[i].at, raws[i].parts.len(), None)),
                |i, p| Ok(block(&raws[i].parts[p])),
            )
            .unwrap();
            assert_eq!(start, cursor);
            assert!(!page.is_empty());
            for turn in &page {
                seen.extend((turn.first..turn.first + turn.blocks.len()).map(|p| (turn.index, p)));
            }
            let last = page.last().unwrap();
            let end = last.first + last.blocks.len();
            cursor = if end < last.parts {
                (last.index, end)
            } else {
                (last.index + 1, 0)
            };
        }
        let expected: Vec<_> = raws
            .iter()
            .enumerate()
            .flat_map(|(i, raw)| (0..raw.parts.len()).map(move |p| (i, p)))
            .collect();
        assert_eq!(seen, expected);
        let (empty, _) = window_after(
            raws.len(),
            (usize::MAX, usize::MAX),
            WINDOW,
            Some(PARTS),
            |_| unreachable!(),
            |_, _| unreachable!(),
        )
        .unwrap();
        assert!(empty.is_empty());
    }
    fn exchanges(replies: &[usize]) -> Vec<Raw> {
        let mut raws = vec![];
        for (i, parts) in replies.iter().enumerate() {
            raws.push(Raw {
                role: Role::Person,
                at: None,
                status: None,
                parts: vec![Part::Text(format!("request {i}"))],
            });
            raws.push(Raw {
                role: Role::Agent,
                at: None,
                status: None,
                parts: (0..*parts)
                    .map(|p| Part::Text(format!("part {p}")))
                    .collect(),
            });
        }
        raws
    }
    fn nearest(raws: &[Raw], place: (usize, usize), previous: bool) -> Option<usize> {
        nearest_request(
            raws.len(),
            place,
            previous,
            |i| Ok(raws[i].role),
            |i| {
                Ok(raws[i].parts.iter().find_map(|p| match p {
                    Part::Text(t) => Some(t.clone()),
                    _ => None,
                }))
            },
        )
        .unwrap()
    }
    #[test]
    fn a_request_is_decided_by_what_the_page_shows() {
        let request = |t: &str| is_person_request(Some(t));
        assert!(request("explain the design"));
        assert!(request("[not a relay] explain"));
        assert!(request(
            "[from scratch](https://example.invalid) explain the design"
        ));
        assert!(request(
            "  \n[from scratch](https://example.invalid) explain"
        ));
        assert!(request("`[from` code first"));
        assert!(!request("[from host-a ~/x] please review"));
        assert!(!request("  \n [from a] relayed"));
        assert!(!request("**[from helper]** please check"));
        assert!(!request("> [from helper] quoted header"));
        assert!(!request("\\[from helper] escaped bracket"));
        assert!(!is_person_request(None));
        assert_eq!(
            rendered_head("<p><strong>[from helper]</strong> &amp; more</p>"),
            "[from helper] & more"
        );
        assert_eq!(rendered_head("<p>&#91;from x&#x5D;</p>"), "[from x]");
    }
    #[test]
    fn nearest_request_is_found_across_a_long_reply_in_one_lookup() {
        // Requests at turns 0, 2, 4; the reply at turn 3 holds 50,000 parts, and the lookup
        // reads only metadata and the first text of the turns it passes.
        let raws = exchanges(&[3, 50_000, 3]);
        let mut parts_read = 0;
        let found = nearest_request(
            raws.len(),
            (5, 0),
            true,
            |i| Ok(raws[i].role),
            |i| {
                parts_read += 1;
                Ok(Some(match &raws[i].parts[0] {
                    Part::Text(t) => t.clone(),
                    _ => unreachable!(),
                }))
            },
        )
        .unwrap();
        assert_eq!(found, Some(4));
        assert_eq!(parts_read, 1);
        assert_eq!(nearest(&raws, (4, 0), true), Some(2));
        assert_eq!(nearest(&raws, (2, 0), true), Some(0));
        assert_eq!(nearest(&raws, (0, 0), true), None);
    }
    #[test]
    fn nearest_request_treats_a_started_turn_as_before_the_place() {
        let raws = exchanges(&[3, 3, 3]);
        // The window begins inside the request's own turn: its first part is earlier.
        assert_eq!(nearest(&raws, (2, 1), true), Some(2));
        assert_eq!(nearest(&raws, (2, 0), true), Some(0));
        // Forward from the newest end: a turn not yet started is next; a started one is not.
        assert_eq!(nearest(&raws, (2, 0), false), Some(2));
        assert_eq!(nearest(&raws, (2, 1), false), Some(4));
        assert_eq!(nearest(&raws, (4, 1), false), None);
        assert_eq!(nearest(&raws, (6, 0), false), None);
        assert_eq!(nearest(&raws, (usize::MAX, 0), true), Some(4));
    }
    #[test]
    fn nearest_request_skips_relayed_and_non_person_turns() {
        let mut raws = exchanges(&[2, 2, 2]);
        raws[2].parts = vec![Part::Text("  [from a] hello".into())];
        raws[4].parts = vec![Part::Detail(Detail::Plan, "no text".into(), None)];
        raws[4].role = Role::Person;
        assert_eq!(nearest(&raws, (5, 0), true), Some(0));
        assert_eq!(nearest(&raws, (0, 0), false), Some(0));
        assert_eq!(nearest(&raws, (1, 0), false), None);
        raws[3].role = Role::Note;
        assert_eq!(nearest(&raws, (5, 0), true), Some(0));
    }
    #[test]
    fn nearest_request_scans_only_turns_when_every_request_is_relayed() {
        let mut raws = exchanges(&[1; 50_000]);
        for raw in raws.iter_mut().filter(|r| r.role == Role::Person) {
            raw.parts = vec![Part::Text("[from a] relayed".into())];
        }
        let started = std::time::Instant::now();
        assert_eq!(nearest(&raws, (raws.len(), 0), true), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
    #[test]
    fn rollout_selection_tracks_new_and_changed_files_across_stores() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let archives = dir.path().join("archived_sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archives).unwrap();
        let a = sessions.join("rollout-a-thread.jsonl");
        let b = archives.join("rollout-b-thread.jsonl");
        let c = sessions.join("rollout-c-thread.jsonl");
        let record = |stamp: &str| format!("{{\"timestamp\":\"{stamp}\"}}\n");
        std::fs::write(&a, record("2026-01-01T00:00:00Z")).unwrap();
        std::fs::write(&b, record("2026-01-02T00:00:00Z")).unwrap();
        std::fs::write(&c, record("2026-01-03T00:00:00Z")).unwrap();
        let roots = [sessions.clone(), archives.clone()];
        for _ in 0..3 {
            assert_eq!(super::rollout_roots(&roots, "thread"), Some(c.clone()));
        }
        std::fs::write(&a, record("2026-01-04T00:00:00.1Z")).unwrap();
        assert_eq!(super::rollout_roots(&roots, "thread"), Some(a.clone()));
        let added = archives.join("rollout-new-thread.jsonl");
        std::fs::write(&added, record("2026-01-05T00:00:00Z")).unwrap();
        assert_eq!(super::rollout_roots(&roots, "thread"), Some(added));
    }

    #[test]
    fn agent_on_review_rollout_cache_is_scoped_to_the_selected_store() {
        let temp = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        for label in ["one", "two"] {
            let sessions = temp.path().join(label).join("sessions");
            std::fs::create_dir_all(&sessions).unwrap();
            let path = sessions.join(format!("rollout-fixture-{id}.jsonl"));
            std::fs::write(&path, "").unwrap();
            assert_eq!(super::rollout(&sessions, &id), Some(path));
        }
        for wrapped in [false, true] {
            for label in ["one", "two"] {
                let root = temp.path().join(format!("{wrapped}-{label}"));
                let home = if wrapped {
                    root.join("codex-homes/a/codex-home")
                } else {
                    root.clone()
                };
                std::fs::create_dir_all(home.join("sessions")).unwrap();
                let records = [
                    json!({"type":"session_meta", "payload":{"id":id, "cwd":"/work"}}),
                    json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":label}]}}),
                ];
                let data = records.iter().map(|v| format!("{v}\n")).collect::<String>();
                let compressed = label == "two";
                let path = home.join("sessions").join(format!(
                    "rollout-fixture-{id}.jsonl{}",
                    if compressed { ".zst" } else { "" }
                ));
                let bytes = if compressed {
                    ruzstd::encoding::compress_to_vec(
                        data.as_bytes(),
                        ruzstd::encoding::CompressionLevel::Fastest,
                    )
                } else {
                    data.into_bytes()
                };
                std::fs::write(path, bytes).unwrap();
                let profile = vec![
                    "env".into(),
                    format!(
                        "{}={}",
                        if wrapped {
                            "AGENT_ON_STATE"
                        } else {
                            "CODEX_HOME"
                        },
                        root.display()
                    ),
                    if wrapped {
                        "codex-on".into()
                    } else {
                        "codex".into()
                    },
                    "route".into(),
                ];
                let turns = super::read("codex", Some(&id), "/work", &profile)
                    .unwrap()
                    .unwrap();
                assert_eq!(turns[0].parts, vec![super::Part::Text(label.into())]);
            }
        }
    }

    #[test]
    fn agent_on_review_task_transcript_uses_the_selected_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("parent");
        let task = temp.path().join("task");
        let checkout = temp.path().join("checkout");
        for dir in [&parent, &task, &checkout.join("knowledge")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let task = std::fs::canonicalize(task).unwrap();
        let id = "20261025T000000Z-task-abcdef";
        std::fs::write(
            checkout.join("knowledge/tasks.jsonl"),
            json!({"task_id":id, "event":"created", "worktree":task}).to_string(),
        )
        .unwrap();
        let profile = vec![
            "env".into(),
            format!("AGENT_ON_STATE={}", temp.path().display()),
            format!("AGENT_ON_CHECKOUT={}", checkout.display()),
            "claude-on".into(),
            "--task".into(),
            id.into(),
            "route".into(),
        ];
        let project = temp
            .path()
            .join("claude-config/projects")
            .join(crate::find::transcripts::slug(task.to_str().unwrap()));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("saved.jsonl"),
            format!(
                "{}\n",
                json!({"type":"user", "sessionId":"saved", "message":{"content":"task question"}})
            ),
        )
        .unwrap();
        assert!(
            super::read("claude", Some("saved"), parent.to_str().unwrap(), &profile)
                .unwrap()
                .is_some()
        );
    }

    use super::*;
    use serde_json::json;
    fn whole(raw: &Raw) -> Turn {
        window(std::slice::from_ref(raw), (0, 0), (1, 0), None)
            .0
            .remove(0)
    }
    fn texts(raws: &[Raw]) -> Vec<(Role, Vec<String>)> {
        raws.iter()
            .map(|r| {
                let parts = r
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t.clone()),
                        Part::Detail(..) => None,
                        Part::Tool {
                            name,
                            summary,
                            result,
                            ..
                        } => Some(format!(
                            "{name}({summary}) -> {}",
                            result.as_deref().unwrap_or("-")
                        )),
                    })
                    .collect();
                (r.role, parts)
            })
            .collect()
    }
    #[test]
    fn claude_native_paste_envelopes_preserve_exact_inner_text() {
        for (record, expected) in [
            (
                include_str!("../tests/fixtures/chat-paste/claude-person.json"),
                include_str!("../tests/fixtures/chat-paste/claude-person.expected.txt"),
            ),
            (
                include_str!("../tests/fixtures/chat-paste/claude-agent-message.json"),
                include_str!("../tests/fixtures/chat-paste/claude-agent-message.expected.txt"),
            ),
            (
                include_str!("../tests/fixtures/chat-paste/claude-no-padding.json"),
                include_str!("../tests/fixtures/chat-paste/claude-no-padding.expected.txt"),
            ),
            (
                include_str!("../tests/fixtures/chat-paste/claude-prefix.json"),
                include_str!("../tests/fixtures/chat-paste/claude-prefix.expected.txt"),
            ),
            (
                include_str!("../tests/fixtures/chat-paste/claude-suffix.json"),
                include_str!("../tests/fixtures/chat-paste/claude-suffix.expected.txt"),
            ),
        ] {
            let record: Value = serde_json::from_str(record).unwrap();
            for array in [false, true] {
                let mut record = record.clone();
                if array {
                    record["message"]["content"] =
                        json!([{"type":"text", "text":record["message"]["content"]}]);
                }
                let mut entries = vec![];
                claude(&record, "fixture", &mut entries);
                assert_eq!(entries, vec![Entry::Person(expected.into(), None)]);
            }
        }
    }
    #[test]
    fn native_paste_display_keeps_literal_content_and_other_record_kinds() {
        let inner = "\t first\r\n\r\n<system-reminder>literal pasted text</system-reminder>  \n";
        let wrap = |text: &str| {
            format!("\n\n<pasted_content id=\"a1f0\">\n{text}\n</pasted_content id=\"a1f0\">\n")
        };
        let nested = wrap("literal inner envelope");
        for (raw, expected) in [
            (wrap(inner), inner.to_string()),
            (
                wrap("<system-reminder>literal pasted text</system-reminder>"),
                "<system-reminder>literal pasted text</system-reminder>".into(),
            ),
            (
                wrap(&nested),
                "\n\nliteral inner envelope\n".into(),
            ),
            ("ordinary\t text  \n".into(), "ordinary\t text  \n".into()),
            ("<pasted_content id=\"e\">\n</pasted_content id=\"e\">".into(), "".into()),
            (wrap(""), "".into()),
            (
                "앞 <pasted_content id=\"a\">첫째</pasted_content id=\"a\"> 사이\t<pasted_content id=\"b\">둘째\r\n\n</pasted_content id=\"b\"> 뒤".into(),
                "앞 첫째 사이\t둘째\r\n 뒤".into(),
            ),
            (
                "<pasted_content id=\"a\">unclosed".into(),
                "<pasted_content id=\"a\">unclosed".into(),
            ),
            (
                "<pasted_content id=\"a\" broken>body</pasted_content id=\"a\">".into(),
                "<pasted_content id=\"a\" broken>body</pasted_content id=\"a\">".into(),
            ),
            (
                "Literal <pasted_content id=\"a1f0\">example</pasted_content>".into(),
                "Literal <pasted_content id=\"a1f0\">example</pasted_content>".into(),
            ),
            (
                wrap("mismatched").replace(
                    "</pasted_content id=\"a1f0\">",
                    "</pasted_content id=\"other\">",
                ),
                wrap("mismatched").replace(
                    "</pasted_content id=\"a1f0\">",
                    "</pasted_content id=\"other\">",
                ),
            ),
        ] {
            let mut entries = vec![];
            claude(
                &json!({"type":"user","message":{"content":raw}}),
                "fixture",
                &mut entries,
            );
            assert_eq!(entries, vec![Entry::Person(expected, None)]);
        }
        let raw = wrap("tool and agent text");
        let mut entries = vec![];
        claude(
            &json!({"type":"assistant","message":{"content":[{"type":"text","text":raw}]}}),
            "fixture",
            &mut entries,
        );
        assert_eq!(
            entries,
            vec![
                Entry::Agent(raw.clone(), None),
                Entry::Status(
                    StatusScope::Current,
                    RecordedStatus {
                        reply: Some(ReplyMetadata::default()),
                        context: Some(ContextStatus::default()),
                        ..RecordedStatus::default()
                    }
                )
            ]
        );
        entries.clear();
        claude(
            &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":raw}]}}),
            "fixture",
            &mut entries,
        );
        assert_eq!(
            entries,
            vec![Entry::Result {
                id: "t".into(),
                text: raw,
                failed: false
            }]
        );
    }
    #[test]
    fn claude_input_sent_during_a_turn_is_the_persons_words() {
        let id = "c0ffee";
        let queued = |prompt: Value, mode: &str, kind: &str| json!({"type":"attachment","sessionId":id,"attachment":{"type":"queued_command","prompt":prompt,"commandMode":mode,"origin":{"kind":kind}}});
        let records = [
            json!({"type":"user","sessionId":id,"message":{"role":"user","content":"First."}}),
            json!({"type":"assistant","sessionId":id,"message":{"role":"assistant","content":[{"type":"text","text":"Working."}]}}),
            queued(json!("Also check the docs."), "prompt", "human"),
            queued(
                json!([{"type":"text","text":"Look at this."},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"x"}}]),
                "prompt",
                "human",
            ),
            queued(
                json!("<task-notification>\n<task-id>b1</task-id>\n</task-notification>"),
                "task-notification",
                "task-notification",
            ),
            json!({"type":"assistant","sessionId":id,"message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}),
        ];
        let mut entries = vec![];
        for r in &records {
            claude(r, id, &mut entries);
        }
        assert_eq!(
            texts(&turns(&entries)),
            [
                (Role::Person, vec!["First.".to_string()]),
                (Role::Agent, vec!["Working.".to_string()]),
                (Role::Person, vec!["Also check the docs.".to_string()]),
                (Role::Person, vec!["Look at this.".to_string()]),
                (Role::Agent, vec!["Done.".to_string()]),
            ]
        );
    }
    #[test]
    fn claude_background_notices_are_not_the_persons_words() {
        let id = "c0ffee";
        let notice = "<task-notification>\n<task-id>b1</task-id>\n</task-notification>";
        let records = [
            json!({"type":"user","sessionId":id,"origin":{"kind":"task-notification","producer":"session-task"},"message":{"role":"user","content":notice}}),
            json!({"type":"user","sessionId":id,"message":{"role":"user","content":notice}}),
            json!({"type":"user","sessionId":id,"origin":{"kind":"human"},"message":{"role":"user","content":notice}}),
        ];
        let mut entries = vec![];
        for r in &records {
            claude(r, id, &mut entries);
        }
        assert_eq!(
            texts(&turns(&entries)),
            [(Role::Person, vec![notice.to_string()])]
        );
    }
    #[test]
    fn claude_turns_take_tool_results_into_the_agent_turn() {
        let id = "c0ffee";
        let rec = |v: Value| {
            let mut v = v;
            v["sessionId"] = id.into();
            v
        };
        let records = [
            rec(
                json!({"type":"user","message":{"role":"user","content":"Add a retry limit."},"timestamp":"2026-10-24T01:00:00Z"}),
            ),
            rec(
                json!({"type":"user","isMeta":true,"message":{"role":"user","content":"<local-command-caveat>"}}),
            ),
            rec(
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hidden"}]}}),
            ),
            rec(
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Reading it."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test -p upload","description":"Run tests"}}]}}),
            ),
            rec(
                json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"test result: ok","is_error":false}]}}),
            ),
            rec(
                json!({"type":"assistant","isSidechain":true,"message":{"role":"assistant","content":[{"type":"text","text":"a subagent"}]}}),
            ),
            json!({"type":"assistant","sessionId":"other","message":{"role":"assistant","content":[{"type":"text","text":"another conversation"}]}}),
            rec(
                json!({"type":"user","isCompactSummary":true,"message":{"role":"user","content":"Summary of the earlier work."}}),
            ),
            rec(
                json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"Now the docs."}]}}),
            ),
            rec(
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Edit","input":{"file_path":"docs/usage.md","old_string":"a","new_string":"b"}}]}}),
            ),
            rec(
                json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"no such file"}],"is_error":true}]}}),
            ),
        ];
        let mut entries = vec![];
        for r in &records {
            claude(r, id, &mut entries);
        }
        let raws = turns(&entries);
        assert_eq!(
            texts(&raws),
            [
                (Role::Person, vec!["Add a retry limit.".to_string()]),
                (
                    Role::Agent,
                    vec![
                        "Reading it.".into(),
                        "Bash(cargo test -p upload) -> test result: ok".into()
                    ]
                ),
                (Role::Note, vec!["Earlier turns summarized.".into()]),
                (Role::Person, vec!["Now the docs.".into()]),
                (
                    Role::Agent,
                    vec!["Edit(docs/usage.md) -> no such file".into()]
                ),
            ]
        );
        assert_eq!(raws[0].at, Some(1792803600));
        assert!(matches!(&raws[4].parts[0], Part::Tool { failed: true, .. }));
    }
    #[test]
    fn codex_exec_summary_names_the_inner_command() {
        let mut entries = vec![];
        codex(
            &json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"inner","input":"// @exec: {\"max_output_tokens\": 1000}\ntext(await tools.exec_command({cmd:'tail -n 20 build.log'}));"}}),
            &mut entries,
        );
        assert!(
            matches!(&entries[0], Entry::Tool { name, summary, input: RecordedInput::Text(script), .. }
            if name == "exec_command" && summary == "tail -n 20 build.log" && script.contains("tools.exec_command"))
        );
    }
    #[test]
    fn code_mode_summaries_keep_literals_and_dynamic_arguments_distinct() {
        for (script, name, text) in [
            (
                r#"text(await tools.exec_command({"cmd":"printf \"한글\\n\""}));"#,
                "exec_command",
                "printf \"한글\\n\"",
            ),
            (
                "/* tools.wrong({cmd:'wrong'}) */ text('tools.wrong()'); await tools.exec_command({cmd:`tail build.log`});",
                "exec_command",
                "tail build.log",
            ),
            (
                "await tools.exec_command({cmd:'first'}); await tools.write_stdin({session_id:4});",
                "exec_command",
                "first (+1 calls)",
            ),
            (
                "await tools.exec_command({cmd: command});",
                "exec_command",
                "",
            ),
            (
                "await tools.exec_command({cmd: 'prefix' + command});",
                "exec_command",
                "",
            ),
            (
                "await tools.exec_command({cmd: `tail ${file}`});",
                "exec_command",
                "",
            ),
            (
                "await tools.exec_command({nested:{cmd:'wrong'},cmd:'correct'});",
                "exec_command",
                "correct",
            ),
            (
                "await tools.apply_patch('*** Begin Patch\\n*** End Patch');",
                "apply_patch",
                "*** Begin Patch",
            ),
            (
                "await tools.web__run({query:'sample'});",
                "web__run",
                "sample",
            ),
            (
                "const pattern=/tools.fake({cmd:'wrong'})/; await tools.exec_command({cmd:'correct'});",
                "exec_command",
                "correct",
            ),
        ] {
            assert_eq!(
                code_mode_summary(script),
                Some((name.into(), text.into())),
                "{script}"
            );
        }
        assert_eq!(
            code_mode_summary("text('tools.exec_command({cmd:1})')"),
            None
        );
        assert_eq!(
            code_mode_summary("await tools.exec_command({cmd:'unfinished"),
            Some(("exec_command".into(), String::new()))
        );
        let (_, text) = code_mode_summary(
            "await tools.exec_command({cmd:'echo ghp_SYNTHETIC_SECRET_CANARY_0123456789'});",
        )
        .expect("literal call");
        assert!(!mask(&text).contains("SYNTHETIC_SECRET_CANARY"));
    }
    #[test]
    fn codex_turns_skip_injected_instructions_and_pair_calls_with_outputs() {
        let records = [
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /home/user/my-project"}]}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Make the list reload."}]}}),
            json!({"type":"response_item","payload":{"type":"reasoning","summary":[]}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"ls src\"]}","call_id":"c1"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"main.rs"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/list.rs","call_id":"c2","status":"completed"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c2","output":[{"type":"input_text","text":"Done"}]}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"It reloads now."}]}}),
            json!({"type":"compacted","payload":{"message":"Earlier turns summarized."}}),
        ];
        let mut entries = vec![];
        for r in &records {
            codex(r, &mut entries);
        }
        assert_eq!(
            texts(&turns(&entries)),
            [
                (Role::Person, vec!["Make the list reload.".to_string()]),
                (
                    Role::Agent,
                    vec![
                        "shell(ls src) -> main.rs".into(),
                        "apply_patch(*** Begin Patch) -> Done".into(),
                        "It reloads now.".into()
                    ]
                ),
                (Role::Note, vec!["Earlier turns summarized.".into()]),
            ]
        );
    }
    #[test]
    fn a_compaction_shows_one_line_not_its_summary() {
        let summary = "Primary request and intent: pages of the agent's own working notes.";
        let mut entries = vec![];
        claude(
            &json!({"type":"user","sessionId":"c","isCompactSummary":true,"message":{"role":"user","content":summary}}),
            "c",
            &mut entries,
        );
        claude(
            &json!({"type":"user","sessionId":"c","isCompactSummary":true,"message":{"role":"user","content":[{"type":"text","text":summary}]}}),
            "c",
            &mut entries,
        );
        codex(
            &json!({"type":"compacted","payload":{"message":summary}}),
            &mut entries,
        );
        opencode_message(
            "compaction",
            None,
            &json!({"summary":summary}),
            &mut entries,
        );
        let notes: Vec<_> = entries
            .iter()
            .map(|e| match e {
                Entry::Note(text, _) => text.as_str(),
                _ => panic!("a compaction is a note"),
            })
            .collect();
        assert_eq!(notes, vec!["Earlier turns summarized."; 4]);
    }

    #[test]
    fn opencode_parts_make_turns() {
        let mut entries = vec![];
        opencode(
            "user",
            Some(1),
            &json!({"type":"text","text":"Write the usage page."}),
            &mut entries,
        );
        opencode(
            "assistant",
            Some(2),
            &json!({"type":"tool","callID":"o1","tool":"write","state":{"status":"completed","input":{"filePath":"docs/usage.md"},"output":"Wrote 64 lines"}}),
            &mut entries,
        );
        opencode(
            "assistant",
            Some(3),
            &json!({"type":"text","text":"Done."}),
            &mut entries,
        );
        opencode(
            "assistant",
            Some(3),
            &json!({"type":"step-start"}),
            &mut entries,
        );
        assert_eq!(
            texts(&turns(&entries)),
            [
                (Role::Person, vec!["Write the usage page.".to_string()]),
                (
                    Role::Agent,
                    vec![
                        "write(docs/usage.md) -> Wrote 64 lines".into(),
                        "Done.".into()
                    ]
                ),
            ]
        );
    }
    #[test]
    fn details_are_masked_and_running_opencode_tools_are_pending() {
        let mut entries = vec![];
        opencode(
            "assistant",
            Some(1),
            &json!({"type":"tool","id":"q","name":"question",
            "state":{"status":"running","content":[],"input":{"questions":[{"question":"Pick a sample"}]}}}),
            &mut entries,
        );
        assert!(!entries.iter().any(|e| matches!(e, Entry::Result { .. })));
        entries.push(Entry::Detail(
            Detail::Reasoning,
            "sk-proj-0123456789abcdef0123456789abcdef".into(),
            Some(2),
        ));
        let raws = turns(&entries);
        let rendered = serde_json::to_string(&whole(&raws[0])).unwrap();
        assert!(!rendered.contains("0123456789abcdef"));
        assert!(
            matches!(&whole(&raws[0]).blocks[2], Block::Detail { more: true, text, .. } if text.is_empty())
        );
        let part = &raws[0].parts[2];
        let Part::Detail(_, body, _) = part else {
            panic!("recorded reasoning")
        };
        let disclosed = reasoning_text(part, &reasoning_revision(body)).unwrap();
        assert_eq!(reasoning_text(part, "stale"), None);
        assert!(disclosed.contains("masked") && !disclosed.contains("0123456789abcdef"));
        assert!(
            matches!(&raws[0].parts[0], Part::Tool { result: None, input, .. } if input.display().is_some_and(|s| s.contains("Pick a sample")))
        );
    }
    #[test]
    fn every_result_in_one_modern_message_is_bounded() {
        let rows = serde_json::to_string(&json!({"type":"assistant","time":1000,"message":{"content":[
            {"type":"tool","id":"a","name":"read","state":{"status":"completed","input":{},"content":[{"type":"text","text":"a".repeat(KEEP+10)}]}},
            {"type":"tool","id":"b","name":"read","state":{"status":"completed","input":{},"content":[{"type":"text","text":"b".repeat(KEEP+10)}]}}
        ]}})).unwrap();
        let mut read = Read::default();
        read.opencode("v2:1", &rows);
        let results = read
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::Result { text, .. } => Some(text.len()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results, vec![KEEP, KEEP]);
    }
    #[test]
    fn local_file_links_become_paths_without_enabling_other_schemes() {
        for dest in [
            "file:///tmp/report.md",
            "file:/tmp/report.md",
            "file://localhost/tmp/report.md",
        ] {
            let Block::Text { html, .. } = block(&Part::Text(format!("[report]({dest})"))) else {
                panic!("text")
            };
            assert!(html.contains("href=\"/tmp/report.md\""), "{html}");
        }
        for dest in [
            "file://other/tmp/report.md",
            "javascript:alert(1)",
            "file:////other/report.md",
        ] {
            let Block::Text { html, .. } = block(&Part::Text(format!("[report]({dest})"))) else {
                panic!("text")
            };
            assert!(!html.contains("href="), "{html}");
        }
    }
    #[test]
    fn rendered_text_is_inert_and_tool_output_is_capped() {
        let raw = Raw {
            role: Role::Agent,
            at: None,
                status: None,
            parts: vec![
                Part::Text("**done** <script>alert(1)</script>\n\n<img src=x onerror=alert(2)>\n\n![p](https://example.com/p.png)".into()),
                Part::Tool { id: "t".into(), name: "Bash".into(), summary: "x".repeat(500), input: RecordedInput::None, result: Some("line\n".repeat(1000)), failed: false },
            ],
        };
        let turn = whole(&raw);
        assert_eq!((turn.index, turn.first, turn.parts), (0, 0, 2));
        let Block::Text { html, .. } = &turn.blocks[0] else {
            panic!("text first")
        };
        assert!(html.contains("<strong>done</strong>"), "{html}");
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("<img"), "{html}");
        assert!(!html.contains("src=\"https://example.com"), "{html}");
        let Block::Tool {
            summary,
            result,
            more,
            ..
        } = &turn.blocks[1]
        else {
            panic!("tool second")
        };
        assert!(
            summary.chars().count() <= SUMMARY + 1
                && result.as_ref().unwrap().chars().count() <= RESULT + 1
                && *more
        );
        assert_eq!(
            tool_result(std::slice::from_ref(&raw), 0, "t")
                .unwrap()
                .len(),
            5000
        );
    }
    #[test]
    fn a_long_turn_comes_in_parts_newest_first() {
        let tool = |i: usize| Part::Tool {
            id: format!("t{i}"),
            name: "Bash".into(),
            summary: format!("step {i}"),
            input: RecordedInput::None,
            result: Some("ok".into()),
            failed: false,
        };
        let raws = vec![
            Raw {
                role: Role::Person,
                at: None,
                status: None,
                parts: vec![Part::Text("go".into())],
            },
            Raw {
                role: Role::Agent,
                at: None,
                status: None,
                parts: (0..100).map(tool).collect(),
            },
        ];
        let summaries = |t: &Turn| {
            t.blocks
                .iter()
                .map(|b| match b {
                    Block::Tool { summary, .. } => summary.clone(),
                    Block::Text { html, .. } => html.clone(),
                    Block::Detail { text, .. } => text.clone(),
                })
                .collect::<Vec<_>>()
        };
        // The newest: only the turn's last parts, and where they begin.
        let (turns, start) = window(&raws, (0, 0), (2, 0), Some(PARTS));
        assert_eq!((turns.len(), start), (1, (1, 100 - PARTS)));
        assert_eq!(
            (turns[0].index, turns[0].first, turns[0].parts),
            (1, 100 - PARTS, 100)
        );
        assert_eq!(
            summaries(&turns[0]).last().map(String::as_str),
            Some("step 99")
        );
        // Scrolled up: the parts before those, then the rest of the turn and the turn before it.
        let (turns, start) = window(&raws, (0, 0), start, Some(PARTS));
        assert_eq!(
            (turns.len(), turns[0].blocks.len(), start),
            (1, PARTS, (1, 100 - 2 * PARTS))
        );
        let (turns, start) = window(&raws, (0, 0), start, Some(PARTS));
        assert_eq!(
            (turns.len(), turns[1].blocks.len(), start),
            (2, 100 - 2 * PARTS, (0, 0))
        );
        // A poll: only the parts from the one the page may not have whole.
        let (turns, start) = window(&raws, (1, 98), (2, 0), Some(usize::MAX));
        assert_eq!(
            (summaries(&turns[0]), start),
            (vec!["step 98".to_string(), "step 99".into()], (1, 98))
        );
    }
    #[test]
    fn whole_turn_callers_can_reach_a_turn_above_the_byte_budget() {
        let raws = vec![
            Raw {
                role: Role::Person,
                at: None,
                status: None,
                parts: vec![Part::Text("go".into())],
            },
            Raw {
                role: Role::Agent,
                at: None,
                status: None,
                parts: (0..1000)
                    .map(|i| Part::Tool {
                        id: format!("t{i}"),
                        name: "Bash".into(),
                        summary: format!("step {i}"),
                        input: RecordedInput::None,
                        result: Some("x".repeat(RESULT)),
                        failed: false,
                    })
                    .collect(),
            },
        ];
        let (turns, start) = window(&raws, (0, 0), (2, 0), None);
        assert_eq!(start, (1, 0));
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].blocks.len(), 1000);
        assert!(serde_json::to_vec(&turns[0]).unwrap().len() > BUDGET);
        let (older, start) = window(&raws, (0, 0), start, None);
        assert_eq!(start, (0, 0));
        assert_eq!(older[0].role, Role::Person);
        let (poll, start) = window(&raws, (1, 0), (2, 0), None);
        assert_eq!(start, (1, 0));
        assert_eq!(poll[0].blocks.len(), 1000);
        let (parts, start) = window(&raws, (0, 0), (2, 0), Some(PARTS));
        assert_eq!(start, (1, 960));
        assert_eq!(parts[0].blocks.len(), PARTS);
    }
    include!("../tests/fixtures/conversation-mask-main.rs");
    fn assert_main_mask_coverage(text: &str) {
        let mut actual = Vec::new();
        mask_spans(text, |span| actual.push(span));
        let mut at = 0;
        for (start, end) in main_masked_spans(text) {
            while at < actual.len() && actual[at].end <= start {
                at += 1;
            }
            assert!(
                at < actual.len() && actual[at].start <= start && actual[at].end >= end,
                "main masked {start}..{end}; candidate spans {actual:?}; input {:?}",
                text.chars().take(240).collect::<String>()
            );
        }
    }
    #[test]
    fn every_secret_corpus_shape_keeps_main_mask_coverage() {
        let shapes: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../tests/fixtures/chat-view-secret-shapes.json"
        ))
        .unwrap();
        for shape in shapes {
            assert_main_mask_coverage(shape["text"].as_str().unwrap());
        }
    }
    #[test]
    fn empty_url_password_keeps_named_separator_coverage() {
        for name in ["key", "token", "secret", "password", "passwd", "pwd"] {
            assert_main_mask_coverage(&format!("{name}://abcdefghijklmnop:@"));
        }
    }
    #[test]
    fn input_masks_whole_values_touched_by_a_split_private_key() {
        let input = RecordedInput::Json(json!({"public":"before", "lines":[
            "-----BEGIN PRIVATE KEY-----", "SPLIT_BODY_FIRST", 123456789,
            {"nested":"SPLIT_BODY_SECOND"}, "-----END PRIVATE KEY-----", "after"
        ]}));
        let text = input.display().unwrap();
        assert!(text.contains("before") && text.contains("after"));
        assert!(!text.contains("SPLIT_BODY") && !text.contains("123456789"));
        assert!(serde_json::from_str::<Value>(&text).is_ok());
    }
    #[test]
    fn reasoning_revision_does_not_distinguish_masked_values() {
        assert_eq!(
            reasoning_revision("public password=abcdefghijklmnop"),
            reasoning_revision("public password=qrstuvwxyzabcdef")
        );
    }
    #[test]
    fn result_preview_masks_past_the_visible_cut_and_keeps_more() {
        let text = format!("{}ghp_{} public after", "x ".repeat(990), "a".repeat(4000));
        assert_eq!(result_preview(&text), cap(&mask(&text), RESULT));
        let text = format!(
            "{}-----BEGIN PRIVATE KEY-----\n{}",
            "x ".repeat(990),
            "body".repeat(16000)
        );
        let (preview, more) = result_preview(&text);
        assert!(more && !preview.contains("body") && preview.contains("masked"));
    }
    #[test]
    fn masking_adversarial_megabyte_runs_is_linear() {
        for text in [
            "eyJ".repeat(350_000),
            "eyJ_".repeat(262_144),
            "eyJ.".repeat(262_144),
            "ghp_".repeat(262_144),
            "-----BEGIN ".repeat(100_000),
            "Bearer ".repeat(150_000),
            "://".repeat(350_000),
        ] {
            let started = std::time::Instant::now();
            let _ = mask(&text);
            assert!(
                started.elapsed() < std::time::Duration::from_millis(500),
                "{} bytes took {:?}",
                text.len(),
                started.elapsed()
            );
        }
    }
    #[test]
    fn masking_a_long_run_of_separators_takes_milliseconds() {
        // Text an agent read reaches `mask`: 256 KiB of '=' (or 'a=a=…', or '://' repeated) must
        // not cost seconds per tap or poll (the value run was scanned at every '=' before the
        // name before it was checked).
        for text in [
            "=".repeat(256 * 1024),
            "a=".repeat(128 * 1024),
            ":".repeat(256 * 1024),
            "://".repeat(85 * 1024),
        ] {
            let t = std::time::Instant::now();
            let out = mask(&text);
            let took = t.elapsed();
            assert_eq!(out.len(), text.len(), "nothing here is a secret");
            assert!(
                took < std::time::Duration::from_millis(500),
                "{} bytes of {:?}… took {took:?}",
                text.len(),
                &text[..4]
            );
        }
        // The secret after a secret word is still hidden.
        assert!(!mask("api_key=abcdefghijklmnopqrstuvwxyz").contains("abcdefghijklmnop"));
    }
    #[test]
    fn masking_repeated_begin_candidates_is_linear() {
        // Each `-----BEGIN ` looked for the newline ending its line, to the end of the text.
        let text = "-----BEGIN ".repeat(1024 * 1024 / 11);
        let t = std::time::Instant::now();
        let out = mask(&text);
        let took = t.elapsed();
        assert_eq!(out, text, "no private-key keyword");
        assert!(
            took < std::time::Duration::from_millis(100),
            "{} bytes took {took:?}",
            text.len()
        );
    }
    #[test]
    fn secrets_stay_hidden_after_random_trigger_prefixes() {
        const PIECES: [&str; 48] = [
            "sk-",
            "sk-ant-",
            "sk-proj-",
            "ghp_",
            "gho_",
            "github_pat_",
            "AKIA",
            "AIza",
            "xox",
            "xoxb-",
            "Bearer ",
            "bearer ",
            "eyJ",
            ".",
            "key=",
            "token=",
            "secret=",
            "password=",
            "api_key",
            "pwd",
            ": ",
            "=",
            ":",
            "\"",
            "'",
            "://",
            "https://",
            "user:pass@host",
            "@",
            "/",
            "-----BEGIN ",
            "PRIVATE KEY",
            "-----END ",
            "-----",
            " ",
            "\n",
            "-",
            "_",
            "+",
            "~",
            "é",
            "abcdefghij",
            "ABCDEFGHIJ",
            "0123456789",
            "a",
            "Z",
            "9",
            "Zm9v",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..50_000 {
            let len = next(40);
            let text: String = (0..len).map(|_| PIECES[next(PIECES.len())]).collect();
            assert_main_mask_coverage(&text);
            let _ = mask(&text);
            for secret in [
                "ghp_SYNTHETIC_CANARY_0123456789",
                "-----BEGIN PRIVATE KEY-----\\nSYNTHETIC_CANARY_0123456789\\n-----END PRIVATE KEY-----",
                "-----BEGIN RSA PRIVATE KEY-----SYNTHETIC_CANARY_0123456789-----END RSA PRIVATE KEY-----",
                "-----BEGIN EC PRIVATE KEY\\nSYNTHETIC_CANARY_0123456789\\n-----END EC PRIVATE KEY-----",
                "-----begin encrypted private key\nSYNTHETIC_CANARY_0123456789\n-----end encrypted private key-----",
            ] {
                let combined = format!("{text}{secret}");
                assert_main_mask_coverage(&combined);
                let masked = mask(&combined);
                assert!(!masked.contains("SYNTHETIC_CANARY_0123456789"), "{text:?}");
            }
        }
    }
    #[test]
    fn incomplete_private_key_headers_still_hide_the_body() {
        for label in [
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "EC PRIVATE KEY",
            "OPENSSH PRIVATE KEY",
            "ENCRYPTED PRIVATE KEY",
            "SSH2 ENCRYPTED PRIVATE KEY",
        ] {
            for newline in ["\n", "\\n"] {
                let prefix =
                    format!("before -----BEGIN {label}{newline}SYNTHETIC_PRIVATE_BODY{newline}");
                let closed = mask(&format!("{prefix}-----END {label}-----\nafter"));
                assert!(
                    closed.contains("before")
                        && closed.contains("after")
                        && closed.contains("[masked]")
                );
                assert!(!closed.contains("SYNTHETIC_PRIVATE_BODY"));
                let open = mask(&prefix);
                assert!(open.contains("before") && open.contains("[masked]"));
                assert!(!open.contains("SYNTHETIC_PRIVATE_BODY"));
            }
        }
    }
    #[test]
    fn key_shaped_values_never_leave_the_server() {
        let env = "OPENAI_API_KEY=sk-proj-AbC123def456GHI789jkl012mno345\nANTHROPIC_API_KEY=sk-ant-api03-xyzXYZ0123456789abcdefABCDEF\n";
        let masked = mask(env);
        assert!(
            !masked.contains("AbC123def456") && !masked.contains("xyzXYZ0123456789"),
            "{masked}"
        );
        assert!(
            masked.contains("OPENAI_API_KEY=") && masked.contains("[masked]"),
            "{masked}"
        );
        for secret in [
            "push with ghp_0123456789abcdefghijABCDEFGHIJ0123 now",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
            "aws AKIAIOSFODNN7EXAMPLE key",
            "slack xoxb-1234567890-abcdefghijklmn",
            "token=0123456789abcdef0123456789abcdef",
            "\"client_secret\": \"Zm9vYmFyYmF6cXV4cXV1eDEyMzQ1Njc4OTA=\"",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmU\n-----END OPENSSH PRIVATE KEY-----",
        ] {
            let m = mask(secret);
            assert!(m.contains("[masked]"), "{secret} -> {m}");
            for long in [
                "0123456789abcdefghij",
                "11ABCDEFG0123456789",
                "IOSFODNN7EXAMPLE",
                "1234567890-abcdef",
                "0123456789abcdef0123",
                "Zm9vYmFyYmF6",
                "b3BlbnNzaC1rZXkt",
            ] {
                assert!(!m.contains(long), "{secret} -> {m}");
            }
        }
        // Bearer tokens, JWTs, Google keys and a password in a URL.
        for (secret, long) in [
            (
                "Authorization: Bearer abcdef0123456789ABCDEF.ghij",
                "abcdef0123456789ABCDEF",
            ),
            (
                "curl -H 'authorization: bearer zyxw9876543210zyxw98' x",
                "zyxw9876543210zyxw98",
            ),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U ok",
                "dozjgNryP4J3jVmNHl0w5N",
            ),
            (
                "maps AIzaSyA1bcdEfGhIjKlMnOpQrStUvWxYz012345 key",
                "SyA1bcdEfGhIjKlMnOpQrSt",
            ),
            (
                "git clone https://user:hunter2pass@example.com/repo.git",
                "hunter2pass",
            ),
            ("postgres://admin:s3cr3t@db.local:5432/app", "s3cr3t"),
        ] {
            let m = mask(secret);
            assert!(
                m.contains("[masked]") && !m.contains(long),
                "{secret} -> {m}"
            );
        }
        assert_eq!(
            mask("https://example.com:8080/path and user@example.com"),
            "https://example.com:8080/path and user@example.com"
        );
        for plain in [
            "a risk-free task-runner skips steps",
            "token=short",
            "see sk-1 and sk-2",
            "password: (ask the person)",
        ] {
            assert_eq!(mask(plain), plain);
        }
        // Rendered text, tool summaries and results, and "more" are all masked.
        let raw = Raw {
            role: Role::Agent,
            at: None,
            status: None,
            parts: vec![
                Part::Text(format!("Found {env}")),
                Part::Tool {
                    id: "r".into(),
                    name: "Read".into(),
                    summary: "export TOKEN=0123456789abcdef0123456789abcdef".into(),
                    input: RecordedInput::None,
                    result: Some(env.into()),
                    failed: false,
                },
            ],
        };
        let shown = serde_json::to_string(&whole(&raw)).unwrap();
        assert!(
            !shown.contains("AbC123def456") && !shown.contains("0123456789abcdef0123"),
            "{shown}"
        );
        assert!(
            !tool_result(std::slice::from_ref(&raw), 0, "r")
                .unwrap()
                .contains("xyzXYZ0123456789")
        );
    }
    #[test]
    fn a_huge_message_is_cut_and_the_cache_keeps_to_its_bounds() {
        let raw = Raw {
            role: Role::Person,
            at: None,
            status: None,
            parts: vec![Part::Text("word ".repeat(100_000))],
        };
        let Block::Text { html, .. } = &whole(&raw).blocks[0] else {
            panic!("text")
        };
        assert!(html.len() < 200 * 1024, "{}", html.len());
        let mut cache = Cache::new(1000, 2);
        for key in ["a", "b", "c"] {
            cache.slot(key);
            cache.settle(key, 10);
        }
        assert_eq!(cache.keys().len(), 2, "count bound");
        cache.slot("b");
        cache.settle("b", 10);
        cache.slot("d");
        cache.settle("d", 990);
        let mut keys = cache.keys();
        keys.sort();
        assert_eq!(
            keys,
            ["b", "d"],
            "past the byte bound the least recently used (c) goes, not b (just used) or d (just read)"
        );
    }
    #[test]
    fn opencode_rows_are_bounded_like_a_transcript() {
        let row = |part: Value| json!({"role":"assistant","time":2000,"part":part}).to_string();
        let rows = [
            row(json!({"type":"text","text":"Reading it."})),
            row(
                json!({"type":"tool","callID":"o1","tool":"read","state":{"status":"completed","input":{},"output":"x".repeat(KEEP * 4)}}),
            ),
        ]
        .join("\n");
        let mut read = Read::default();
        read.opencode("1:2", &rows);
        assert_eq!(read.entries.len(), 3);
        let Some(Entry::Result { text, .. }) = read.entries.last() else {
            panic!("result")
        };
        assert_eq!(
            text.len(),
            KEEP,
            "a tool result is cut as a transcript's is"
        );
        assert_eq!(
            read.bytes,
            "Reading it.".len() + 2 * "o1".len() + "read".len() + KEEP
        );
        // A new revision replaces what was read, not adds to it.
        read.opencode("2:1", &row(json!({"type":"text","text":"Done."})));
        assert_eq!(read.entries, [Entry::Agent("Done.".into(), Some(2))]);
        assert_eq!((read.revision.as_str(), read.bytes), ("2:1", 5));
    }
    fn hermes_write(db: &Path, sql: &str) {
        let out = crate::child_command("sqlite3")
            .arg(db)
            .arg(sql)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fn hermes_snapshot(root: &Path) -> (Vec<Raw>, String) {
        let argv = vec![
            "env".into(),
            format!("HERMES_HOME={}", root.display()),
            "hermes".into(),
        ];
        read_with(
            "hermes",
            Some("pctl-incremental"),
            "/work",
            &argv,
            false,
            None,
            &mut |read, _| Ok((turns(&read.entries), read.generation.clone())),
        )
        .unwrap()
        .unwrap()
    }
    #[test]
    fn hermes_invisible_backfill_and_append_keep_the_generation() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.db");
        hermes_write(&db, include_str!("../tests/fixtures/hermes/schema.sql"));
        hermes_write(
            &db,
            "INSERT INTO sessions(id,source,title,started_at,message_count) VALUES('local','cli','pctl-incremental',1,1); INSERT INTO messages(session_id,role,content,timestamp) VALUES('local','user','Question',1);",
        );
        let (_, generation) = hermes_snapshot(root.path());
        hermes_write(
            &db,
            "UPDATE messages SET api_content='model-facing backfill'; UPDATE sessions SET transcript_revision=transcript_revision+1; INSERT INTO messages(session_id,role,content,timestamp) VALUES('local','assistant','Answer',2); UPDATE sessions SET message_count=2;",
        );
        let (rows, appended) = hermes_snapshot(root.path());
        assert_eq!(
            texts(&rows),
            [
                (Role::Person, vec!["Question".into()]),
                (Role::Agent, vec!["Answer".into()])
            ]
        );
        assert_eq!(
            generation, appended,
            "invisible API backfill plus append does not reopen the view"
        );
    }
    #[test]
    fn hermes_unchanged_poll_fetches_no_payload_and_append_fetches_only_the_suffix() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.db");
        hermes_write(&db, include_str!("../tests/fixtures/hermes/schema.sql"));
        hermes_write(
            &db,
            "INSERT INTO sessions(id,source,title,started_at,message_count) VALUES('local','cli','pctl-incremental',1,1); INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('local','user','Question',1,1,'first');",
        );
        hermes_snapshot(root.path());
        SQL_READS.with_borrow_mut(Vec::clear);
        hermes_snapshot(root.path());
        SQL_READS.with_borrow(|reads| {
            assert!(
                reads.iter().all(|(_, sql)| !sql.contains("'content'")),
                "an unchanged poll must not fetch message bodies"
            )
        });
        hermes_write(
            &db,
            "INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('local','assistant','Answer',2,2,'second'); UPDATE sessions SET message_count=2;",
        );
        SQL_READS.with_borrow_mut(Vec::clear);
        hermes_snapshot(root.path());
        let payload: Vec<_> = SQL_READS.with_borrow(|reads| {
            reads
                .iter()
                .filter(|(_, sql)| sql.contains("'content'"))
                .map(|(_, sql)| sql.clone())
                .collect()
        });
        assert!(!payload.is_empty());
        for query in payload {
            let rows = sqlite(&db, &query).unwrap();
            let ids: Vec<_> = rows
                .lines()
                .map(|line| {
                    serde_json::from_str::<Value>(line).unwrap()["id"]
                        .as_i64()
                        .unwrap()
                })
                .collect();
            assert_eq!(ids, [2], "the payload query fetches only the appended row");
            let plan = sqlite(&db, &format!("EXPLAIN QUERY PLAN {query}")).unwrap();
            assert!(
                !plan.contains("SCAN m"),
                "payload queries must start from the selected session's index: {plan}"
            );
        }
    }
    #[test]
    fn hermes_history_larger_than_one_sql_response_remains_readable() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.db");
        hermes_write(&db, include_str!("../tests/fixtures/hermes/schema.sql"));
        hermes_write(
            &db,
            "INSERT INTO sessions(id,source,title,started_at,message_count) VALUES('local','cli','pctl-incremental',1,81); INSERT INTO messages(session_id,role,content,timestamp) VALUES('local','user','Large history',1); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<80) INSERT INTO messages(session_id,role,content,timestamp,tool_call_id) SELECT 'local','tool',printf('%0900000d',i),i+1,'tool-'||i FROM n;",
        );
        let (rows, _) = hermes_snapshot(root.path());
        assert!(!rows.is_empty());
        assert!(
            rows[0]
                .parts
                .iter()
                .any(|p| matches!(p, Part::Text(t) if t=="Large history"))
        );
    }
    #[test]
    fn hermes_private_schema_reads_the_titled_conversation() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.db");
        let sql = format!(
            "{}\nINSERT INTO sessions(id,source,title,started_at) VALUES('local-private','cli','pctl-example',1);\nINSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('local-private','user','Choose Red or Blue.',2,1,'u1'),('local-private','assistant','Red.',3,2,'a1');",
            include_str!("../tests/fixtures/hermes/schema.sql")
        );
        let result = crate::child_command("sqlite3")
            .arg(&db)
            .arg(sql)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let argv = vec![
            "env".into(),
            format!("HERMES_HOME={}", root.path().display()),
            "hermes".into(),
            "chat".into(),
            "--tui".into(),
        ];
        let raws = read("hermes", Some("pctl-example"), "/work", &argv)
            .unwrap()
            .expect("Hermes has a saved conversation");
        assert_eq!(
            texts(&raws),
            [
                (Role::Person, vec!["Choose Red or Blue.".into()]),
                (Role::Agent, vec!["Red.".into()])
            ]
        );
    }
    #[test]
    fn hermes_display_projection_and_generation_follow_the_private_schema() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.db");
        let write = |sql: &str| {
            let out = crate::child_command("sqlite3")
                .arg(&db)
                .arg(sql)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(include_str!("../tests/fixtures/hermes/schema.sql"));
        write("INSERT INTO sessions(id,source,title,started_at) VALUES('ancestor','cli',NULL,1),('tip','cli','pctl-example',2),('foreign','discord','pctl-foreign',1); UPDATE sessions SET end_reason='compression' WHERE id='ancestor'; UPDATE sessions SET parent_session_id='ancestor' WHERE id='tip';
        INSERT INTO messages(session_id,role,content,timestamp,active,compacted,display_order,message_uid) VALUES('ancestor','user','Original question',1,0,1,1,'u'),('ancestor','assistant','Original answer',2,0,1,2,'a'),('tip','user','Original question',1,1,0,3,'u');
        INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid,display_metadata) VALUES('tip','user','Model context only',3,4,'hidden','{\"model_only\":true}');
        INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('tip','user',char(0)||'json:[{\"type\":\"text\",\"text\":\"Follow up\"}]',4,5,'u2');
        INSERT INTO messages(session_id,role,content,tool_calls,timestamp,display_order,message_uid) VALUES('tip','assistant','Checking.','[{\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"terminal\",\"arguments\":\"{\\\"command\\\":\\\"echo example\\\"}\"}}]',5,6,'a2');
        INSERT INTO messages(session_id,role,content,tool_call_id,timestamp,display_order,message_uid) VALUES('tip','tool','example','call-1',6,7,'t');
        INSERT INTO messages(session_id,role,content,timestamp,active,compacted,display_order,message_uid) VALUES('tip','user','Rewound',7,0,0,8,'gone');");
        write(
            "UPDATE sessions SET message_count=(SELECT count(*) FROM messages WHERE session_id=sessions.id AND active=1);",
        );
        let argv = vec![
            "env".into(),
            format!("HERMES_HOME={}", root.path().display()),
            "hermes".into(),
            "chat".into(),
        ];
        let snapshot = |id| {
            read_with(
                "hermes",
                Some(id),
                "/work",
                &argv,
                false,
                None,
                &mut |r, _| Ok((texts(&turns(&r.entries)), r.generation.clone())),
            )
            .unwrap()
        };
        let (rows, first) = snapshot("pctl-example").unwrap();
        assert_eq!(
            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            [Role::Person, Role::Agent, Role::Person, Role::Agent]
        );
        assert_eq!(rows[0].1, ["Original question"]);
        assert_eq!(rows[2].1, ["Follow up"]);
        assert!(
            rows[3]
                .1
                .iter()
                .any(|s| s.contains("terminal(echo example) -> example"))
        );
        assert!(
            snapshot("pctl-foreign").is_none(),
            "a platform conversation is never a TUI transcript"
        );
        write(
            "INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('tip','assistant','Done.',8,9,'a3'); UPDATE sessions SET message_count=message_count+1 WHERE id='tip';",
        );
        assert_eq!(
            snapshot("pctl-example").unwrap().1,
            first,
            "append retains the generation"
        );
        write("UPDATE messages SET content='Rewritten' WHERE message_uid='a';");
        let rewritten = snapshot("pctl-example").unwrap().1;
        assert_ne!(
            rewritten, first,
            "a same-count rewrite invalidates retained history"
        );
        write(
            "UPDATE messages SET active=0,compacted=1 WHERE session_id='tip' AND active=1; UPDATE sessions SET message_count=0 WHERE id='tip';",
        );
        let compacted = snapshot("pctl-example").unwrap().1;
        assert_ne!(
            compacted, rewritten,
            "compaction changes generation even when display text survives"
        );
        assert_eq!(
            snapshot("pctl-example").unwrap().1,
            compacted,
            "one reset per change"
        );
        write(
            "UPDATE sessions SET model_config='{\"_branched_from\":\"ancestor\"}' WHERE id='tip';",
        );
        assert!(
            !snapshot("pctl-example")
                .unwrap()
                .0
                .iter()
                .any(|r| r.1 == ["Original answer"]),
            "forks do not expose ancestors"
        );
    }
    #[test]
    fn generation_tracks_rewrites_but_not_jsonl_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        let line = |text: &str| {
            format!(
                "{}\n",
                json!({"type":"user","sessionId":"s","message":{"role":"user","content":text}})
            )
        };
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        std::fs::write(&path, line("one")).unwrap();
        let mut read = Read::default();
        read.update(&path, &mut parse).unwrap();
        let original = read.generation.clone();
        assert!(uuid::Uuid::parse_str(&original).is_ok());
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, line("two").as_bytes()).unwrap();
        read.update(&path, &mut parse).unwrap();
        assert_eq!(read.generation, original);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, format!("{}{}", line("new"), line("two"))).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified + std::time::Duration::from_secs(1))
            .unwrap();
        read.update(&path, &mut parse).unwrap();
        assert_ne!(
            read.generation, original,
            "same-size replacement is a new generation"
        );
        let replaced = read.generation.clone();
        std::fs::write(&path, line("cut")).unwrap();
        read.update(&path, &mut parse).unwrap();
        assert_ne!(read.generation, replaced, "shorter replacement");
        let shorter = read.generation.clone();
        let new_path = dir.path().join("new.jsonl");
        std::fs::write(&new_path, line("cut")).unwrap();
        std::fs::rename(&new_path, &path).unwrap();
        read.update(&path, &mut parse).unwrap();
        assert_ne!(read.generation, shorter, "replaced file identity");
    }
    #[test]
    fn generation_store_failures_keep_live_rows_and_log_once() {
        for fail_open in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            std::fs::create_dir(&state).unwrap();
            let file = dir.path().join("source");
            let line = |text: &str| {
                format!(
                    "{}\n",
                    json!({"type":"user","sessionId":"s","message":{"role":"user","content":text}})
                )
            };
            std::fs::write(&file, line("one")).unwrap();
            let mut read = Read::default();
            let update = |read: &mut Read| {
                read.update(&file, &mut |v, _, out, mode| {
                    claude_with_inputs(v, "s", out, mode)
                })
            };
            read.with_generation(Some(&state), "fault-test", update)
                .unwrap();
            let original = read.generation.clone();
            let store = state.join("transcript-generations");
            let saved = state.join("saved-store");
            let break_store = || {
                std::fs::rename(&store, &saved).unwrap();
                std::fs::write(&store, "not a directory").unwrap();
            };
            if fail_open {
                break_store();
            }
            std::fs::write(&file, format!("{}{}", line("one"), line("two"))).unwrap();
            read.with_generation(Some(&state), "fault-test", |read| {
                if !fail_open {
                    break_store();
                }
                update(read)
            })
            .unwrap();
            assert_eq!(
                read.generation, original,
                "an append must keep the reading token"
            );
            assert_eq!(turns(&read.entries).len(), 2);
            std::fs::write(&file, line("rewritten")).unwrap();
            read.with_generation(Some(&state), "fault-test", update)
                .unwrap();
            let rewritten = read.generation.clone();
            assert!(!rewritten.is_empty());
            assert_ne!(
                rewritten, original,
                "failed persistence must keep rewrite detection"
            );
            assert_eq!(
                turns(&read.entries)[0].parts,
                vec![Part::Text("rewritten".into())]
            );
            std::fs::rename(&store, state.join("broken-store")).unwrap();
            std::fs::rename(&saved, &store).unwrap();
            for _ in 0..3 {
                read.with_generation(Some(&state), "fault-test", update)
                    .unwrap();
                assert_eq!(
                    read.generation, rewritten,
                    "recovery must not reset the live reader"
                );
            }
            let log = std::fs::read_to_string(state.join("conversation.log")).unwrap();
            assert_eq!(
                log.lines().count(),
                1,
                "one diagnostic per failed cached reader"
            );
            assert!(log.contains("generation_store_unavailable"));
        }
    }
    #[test]
    fn generation_survives_cache_eviction_after_verifying_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let verify = |read: &mut Read| {
            let epoch = generation::Store::open(dir.path(), "cache-eviction").unwrap();
            epoch.prepare(read);
            read.update(&path, &mut |_, _, _, _| {}).unwrap();
            epoch.settle(read).unwrap();
        };
        let mut cache = Cache::new(1024, 1);
        let slot = cache.slot("a");
        let weak = std::sync::Arc::downgrade(&slot);
        verify(&mut slot.lock().unwrap());
        let before = slot.lock().unwrap().generation.clone();
        drop(slot);
        cache.slot("b");
        assert!(
            weak.upgrade().is_none(),
            "evicted read and its generation are dropped"
        );
        let slot = cache.slot("a");
        verify(&mut slot.lock().unwrap());
        assert_eq!(slot.lock().unwrap().generation, before);
    }
    #[test]
    fn opencode_generation_keeps_incremental_updates_and_rejects_changed_history() {
        let row = |role: &str, part: Value| json!({"role":role,"time":1000,"part":part});
        let text = |s: &str| json!({"type":"text","text":s});
        let mut rows = vec![
            row("user", text("Question")),
            row("assistant", text("Earlier")),
            row(
                "assistant",
                json!({"type":"tool","callID":"t","tool":"read","state":{"status":"running","input":{}}}),
            ),
            row("assistant", text("Streaming")),
        ];
        let encoded = |rows: &[Value]| {
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut read = Read::default();
        read.opencode("1", &encoded(&rows));
        let initial = read.generation.clone();
        rows[2]["part"]["state"]["input"] = json!({"path":"sample"});
        read.opencode("2", &encoded(&rows));
        assert_eq!(
            read.generation, initial,
            "pending tool input is polled again"
        );
        rows[2]["part"]["state"]["status"] = json!("completed");
        rows[2]["part"]["state"]["output"] = json!("done");
        read.opencode("3", &encoded(&rows));
        assert_eq!(
            read.generation, initial,
            "pending result before the newest part"
        );
        rows[3]["part"]["text"] = json!("Streaming continued");
        read.opencode("4", &encoded(&rows));
        assert_eq!(read.generation, initial, "newest part is polled again");
        rows[1]["part"]["text"] = json!("Rewritten earlier part");
        read.opencode("5", &encoded(&rows));
        assert_ne!(
            read.generation, initial,
            "earlier part is outside the poll cursor"
        );
        let rewritten = read.generation.clone();
        rows.push(row("user", text("Next question")));
        rows.push(row("assistant", text("Next answer")));
        read.opencode("6", &encoded(&rows));
        assert_eq!(
            read.generation, rewritten,
            "new turns append to the retained history"
        );
        rows[2]["part"]["state"]["output"] = json!("Rewritten completed result");
        read.opencode("7", &encoded(&rows));
        assert_ne!(
            read.generation, rewritten,
            "completed result in an earlier turn"
        );
    }
    #[test]
    fn a_transcript_is_read_once_then_only_what_was_appended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        let line = |t: &str| {
            format!(
                "{}\n",
                json!({"type":"user","sessionId":"s","message":{"role":"user","content":t}})
            )
        };
        std::fs::write(&path, format!("{}{}", line("one"), line("two"))).unwrap();
        let (mut read, calls) = (Read::default(), std::cell::Cell::new(0));
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            calls.set(calls.get() + 1);
            claude_with_inputs(v, "s", out, mode)
        };
        read.update(&path, &mut parse).unwrap();
        assert_eq!(read.entries.len(), 2);
        // Appended, with a record still being written: only the complete new line is read.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(
            &mut f,
            format!("{}{{\"type\":\"user\",\"sess", line("three")).as_bytes(),
        )
        .unwrap();
        read.update(&path, &mut parse).unwrap();
        assert_eq!((read.entries.len(), calls.get()), (3, 3));
        // Rewritten shorter (a new conversation file at the same path): read again from the start.
        std::fs::write(&path, line("fresh")).unwrap();
        read.update(&path, &mut parse).unwrap();
        assert_eq!(read.entries, [Entry::Person("fresh".into(), None)]);
        // However long the file, it is read to its end; a record over the cap is skipped.
        let big = format!("{}\n", "x".repeat(MAX_LINE + 10));
        let many: String = (0..2000).map(|i| line(&format!("turn {i}"))).collect();
        std::fs::write(&path, format!("{big}{many}")).unwrap();
        read.update(&path, &mut parse).unwrap();
        assert_eq!(read.entries.len(), 2000);
        assert_eq!(
            read.entries.last(),
            Some(&Entry::Person("turn 1999".into(), None))
        );
        // A symlink is not followed.
        let link = dir.path().join("l.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Read::default().update(&link, &mut parse).is_err());
    }
    #[test]
    fn index_projection_ignores_malformed_shapes_and_preserves_result_ordinals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let rows = [
            json!({"type":"user","message":"malformed"}),
            json!({"type":"user","message":7}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"original result"}],"is_error":true},{"type":"text","text":"next question"}]}}),
        ];
        let text = rows
            .iter()
            .map(|v| v.to_string() + "\n")
            .collect::<String>();
        std::fs::write(&path, &text).unwrap();
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        let mut old = Read::default();
        old.update(&path, &mut parse).unwrap();
        let golden = turns(&old.entries);
        let mut indexed = Read {
            windowed: true,
            index_dir: Some(dir.path().into()),
            ..Default::default()
        };
        indexed.update(&path, &mut parse).unwrap();
        let actual = indexed
            .indexed
            .as_ref()
            .unwrap()
            .window((0, 0), (golden.len(), 0), Some(PARTS), &mut parse)
            .unwrap();
        assert_eq!(
            serde_json::to_value(actual.0).unwrap(),
            serde_json::to_value(window(&golden, (0, 0), (golden.len(), 0), Some(PARTS)).0)
                .unwrap()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn indexed_reads_require_private_state_without_transcript_directory_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(&path, "").unwrap();
        let mut read = Read {
            windowed: true,
            ..Default::default()
        };
        let error = read.update(&path, &mut |_, _, _, _| {}).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("private state directory required")
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn indexed_storage_uses_private_state_and_counts_only_resident_data() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = dir.path().join("transcript.jsonl");
        let line =
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"x".repeat(64000)}]}}).to_string() + "\n";
        std::fs::write(&path, line.repeat(100)).unwrap();
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        let mut read = Read {
            windowed: true,
            index_dir: Some(state.clone()),
            ..Default::default()
        };
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        for _ in 0..40 {
            let error = read.update(&path, &mut parse).unwrap_err();
            assert!(format!("{error:#}").contains("private state"));
        }
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(read.indexed.is_none());
        read.update(&path, &mut parse).unwrap();
        assert_eq!(
            std::fs::read_dir(&state).unwrap().count(),
            0,
            "index files are unlinked"
        );
        assert!(std::fs::metadata(&path).unwrap().len() > 6_000_000);
        assert!(
            read.resident_bytes() < 1024 * 1024,
            "plain offsets do not retain transcript bodies"
        );
    }

    #[test]
    fn compressed_misses_continue_forward_without_redecoding_previous_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl.zst");
        let lines: Vec<_> = (0..3)
            .map(|n| {
                json!({"type":"assistant","message":{"content":[{"type":"text","text":format!("part {n}")} ]}}).to_string()
                    + "\n"
            })
            .collect();
        std::fs::write(
            &path,
            ruzstd::encoding::compress_to_vec(
                lines.concat().as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        let calls = std::cell::Cell::new(0);
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            calls.set(calls.get() + 1);
            claude_with_inputs(v, "s", out, mode);
        };
        let mut read = Read {
            windowed: true,
            index_dir: Some(dir.path().into()),
            ..Default::default()
        };
        read.update(&path, &mut parse).unwrap();
        let indexed = read.indexed.as_ref().unwrap();
        *indexed.hot.lock().unwrap() = Hot::default();
        calls.set(0);
        let mut offset = 0;
        for line in lines.iter().take(2) {
            indexed
                .entry([offset, line.len() as u64, 0], &mut parse)
                .unwrap();
            offset += line.len() as u64;
        }
        assert_eq!(
            calls.get(),
            2,
            "each requested record is decoded once on a forward miss"
        );
    }

    #[test]
    fn indexed_timestamps_preserve_the_full_numeric_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        let mut lines = String::new();
        for at in [None, Some(0), Some(u64::MAX - 1), Some(u64::MAX)] {
            for (kind, content) in [
                ("user", json!("question")),
                ("assistant", json!([{"type":"text","text":"one"}])),
                ("assistant", json!([{"type":"text","text":"two"}])),
            ] {
                lines += &(json!({"type":kind,"timestamp":at,"message":{"content":content}})
                    .to_string()
                    + "\n");
            }
        }
        std::fs::write(&path, lines).unwrap();
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        let mut old = Read::default();
        old.update(&path, &mut parse).unwrap();
        let golden = turns(&old.entries);
        let mut indexed = Read {
            windowed: true,
            index_dir: Some(dir.path().into()),
            ..Read::default()
        };
        indexed.update(&path, &mut parse).unwrap();
        let actual = indexed
            .indexed
            .as_ref()
            .unwrap()
            .window((0, 0), (golden.len(), 0), Some(PARTS), &mut parse)
            .unwrap();
        let expected = window(&golden, (0, 0), (golden.len(), 0), Some(PARTS));
        assert_eq!(
            serde_json::to_value(actual.0).unwrap(),
            serde_json::to_value(expected.0).unwrap()
        );
    }

    #[test]
    fn a_failed_index_write_does_not_duplicate_parts_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        std::fs::write(&path, "").unwrap();
        let mut read = Read {
            windowed: true,
            index_dir: Some(dir.path().into()),
            ..Read::default()
        };
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        read.update(&path, &mut parse).unwrap();
        // An actual failed write after part of a multi-part record has entered the index.
        read.indexed.as_mut().unwrap().parts.file = std::fs::File::open(&path).unwrap();
        let content: Vec<_> = (0..1025)
            .map(|n| json!({"type":"text","text":format!("part {n}")}))
            .collect();
        std::fs::write(
            &path,
            json!({"type":"assistant","message":{"content":content}}).to_string() + "\n",
        )
        .unwrap();
        assert!(read.update(&path, &mut parse).is_err());
        if let Some(indexed) = &mut read.indexed {
            indexed.parts.file = anonymous(dir.path()).unwrap();
        }
        read.update(&path, &mut parse).unwrap();
        let actual = read
            .indexed
            .as_ref()
            .unwrap()
            .window((0, 0), (1, 0), Some(PARTS), &mut parse)
            .unwrap();
        assert_eq!((actual.0[0].parts, actual.1), (1025, (0, 985)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn full_index_write_retries_in_private_local_scratch_without_duplicate_parts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        std::fs::write(&path, "").unwrap();
        let mut read = Read {
            windowed: true,
            index_dir: Some(dir.path().into()),
            ..Default::default()
        };
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        read.update(&path, &mut parse).unwrap();
        read.indexed.as_mut().unwrap().parts.file = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let content: Vec<_> = (0..1025)
            .map(|n| json!({"type":"text","text":format!("part {n}")}))
            .collect();
        std::fs::write(
            &path,
            json!({"type":"assistant","message":{"content":content}}).to_string() + "\n",
        )
        .unwrap();
        read.update(&path, &mut parse).unwrap();
        let indexed = read.indexed.as_ref().unwrap();
        let scratch = indexed._directory.path().to_owned();
        assert_ne!(scratch, dir.path());
        assert!(indexed.snapshot.is_none());
        let (turns, start) = indexed
            .window((0, 0), (1, 0), Some(PARTS), &mut parse)
            .unwrap();
        assert_eq!((turns[0].parts, start), (1025, (0, 985)));
        drop(read);
        assert!(!scratch.exists());
    }

    #[test]
    fn duplicate_tool_ids_expand_the_first_available_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        let text = [
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"same","name":"Bash","input":{}},{"type":"tool_use","id":"same","name":"Bash","input":{}}]}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"same","content":"done"}]}}),
        ].iter().map(|v|v.to_string()+"\n").collect::<String>();
        std::fs::write(&path, text).unwrap();
        let mut read = Read {
            windowed: true,
            index_dir: Some(dir.path().into()),
            ..Read::default()
        };
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        read.update(&path, &mut parse).unwrap();
        let indexed = read.indexed.as_ref().unwrap();
        let expanded =
            (0..2).find_map(|p| result_text(&indexed.part(p, &mut parse).unwrap(), "same"));
        assert_eq!(expanded.as_deref(), Some("done"));
    }

    #[test]
    fn disk_windows_match_the_original_json_for_both_harnesses() {
        for harness in ["claude", "codex"] {
            let mut rows = vec![];
            let mut add = |v: Value| rows.push(v.to_string() + "\n");
            if harness == "codex" {
                add(json!({"type":"session_meta","payload":{"id":"s"}}));
            }
            for cycle in 0..70 {
                if harness == "claude" {
                    add(
                        json!({"type":"user","sessionId":"s","message":{"content":format!("Question {cycle}: 한글")}}),
                    );
                    for n in 0..45 {
                        add(
                            json!({"type":"assistant","sessionId":"s","message":{"content":[{"type":"text","text":format!("Answer {n} <script>x</script>")},{"type":"tool_use","id":format!("t{n}"),"name":"Bash","input":{"command":"echo hello"}}]}}),
                        );
                        add(
                            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":format!("t{n}"),"content":"hello 한글".repeat(40),"is_error":n%3==0}]}}),
                        );
                    }
                    add(
                        json!({"type":"user","isCompactSummary":true,"message":{"content":"Summary"}}),
                    );
                    add(
                        json!({"type":"user","sessionId":"other","message":{"content":"excluded"}}),
                    );
                } else {
                    add(
                        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("Question {cycle}")}]}}),
                    );
                    for n in 0..45 {
                        add(
                            json!({"type":"response_item","payload":{"type":"function_call","call_id":format!("t{n}"),"name":"exec","arguments":"{\"cmd\":\"echo hello\"}"}}),
                        );
                        add(
                            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":format!("t{n}"),"output":"hello 한글".repeat(40)}}),
                        );
                    }
                    add(json!({"type":"compacted","payload":{"message":"Summary"}}));
                }
            }
            let mut parse =
                |v: &Value, identity: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
                    if harness == "claude" {
                        claude_with_inputs(v, "s", out, mode);
                    } else if v["type"] == "session_meta" {
                        *identity = v["payload"]["id"] == "s";
                    } else if *identity {
                        codex_with_inputs(v, out, mode);
                    }
                };
            let dir = tempfile::tempdir().unwrap();
            for packed in [false, true] {
                let path = dir
                    .path()
                    .join(if packed { "c.jsonl.zst" } else { "c.jsonl" });
                let text = rows.concat();
                std::fs::write(
                    &path,
                    if packed {
                        ruzstd::encoding::compress_to_vec(
                            text.as_bytes(),
                            ruzstd::encoding::CompressionLevel::Fastest,
                        )
                    } else {
                        text.into_bytes()
                    },
                )
                .unwrap();
                let mut old = Read::default();
                old.update(&path, &mut parse).unwrap();
                let expected = turns(&old.entries);
                let mut read = Read {
                    windowed: true,
                    index_dir: Some(dir.path().into()),
                    ..Read::default()
                };
                read.update(&path, &mut parse).unwrap();
                assert!(
                    read.entries.is_empty(),
                    "no transcript bodies retained on the heap"
                );
                let indexed = read.indexed.as_ref().unwrap();
                assert_eq!(indexed.total, expected.len());
                for most in [None, Some(PARTS), Some(usize::MAX)] {
                    for (low, high) in [
                        ((0, 0), (expected.len(), 0)),
                        ((3, 7), (20, 5)),
                        ((expected.len() - 60, 0), (expected.len(), 0)),
                        ((0, 0), (1, 12)),
                        ((10, usize::MAX), (11, 0)),
                    ] {
                        if packed {
                            *indexed.hot.lock().unwrap() = Hot::default();
                        }
                        let actual = indexed.window(low, high, most, &mut parse).unwrap();
                        let golden = window(&expected, low, high, most);
                        assert_eq!(
                            serde_json::to_value(&actual.0).unwrap(),
                            serde_json::to_value(&golden.0).unwrap(),
                            "{harness}, packed={packed}, {low:?}..{high:?}, {most:?}"
                        );
                        assert_eq!(actual.1, golden.1);
                    }
                }
                read.update(&path, &mut parse).unwrap();
                assert_eq!(read.indexed.as_ref().unwrap().total, expected.len());
            }
        }
    }

    #[test]
    fn disk_windows_follow_append_partial_truncate_and_replacement() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        let line =
            |text: &str| json!({"type":"user","message":{"content":text}}).to_string() + "\n";
        let mut parse = |v: &Value, _: &mut bool, out: &mut Vec<Entry>, mode: InputMode| {
            claude_with_inputs(v, "s", out, mode)
        };
        std::fs::write(&path, line("one")).unwrap();
        let mut read = Read {
            windowed: true,
            index_dir: Some(dir.path().into()),
            ..Read::default()
        };
        for expected in [1, 2, 2, 3, 1, 1] {
            read.update(&path, &mut parse).unwrap();
            assert_eq!(read.indexed.as_ref().unwrap().total, expected);
            let total = read.indexed.as_ref().unwrap().total;
            let actual = read
                .indexed
                .as_ref()
                .unwrap()
                .window((0, 0), (total, 0), Some(PARTS), &mut parse)
                .unwrap();
            assert_eq!(actual.0.len(), expected);
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            match expected {
                1 if total == 1 && read.offset == line("one").len() as u64 => {
                    f.write_all(line("two").as_bytes()).unwrap();
                }
                2 if read.file.unwrap().2 == read.offset => {
                    f.write_all(b"{\"type\":\"user\",").unwrap();
                }
                2 => {
                    f.write_all(b"\"message\":{\"content\":\"three\"}}\n")
                        .unwrap();
                }
                3 => {
                    std::fs::write(&path, line("fresh")).unwrap();
                }
                _ => {
                    let next = dir.path().join("replacement");
                    std::fs::write(&next, line("replacement")).unwrap();
                    std::fs::rename(next, &path).unwrap();
                }
            }
        }
    }
}

#[cfg(test)]
mod chat_status_tests {
    use super::*;
    use serde_json::json;


    #[test]
    fn claude_metadata_is_from_each_reply_and_context_is_current_input() {
        let mut entries = vec![];
        for (index, extra) in [json!({"model":"recorded-model","effort":"high","perTurnEffort":"xhigh","usage":{"input_tokens":2,"cache_read_input_tokens":941949,"cache_creation_input_tokens":511,"output_tokens":482}}), json!({"model":"recorded-model"}), json!({})].into_iter().enumerate() {
            claude(&json!({"type":"user","sessionId":"one","message":{"content":format!("Question {index}")}}), "one", &mut entries);
            claude(&json!({"type":"assistant","sessionId":"one","effort":extra["effort"],"perTurnEffort":extra["perTurnEffort"],"message":{"model":extra["model"],"usage":extra["usage"],"content":[{"type":"text","text":"Reply"}]}}), "one", &mut entries);
        }
        let turns = turns(&entries);
        let first = turns[1].status.as_ref().unwrap();
        assert_eq!(
            first.reply.as_ref().unwrap().effort.as_deref(),
            Some("xhigh")
        );
        assert_eq!(first.context.as_ref().unwrap().used_tokens, Some(942462));
        assert_eq!(first.context.as_ref().unwrap().window_tokens, None);
        assert_eq!(
            turns[3]
                .status
                .as_ref()
                .unwrap()
                .reply
                .as_ref()
                .unwrap()
                .effort,
            None
        );
        assert_eq!(
            turns[5]
                .status
                .as_ref()
                .unwrap()
                .reply
                .as_ref()
                .unwrap()
                .model,
            None
        );
        assert!(
            turns[5]
                .status
                .as_ref()
                .unwrap()
                .fields
                .iter()
                .all(|(key, _)| !matches!(key.as_str(), "Model" | "Effort" | "Variant"))
        );
        assert_eq!(
            turns[3]
                .status
                .as_ref()
                .unwrap()
                .context
                .as_ref()
                .unwrap()
                .used_tokens,
            None
        );
    }

    #[test]
    fn codex_each_turn_keeps_its_identity_and_does_not_double_count_cache() {
        let mut entries = vec![];
        for model in ["first-model", "first-model", "second-model"] {
            codex(
                &json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Question"}]}}),
                &mut entries,
            );
            codex(
                &json!({"type":"turn_context","payload":{"model":model,"effort":"high"}}),
                &mut entries,
            );
            codex(
                &json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reply"}]}}),
                &mut entries,
            );
            codex(
                &json!({"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":114733,"cached_input_tokens":110592,"output_tokens":170,"total_tokens":114903},"model_context_window":475000}}}),
                &mut entries,
            );
        }
        let turns = turns(&entries);
        for (index, model) in [(1, "first-model"), (3, "first-model"), (5, "second-model")] {
            let status = turns[index].status.as_ref().unwrap();
            assert_eq!(status.reply.as_ref().unwrap().model.as_deref(), Some(model));
            let context = status.context.as_ref().unwrap();
            assert_eq!(context.used_tokens, Some(114903));
            assert_eq!(context.window_tokens, Some(475000));
        }
    }
}
