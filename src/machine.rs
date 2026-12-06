//! Saved other computers: `pctl machine ...` and the `--machine <label>` shortcut. pctl owns this
//! one file itself — `$XDG_CONFIG_HOME/pctl/machines`, else `~/.config/pctl/machines`, the folder
//! `app::keys::config_path` reads `config.toml` from. `config.toml` is never written here.
use crate::bridge::{Remote, RemoteState};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// How long `machine status` and `machine add` wait for a hello, and for one answer.
const WAIT: Duration = Duration::from_secs(15);
const ANSWER: Duration = Duration::from_secs(6);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub label: String,
    pub target: String,
    pub enabled: bool,
}

/// The machines file. `None` only when neither `XDG_CONFIG_HOME` nor `HOME` is usable.
pub fn path() -> Option<PathBuf> {
    crate::app::keys::config_file("machines")
}

/// Labels use ASCII letters, digits and `-`, `_`, `.`, with at least one letter or digit.
pub fn valid_label(label: &str) -> bool {
    label.chars().any(|c| c.is_ascii_alphanumeric())
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// An ssh destination as pctl takes one: `[user@]host`, an ssh config alias or an IPv6 address.
/// Letters, digits and `. _ - @ : [ ]` only, not starting with `-`: a target may come from another
/// computer's answer (`fleet`), so it can never be an ssh option or carry spaces or control
/// characters.
pub fn valid_target(target: &str) -> bool {
    !target.is_empty()
        && !target.starts_with('-')
        && target.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | ':' | '[' | ']')
        })
}

/// Resolve SSH aliases without connecting. Only a direct connection to this host's usual SSH
/// port counts: a local forwarded port or a proxy can lead to another computer.
pub fn is_self(target: &str) -> bool {
    static RESOLVED: std::sync::Mutex<std::collections::BTreeMap<String, bool>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    if !valid_target(target) {
        return false;
    }
    if let Some(local) = RESOLVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(target)
    {
        return *local;
    }
    let mut ssh = crate::child_command(crate::bridge::env_ssh());
    ssh.args(["-G", "--", target]);
    let Some(out) = crate::clipboard::output_within(ssh, 64 * 1024, Duration::from_secs(2))
        .ok()
        .flatten()
    else {
        return false;
    };
    let local = self_config(&String::from_utf8_lossy(&out), &crate::bridge::hostname());
    RESOLVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(target.into(), local);
    local
}

fn self_config(config: &str, local: &str) -> bool {
    let value = |key: &str| {
        config.lines().find_map(|line| {
            let (k, v) = line.split_once(' ')?;
            (k == key).then_some(v.trim())
        })
    };
    if value("port") != Some("22")
        || ["proxycommand", "proxyjump"]
            .iter()
            .any(|key| value(key).is_some_and(|v| v != "none"))
    {
        return false;
    }
    let Some(host) = value("hostname") else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let local = local.to_ascii_lowercase();
    if host == "localhost" || host == local || host.strip_suffix(".local") == Some(local.as_str()) {
        return true;
    }
    // shortcut: other DNS names rely on the hello identity check; resolve them here if needed.
    host.trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| {
            ip.is_loopback()
                || (!ip.is_unspecified()
                    && !ip.is_multicast()
                    && std::net::UdpSocket::bind((ip, 0)).is_ok())
        })
}

/// This computer's load where people and agents look (`machine list`, the bridge's hello and
/// list, the app's computer row): the 1-minute load average per core, and the first line of
/// `[hosts] free_slots_command` when one is set (the operator's heavy-job slots, e.g. `free 2/3`).
pub fn host_load() -> Value {
    let mut avg = [0f64; 1];
    // SAFETY: one f64 to fill; getloadavg writes at most that many.
    let got = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let per_core = (got == 1).then(|| (avg[0] / cores as f64 * 100.0).round() / 100.0);
    json!({"load_per_core": per_core, "cores": cores, "free": free_slots()})
}

