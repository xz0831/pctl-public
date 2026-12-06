//! A resolved Tailscale peer can use a listener on the tailnet without browser pairing.
use serde_json::Value;
use std::{
    io::Read,
    net::IpAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::OnceLock,
    time::{Duration, Instant},
};

/// A Tailscale address in RFC 6598 shared space or fd7a:115c:a1e0::/48.
pub fn is_tailnet(ip: IpAddr) -> bool {
    !ip.is_loopback() && super::listen_allowed(ip)
}

/// Whether a request from `peer` may be checked at all. In test mode a loopback peer counts as a
/// Tailscale one when the suite says so, since tests cannot connect from a 100.x address.
pub fn checkable(peer: IpAddr) -> bool {
    is_tailnet(peer)
        || (crate::web::docs::testing()
            && peer.is_loopback()
            && std::env::var_os("PCTL_TEST_TAILNET_LOOPBACK").is_some_and(|v| v == "1"))
}

/// A resolved Tailscale node: its StableID and device name.
#[derive(Clone)]
pub struct Node {
    pub stable: String,
    pub name: String,
}

/// A whois-resolved peer, including tagged nodes and nodes shared into the tailnet.
pub fn peer(address: IpAddr) -> Option<Node> {
    peer_of(&tailscale(&["whois", "--json", &address.to_string()])?)
}

fn peer_of(peer: &Value) -> Option<Node> {
    let node = &peer["Node"];
    let stable = node["StableID"].as_str().filter(|s| !s.is_empty())?;
    Some(Node {
        stable: stable.to_string(),
        name: node["ComputedName"]
            .as_str()
            .filter(|n| !n.is_empty())
            .unwrap_or("device")
            .to_string(),
    })
}

/// Where Tailscale installs its CLI when it is not on PATH. A launchd service usually runs without
/// /usr/local/bin, where the macOS app's "Install CLI" puts it, so whois would fail and every peer
/// would be sent to pairing.
const STANDARD_CLI: [&str; 4] = [
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/bin/tailscale",
];

fn find_cli(path: Option<&std::ffi::OsStr>, standard: &[&str]) -> Option<PathBuf> {
    let executable = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("tailscale"))
        .chain(standard.iter().map(PathBuf::from))
        .find(|p| executable(p))
}

/// The Tailscale CLI this process uses, found once.
pub fn cli() -> Option<&'static Path> {
    static CLI: OnceLock<Option<PathBuf>> = OnceLock::new();
    CLI.get_or_init(|| find_cli(std::env::var_os("PATH").as_deref(), &STANDARD_CLI))
        .as_deref()
}

/// `tailscale <args>` as JSON, or None when it is missing, fails, or takes over two seconds.
fn tailscale(args: &[&str]) -> Option<Value> {
    let mut child = crate::child_command(cli()?)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let result = out
            .by_ref()
            .take(4 << 20)
            .read_to_end(&mut text)
            .map(|_| text);
        let _ = tx.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let text = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()?;
    status
        .success()
        .then(|| serde_json::from_slice(&text).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::{find_cli, peer_of};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn executable(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_service_without_the_cli_on_path_still_finds_its_install_location() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let installed = executable(dir.path(), "Tailscale");
        let standard = [installed.to_str().unwrap()];
        assert_eq!(
            find_cli(Some(empty.as_os_str()), &standard),
            Some(installed)
        );
    }

    #[test]
    fn the_cli_on_path_wins_and_a_non_executable_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let on_path = dir.path().join("bin");
        std::fs::create_dir(&on_path).unwrap();
        let first = executable(&on_path, "tailscale");
        let other = executable(dir.path(), "Tailscale");
        let standard = [other.to_str().unwrap()];
        assert_eq!(
            find_cli(Some(on_path.as_os_str()), &standard),
            Some(first.clone())
        );
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find_cli(Some(on_path.as_os_str()), &standard), Some(other));
        assert_eq!(find_cli(None, &[]), None);
    }

    #[test]
    fn every_resolved_node_is_a_peer_regardless_of_owner_tags_or_sharing() {
        for node in [
            json!({"StableID":"n1","ComputedName":"laptop","User":7}),
            json!({"StableID":"n1","ComputedName":"laptop","User":8}),
            json!({"StableID":"n1","ComputedName":"laptop","Tags":["tag:server"]}),
            json!({"StableID":"n1","ComputedName":"laptop","Sharer":9}),
        ] {
            let node = peer_of(&json!({"Node":node})).unwrap();
            assert_eq!((node.stable.as_str(), node.name.as_str()), ("n1", "laptop"));
        }
        assert!(peer_of(&json!({})).is_none());
        assert!(peer_of(&json!({"Node":{"StableID":""}})).is_none());
    }
}
