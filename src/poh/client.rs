pub(crate) use super::process::CensusUnavailable;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, Instant},
};

pub struct Client {
    socket: PathBuf,
    deadline: Option<Instant>,
}
/// One Herdr server lifetime: the process that answers on the socket, by pid and kernel start
/// stamp. Herdr keeps pane and tab ids through a restart and exposes no instance id of its own,
/// so a read from one lifetime may name a pane that, in the next, is another terminal.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Server {
    pub pid: u32,
    pub birth: (u64, u64),
}
impl Server {
    /// Whether this lifetime's process still runs.
    pub fn alive(&self) -> bool {
        crate::foreground::kernel_birth(i64::from(self.pid)) == Some(self.birth)
    }
}
impl std::fmt::Display for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pid {} born {}.{:06}",
            self.pid, self.birth.0, self.birth.1
        )
    }
}
/// A request bound to a server lifetime met another one: nothing was written.
#[derive(Debug)]
pub struct LifetimeChanged {
    pub expected: Server,
    pub found: Server,
}
impl std::fmt::Display for LifetimeChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the Herdr server is another lifetime ({}, expected {}); nothing was sent",
            self.found, self.expected
        )
    }
}
impl std::error::Error for LifetimeChanged {}
pub fn lifetime_changed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<LifetimeChanged>().is_some()
}
/// The process at the other end of a connected Unix socket.
fn peer(stream: &UnixStream) -> Result<Server> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    let pid = {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: the fd is a live connected socket; pid and len describe a pid_t buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &raw mut len,
            )
        };
        ensure!(
            rc == 0,
            "Herdr server pid: {}",
            std::io::Error::last_os_error()
        );
        pid
    };
    #[cfg(not(target_os = "macos"))]
    let pid = {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the fd is a live connected socket; cred and len describe a ucred buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &raw mut len,
            )
        };
        ensure!(
            rc == 0,
            "Herdr server pid: {}",
            std::io::Error::last_os_error()
        );
        cred.pid
    };
    let pid = u32::try_from(pid)
        .ok()
        .filter(|p| *p > 0)
        .context("Herdr server pid")?;
    let birth = crate::foreground::kernel_birth(i64::from(pid))
        .context("Herdr server start stamp unreadable")?;
    Ok(Server { pid, birth })
}
#[derive(Debug)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Herdr {}: {}", self.code, self.message)
    }
}
impl std::error::Error for ApiError {}
impl Client {
    pub(super) fn socket_present(&self) -> bool {
        self.socket.exists()
    }

    pub(super) fn until(&self, deadline: Instant) -> Self {
        Self {
            socket: self.socket.clone(),
            deadline: Some(self.deadline.map_or(deadline, |d| d.min(deadline))),
        }
    }

    pub fn available_caller() -> Result<Option<String>> {
        if std::env::var_os("HERDR_PANE_ID").is_none() {
            return Ok(None);
        }
        match Self::from_env().and_then(|client| client.proven_caller()) {
            Err(error) if error.downcast_ref::<CensusUnavailable>().is_some() => Err(error),
            Ok(sender) => Ok(sender),
            Err(_) => Ok(None),
        }
    }
    fn config_root() -> Result<PathBuf> {
        Ok(std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or(
                PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(".config"),
            )
            .join("herdr"))
    }
    pub fn proven_caller(&self) -> Result<Option<String>> {
        self.session()?;
        let Some(pane) = std::env::var("HERDR_PANE_ID").ok() else {
            return Ok(None);
        };
        let info = self.call("agent.get", json!({"target":pane}), Duration::from_secs(2))?;
        let agent = &info["agent"];
        if agent["pane_id"] != pane
            || agent["agent"].as_str().is_none()
            || agent["terminal_id"].as_str().is_none()
        {
            return Ok(None);
        }
        let process = self.call(
            "pane.process_info",
            json!({"pane_id":pane}),
            Duration::from_secs(2),
        )?;
        let Some(shell) = process["process_info"]["shell_pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
        else {
            return Ok(None);
        };
        if !super::process::ancestor(shell)? {
            return Ok(None);
        }
        Ok(agent["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned))
    }
    pub fn cli_config_home(&self) -> Result<PathBuf> {
        let parent = self.socket.parent().context("Herdr socket parent")?;
        let root = if parent
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "sessions")
        {
            parent
                .parent()
                .and_then(|p| p.parent())
                .context("Herdr config root")?
        } else {
            parent
        };
        Ok(root.parent().context("Herdr config home")?.to_path_buf())
    }
    pub fn for_session(session: &str) -> Result<Self> {
        ensure!(
            !session.is_empty()
                && session
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
            "invalid HERDR_SESSION"
        );
        let existing = Self::from_env()?;
        if existing.session().ok().as_deref() == Some(session) {
            return Ok(existing);
        }
        let root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
            })
            .join("herdr");
        Ok(Self {
            deadline: None,
            socket: if session == "default" {
                root.join("herdr.sock")
            } else {
                root.join("sessions").join(session).join("herdr.sock")
            },
        })
    }