/// The first line of `[hosts] free_slots_command`, kept 5 s (lists come often); at most 2 s to answer.
fn free_slots() -> Option<String> {
    static LAST: std::sync::Mutex<Option<(std::time::Instant, Option<String>)>> =
        std::sync::Mutex::new(None);
    let cmd = crate::app::keys::config_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|t| {
            crate::app::keys::section(&t, "hosts")
                .into_iter()
                .rev()
                .find(|(k, _)| k == "free_slots_command")
                .map(|(_, v)| v)
        })
        .filter(|c| !c.trim().is_empty())?;
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, v)) = last
        .as_ref()
        .filter(|(at, _)| at.elapsed() < Duration::from_secs(5))
    {
        return v.clone();
    }
    let mut sh = crate::child_command("sh");
    sh.args(["-c", &cmd]);
    let line = crate::clipboard::output_within(sh, 4096, Duration::from_secs(2))
        .ok()
        .flatten()
        .and_then(|out| {
            let text = String::from_utf8_lossy(&out);
            let first: String = text.lines().next()?.trim().chars().take(40).collect();
            (!first.is_empty()).then_some(first)
        });
    *last = Some((std::time::Instant::now(), line.clone()));
    line
}

/// `session add --host auto`: which computer gets the new session, among those that hold the
/// project (`here` first, then the saved machines as `(label, load)`), and why. By free heavy-job
/// slots (`free N/M`) when every one says them, else by the lowest load per core; a tie stays here.
/// None: here.
pub fn pick(here: &Value, there: &[(String, Value)]) -> (Option<String>, String) {
    let slots = |l: &Value| -> Option<u64> {
        l["free"]
            .as_str()?
            .strip_prefix("free ")?
            .split('/')
            .next()?
            .trim()
            .parse()
            .ok()
    };
    let per_core = |l: &Value| l["load_per_core"].as_f64().unwrap_or(f64::MAX);
    let said = |l: &Value| match (l["free"].as_str(), l["load_per_core"].as_f64()) {
        (Some(f), _) => f.to_string(),
        (None, Some(p)) => format!("load {p:.2}/core"),
        _ => "load unknown".into(),
    };
    let all: Vec<(Option<&String>, &Value)> = std::iter::once((None, here))
        .chain(there.iter().map(|(n, l)| (Some(n), l)))
        .collect();
    let by_slots = all.iter().all(|(_, l)| slots(l).is_some());
    // Strictly better than everything before it, so a tie keeps the earlier one (here first).
    let mut best = 0;
    for (i, (_, l)) in all.iter().enumerate().skip(1) {
        let better = if by_slots {
            slots(l) > slots(all[best].1)
        } else {
            per_core(l) < per_core(all[best].1)
        };
        if better {
            best = i;
        }
    }
    let others: Vec<String> = all
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != best)
        .map(|(_, (n, l))| format!("{} {}", n.map_or("here", |n| n.as_str()), said(l)))
        .collect();
    let why = if others.is_empty() {
        format!(
            "{} (no other computer holds the project)",
            said(all[best].1)
        )
    } else {
        format!("{} ({})", said(all[best].1), others.join(", "))
    };
    (all[best].0.cloned(), why)
}

/// The saved, enabled machines that hold `project`, with their load (asked at once, each within a
/// few seconds; one that does not answer is left out), plus diagnostics for refused saved rows.
pub struct Holders {
    pub machines: Vec<(Machine, Value)>,
    pub errors: Vec<String>,
}

pub fn holders(project: &str) -> Result<Holders> {
    let (machines, errors) = parse_rows(&read_at(&path_or_err()?)?);
    let asks: Vec<_> = machines
        .into_iter()
        .filter(|m| m.enabled)
        .map(|m| {
            let project = project.to_string();
            std::thread::spawn(move || -> Option<(Machine, Value)> {
                let remote = Remote::connect(&m.target).ok()?;
                if !matches!(remote.wait_ready(Duration::from_secs(8)), RemoteState::Up) {
                    return None;
                }
                let list = remote
                    .request(json!({"op": "list"}))
                    .recv_timeout(ANSWER)
                    .ok()?
                    .ok()?;
                let holds = list["projects"]
                    .as_array()?
                    .iter()
                    .any(|p| p["name"] == project.as_str());
                holds.then(|| (m, list["load"].clone()))
            })
        })
        .collect();
    Ok(Holders {
        machines: asks
            .into_iter()
            .filter_map(|t| t.join().ok().flatten())
            .collect(),
        errors,
    })
}

