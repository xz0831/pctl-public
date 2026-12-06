//! PCTL's nine person-door keys as entries for a Herdr config file.
//!
//! Herdr lets a custom command shadow a default silently and still reports `config: ok`, so the
//! collision check has to happen here. Nothing in this module needs a running Herdr server, a
//! tmux session or the ledger: it reads and writes one config file.
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::{IsTerminal as _, Write as _},
    path::{Path, PathBuf},
};

/// The one pair of comment lines `--install` owns. Nothing else in the file is touched.
pub const BEGIN: &str = "# pctl keys begin";
pub const END: &str = "# pctl keys end";
const POPUP_WIDTH: &str = "90%";
const POPUP_HEIGHT: &str = "80%";
/// Herdr config field names that are settings or command fields, never action bindings.
const NOT_ACTIONS: [&str; 7] = [
    "prefix",
    "key",
    "type",
    "command",
    "width",
    "height",
    "description",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Popup,
    PluginAction,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Popup => "popup",
            Kind::PluginAction => "plugin_action",
        }
    }
}

pub struct Entry {
    pub key: &'static str,
    pub action: &'static str,
    pub kind: Kind,
    /// A shell line for a popup; an action id for a plugin action.
    pub command: &'static str,
    pub description: &'static str,
}

/// The table is the whole of KEYS-1: one place to read, one place to change.
pub const ENTRIES: [Entry; 9] = [
    Entry {
        key: "prefix+a",
        action: "task_start",
        kind: Kind::Popup,
        command: "pctl task start --pick",
        description: "start a task (new worker)",
    },
    Entry {
        key: "prefix+t",
        action: "task_board",
        kind: Kind::Popup,
        command: "pctl task list --watch",
        description: "task board",
    },
    Entry {
        key: "prefix+m",
        action: "tell",
        kind: Kind::Popup,
        command: "pctl tell --pick",
        description: "message a session",
    },
    Entry {
        key: "prefix+shift+e",
        action: "session_close",
        kind: Kind::Popup,
        command: "pctl session close --pick",
        description: "close session with outcome",
    },
    Entry {
        key: "prefix+u",
        action: "harness_update",
        kind: Kind::PluginAction,
        command: "pctl.harness_update",
        description: "update every idle harness",
    },
    Entry {
        key: "prefix+shift+m",
        action: "project_main",
        kind: Kind::Popup,
        command: "pctl project main --pick",
        description: "hand over main",
    },
    Entry {
        key: "prefix+shift+q",
        action: "web_qr",
        kind: Kind::Popup,
        command: "pctl web qr",
        description: "phone QR",
    },
    Entry {
        key: "prefix+shift+o",
        action: "doc_last",
        kind: Kind::PluginAction,
        command: "pctl.doc_last",
        description: "open last document",
    },
    Entry {
        key: "prefix+i",
        action: "inbox",
        kind: Kind::Popup,
        command: "pctl inbox",
        description: "the person's inbox",
    },
];

pub struct Options<'a> {
    pub check: bool,
    pub install: bool,
    pub config: Option<&'a Path>,
    pub defaults: Option<&'a Path>,
    pub json: bool,
}

/// What one of our keys looks like in the person's config right now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Free,
    AlreadyOurs,
    Default,
    User,
}

impl Status {
    fn code(self) -> &'static str {
        match self {
            Status::Free => "free",
            Status::AlreadyOurs => "already_ours",
            Status::Default => "taken_by_default",
            Status::User => "taken_by_user",
        }
    }
    /// True when something other than PCTL holds the key.
    fn blocked(self) -> bool {
        matches!(self, Status::Default | Status::User)
    }
    fn line(self, detail: &str) -> String {
        match self {
            Status::Free => "free".into(),
            Status::AlreadyOurs => "already ours".into(),
            Status::Default => format!("taken by default {detail}"),
            Status::User => format!("taken by user entry {detail}"),
        }
    }
}

/// One binding found in a config file, and whether it sits inside the pctl block.
#[derive(Clone)]
struct Binding {
    key: String,
    /// How to name it back to the person: `[keys] t` or `[[keys.command]] lazygit`.
    what: String,
    /// The command of a `[[keys.command]]` entry; a `[keys]` field has none.
    command: Option<String>,
    in_block: bool,
}

