//! Shared remembered-device metadata. Only hashes cross this file boundary.
use anyhow::{Context, Result, ensure};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

pub const AGE: u64 = 30 * 24 * 60 * 60;
const LIMIT: usize = 1024;
const MAX_BYTES: u64 = 1024 * 1024;

fn present(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub hash: String,
    pub label: String,
    pub listener: String,
    pub created: u64,
    pub last_used: u64,
    /// The Tailscale node (StableID), shared by its browsers without per-page records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}
impl Device {
    fn summary(&self) -> Value {
        json!({"id":self.id,"label":self.label,"listener":self.listener,
            "created":self.created,"last_used":self.last_used})
    }
}
#[derive(Default, Serialize, Deserialize)]
struct State {
    devices: Vec<Device>,
}

pub struct Store {
    directory: PathBuf,
}
impl Store {
    pub fn new(state: &Path) -> Self {
        Self {
            directory: state.to_owned(),
        }
    }
    fn transaction<T>(
        &self,
        now: u64,
        op: impl FnOnce(&mut Vec<Device>) -> Result<(T, bool)>,
    ) -> Result<T> {
        let lock_path = self.directory.join("web-devices.lock");
        if present(&lock_path)? {
            crate::private_path(&lock_path, false)?;
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&lock_path)?;
        crate::private_path(&lock_path, false)?;
        // Each holder only reads and rewrites one small file; 2 s was too short under load (seen in the full test run).
        ensure!(
            crate::lock_within(&lock, Duration::from_secs(10))?,
            "device store busy"
        );
        let path = self.directory.join("web-devices.json");
        let mut state = if present(&path)? {
            crate::private_path(&path, false)?;
            let mut bytes = Vec::new();
            fs::File::open(&path)?
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 <= MAX_BYTES, "device store too large");
            let state: State = serde_json::from_slice(&bytes).context("invalid device store")?;
            ensure!(state.devices.len() <= LIMIT, "device store too large");
            state
        } else {
            State::default()
        };
        let before = state.devices.len();
        state
            .devices
            .retain(|d| now.saturating_sub(d.last_used) < AGE);
        let (result, changed) = op(&mut state.devices)?;
        if changed || state.devices.len() != before {
            crate::atomic_json(&path, &state)?;
        }
        Ok(result)
    }
    pub fn register(&self, hash: &str, label: &str, now: u64) -> Result<Device> {
        self.register_on(hash, label, None, now)
    }
    pub fn register_on(
        &self,
        hash: &str,
        label: &str,
        node: Option<&str>,
        now: u64,
    ) -> Result<Device> {
        self.transaction(now, |devices| {
            ensure!(devices.len() < LIMIT, "remembered device limit reached");
            let label = label
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(120)
                .collect();
            let d = Device {
                id: uuid::Uuid::new_v4().to_string(),
                hash: hash.to_owned(),
                label,
                listener: "both".into(),
                created: now,
                last_used: now,
                node: node.map(String::from),
            };
            devices.push(d.clone());
            Ok((d, true))
        })
    }
    pub fn authorize(&self, hash: &str, now: u64) -> Result<Option<Device>> {
        self.transaction(now, |devices| {
            let Some(d) = devices
                .iter_mut()
                .find(|d| super::same(d.hash.as_bytes(), hash.as_bytes()))
            else {
                return Ok((None, false));
            };
            // A 30-day sliding expiry needs no per-second precision: write at most once a minute.
            let changed = now.saturating_sub(d.last_used) >= 60;
            if changed {
                d.last_used = now;
            }
            Ok((Some(d.clone()), changed))
        })
    }
    pub fn register_node(&self, stable: &str, hash: &str, label: &str, now: u64) -> Result<Device> {
        self.transaction(now, |devices| {
            let mut device = match devices
                .iter()
                .find(|device| device.node.as_deref() == Some(stable))
            {
                Some(device) => device.clone(),
                None => {
                    ensure!(devices.len() < LIMIT, "remembered device limit reached");
                    Device {
                        id: uuid::Uuid::new_v4().to_string(),
                        hash: hash.into(),
                        label: String::new(),
                        listener: "both".into(),
                        created: now,
                        last_used: now,
                        node: Some(stable.into()),
                    }
                }
            };
            device.hash = hash.into();
            device.label = label
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(120)
                .collect();
            device.last_used = now;
            devices.retain(|old| old.node.as_deref() != Some(stable));
            devices.push(device.clone());
            Ok((device, true))
        })
    }
    pub fn authorize_node(&self, stable: &str, now: u64) -> Result<Option<Device>> {
        self.transaction(now, |devices| {
            let Some(device) = devices
                .iter_mut()
                .find(|device| device.node.as_deref() == Some(stable))
            else {
                return Ok((None, false));
            };
            let changed = now.saturating_sub(device.last_used) >= 60;
            if changed {
                device.last_used = now;
            }
            Ok((Some(device.clone()), changed))
        })
    }
    pub fn list(&self, now: u64) -> Result<Value> {
        self.transaction(now, |devices| {
            Ok((
                json!(devices.iter().map(Device::summary).collect::<Vec<_>>()),
                false,
            ))
        })
    }
    pub fn revoke(&self, id: Option<&str>, now: u64) -> Result<usize> {
        self.transaction(now, |devices| {
            let before = devices.len();
            // A known node goes with the browsers that entered through it.
            let node = devices
                .iter()
                .find(|d| id == Some(d.id.as_str()))
                .and_then(|d| d.node.clone());
            devices
                .retain(|d| id.is_some_and(|id| d.id != id) && (node.is_none() || d.node != node));
            let removed = before - devices.len();
            ensure!(id.is_none() || removed > 0, "device not found");
            Ok((removed, removed > 0))
        })
    }
}