/// `label`, `ssh-target`, `enabled|disabled`, one machine per line, tab separated.
fn parse(text: &str) -> Result<Vec<Machine>> {
    let (machines, errors) = parse_rows(text);
    if let Some(error) = errors.first() {
        bail!("{error}");
    }
    Ok(machines)
}

fn parse_rows(text: &str) -> (Vec<Machine>, Vec<String>) {
    let mut machines = vec![];
    let mut errors = vec![];
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let row = (|| -> Result<Machine> {
            let f: Vec<&str> = line.split('\t').collect();
            let at = n + 1;
            ensure!(
                f.len() == 3,
                "machines line {at}: expected label, ssh target and enabled or disabled"
            );
            ensure!(
                valid_label(f[0]),
                "machines line {at}: bad label {:?}; use letters, digits, - _ . with at least one letter or digit",
                f[0]
            );
            ensure!(!f[1].is_empty(), "machines line {at}: empty ssh target");
            let enabled = match f[2] {
                "enabled" => true,
                "disabled" => false,
                other => bail!("machines line {at}: {other:?} is not enabled or disabled"),
            };
            ensure!(
                !machines.iter().any(|m: &Machine| m.label == f[0]),
                "machines line {at}: {} appears twice",
                f[0]
            );
            Ok(Machine {
                label: f[0].into(),
                target: f[1].into(),
                enabled,
            })
        })();
        match row {
            Ok(machine) => machines.push(machine),
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    (machines, errors)
}

fn render(machines: &[Machine]) -> String {
    machines
        .iter()
        .map(|m| {
            format!(
                "{}\t{}\t{}\n",
                m.label,
                m.target,
                if m.enabled { "enabled" } else { "disabled" }
            )
        })
        .collect()
}

fn path_or_err() -> Result<PathBuf> {
    path().context("no config folder; set HOME or XDG_CONFIG_HOME")
}

pub fn load() -> Result<Vec<Machine>> {
    load_at(&path_or_err()?)
}

fn load_at(path: &Path) -> Result<Vec<Machine>> {
    parse(&read_at(path)?)
}

fn read_at(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub fn save(machines: &[Machine]) -> Result<()> {
    let path = path_or_err()?;
    let _lock = store_lock(&path)?;
    save_at(&path, machines)
}

fn store_lock(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::create_dir_all(path.parent().context("machines file has no folder")?)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.with_file_name("machines.lock"))?;
    ensure!(
        crate::lock_within(&lock, Duration::from_secs(5))?,
        "machine store lock timeout"
    );
    Ok(lock)
}

/// Replace the file in one step: a temp file beside it, then a rename, so a reader never sees half
/// a line and a crash never leaves the list truncated.
fn save_at(path: &Path, machines: &[Machine]) -> Result<()> {
    let dir = path.parent().context("machines file has no folder")?;
    fs::create_dir_all(dir)?;
    Ok(crate::atomic::write(
        path,
        render(machines).as_bytes(),
        0o666,
        crate::atomic::Flush::FileAndFolder,
    )?)
}

fn find<'a>(machines: &'a [Machine], label: &str) -> Result<&'a Machine> {
    machines
        .iter()
        .find(|m| m.label == label)
        .with_context(|| format!("machine {label} not found; see `pctl machine list`"))
}

fn find_mut<'a>(machines: &'a mut [Machine], label: &str) -> Result<&'a mut Machine> {
    machines
        .iter_mut()
        .find(|m| m.label == label)
        .with_context(|| format!("machine {label} not found; see `pctl machine list`"))
}