/// The config's own bindings, and the line span of the pctl block when there is one.
type Scan = (Vec<Binding>, Option<(usize, usize)>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Keys,
    Command,
    Other,
}

pub fn run(options: &Options) -> Result<u8> {
    if !options.check && !options.install {
        print!("{}", block());
        return Ok(0);
    }
    let config = config_path(options.config)?;
    let text = match config.is_file() {
        true => fs::read_to_string(&config)
            .with_context(|| format!("cannot read {}", config.display()))?,
        false if config.exists() => bail!("{} is not a file", config.display()),
        false => String::new(),
    };
    let (bindings, span) = scan(&text)
        .with_context(|| format!("{} is not a Herdr config this can read", config.display()))?;
    let defaults = defaults_map(options.defaults)?;
    match options.install {
        true => install(&config, &text, span, &bindings, &defaults, options.json),
        false => check(&config, &bindings, &defaults, options.json),
    }
}

/// The `[[keys.command]]` block for all nine, as it would appear in a config file.
pub fn block() -> String {
    let groups: Vec<Vec<String>> = ENTRIES.iter().map(entry_lines).collect();
    format!("{}\n", joined(&groups).join("\n"))
}

fn entry_lines(entry: &Entry) -> Vec<String> {
    let mut lines = vec![
        "[[keys.command]]".to_string(),
        format!("key = {}", quoted(entry.key)),
        format!("type = {}", quoted(entry.kind.as_str())),
        format!("command = {}", quoted(entry.command)),
        format!("description = {}", quoted(entry.description)),
    ];
    if entry.kind == Kind::Popup {
        lines.push(format!("width = {}", quoted(POPUP_WIDTH)));
        lines.push(format!("height = {}", quoted(POPUP_HEIGHT)));
    }
    lines
}

fn joined(groups: &[Vec<String>]) -> Vec<String> {
    let mut lines = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        if index > 0 {
            lines.push(String::new());
        }
        lines.extend(group.iter().cloned());
    }
    lines
}

fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn check(
    config: &Path,
    bindings: &[Binding],
    defaults: &BTreeMap<String, String>,
    json: bool,
) -> Result<u8> {
    let reports: Vec<(Entry, Status, String)> = ENTRIES
        .iter()
        .map(|entry| {
            let (status, detail) = classify(entry, bindings, defaults);
            (Entry { ..*entry }, status, detail)
        })
        .collect();
    let ok = !reports.iter().any(|(_, status, _)| status.blocked());
    if json {
        let keys: Vec<_> = reports
            .iter()
            .map(|(entry, status, detail)| {
                json!({
                    "key": entry.key,
                    "action": entry.action,
                    "type": entry.kind.as_str(),
                    "command": entry.command,
                    "status": status.code(),
                    "detail": detail,
                })
            })
            .collect();
        emit_json(&json!({
            "config": config.display().to_string(),
            "keys": keys,
            "ok": ok,
        }))?;
    } else {
        println!("config: {}", config.display());
        for (entry, status, detail) in &reports {
            println!("{:<15} {}", entry.key, status.line(detail));
        }
    }
    Ok(if ok { 0 } else { 1 })
}

fn classify(
    entry: &Entry,
    bindings: &[Binding],
    defaults: &BTreeMap<String, String>,
) -> (Status, String) {
    if let Some(action) = defaults.get(entry.key) {
        return (Status::Default, action.clone());
    }
    let ours = bindings
        .iter()
        .filter(|binding| binding.key == entry.key && !binding.in_block)
        .collect::<Vec<_>>();
    if ours
        .iter()
        .any(|binding| binding.command.as_deref() == Some(entry.command))
    {
        return (Status::AlreadyOurs, String::new());
    }
    if let Some(binding) = ours.first() {
        return (Status::User, binding.what.clone());
    }
    let inside = bindings
        .iter()
        .filter(|binding| binding.key == entry.key && binding.in_block)
        .collect::<Vec<_>>();
    if inside
        .iter()
        .any(|binding| binding.command.as_deref() == Some(entry.command))
    {
        return (Status::AlreadyOurs, String::new());
    }
    if let Some(binding) = inside.first() {
        return (
            Status::User,
            format!("{} (in the pctl block)", binding.what),
        );
    }
    (Status::Free, String::new())
}

