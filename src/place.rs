//! `pctl place`: an agent says which worker of its project it wants next to itself, or away. It
//! never says where: the person's app decides the tab, the cell and what makes room (see
//! `app::place`). The request is recorded here and carried in the `list` answer, so the app of
//! this computer and the app of another computer each act on it once.
use crate::{Core, atomic_json};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The ways to place a worker.
pub const WAYS: [&str; 2] = ["beside", "away"];
/// Requests kept; an app only needs the ones that came since it last looked.
const KEPT: usize = 32;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Request {
    /// Grows with every request (milliseconds, never repeated), so an app can tell new ones.
    pub seq: u64,
    pub project: String,
    /// The session that asked.
    pub by: String,
    /// The worker.
    pub who: String,
    pub way: String,
}
#[derive(Default, Serialize, Deserialize)]
struct Store {
    items: Vec<Request>,
}

impl Core {
    fn place_store(&self) -> Store {
        std::fs::read(self.state.join("places.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    pub fn place_list(&self) -> Vec<Request> {
        self.place_store().items
    }
    /// The calling session asks to have `who` (a session of its project) `way`.
    pub fn place_request(&self, who: &str, way: &str) -> Result<Value> {
        ensure!(WAYS.contains(&way), "place beside or away");
        let me = self.session_whoami()?;
        let by = me["name"].as_str().context("no session name")?.to_string();
        ensure!(by != who, "a session is placed by another one");
        let project = self.session_get(&by)?["project"]
            .as_str()
            .context("the session has no project")?
            .to_string();
        let theirs = self.session_get(who)?;
        if theirs["project"].as_str() != Some(project.as_str()) {
            bail!("{who} is not in project {project}");
        }
        ensure!(theirs["viewer"] != true, "{who} is a document reader");
        let _lock = self.lock()?;
        let mut store = self.place_store();
        let last = store.items.iter().map(|r| r.seq).max().unwrap_or(0);
        let seq = (crate::now().saturating_mul(1000)).max(last + 1);
        store.items.push(Request {
            seq,
            project,
            by: by.clone(),
            who: who.into(),
            way: way.into(),
        });
        let drop = store.items.len().saturating_sub(KEPT);
        store.items.drain(..drop);
        atomic_json(&self.state.join("places.json"), &store)?;
        Ok(json!({"asked": way, "session": who, "by": by}))
    }
}