/// The ssh target `--machine <label>` uses.
pub fn resolve(label: &str) -> Result<String> {
    let machines = load()?;
    let m = find(&machines, label)?;
    ensure!(
        m.enabled,
        "machine {label} is disabled; `pctl machine enable {label}` first"
    );
    Ok(m.target.clone())
}

/// Save a machine, but only after its bridge answers the hello.
pub fn add(label: &str, target: &str) -> Result<Value> {
    ensure!(
        valid_label(label),
        "label {label:?}: use letters, digits, - _ . with at least one letter or digit"
    );
    ensure!(
        valid_target(target),
        "ssh target {target:?}: use [user@]host or an ssh config alias (letters, digits, . _ - @ : [ ]; not starting with -)"
    );
    let machines = load()?;
    ensure!(
        !machines.iter().any(|m| m.label == label),
        "machine {label} already exists"
    );
    let remote = Remote::connect(target)?;
    let hello = match remote.wait_ready(WAIT) {
        RemoteState::Up => remote.hello().unwrap_or_default(),
        RemoteState::Connecting => bail!("machine {label}: no hello from {target}"),
        RemoteState::Down(reason) => bail!("machine {label}: {target}: {reason}"),
    };
    let path = path_or_err()?;
    let _lock = store_lock(&path)?;
    let mut machines = load_at(&path)?;
    ensure!(
        !machines.iter().any(|m| m.label == label),
        "machine {label} already exists"
    );
    machines.push(Machine {
        label: label.into(),
        target: target.into(),
        enabled: true,
    });
    save_at(&path, &machines)?;
    set_removed_at(&path, target, false)?;
    Ok(json!({
        "label": label, "target": target, "state": "enabled",
        "host": hello.host, "version": hello.version,
    }))
}

pub fn list() -> Result<Value> {
    let machines = load()?;
    Ok(json!({
        "this": {"host": crate::bridge::hostname(), "load": host_load()},
        "machines": machines
            .iter()
            .map(|m| json!({"label": m.label, "target": m.target, "enabled": m.enabled}))
            .collect::<Vec<_>>(),
    }))
}

/// Ask every enabled machine over the bridge who it is: reachable, host, pctl version, whether a
/// pctl server runs there and how many agents it holds.
pub fn status() -> Result<Value> {
    let machines = load()?;
    Ok(json!({
        "machines": machines.iter().filter(|m| m.enabled).map(probe).collect::<Vec<_>>(),
    }))
}

fn probe(m: &Machine) -> Value {
    let mut row = json!({
        "label": m.label, "target": m.target, "reachable": false, "state": "connecting",
        "host": Value::Null, "version": Value::Null, "server": false, "agents": 0,
    });
    let remote = match Remote::connect(&m.target) {
        Ok(remote) => remote,
        Err(e) => {
            row["state"] = json!("down");
            row["error"] = json!(format!("{e:#}"));
            return row;
        }
    };
    let hello = match remote.wait_ready(WAIT) {
        RemoteState::Up => remote.hello().unwrap_or_default(),
        RemoteState::Connecting => {
            row["state"] = json!("down");
            row["error"] = json!("no hello");
            return row;
        }
        RemoteState::Down(reason) => {
            row["state"] = json!("down");
            row["error"] = json!(reason);
            return row;
        }
    };
    row["host"] = json!(hello.host);
    row["version"] = json!(hello.version);
    row["reachable"] = json!(true);
    row["state"] = json!("up");
    match remote.request(json!({"op": "list"})).recv_timeout(ANSWER) {
        Ok(Ok(list)) => {
            row["server"] = json!(list["connected"].as_bool().unwrap_or(false));
            row["load"] = list["load"].clone();
            row["agents"] = json!(list["sessions"].as_array().map_or(0, Vec::len));
            if let Some(e) = list["error"].as_str() {
                row["error"] = json!(format!("list: {e}"));
            }
        }
        Ok(Err(e)) => {
            row["error"] = json!(format!("list: {e:#}"));
            if let RemoteState::Down(_) = remote.state() {
                row["state"] = json!("down");
            }
        }
        Err(_) => row["error"] = json!("list: no answer within 6 s"),
    }
    row
}

