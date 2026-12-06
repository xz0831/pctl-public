//! Sessions by event, as the app follows its own computer's: the bridge reads every session again
//! only when its host said something changed (a followed pane's status, a window or process that
//! ended, the registry or the tell queue), and otherwise answers `list` from its last full read
//! with the files read again. When something changed it also pushes `{"ev": "sessions"}`, so an
//! app that knows the event asks at once; an older app drops events it does not know and keeps
//! asking every 1.5 s, getting the same answers.
use super::{emit, inputs_signature, list_from};
use crate::{Core, control::Control};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

pub struct Follow {
    control: Arc<Control>,
    /// The last full read, when, and the signature of its files.
    last: Mutex<Option<(Value, Instant, u64)>>,
    /// Something changed since the last full read.
    stale: Arc<AtomicBool>,
    /// Every followed pane has a ready control client, so its changes reach us.
    covered: AtomicBool,
    /// This computer's own arrangement of its projects' layouts.
    arranger: Mutex<crate::layouts::Arranger>,
}

impl Follow {
    pub fn start(control: Arc<Control>) -> Arc<Follow> {
        let stale = Arc::new(AtomicBool::new(true));
        let (wrote_tx, wrote_rx) = mpsc::channel::<String>();
        let (poke_tx, poke_rx) = mpsc::channel::<()>();
        let changed = poke_tx.clone();
        control.on_status(
            Arc::new(move |pane| {
                let _ = wrote_tx.send(pane.to_string());
            }),
            Arc::new(move || {
                let _ = changed.send(());
            }),
        );
        let c = control.clone();
        thread::spawn(move || crate::app::follow_status(&c, &wrote_rx, &poke_tx));
        let s = stale.clone();
        thread::spawn(move || {
            while poke_rx.recv().is_ok() {
                // A burst (tmux reports every pane when a client attaches) is one event.
                poke_rx.try_iter().for_each(drop);
                s.store(true, Ordering::Relaxed);
                if emit(json!({"ev": "sessions"})).is_err() {
                    return;
                }
            }
        });
        Arc::new(Follow {
            control,
            last: Mutex::new(None),
            stale,
            covered: AtomicBool::new(false),
            arranger: Mutex::new(Default::default()),
        })
    }

    /// The `list` answer: sessions read again only when something changed, else the last ones.
    pub fn list(&self, core: &Core, done_have: Option<&str>) -> Result<Value> {
        let sig = inputs_signature(core);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        // Taken before reading, so a change during the read is not lost.
        let stale = self.stale.swap(false, Ordering::Relaxed);
        let answer = match &*last {
            Some((earlier, at, was))
                if !stale
                    && *was == sig
                    && at.elapsed() < crate::app::full_every()
                    && !crate::app::time_matters(earlier)
                    && self.covered.load(Ordering::Relaxed) =>
            {
                list_from(core, done_have, Some(earlier))?
            }
            _ => {
                let answer = list_from(core, done_have, None)?;
                *last = Some((answer.clone(), Instant::now(), sig));
                answer
            }
        };
        self.track(&answer);
        self.arranger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .look(core, sig, Some(&answer));
        Ok(answer)
    }

    /// Follow the panes whose status the answer shows, as the app does for its own computer.
    fn track(&self, answer: &Value) {
        let sessions = answer["sessions"].as_array().cloned().unwrap_or_default();
        let with = |states: &[&str]| -> Vec<&Value> {
            sessions
                .iter()
                .filter(|s| states.contains(&s["status"].as_str().unwrap_or("")))
                .filter(|s| s["pane"].is_string())
                .collect()
        };
        let text = |s: &Value, k: &str| s[k].as_str().unwrap_or("").to_string();
        let tracked: Vec<(String, String, String)> = with(&["idle", "working", "blocked"])
            .into_iter()
            .map(|s| (text(s, "pane"), text(s, "harness"), text(s, "status")))
            .collect();
        let kept: Vec<String> = with(&["lost", "unknown"])
            .into_iter()
            .map(|s| text(s, "pane"))
            .collect();
        self.covered
            .store(self.control.track(&tracked, &kept), Ordering::Relaxed);
        self.control.sweep();
    }
}
