use anyhow::{Result, ensure};
use std::path::Path;

fn admitted(receipt: &serde_json::Value) -> bool {
    matches!(
        receipt["result"].as_str(),
        Some(
            "reached"
                | "queued"
                | "queued_blocked"
                | "queued_typing"
                | "typed_unconfirmed"
                | "accepted"
                | "replied"
                | "outcome_unknown"
                | "mixed_draft"
        )
    )
}

pub(super) fn deliver(
    path: &Path,
    send: impl FnOnce() -> Result<serde_json::Value>,
    acknowledge: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path.with_extension("delivery-lock"))?;
    if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
        return Ok(false);
    }
    let previous = match std::fs::read(path) {
        Ok(raw) => Some(serde_json::from_slice::<serde_json::Value>(&raw)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if previous.as_ref().is_some_and(admitted) {
        return acknowledge();
    }
    let attempt = path.with_extension("sending");
    let retried = path.with_extension("sending-retried");
    if attempt.try_exists()? {
        const STALE_SECS: u64 = 60;
        let age = std::fs::metadata(&attempt)?
            .modified()?
            .elapsed()
            .unwrap_or_default()
            .as_secs();
        if age < STALE_SECS || retried.try_exists()? {
            eprintln!(
                "hold notice: {} is an unconfirmed send attempt (age {age}s; one automatic retry after {STALE_SECS}s, unless already used); inspect and remove this sending file before a manual retry",
                attempt.display()
            );
            return Ok(false);
        }
        super::storage::write_new(&retried, b"one aged send attempt retry\n")?;
        std::fs::rename(
            &attempt,
            path.with_extension(format!("sending-expired-{}", uuid::Uuid::new_v4())),
        )?;
    }
    // The single aged retry never overrides a durable uncertain receipt.
    super::storage::write_new(&attempt, b"input attempt in progress\n")?;
    let receipt = send()?;
    super::storage::replace(path, &serde_json::to_vec(&receipt)?)?;
    if admitted(&receipt) {
        acknowledge()
    } else {
        std::fs::remove_file(attempt)?;
        if retried.try_exists()? {
            std::fs::remove_file(retried)?;
        }
        Ok(false)
    }
}

pub(super) fn reopen(
    path: &Path,
    task: &str,
    ask: Option<&str>,
    transition: &str,
    to: &str,
) -> Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path.with_extension("delivery-lock"))?;
    if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
        return Ok(false);
    }
    let previous = match std::fs::read(path) {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(raw) = previous {
        let receipt: serde_json::Value = serde_json::from_slice(&raw)?;
        if receipt["result"] != "queued" || receipt["to"] != to {
            return Ok(true);
        }
        std::fs::rename(
            path,
            path.with_extension(format!("undelivered-{}.json", uuid::Uuid::new_v4())),
        )?;
    }
    for extension in ["sending", "sending-retried"] {
        let marker = path.with_extension(extension);
        if marker.try_exists()? {
            std::fs::remove_file(marker)?;
        }
    }
    let mut log = super::roster::Log::new(super::roster::path()?).lock()?;
    let roster = log.read()?;
    let reserved = match ask {
        Some(id) => roster.inbox.get(id).is_some_and(|item| item.told),
        None => roster
            .tasks
            .get(task)
            .is_some_and(|record| record.told.iter().any(|t| t.transition == transition)),
    };
    if reserved {
        log.append(&super::roster::Event::NoticeRetry {
            t: super::now(),
            task: task.into(),
            ask: ask.map(str::to_owned),
            transition: transition.into(),
        })?;
    }
    Ok(true)
}

pub struct Item<'a> {
    pub task: &'a str,
    pub worker: &'a str,
    pub transition: &'a str,
    pub summary: &'a str,
}
fn line(text: &str) -> String {
    crate::conversation::mask(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn quoted(text: &str, limit: usize) -> Result<String> {
    let encoded = serde_json::to_string(text)?;
    if encoded.chars().count() <= limit {
        return Ok(encoded);
    }
    let mut short = String::new();
    for c in text.chars() {
        let mut next = short.clone();
        next.push(c);
        next.push('…');
        if serde_json::to_string(&next)?.chars().count() > limit {
            break;
        }
        short.push(c);
    }
    short.push('…');
    Ok(serde_json::to_string(&short)?)
}
pub fn build(items: &[Item<'_>], path: &Path) -> Result<String> {
    ensure!(
        !items.is_empty() && path.is_absolute(),
        "notice needs evidence at an absolute path"
    );
    let path = line(&path.to_string_lossy());
    ensure!(
        path.chars().count() < 260,
        "notice evidence path exceeds the compact notice budget"
    );
    let budget = 300 - path.chars().count() - 2;
    let prefix = |index: usize, count: usize| {
        let item = &items[index];
        let short: String = item.task.chars().take(8).collect();
        let more = if index + 1 == count && items.len() > count {
            format!(" (+{} more)", items.len() - count)
        } else {
            String::new()
        };
        line(&format!(
            "{} {} {}{}",
            short, item.worker, item.transition, more
        ))
    };
    let mut count = items.len().min(2);
    if count == 2 && (0..count).any(|i| prefix(i, count).chars().count() + 10 > budget / count) {
        count = 1;
    }
    let mut lines = vec![];
    for (index, item) in items.iter().take(count).enumerate() {
        let prefix = prefix(index, count);
        let available = budget / count;
        ensure!(
            prefix.chars().count() + 5 <= available,
            "notice path leaves no room for task, worker, transition and summary"
        );
        let summary = quoted(&line(item.summary), available - prefix.chars().count() - 2)?;
        lines.push(format!("{prefix}: {summary}"));
    }
    lines.push(path);
    let notice = lines.join("\n");
    ensure!(
        notice.chars().count() <= 300 && notice.lines().count() <= 3,
        "notice exceeds limits"
    );
    Ok(notice)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quoted_summaries_are_bounded_after_encoding() {
        for summary in ["\\".repeat(500), "\"".repeat(500), "\u{1b}[31m".repeat(500)] {
            let text = build(
                &[Item {
                    task: "12345678",
                    worker: "codex",
                    transition: "reported",
                    summary: &summary,
                }],
                Path::new("/tmp/evidence.json"),
            )
            .unwrap();
            assert!(text.chars().count() <= 300 && text.lines().count() <= 3);
            assert!(text.lines().next().unwrap().ends_with('"'));
        }
    }
    #[test]
    fn every_transition_and_digest_is_bounded_after_redaction() {
        for transition in [
            "reported",
            "needs_input",
            "failed",
            "lost",
            "limited",
            "quiet",
            "loop",
            "started",
            "answer",
            "handover",
        ] {
            let summary = "password=SYNTHETIC_SECRET_CANARY\n".repeat(300);
            let item = Item {
                task: "12345678-1234",
                worker: "claude-on",
                transition,
                summary: &summary,
            };
            let text = build(&[item], Path::new("/tmp/full-result.json")).unwrap();
            assert!(text.chars().count() <= 300 && text.lines().count() <= 3);
            assert!(!text.contains("SYNTHETIC_SECRET_CANARY"));
            assert!(
                text.contains(transition)
                    && text.contains("12345678")
                    && text.contains("claude-on")
            );
        }
        let items: Vec<_> = (0..20)
            .map(|_| Item {
                task: "12345678",
                worker: "codex",
                transition: "reported",
                summary: "one result",
            })
            .collect();
        let text = build(&items, Path::new("/tmp/digest.json")).unwrap();
        assert!(
            text.contains("+18 more") && text.lines().count() == 3 && text.chars().count() <= 300
        );
    }
}