pub fn remove(label: &str) -> Result<Value> {
    let path = path_or_err()?;
    let _lock = store_lock(&path)?;
    let mut machines = load_at(&path)?;
    let gone = find(&machines, label)?.target.clone();
    machines.retain(|m| m.label != label);
    save_at(&path, &machines)?;
    // Others' rosters do not bring it back here.
    set_removed_at(&path, &gone, true)?;
    Ok(json!({"removed": label}))
}

/// The ssh targets removed on this device (`machines.removed`, one per line): the machines that
/// other computers know and this device does not take from them.
fn removed_at(path: &Path) -> Vec<String> {
    fs::read_to_string(path.with_file_name("machines.removed"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(String::from)
        .collect()
}
fn set_removed_at(path: &Path, target: &str, gone: bool) -> Result<()> {
    let mut list = removed_at(path);
    list.retain(|t| t != target);
    if gone {
        list.push(target.into());
    }
    let text: String = list.iter().map(|t| format!("{t}\n")).collect();
    let file = path.with_file_name("machines.removed");
    crate::atomic::write(&file, text.as_bytes(), 0o666, crate::atomic::Flush::No)
        .context("machines.removed")
}

/// What this computer tells another's app over the bridge (`fleet`): the machines it saved and
/// uses, by label and ssh target as the person typed them. No keys, nothing secret.
pub fn roster() -> Result<Value> {
    let (machines, errors) = parse_rows(&read_at(&path_or_err()?)?);
    let mut reply = json!({"machines": machines
            .iter()
            .filter(|m| m.enabled)
            .map(|m| json!({"label": m.label, "target": m.target}))
            .collect::<Vec<_>>()});
    if !errors.is_empty() {
        reply["ok"] = json!(false);
        reply["error"] = json!(errors.join("; "));
    }
    Ok(reply)
}

/// Save a machine another of the person's computers knows (an app's auto-add, never an agent's):
/// only when neither its label nor its target is here and it was not removed here. Whether it
/// was added.
pub fn adopt(label: &str, target: &str) -> Result<bool> {
    if !valid_label(label) || !valid_target(target) {
        return Ok(false);
    }
    let path = path_or_err()?;
    if load_at(&path)?
        .iter()
        .any(|m| m.label == label || m.target == target)
        || removed_at(&path).iter().any(|t| t == target)
    {
        return Ok(false);
    }
    if is_self(target) {
        return Ok(false);
    }
    // The person may remove or add it while SSH resolves: recheck under the store lock.
    adopt_at(&path, label, target)
}
fn adopt_at(path: &Path, label: &str, target: &str) -> Result<bool> {
    if !valid_label(label) || !valid_target(target) {
        return Ok(false);
    }
    let _lock = store_lock(path)?;
    let mut machines = load_at(path)?;
    if machines
        .iter()
        .any(|m| m.label == label || m.target == target)
        || removed_at(path).iter().any(|t| t == target)
    {
        return Ok(false);
    }
    machines.push(Machine {
        label: label.into(),
        target: target.into(),
        enabled: true,
    });
    save_at(path, &machines)?;
    Ok(true)
}

pub fn rename(old: &str, new: &str) -> Result<Value> {
    ensure!(
        valid_label(new),
        "label {new:?}: use letters, digits, - _ . with at least one letter or digit"
    );
    let path = path_or_err()?;
    let _lock = store_lock(&path)?;
    let mut machines = load_at(&path)?;
    ensure!(
        !machines.iter().any(|m| m.label == new),
        "machine {new} already exists"
    );
    find_mut(&mut machines, old)?.label = new.into();
    save_at(&path, &machines)?;
    Ok(json!({"renamed": old, "label": new}))
}

pub fn set_enabled(label: &str, enabled: bool) -> Result<Value> {
    let path = path_or_err()?;
    let _lock = store_lock(&path)?;
    let mut machines = load_at(&path)?;
    find_mut(&mut machines, label)?.enabled = enabled;
    save_at(&path, &machines)?;
    Ok(json!({
        "label": label,
        "state": if enabled { "enabled" } else { "disabled" },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_detection_uses_the_ssh_destination_not_its_label() {
        for host in [
            "127.0.0.1",
            "::1",
            "[::1]",
            "localhost",
            "HOST-A",
            "host-a.local",
        ] {
            assert!(
                self_config(&format!("hostname {host}\nport 22\n"), "host-a"),
                "{host}"
            );
        }
        for config in [
            "hostname 192.0.2.1\nport 22\n",
            "hostname host-b\nport 22\n",
            "hostname 127.0.0.1\nport 2222\n",
            "hostname 127.0.0.1\nport 22\nproxyjump host-b\n",
            "hostname 127.0.0.1\nport 22\nproxycommand connect-host\n",
            "hostname 0.0.0.0\nport 22\n",
            "not an SSH config",
        ] {
            assert!(!self_config(config, "host-a"), "{config}");
        }
    }

    #[test]
    fn adoption_rechecks_tombstones_after_waiting_for_the_store_lock() {
        use fs2::FileExt;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("machines");
        save_at(&path, &[]).unwrap();
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_file_name("machines.lock"))
            .unwrap();
        lock.lock_exclusive().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let child_path = path.clone();
        let child = std::thread::spawn(move || {
            tx.send(adopt_at(&child_path, "peer", "host-a")).unwrap();
        });
        let early = rx.recv_timeout(Duration::from_millis(200)).ok();
        save_at(&path, &[m("kept", "host-b", false)]).unwrap();
        set_removed_at(&path, "host-a", true).unwrap();
        drop(lock);
        let blocked = early.is_none();
        let adopted = early
            .unwrap_or_else(|| rx.recv_timeout(Duration::from_secs(3)).unwrap())
            .unwrap();
        child.join().unwrap();
        assert!(
            blocked,
            "adoption bypassed the machine-store transaction lock"
        );
        assert!(
            !adopted,
            "a removed machine was adopted from a stale snapshot"
        );
        assert_eq!(load_at(&path).unwrap(), [m("kept", "host-b", false)]);
    }

    fn m(label: &str, target: &str, enabled: bool) -> Machine {
        Machine {
            label: label.into(),
            target: target.into(),
            enabled,
        }
    }

    #[test]
    fn a_target_from_another_computer_is_never_an_option_spaces_or_control_characters() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("machines");
        save_at(&path, &[]).unwrap();
        for hostile in [
            "-oProxyCommand=touch /tmp/x",
            "a b",
            "x\u{7}",
            "-p",
            "host\tx",
            "",
            "h;id",
            "h/../x",
        ] {
            assert!(!valid_target(hostile), "{hostile:?}");
            assert!(!adopt_at(&path, "evil", hostile).unwrap(), "{hostile:?}");
        }
        for fine in [
            "desk",
            "me@example.invalid",
            "me@10.0.0.5",
            "[fe80::1]",
            "me@[2001:db8::2]",
            "alias_1",
        ] {
            assert!(valid_target(fine), "{fine:?}");
        }
        assert!(load_at(&path).unwrap().is_empty());
    }
    #[test]
    fn host_auto_picks_by_free_slots_else_by_load_and_a_tie_stays_here() {
        let l =
            |free: Option<&str>, per: f64| json!({"free": free, "load_per_core": per, "cores": 32});
        let there = |v: Vec<(&str, Value)>| {
            v.into_iter()
                .map(|(n, l)| (n.to_string(), l))
                .collect::<Vec<_>>()
        };
        // Every one says its slots: the most free slots wins, whatever the load.
        let (to, why) = pick(
            &l(Some("free 0/3"), 0.1),
            &there(vec![("host-b", l(Some("free 2/2"), 0.9))]),
        );
        assert_eq!(to.as_deref(), Some("host-b"));
        assert_eq!(why, "free 2/2 (here free 0/3)");
        // One does not: the lowest load per core.
        let (to, _) = pick(
            &l(None, 0.8),
            &there(vec![("host-b", l(Some("free 2/2"), 0.2))]),
        );
        assert_eq!(to.as_deref(), Some("host-b"));
        let (to, why) = pick(&l(None, 0.1), &there(vec![("host-b", l(None, 0.5))]));
        assert_eq!(
            (to, why.as_str()),
            (None, "load 0.10/core (host-b load 0.50/core)")
        );
        // A tie stays here; no other computer holds the project.
        assert_eq!(
            pick(&l(None, 0.3), &there(vec![("host-b", l(None, 0.3))])).0,
            None
        );
        assert_eq!(
            pick(&l(None, 0.3), &[]).1,
            "load 0.30/core (no other computer holds the project)"
        );
    }
    #[test]
    fn another_devices_machine_is_taken_once_and_not_after_it_was_removed_here() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("machines");
        save_at(&path, &[m("desk", "me@desk", true)]).unwrap();
        assert!(adopt_at(&path, "lab", "me@lab").unwrap());
        assert!(!adopt_at(&path, "lab", "me@lab").unwrap(), "once");
        assert!(
            !adopt_at(&path, "desk2", "me@desk").unwrap(),
            "a target saved under another label"
        );
        for bad in ["bad label", ".", "..", "---", "___", "._-"] {
            assert!(!adopt_at(&path, bad, "x").unwrap(), "{bad}");
        }
        // Removed here: others' rosters do not bring it back, until it is added here again.
        set_removed_at(&path, "me@pi", true).unwrap();
        assert!(!adopt_at(&path, "pi", "me@pi").unwrap());
        set_removed_at(&path, "me@pi", false).unwrap();
        assert!(adopt_at(&path, "pi", "me@pi").unwrap());
        let labels: Vec<String> = load_at(&path)
            .unwrap()
            .into_iter()
            .map(|m| m.label)
            .collect();
        assert_eq!(labels, ["desk", "lab", "pi"]);
    }
    #[test]
    fn a_list_of_machines_round_trips() {
        let machines = vec![m("host-a", "host-a", true), m("host-b2", "host-b", false)];
        assert_eq!(parse(&render(&machines)).expect("parse"), machines);
        assert_eq!(
            render(&machines),
            "host-a\thost-a\tenabled\nhost-b2\thost-b\tdisabled\n"
        );
        assert_eq!(parse("").expect("empty"), vec![]);
        assert_eq!(parse("\n\n").expect("blank lines"), vec![]);
    }

    #[test]
    fn only_letters_digits_and_dot_dash_underscore_are_labels() {
        for good in ["host-a", "laptop7", "a.b_c-d", "9", ".a", "a.", "_9", "-x"] {
            assert!(valid_label(good), "{good}");
        }
        for bad in [
            "", ".", "..", "---", "___", "._-", "a b", "a\tb", "ho/st", "리", "a\nb", "-x y",
        ] {
            assert!(!valid_label(bad), "{bad}");
        }
    }

    #[test]
    fn a_broken_line_is_refused() {
        for bad in [
            ".\thost\tenabled",
            "..\thost\tdisabled",
            "._-\thost\tenabled",
            "host-a\thost",
            "host-a\t\tenabled",
            "ho st\thost\tenabled",
            "host-a\thost\tmaybe",
            "host-a\thost\tenabled\tx",
            "host-a\thost\tenabled\nhost-a\tother\tenabled",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} must not parse");
        }
    }

    #[test]
    fn the_file_is_replaced_in_one_step() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("pctl").join("machines");
        save_at(&path, &[m("host-a", "host-a", true)]).expect("first save");
        save_at(
            &path,
            &[m("host-a", "host-a", true), m("host-b", "host-b", false)],
        )
        .expect("second save");
        assert_eq!(load_at(&path).expect("load").len(), 2);
        let left: Vec<String> = fs::read_dir(path.parent().expect("dir"))
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            vec!["machines".to_string()],
            "no temp file is left behind"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "host-a\thost-a\tenabled\nhost-b\thost-b\tdisabled\n"
        );
    }
}
