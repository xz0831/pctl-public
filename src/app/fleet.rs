//! Joining: a computer the person added on one device is added on every device of theirs. Each
//! computer that says `fleet` in its hello answers `fleet` with the machines it uses (label and ssh
//! target as the person typed them). An app saves the ones its own machines file lacks, unless they
//! were removed on this device (`machine::adopt`), and connects to them at once. ssh trust stays per
//! device: without a key the new machine only shows as not reachable. Agents never add machines:
//! only the person's app does this.
//!
//! An added machine that turns out to be this computer, or one already saved under another name
//! (the same install id in its hello), is taken out again; two computers the person saved that say
//! the same install id (a copied state) are told on the status line.
use super::{App, machines::Mach};
use crate::Core;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

/// How often each computer is asked for the machines it uses.
const ASK_EVERY: Duration = Duration::from_secs(60);
const WITHIN: Duration = Duration::from_secs(8);

type Answer = mpsc::Receiver<Result<Value>>;

struct Adoption {
    from: String,
    label: String,
    target: String,
    answer: mpsc::Receiver<Result<bool>>,
}

#[derive(Default)]
pub struct Fleet {
    /// Per computer (its label): when to ask next, and the answer in flight.
    asked: Vec<(String, Instant, Option<Answer>)>,
    /// Labels this app added in this run, checked against their hello.
    added: Vec<String>,
    /// Pairs of computers already said to share an install id.
    said: Vec<(String, String)>,
    adopting: Vec<Adoption>,
}

impl App {
    /// Ask, add, and check what was added. Whether the sidebar changed.
    pub(super) fn sync_fleet(&mut self, core: &Core) -> bool {
        let now = Instant::now();
        let mut answers = vec![];
        for m in self.machines.iter().filter(|m| !m.is_local()) {
            let i = match self.fleet.asked.iter().position(|(l, ..)| *l == m.id) {
                Some(i) => i,
                None => {
                    self.fleet.asked.push((m.id.clone(), now, None));
                    self.fleet.asked.len() - 1
                }
            };
            let (_, next, rx) = &mut self.fleet.asked[i];
            if let Some(r) = rx.take() {
                match r.try_recv() {
                    Ok(Ok(v)) => answers.push((m.label.clone(), v)),
                    Err(mpsc::TryRecvError::Empty) => *rx = Some(r),
                    _ => {}
                }
            } else if *next <= now && m.unusable().is_none() && m.can("fleet") {
                *next = now + ASK_EVERY;
                *rx = m.request(json!({"op": "fleet"}), Some(WITHIN)).ok();
            }
        }
        let mut changed = false;
        for (from, v) in answers {
            if let Some(error) = v["error"].as_str() {
                self.say(format!("Machines on {from}: {error}"));
                changed = true;
            }
            for e in v["machines"].as_array().into_iter().flatten() {
                let (Some(label), Some(target)) = (e["label"].as_str(), e["target"].as_str())
                else {
                    continue;
                };
                if !crate::machine::valid_label(label)
                    || self
                        .machines
                        .iter()
                        .any(|m| m.id == label || m.label == label)
                    || self
                        .fleet
                        .adopting
                        .iter()
                        .any(|a| a.label == label || a.target == target)
                {
                    continue;
                }
                let (tx, answer) = mpsc::channel();
                let (label, target) = (label.to_string(), target.to_string());
                let (l, t, wake) = (label.clone(), target.clone(), self.machine_waker.clone());
                std::thread::spawn(move || {
                    let _ = tx.send(crate::machine::adopt(&l, &t));
                    if let Some(w) = wake {
                        w(false);
                    }
                });
                self.fleet.adopting.push(Adoption {
                    from: from.clone(),
                    label,
                    target,
                    answer,
                });
            }
        }
        for a in std::mem::take(&mut self.fleet.adopting) {
            match a.answer.try_recv() {
                Ok(Ok(true))
                    if !self
                        .machines
                        .iter()
                        .any(|m| m.id == a.label || m.label == a.label) =>
                {
                    let mut m =
                        Mach::remote(&a.label, &a.target, core.state.join("app-machines.log"));
                    if let Some(w) = &self.machine_waker {
                        m.set_waker(w.clone());
                    }
                    self.machines.push(m);
                    self.fleet.added.push(a.label.clone());
                    self.say(format!("Added {} (known to {})", a.label, a.from));
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => self.fleet.adopting.push(a),
                _ => {}
            }
        }
        changed | self.check_ids()
    }

    /// An added machine that is this computer or one already here goes again; two the person saved
    /// with one install id are said once.
    pub(super) fn check_ids(&mut self) -> bool {
        // (label in the file, what the sidebar shows, install id, host)
        let ids: Vec<(String, String, String, Option<String>)> = self
            .machines
            .iter()
            .filter_map(|m| Some((m.id.clone(), m.label.clone(), m.install_id()?, m.host())))
            .collect();
        let gone: Vec<String> = self
            .fleet
            .added
            .iter()
            .filter(|label| {
                ids.iter().any(|(id, _, mine, _)| {
                    id == *label && ids.iter().any(|(o, _, i, _)| o != *label && i == mine)
                })
            })
            .cloned()
            .collect();
        for label in &gone {
            let _ = crate::machine::remove(label);
            if let Some(m) = self.machines.iter_mut().find(|m| m.id == *label) {
                m.close();
            }
            self.machines.retain(|m| m.id != *label);
            self.fleet.added.retain(|l| l != label);
        }
        for (i, (a, la, ia, ha)) in ids.iter().enumerate() {
            for (b, lb, ib, hb) in &ids[i + 1..] {
                let pair = (a.clone(), b.clone());
                // One computer saved twice says one host; a copied state says two.
                if ia == ib
                    && ha != hb
                    && !gone.contains(a)
                    && !gone.contains(b)
                    && !self.fleet.said.contains(&pair)
                {
                    self.fleet.said.push(pair);
                    self.say(format!(
                        "{la} and {lb} have one install id: run `pctl machine id --new` on one"
                    ));
                }
            }
        }
        !gone.is_empty()
    }
}