    pub fn live_agents(&self) -> Result<Vec<Value>> {
        self.live_agents_with_timeout(Duration::from_secs(15))
    }
    pub fn live_agents_with_timeout(&self, timeout: Duration) -> Result<Vec<Value>> {
        match self.call("agent.list", json!({}), timeout) {
            Ok(value) => value["agents"]
                .as_array()
                .cloned()
                .context("missing Herdr agents"),
            Err(e)
                if e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                }) =>
            {
                Ok(vec![])
            }
            Err(e) => Err(e),
        }
    }
    pub fn from_env() -> Result<Self> {
        let socket = if let Some(path) = std::env::var_os("HERDR_SOCKET_PATH") {
            PathBuf::from(path)
        } else {
            let home = std::env::var_os("HOME").context("HOME is unset")?;
            let root = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(home).join(".config"))
                .join("herdr");
            match std::env::var("HERDR_SESSION").ok().as_deref() {
                None | Some("default") => root.join("herdr.sock"),
                Some(session) => {
                    ensure!(
                        !session.is_empty()
                            && session
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
                        "invalid HERDR_SESSION"
                    );
                    root.join("sessions").join(session).join("herdr.sock")
                }
            }
        };
        Ok(Self {
            socket,
            deadline: None,
        })
    }
    /// Herdr's persisted resume records, beside this server's documented socket. These name
    /// pending resumes before a harness process exists; runtime agent rows omit that record.
    pub(super) fn resume_records(&self) -> Result<Value> {
        self.session()?;
        let path = self
            .socket
            .parent()
            .context("Herdr socket parent")?
            .join("session.json");
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Herdr resume records"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
            Err(e) => Err(e.into()),
        }
    }
    pub fn session(&self) -> Result<String> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let root = Self::config_root()?;
        let parent = self.socket.parent().context("Herdr socket parent")?;
        let session = if parent == root {
            "default".to_owned()
        } else if parent.parent() == Some(root.join("sessions").as_path()) {
            let name = parent
                .file_name()
                .and_then(|s| s.to_str())
                .context("Herdr session name")?;
            ensure!(
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
                "invalid HERDR_SESSION"
            );
            name.to_owned()
        } else {
            bail!("Herdr socket is outside its documented config root")
        };
        ensure!(
            self.socket.file_name().is_some_and(|n| n == "herdr.sock"),
            "Herdr socket is not a documented server path"
        );
        if let Ok(metadata) = std::fs::symlink_metadata(&self.socket) {
            // SAFETY: getuid has no preconditions and only reads this process's identity.
            ensure!(
                metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::getuid() },
                "Herdr socket is not owned by the caller's uid"
            );
            ensure!(
                std::fs::canonicalize(&self.socket)?
                    == std::fs::canonicalize(&root)?.join(self.socket.strip_prefix(&root)?),
                "Herdr socket escapes its config root"
            );
        }
        Ok(session)
    }
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.call_in(None, method, params, timeout).map(|(v, _)| v)
    }
    fn connect(&self) -> Result<UnixStream> {
        UnixStream::connect(&self.socket).with_context(|| {
            format!(
                "no Herdr server at {}; PCTL never starts it",
                self.socket.display()
            )
        })
    }
    /// The server lifetime that answers now.
    pub fn server(&self) -> Result<Server> {
        peer(&self.connect()?)
    }
    /// `rpc` written only to the lifetime `server`: the peer is read on the connection before
    /// the request goes out, so a restarted server never receives it (`LifetimeChanged`).
    pub fn rpc_at(&self, server: &Server, method: &str, params: Value) -> Result<Value> {
        self.call_at(server, method, params, Duration::from_secs(15))
    }
    pub fn call_at(
        &self,
        server: &Server,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.call_in(Some(server), method, params, timeout)
            .map(|(v, _)| v)
    }
    /// `rpc` and the lifetime that answered it.
    pub fn rpc_seen(&self, method: &str, params: Value) -> Result<(Value, Server)> {
        self.call_in(None, method, params, Duration::from_secs(15))
    }
    fn call_in(
        &self,
        bound: Option<&Server>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, Server)> {
        let timeout = self.deadline.map_or(timeout, |d| {
            timeout.min(d.saturating_duration_since(Instant::now()))
        });
        ensure!(
            !timeout.is_zero(),
            "Herdr identification wait budget exhausted"
        );
        let mut stream = self.connect()?;
        let server = peer(&stream)?;
        if let Some(expected) = bound
            && *expected != server
        {
            return Err(LifetimeChanged {
                expected: expected.clone(),
                found: server,
            }
            .into());
        }
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout.min(Duration::from_secs(10))))?;
        let id = uuid::Uuid::new_v4().to_string();
        let mut request = serde_json::to_vec(&json!({"id": id, "method":method, "params":params}))?;
        request.push(b'\n');
        stream
            .write_all(&request)
            .context("Herdr request write failed; do not replay mutations")?;
        let mut bytes = Vec::new();
        BufReader::new(stream)
            .take(32 * 1024 * 1024)
            .read_until(b'\n', &mut bytes)
            .context("Herdr response failed; outcome may be unknown, do not replay mutations")?;
        ensure!(
            bytes.last() == Some(&b'\n'),
            "incomplete or oversized Herdr response; do not replay mutations"
        );
        let response: Value = serde_json::from_slice(&bytes)?;
        ensure!(response["id"] == id, "Herdr response id mismatch");
        if let Some(error) = response.get("error") {
            return Err(ApiError {
                code: error["code"].as_str().unwrap_or("unknown").into(),
                message: error["message"].as_str().unwrap_or("no message").into(),
            }
            .into());
        }
        let result = response
            .get("result")
            .cloned()
            .context("missing Herdr result")?;
        Ok((result, server))
    }
    pub fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        self.call(method, params, Duration::from_secs(15))
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_bound_request_reaches_only_the_lifetime_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("herdr.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let client = Client {
            socket: socket.clone(),
            deadline: None,
        };
        let here = Server {
            pid: std::process::id(),
            birth: crate::foreground::kernel_birth(i64::from(std::process::id())).unwrap(),
        };
        assert_eq!(client.server().unwrap(), here);
        assert!(here.alive());
        // A restarted server that got the same pid is another lifetime: the pair differs.
        // Linux reports birth as (0, start ticks), macOS as (seconds, microseconds): change the
        // part both carry.
        let reused = Server {
            pid: here.pid,
            birth: (here.birth.0, here.birth.1 + 1),
        };
        assert!(!reused.alive());
        let refused = client
            .rpc_at(&reused, "pane.close", json!({"pane_id":"w1:p1"}))
            .unwrap_err();
        assert!(lifetime_changed(&refused), "{refused:#}");
        listener.set_nonblocking(true).unwrap();
        let mut connections = 0;
        while let Ok((mut accepted, _)) = listener.accept() {
            connections += 1;
            accepted.set_nonblocking(true).unwrap();
            let mut sent = Vec::new();
            let _ = accepted.read_to_end(&mut sent);
            assert!(sent.is_empty(), "nothing is written to another lifetime");
        }
        assert_eq!(
            connections, 2,
            "the probe and the refused request both connected"
        );
    }
}