/// Why `--install` leaves one key alone, if it does. The pctl block itself is rewritten, so an
/// entry inside it never blocks; only a default or a binding outside the block does.
fn refusal(
    entry: &Entry,
    bindings: &[Binding],
    defaults: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(action) = defaults.get(entry.key) {
        return Some(format!("taken by default {action}"));
    }
    let outside = bindings
        .iter()
        .filter(|binding| binding.key == entry.key && !binding.in_block)
        .collect::<Vec<_>>();
    if outside
        .iter()
        .any(|binding| binding.command.as_deref() == Some(entry.command))
    {
        return Some("already bound outside the pctl block".into());
    }
    outside
        .first()
        .map(|binding| format!("taken by user entry {}", binding.what))
}

fn install(
    config: &Path,
    text: &str,
    span: Option<(usize, usize)>,
    bindings: &[Binding],
    defaults: &BTreeMap<String, String>,
    json: bool,
) -> Result<u8> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut wrote: Vec<&Entry> = Vec::new();
    let mut skipped: Vec<(&Entry, String)> = Vec::new();
    for entry in ENTRIES.iter() {
        match refusal(entry, bindings, defaults) {
            Some(reason) => skipped.push((entry, reason)),
            None => {
                groups.push(entry_lines(entry));
                wrote.push(entry);
            }
        }
    }
    let updated = splice(text, span, &joined(&groups));
    let changed = updated != text;
    let mut backup: Option<PathBuf> = None;
    if changed {
        if config.is_file() {
            let path = backup_path(config);
            fs::copy(config, &path)
                .with_context(|| format!("cannot write the backup {}", path.display()))?;
            backup = Some(path);
        }
        write_atomic(config, updated.as_bytes())?;
    }
    if json {
        emit_json(&json!({
            "config": config.display().to_string(),
            "backup": backup.as_ref().map(|path| path.display().to_string()),
            "changed": changed,
            "wrote": wrote.iter().map(|entry| json!({
                "key": entry.key,
                "action": entry.action,
            })).collect::<Vec<_>>(),
            "skipped": skipped.iter().map(|(entry, reason)| json!({
                "key": entry.key,
                "action": entry.action,
                "reason": reason,
            })).collect::<Vec<_>>(),
        }))?;
    } else {
        println!("config: {}", config.display());
        for entry in &wrote {
            println!("wrote   {} ({})", entry.key, entry.action);
        }
        for (entry, reason) in &skipped {
            println!("skipped {}: {reason}", entry.key);
        }
        let tail = match &backup {
            Some(path) => format!("backup: {}", path.display()),
            None => "the file already had this block".into(),
        };
        println!("{} of 9 keys written; {tail}", wrote.len());
    }
    Ok(0)
}

