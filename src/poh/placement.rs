//! Where a session's Herdr pane lives.
//!
//! Herdr keeps pane ids, tab ids and pane labels through a server restart and gives every pane a new
//! terminal id; it exposes no server-instance id, no view of a shell's input line and no start
//! guarded by a terminal id. So a label, a pane id or a quiet shell never proves that a pane is the
//! session's to type into: the label is a hint for the person, and restore opens a tab of its own.
use super::Sessions;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

impl Sessions {
    /// Labels `pane` as the home of session `name`.
    pub fn mark_pane(&self, pane: &str, name: &str) -> Result<()> {
        self.client
            .rpc("pane.rename", json!({"pane_id":pane,"label":name}))?;
        Ok(())
    }
    /// The project's workspace, by its label.
    pub fn project_workspace(&self, project: &str) -> Result<Option<Value>> {
        let workspaces = self.client.rpc("workspace.list", json!({}))?;
        let found: Vec<_> = workspaces["workspaces"]
            .as_array()
            .context("missing Herdr workspaces")?
            .iter()
            .filter(|w| w["label"] == project)
            .cloned()
            .collect();
        ensure!(found.len() <= 1, "ambiguous workspace label {project}");
        Ok(found.into_iter().next())
    }
}