// A listener shares one device-file watch; closing the socket also interrupts a blocked writer.
#[derive(Default)]
pub(super) struct Streams {
    state: std::sync::Mutex<StreamState>,
    ready: std::sync::Condvar,
}
#[derive(Default)]
struct StreamState {
    running: bool,
    pages: Vec<StreamDevice>,
}
#[derive(Clone)]
struct StreamDevice {
    device: String,
    socket: std::sync::Weak<std::net::TcpStream>,
    revoked: std::sync::Arc<dyn Fn() + Send + Sync>,
}
impl Streams {
    pub(super) fn watch(
        self: &std::sync::Arc<Self>,
        core: &crate::Core,
        device: &str,
        socket: &std::sync::Arc<std::net::TcpStream>,
        revoked: impl Fn() + Send + Sync + 'static,
    ) {
        if device == "token" {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pages.push(StreamDevice {
            device: device.into(),
            socket: std::sync::Arc::downgrade(socket),
            revoked: std::sync::Arc::new(revoked),
        });
        if !state.running {
            state.running = true;
            let (streams, core) = (self.clone(), core.clone());
            std::thread::spawn(move || streams.follow(&core));
        }
        self.ready.notify_one();
    }
    fn follow(&self, core: &crate::Core) {
        let mut before = None;
        let mut live = std::collections::HashMap::<String, String>::new();
        loop {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pages.retain(|p| p.socket.strong_count() > 0);
            if state.pages.is_empty() {
                state.running = false;
                break;
            }
            let pages = state.pages.clone();
            drop(state);
            let current = super::stamp(&core.state.join("web-devices.json"));
            if current != before {
                match Store::new(&core.state).list(super::timestamp()) {
                    Ok(rows) => {
                        live = rows
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| {
                                Some((v["id"].as_str()?.into(), v["label"].as_str()?.into()))
                            })
                            .collect();
                        before = current;
                    }
                    Err(_) => live.clear(),
                }
            }
            for page in pages {
                if !live.contains_key(&page.device) {
                    (page.revoked)();
                    if let Some(socket) = page.socket.upgrade() {
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                    }
                }
            }
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            drop(self.ready.wait_timeout(state, Duration::from_secs(1)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    #[test]
    fn failed_device_snapshot_is_retried_without_another_file_change() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let temp = tempfile::tempdir().unwrap();
        let core = crate::Core::new(temp.path().join("state"), "tmux".into()).unwrap();
        let device = Store::new(&core.state)
            .register(&"a".repeat(64), "Phone", super::super::timestamp())
            .unwrap();
        let path = core.state.join("web-devices.json");
        let valid = fs::read(&path).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let first = Arc::new(listener.accept().unwrap().0);
        let streams = Arc::new(Streams::default());
        let revoked = Arc::new(AtomicUsize::new(0));
        let count = revoked.clone();
        streams.watch(&core, &device.id, &first, move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        std::thread::sleep(Duration::from_millis(1100));
        let mut invalid = valid.clone();
        invalid[0] = b'!';
        fs::write(&path, invalid).unwrap();
        let failed_stamp = fs::metadata(&path).unwrap().modified().unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while revoked.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            revoked.load(Ordering::Relaxed) > 0,
            "invalid device data must fail closed"
        );
        fs::write(&path, valid).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(failed_stamp))
            .unwrap();
        let _next_client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let next = Arc::new(listener.accept().unwrap().0);
        let rejected = Arc::new(AtomicUsize::new(0));
        let count = rejected.clone();
        streams.watch(&core, &device.id, &next, move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            rejected.load(Ordering::Relaxed),
            0,
            "a repaired snapshot with the same stamp must be retried"
        );
    }

    #[test]
    fn a_node_reuses_its_device_and_compacts_legacy_cookies_even_at_capacity() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path());
        let first = store
            .register_node("node-one", "cookie-one", "Node", 0)
            .unwrap();
        store
            .register_on("legacy-cookie", "Old browser", Some("node-one"), 0)
            .unwrap();
        let second = store
            .register_node("node-one", "cookie-one", "Node", 1)
            .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(store.list(1).unwrap().as_array().unwrap().len(), 1);
        let mut devices = vec![second];
        for i in 1..LIMIT {
            let mut device = first.clone();
            device.id = format!("other-{i}");
            device.hash = format!("other-{i}");
            device.node = None;
            devices.push(device);
        }
        crate::atomic_json(
            &directory.path().join("web-devices.json"),
            &State { devices },
        )
        .unwrap();
        assert_eq!(
            store
                .register_node("node-one", "cookie-two", "Node", 2)
                .unwrap()
                .id,
            first.id
        );
        assert!(store.authorize("cookie-one", 2).unwrap().is_none());
        assert!(store.authorize("cookie-two", 2).unwrap().is_some());
        assert_eq!(store.list(2).unwrap().as_array().unwrap().len(), LIMIT);
    }
    #[test]
    fn devices_survive_reload_slide_expire_and_revoke() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path());
        let device = store.register(&"a".repeat(64), "Phone\nlabel", 0).unwrap();
        assert_eq!(device.label, "Phone label");
        assert_eq!(
            fs::metadata(directory.path().join("web-devices.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let store = Store::new(directory.path());
        assert!(store.authorize(&"a".repeat(64), AGE - 1).unwrap().is_some());
        assert_eq!(
            store.list(AGE * 2 - 2).unwrap().as_array().unwrap().len(),
            1
        );
        assert!(
            store
                .list(AGE * 2 - 1)
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        let one = store.register(&"b".repeat(64), "One", AGE * 2).unwrap();
        store.register(&"c".repeat(64), "Two", AGE * 2).unwrap();
        assert_eq!(store.revoke(Some(&one.id), AGE * 2).unwrap(), 1);
        assert!(
            Store::new(directory.path())
                .authorize(&"b".repeat(64), AGE * 2)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.revoke(None, AGE * 2).unwrap(), 1);
        assert!(store.list(AGE * 2).unwrap().as_array().unwrap().is_empty());
    }
    #[test]
    fn shared_store_updates_do_not_lose_devices() {
        let directory = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for n in 0..8 {
                let path = directory.path();
                scope.spawn(move || {
                    for i in 0..8 {
                        Store::new(path)
                            .register(&format!("{:064x}", n * 8 + i), "Phone", 0)
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(
            Store::new(directory.path())
                .list(0)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            64
        );
    }
    #[test]
    fn store_refuses_symlinks_and_tightens_existing_files() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path());
        store.register(&"a".repeat(64), "Phone", 0).unwrap();
        let path = directory.path().join("web-devices.json");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        store.list(0).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let original = directory.path().join("original.json");
        fs::rename(&path, &original).unwrap();
        symlink(&original, &path).unwrap();
        assert!(store.list(0).is_err());
        assert!(!present(&directory.path().join("missing")).unwrap());
        assert!(
            present(&original.join("not-a-directory")).is_err(),
            "a stat error must not reset the store"
        );
    }
}