/// Put the pctl block between the markers, or at the end when there are none. Every byte outside
/// the markers is kept as it was.
fn splice(text: &str, span: Option<(usize, usize)>, lines: &[String]) -> String {
    let mut body = vec![BEGIN.to_string()];
    body.extend(lines.iter().cloned());
    body.push(END.to_string());
    let raw: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len() + 512);
    match span {
        Some((begin, end)) => {
            for line in &raw[..begin] {
                out.push_str(line);
            }
            for line in &body {
                out.push_str(line);
                out.push('\n');
            }
            for line in &raw[end + 1..] {
                out.push_str(line);
            }
        }
        None => {
            out.push_str(text);
            if !text.is_empty() && !text.ends_with('\n') {
                out.push('\n');
            }
            for line in &body {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

fn backup_path(config: &Path) -> PathBuf {
    let mut name = config.as_os_str().to_os_string();
    name.push(".pctl-bak");
    PathBuf::from(name)
}

/// Write through a temporary file beside the target, so a crash never leaves half a config.
fn write_atomic(config: &Path, bytes: &[u8]) -> Result<()> {
    let directory = config.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)
        .with_context(|| format!("cannot make {}", directory.display()))?;
    let name = config
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".into());
    let temp = directory.join(format!(".{name}.pctl-{}.tmp", std::process::id()));
    {
        let mut file =
            fs::File::create(&temp).with_context(|| format!("cannot write {}", temp.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temp, config).with_context(|| {
        let _ = fs::remove_file(&temp);
        format!("cannot replace {}", config.display())
    })?;
    Ok(())
}

fn emit_json(value: &serde_json::Value) -> Result<()> {
    let text = if std::io::stdout().is_terminal() {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    println!("{text}");
    Ok(())
}

fn config_path(given: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = given {
        return Ok(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os("HERDR_CONFIG_PATH").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    if let Some(root) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(root).join("herdr").join("config.toml"));
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .context("HOME is not set; pass --config <file>")?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("herdr")
        .join("config.toml"))
}

fn defaults_map(given: Option<&Path>) -> Result<BTreeMap<String, String>> {
    if let Some(path) = given {
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read the default keymap {}", path.display()))?;
        return Ok(defaults(&text));
    }
    let output = mdv::process::command("herdr")
        .arg("--default-config")
        .output()
        .context("cannot run `herdr --default-config` to learn its default keys; install herdr, or pass --defaults <file>")?;
    if !output.status.success() {
        bail!(
            "`herdr --default-config` failed ({}); pass --defaults <file>",
            output.status
        );
    }
    let text =
        String::from_utf8(output.stdout).context("`herdr --default-config` did not print UTF-8")?;
    Ok(defaults(&text))
}

/// Herdr's default keymap from `herdr --default-config`, which prints every default commented out.
/// Deliberately forgiving: an explanation line that looks like a field is skipped, never fatal.
fn defaults(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut in_keys = false;
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\n', '\r']).trim();
        if line.starts_with('[') {
            in_keys = line == "[keys]";
            continue;
        }
        if !in_keys {
            continue;
        }
        let Some(rest) = line.strip_prefix('#') else {
            continue;
        };
        let Some(at) = rest.find('=') else {
            continue;
        };
        let name = rest[..at].trim();
        if name.is_empty() || NOT_ACTIONS.contains(&name) {
            continue;
        }
        let Some(value) = rest[at + 1..].trim().strip_prefix('"') else {
            continue;
        };
        let Some(end) = value.find('"') else {
            continue;
        };
        let value = &value[..end];
        if value.is_empty() {
            continue;
        }
        for key in expand(value) {
            map.insert(key, name.to_string());
        }
    }
    map
}

/// `prefix+1..9` binds nine keys.
fn expand(value: &str) -> Vec<String> {
    let Some((head, range)) = value.rsplit_once("..") else {
        return vec![value.to_string()];
    };
    let Some((stem, first)) = head.rsplit_once('+') else {
        return vec![value.to_string()];
    };
    let (Ok(first), Ok(last)) = (first.parse::<u8>(), range.parse::<u8>()) else {
        return vec![value.to_string()];
    };
    if first > last || last - first > 100 {
        return vec![value.to_string()];
    }
    (first..=last).map(|n| format!("{stem}+{n}")).collect()
}

fn inside(span: Option<(usize, usize)>, number: usize) -> bool {
    span.is_some_and(|(begin, end)| number > begin && number <= end + 1)
}

/// Read a config's own bindings. A line it cannot understand is an error, because guessing would
/// risk writing over something the person wrote.
fn scan(text: &str) -> Result<Scan> {
    let raw: Vec<&str> = text.split_inclusive('\n').collect();
    let span = marker_span(&raw)?;
    let mut bindings = Vec::new();
    let mut section = Section::Other;
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut entry_line = 0;
    for (index, raw_line) in raw.iter().enumerate() {
        let number = index + 1;
        let line = raw_line.trim_end_matches(['\n', '\r']).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            flush(&mut fields, entry_line, span, &mut bindings)?;
            let name = header(line).with_context(|| format!("line {number}"))?;
            section = match name.as_str() {
                "keys" => Section::Keys,
                "keys.command" => Section::Command,
                _ => Section::Other,
            };
            entry_line = number;
            continue;
        }
        let (name, value) = field(line).with_context(|| format!("line {number}"))?;
        match section {
            Section::Keys => {
                if NOT_ACTIONS.contains(&name.as_str()) || value.is_empty() {
                    continue;
                }
                bindings.push(Binding {
                    key: value,
                    what: format!("[keys] {name}"),
                    command: None,
                    in_block: inside(span, number),
                });
            }
            Section::Command => fields.push((name, value)),
            Section::Other => {}
        }
    }
    flush(&mut fields, entry_line, span, &mut bindings)?;
    Ok((bindings, span))
}

fn marker_span(raw: &[&str]) -> Result<Option<(usize, usize)>> {
    let mut begins = Vec::new();
    let mut ends = Vec::new();
    for (index, line) in raw.iter().enumerate() {
        match line.trim() {
            BEGIN => begins.push(index),
            END => ends.push(index),
            _ => {}
        }
    }
    match (begins.as_slice(), ends.as_slice()) {
        ([], []) => Ok(None),
        ([begin], [end]) if begin < end => Ok(Some((*begin, *end))),
        ([begin], [end]) => bail!(
            "line {} comes before line {}; put {BEGIN} first",
            end + 1,
            begin + 1
        ),
        _ => bail!(
            "found {} `{BEGIN}` and {} `{END}` lines; leave exactly one pair, or none",
            begins.len(),
            ends.len()
        ),
    }
}

/// The table name of a header line, refusing one that is not closed.
pub(super) fn header(line: &str) -> Result<String> {
    if let Some(rest) = line.strip_prefix("[[") {
        let Some(name) = rest.strip_suffix("]]") else {
            bail!("table header is not closed: {line}");
        };
        return Ok(name.trim().to_string());
    }
    let Some(rest) = line.strip_prefix('[') else {
        bail!("not a table header: {line}");
    };
    let Some(name) = rest.strip_suffix(']') else {
        bail!("table header is not closed: {line}");
    };
    if name.contains(['[', ']']) {
        bail!("table header is not closed: {line}");
    }
    Ok(name.trim().to_string())
}

pub(super) fn field(line: &str) -> Result<(String, String)> {
    let Some(at) = line.find('=') else {
        bail!("not a `name = \"value\"` line: {line}");
    };
    let name = line[..at].trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("not a field name: {line}");
    }
    Ok((name.to_string(), string_value(line[at + 1..].trim())?))
}

fn string_value(text: &str) -> Result<String> {
    let Some(rest) = text.strip_prefix('"') else {
        bail!("value is not a quoted string: {text}");
    };
    let mut out = String::new();
    let mut chars = rest.chars();
    loop {
        match chars.next() {
            None => bail!("unterminated string: {text}"),
            Some('"') => break,
            Some('\\') => match chars.next() {
                None => bail!("unterminated string: {text}"),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
            },
            Some(c) => out.push(c),
        }
    }
    let tail = chars.as_str().trim();
    if !tail.is_empty() && !tail.starts_with('#') {
        bail!("unexpected text after the string: {tail}");
    }
    Ok(out)
}

fn flush(
    fields: &mut Vec<(String, String)>,
    entry_line: usize,
    span: Option<(usize, usize)>,
    out: &mut Vec<Binding>,
) -> Result<()> {
    if fields.is_empty() {
        return Ok(());
    }
    let get = |name: &str| {
        fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.clone())
    };
    let Some(key) = get("key") else {
        bail!("line {entry_line}: this `[[keys.command]]` has no key");
    };
    if key.is_empty() {
        bail!("line {entry_line}: `[[keys.command]]` has an empty key");
    }
    let command = get("command").unwrap_or_default();
    let what = match command.is_empty() {
        true => format!("[[keys.command]] ({})", get("type").unwrap_or_default()),
        false => format!("[[keys.command]] {command}"),
    };
    out.push(Binding {
        key,
        what,
        command: Some(command),
        in_block: inside(span, entry_line),
    });
    fields.clear();
    Ok(())
}
