//! A configured carrier may supply the process lineage needed for terminal permissions.
use crate::Core;
use anyhow::{Context, Result, ensure};
use std::{
    os::unix::fs::OpenOptionsExt,
    process::Stdio,
    time::{Duration, Instant},
};

pub(crate) fn command() -> Result<Option<Vec<String>>> {
    let Some(path) = crate::app::keys::config_path() else {
        return Ok(None);
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let keys = crate::app::keys::section(&text, "server");
    let Some((_, value)) = keys.iter().rev().find(|(k, _)| k == "start_command") else {
        return Ok(None);
    };
    let argv: Vec<String> = serde_json::from_str(value)
        .context("[server] start_command must be an array of quoted strings: [\"/path/to/carrier\", \"arg\"]")?;
    ensure!(
        !argv.is_empty() && !argv[0].is_empty() && argv.iter().all(|a| !a.contains('\0')),
        "[server] start_command needs a program and valid arguments"
    );
    Ok(Some(argv))
}

/// Neither a delegated carrier nor a new tmux server inherits its caller's session identity.
pub(crate) fn clear_caller_env(command: &mut std::process::Command) {
    command.env_remove("TMUX");
    let prefix = crate::start_env().map(|name| {
        name.split_once('_')
            .map_or(name.as_str(), |(prefix, _)| prefix)
    });
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| {
            name.starts_with("PCTL_")
                || matches!(
                    name,
                    "TMUX" | "CLAUDECODE" | "CODEX_THREAD_ID" | "OPENCODE_SESSION_ID" | "HERDR_ENV"
                )
                || prefix.is_some_and(|prefix| {
                    name == prefix
                        || name
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with('_'))
                })
        }) {
            command.env_remove(name);
        }
    }
}

impl Core {
    /// Called outside registry locks: a carrier may call back into PCTL to start its server.
    pub(crate) fn prepare_server(&self) -> Result<()> {
        if self.server().is_ok()
            || std::env::var("PCTL_STANDALONE").as_deref() == Ok("1")
            || std::env::var("PCTL_STARTING_SERVER").as_deref() == Ok("1")
            || crate::start_env().is_some_and(|name| std::env::var(name).as_deref() == Ok("1"))
        {
            return Ok(());
        }
        let Some(argv) = command()? else {
            ensure!(
                crate::start_env_setting().is_none(),
                "server_start_failed: configure [server] start_command to start outside the carrier named by start_env"
            );
            return Ok(());
        };
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.state.join("server-start.lock"))?;
        ensure!(
            crate::lock_within(&lock, Duration::from_secs(20))?,
            "server_start_timeout: another carrier start is still in progress"
        );
        if self.server().is_ok() {
            return Ok(());
        }
        let mut program = crate::child_command(&argv[0]);
        clear_caller_env(&mut program);
        let mut child = program
            .args(&argv[1..])
            .env("PCTL_STATE", &self.state)
            .env("PCTL_TMUX", &self.tmux)
            .env("PCTL_STARTING_SERVER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("server_start_failed: cannot execute configured start_command")?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let result = loop {
            match child.try_wait() {
                Ok(Some(status)) if !status.success() => {
                    break Err(anyhow::anyhow!(
                        "server_start_failed: configured start_command exited with {status}"
                    ));
                }
                Err(e) => break Err(e.into()),
                _ => {}
            }
            if self.server().is_ok() {
                break Ok(());
            }
            if Instant::now() >= deadline {
                break Err(anyhow::anyhow!(
                    "server_start_timeout: configured start_command did not make the server answer within 15 seconds"
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if result.is_err() {
            let _ = child.kill();
        }
        // No captured pipes: a carrier's descendants cannot hold this caller's output open.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        result
    }
}
