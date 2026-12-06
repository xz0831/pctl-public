use super::{ContextStatus, UsageLimit};
use crate::app::keys::{config_path, section};
use crate::find::transcripts::timestamp;
use serde_json::Value;
use std::{
    io::Read,
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

pub(super) fn fresh(at: u64, now: u64) -> bool {
    at <= now && now - at <= 300
}

pub(super) fn codex_limits(value: &Value, at: Option<u64>) -> Vec<UsageLimit> {
    let Some(observed_at) = at else { return vec![] };
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| {
            let limit = &value[key];
            let used = limit["used_percent"]
                .as_f64()
                .filter(|n| (0.0..=100.0).contains(n))?;
            let label = match limit["window_minutes"].as_u64() {
                Some(300) => "5h".into(),
                Some(10080) => "weekly".into(),
                Some(minutes) if minutes > 0 => format!("{minutes}m"),
                _ => return None,
            };
            Some(UsageLimit {
                label,
                remaining_percent: 100.0 - used,
                observed_at,
            })
        })
        .collect()
}

#[derive(Default)]
struct Cache {
    command: String,
    checked: Option<Instant>,
    value: Option<Value>,
}
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));

pub(super) fn enrich(telemetry: &mut Value, harness: &str, conversation: Option<&str>) {
    if harness != "claude" {
        return;
    }
    let command = config_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| {
            section(&text, "usage")
                .into_iter()
                .rev()
                .find(|(key, _)| key == "command")
                .map(|(_, command)| command)
        })
        .filter(|command| !command.trim().is_empty());
    let Some(command) = command else { return };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.command != command
        || cache
            .checked
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(60))
    {
        cache.command = command.clone();
        cache.value = run(&command);
        cache.checked = Some(Instant::now());
    }
    if let Some(value) = &cache.value {
        apply(telemetry, value, conversation, crate::now());
    }
}

fn apply(telemetry: &mut Value, value: &Value, conversation: Option<&str>, now: u64) {
    let account = &value["account"]["claude"];
    let limits = timestamp(&account["observed_at"])
        .filter(|at| fresh(*at, now))
        .map(|observed_at| {
            [("seven_day", "weekly"), ("five_hour", "5h")]
                .into_iter()
                .filter_map(|(key, label)| {
                    let remaining_percent = account["data"][key]["remaining_percent"]
                        .as_f64()
                        .filter(|n| (0.0..=100.0).contains(n))?;
                    Some(UsageLimit {
                        label: label.into(),
                        remaining_percent,
                        observed_at,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !limits.is_empty() {
        telemetry["limits"] = serde_json::json!(limits);
    }
    if let Some(id) = conversation {
        let context = &value["sessions"]["claude"][id];
        if let (Some(observed_at), Some(used_tokens), Some(window_tokens)) = (
            timestamp(&context["observed_at"]).filter(|at| fresh(*at, now)),
            context["used_tokens"].as_u64(),
            context["window_tokens"].as_u64().filter(|n| *n > 0),
        ) {
            telemetry["session_context"] = serde_json::json!(ContextStatus {
                used_tokens: Some(used_tokens),
                window_tokens: Some(window_tokens),
                percent_used: None,
                observed_at: Some(observed_at),
            });
        }
    }
}

fn run(command: &str) -> Option<Value> {
    let mut cmd = crate::child_command("/bin/sh");
    cmd.args(["-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setpgid is async-signal-safe and isolates only this command's descendants.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    // SAFETY: stdout owns the pipe for the duration of this call.
    let nonblocking =
        unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } >= 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut bytes = vec![];
    let mut buffer = [0; 8192];
    let mut eof = false;
    let success = nonblocking
        && loop {
            match stdout.read(&mut buffer) {
                Ok(0) => eof = true,
                Ok(n) => bytes.extend_from_slice(&buffer[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break false,
            }
            if bytes.len() > 2 * 1024 * 1024 || Instant::now() >= deadline {
                break false;
            }
            match child.try_wait() {
                Ok(Some(exit)) if eof => break exit.success(),
                Err(_) => break false,
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(5));
        };
    // SAFETY: the child owns the separate process group established above.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    success
        .then(|| {
            serde_json::from_slice::<Value>(&bytes)
                .ok()
                .filter(Value::is_object)
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn context_is_exact_session_fresh_and_current() {
        let value = json!({"account":{"claude":{"observed_at":1000,"data":{"seven_day":{"remaining_percent":17},"five_hour":{"remaining_percent":0},"context_percent":99}}},"sessions":{"claude":{"one":{"observed_at":1000,"used_tokens":452000,"window_tokens":1000000},"two":{"observed_at":900,"used_tokens":12,"window_tokens":200000}}}});
        let mut telemetry = json!({});
        apply(&mut telemetry, &value, Some("one"), 1100);
        assert_eq!(telemetry["session_context"]["used_tokens"], 452000);
        assert_eq!(
            telemetry["limits"][1]["remaining_percent"].as_f64(),
            Some(0.0)
        );
        let mut missing = json!({});
        apply(&mut missing, &value, Some("other"), 1100);
        assert!(missing.get("session_context").is_none());
        let mut stale = json!({});
        apply(&mut stale, &value, Some("one"), 1301);
        assert_eq!(stale, json!({}));
    }


    #[test]
    fn invalid_usage_is_not_zero() {
        let mut telemetry = json!({});
        apply(
            &mut telemetry,
            &json!({"account":{"claude":{"observed_at":1000,"data":{"seven_day":{"remaining_percent":-1}}}}}),
            None,
            1000,
        );
        assert_eq!(telemetry, json!({}));
        assert!(run("printf invalid").is_none());
        assert!(run("printf '{}'; exit 1").is_none());
        assert_eq!(run("printf '{}'"), Some(json!({})));
    }
}
