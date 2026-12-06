use super::{access, ledger::Access};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub access: Option<Access>,
    #[serde(default)]
    pub writable: Vec<PathBuf>,
    #[serde(default)]
    pub caches: Vec<PathBuf>,
    #[serde(default)]
    pub locks: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
}
fn value(text: &str) -> Result<Value> {
    let text = text.trim();
    if text.starts_with('[') && text.ends_with(']') {
        let mut values = vec![];
        let mut quoted = None;
        let mut escape = false;
        let mut start = 1;
        for (at, c) in text.char_indices().skip(1) {
            if escape {
                escape = false;
                continue;
            }
            if quoted == Some('"') && c == '\\' {
                escape = true;
                continue;
            }
            if let Some(q) = quoted {
                if c == q {
                    quoted = None;
                }
                continue;
            }
            if c == '"' || c == '\'' {
                quoted = Some(c);
                continue;
            }
            if c == ',' || at == text.len() - 1 {
                let item = text[start..at].trim();
                if !item.is_empty() {
                    values.push(value(item)?);
                } else {
                    ensure!(at == text.len() - 1, "empty access profile array entry");
                }
                start = at + 1;
            }
        }
        ensure!(quoted.is_none(), "unterminated access profile array string");
        return Ok(Value::Array(values));
    }
    if text.starts_with('\'') && text.ends_with('\'') && text.len() >= 2 {
        return Ok(json!(&text[1..text.len() - 1]));
    }
    serde_json::from_str(text).context("profile values must be quoted strings or arrays of strings")
}
fn parse(text: &str) -> Result<Profile> {
    let mut clean = String::new();
    let mut quote = None;
    let mut escape = false;
    let mut comment = false;
    for c in text.chars() {
        if comment {
            if c == '\n' {
                comment = false;
                clean.push(c);
            }
            continue;
        }
        if escape {
            clean.push(c);
            escape = false;
            continue;
        }
        if quote == Some('"') && c == '\\' {
            clean.push(c);
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c == '#' {
            comment = true;
            continue;
        }
        clean.push(c);
    }
    ensure!(quote.is_none(), "unterminated access profile string");
    let mut fields = BTreeMap::new();
    let mut pending = String::new();
    for line in clean.lines().map(str::trim).filter(|s| !s.is_empty()) {
        pending.push_str(line);
        let (key, raw) = pending
            .split_once('=')
            .context("access profile needs key = value")?;
        if raw.trim().starts_with('[') && !raw.trim_end().ends_with(']') {
            pending.push(' ');
            continue;
        }
        ensure!(
            !fields.contains_key(key.trim()),
            "duplicate access profile key {}",
            key.trim()
        );
        fields.insert(key.trim().to_owned(), value(raw)?);
        pending.clear();
    }
    ensure!(pending.is_empty(), "unterminated access profile array");
    Ok(serde_json::from_value(serde_json::to_value(fields)?)?)
}
pub fn load(root: &Path) -> Result<(Profile, Option<PathBuf>)> {
    let path = root.join("AGENTS.docs/pctl-access.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            ensure!(text.len() <= 64 * 1024, "access profile exceeds 64 KiB");
            Ok((
                parse(&text).with_context(|| format!("access profile {}", path.display()))?,
                Some(std::fs::canonicalize(path)?),
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Profile::default(), None)),
        Err(e) => Err(e.into()),
    }
}
impl Profile {
    pub fn grants(&self, explicit: &[PathBuf]) -> Result<Vec<PathBuf>> {
        access::validate_writable(
            &self
                .writable
                .iter()
                .chain(&self.caches)
                .chain(explicit)
                .cloned()
                .collect::<Vec<_>>(),
        )
    }
    pub fn check(&self) -> Result<()> {
        for name in &self.locks {
            ensure!(
                !name.is_empty()
                    && name.len() <= 80
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
                "invalid profile lock name"
            );
        }
        for name in &self.commands {
            ensure!(
                !name.is_empty() && !name.contains('/'),
                "profile commands must name executables on PATH"
            );
            let found =
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|p| {
                    std::fs::metadata(p.join(name))
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                });
            if !found {
                bail!("access profile requires command {name} on PATH");
            }
        }
        Ok(())
    }
}
pub fn deny(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut result = vec![];
    for path in paths {
        ensure!(
            path.is_absolute() && !path.to_string_lossy().chars().any(char::is_control),
            "--deny-read requires an absolute path without control characters"
        );
        let path = std::fs::canonicalize(path).context("--deny-read path must exist")?;
        ensure!(path != Path::new("/"), "--deny-read refuses /");
        if !result.contains(&path) {
            result.push(path);
        }
    }
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn toml_arrays_accept_literal_strings_trailing_commas_and_comments() {
        let p = parse("writable = [ '/tmp/one', \"/tmp/two#part\", ] # roots\ncommands=['sh',]\n")
            .unwrap();
        assert_eq!(
            p.writable,
            vec![PathBuf::from("/tmp/one"), PathBuf::from("/tmp/two#part")]
        );
        assert_eq!(p.commands, vec!["sh"]);
    }
    #[test]
    fn profile_parsing_is_strict_and_checks_environment() {
        let profile=parse("access = \"folder\" # default\nwritable = [\n\"/tmp/results#1\",\n\"/tmp/cache\"\n]\nlocks=[\"build\"]\ncommands=[\"sh\"]").unwrap();
        assert_eq!(profile.access, Some(Access::Folder));
        assert_eq!(profile.writable.len(), 2);
        profile.check().unwrap();
        for bad in [
            "access=\"open\"\naccess=\"read\"",
            "typo=[]",
            "[access]",
            "writable=[\"/tmp\"",
            "access=\"unknown\"",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(
            parse("commands=[\"missing-router2-command\"]")
                .unwrap()
                .check()
                .is_err()
        );
    }
}
