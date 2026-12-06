use super::{
    harness::{self, Stream},
    ledger, now,
    roster::{self, Log},
    storage,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::Read;

pub fn list(project: Option<&str>, all: bool) -> Result<Vec<Value>> {
    let roster = Log::new(roster::path()?).read()?;
    let mut rows = vec![];
    for record in roster.tasks.values() {
        if project.is_some_and(|p| p != record.task.project) || (!all && record.verdict().is_some())
        {
            continue;
        }
        let run = record.run();
        let turn = record.turn();
        let folder = turn
            .map(|t| storage::directory(&record.task.id, t.attempt, t.n))
            .transpose()?;
        let progress = folder
            .as_ref()
            .and_then(|p| super::storage::read_cache(&p.join("progress")));
        let sum = |field: fn(&ledger::Usage) -> Option<u64>| {
            record
                .usage
                .iter()
                .filter_map(field)
                .reduce(u64::saturating_add)
        };
        let state = ledger::state(
            turn,
            record.result(),
            record.verdict(),
            storage::busy(record)?,
        );
        let phase = record
            .phases
            .iter()
            .rev()
            .find(|p| turn.is_some_and(|t| p.attempt == t.attempt && p.n == t.n));
        let quiet_s = phase
            .filter(|p| p.phase == ledger::Phase::Quiet && state == ledger::State::Running)
            .map(|p| {
                now().saturating_sub(
                    record
                        .quiet
                        .iter()
                        .rev()
                        .find(|q| q.attempt == p.attempt && q.n == p.n && q.t >= p.t)
                        .map_or(p.t, |q| q.since),
                )
            });
        rows.push(
            json!({"id":record.task.id,"project":record.task.project,"goal":record.task.goal,
            "unit":record.task.unit,"parent":record.task.parent,"judge":record.task.judge,"brief_sha256":record.task.brief_sha256,
            "worker":run.map(|r|format!("{}:{}:{}",r.harness,r.model,r.effort)),"state":state,
            "terminal":turn.and_then(|t|t.terminal),"age_s":now().saturating_sub(record.task.t),
            "turns":turn.map_or(0,|t|t.n),"progress":progress.map(|p|crate::conversation::mask(&p)),"quiet_s":quiet_s,"phase":phase.map(|p|&p.phase),"phase_since":phase.map(|p|p.t),
            "tokens":{"input":sum(|u|u.input),"cached":sum(|u|u.cached),"output":sum(|u|u.output)},
            "reported":record.result().map(|r|r.status),"checked":record.verdict().map(|v|v.checked.as_str()),"adopted":record.verdict().and_then(|v|v.adopted.as_deref()),
            "question":record.result().and_then(|r|r.question.as_deref())}),
        );
    }
    rows.sort_by_key(|r| r["age_s"].as_u64().unwrap_or_default());
    Ok(rows)
}
pub fn select(mut rows: Vec<Value>, unit: Option<&str>, tree: bool) -> Vec<Value> {
    rows.retain(|r| unit.is_none_or(|u| r["unit"] == u));
    if tree {
        let parents: std::collections::BTreeMap<_, _> = rows
            .iter()
            .filter_map(|r| {
                Some((
                    r["id"].as_str()?.to_owned(),
                    r["parent"].as_str().map(str::to_owned),
                ))
            })
            .collect();
        for row in &mut rows {
            let mut chain = vec![row["id"].as_str().unwrap_or_default().to_owned()];
            let mut cursor = row["parent"].as_str();
            while let Some(id) = cursor {
                if chain.iter().any(|p| p == id) {
                    break;
                }
                chain.push(id.into());
                cursor = parents.get(id).and_then(|p| p.as_deref());
            }
            row["depth"] = json!(chain.len() - 1);
            chain.reverse();
            row["tree_order"] = json!(chain);
        }
        rows.sort_by_key(|r| r["tree_order"].to_string());
    }
    rows
}
pub fn markdown(rows: &[Value]) -> String {
    let mut output = String::from(
        "| Task | Goal | Unit | Parent | Worker | State | Reported | Checked | Adopted |\n|---|---|---|---|---|---|---|---|---|\n",
    );
    for row in rows {
        let cell = |key: &str| {
            crate::conversation::mask(row[key].as_str().unwrap_or_default())
                .replace('|', "\\|")
                .replace(['\n', '\r'], " ")
        };
        output.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            cell("id"),
            cell("goal"),
            cell("unit"),
            cell("parent"),
            cell("worker"),
            cell("state"),
            cell("reported"),
            cell("checked"),
            cell("adopted")
        ));
    }
    output
}
pub fn get(id: &str) -> Result<Value> {
    let record = storage::record(id)?;
    let folders = record
        .turns
        .iter()
        .map(|t| storage::directory(id, t.attempt, t.n))
        .collect::<Result<std::collections::BTreeSet<_>>>()?;
    let harness = record.run().map(|r| harness::get(&r.harness)).transpose()?;
    let profile = if harness.is_some_and(|h| h.boundary == harness::Boundary::Native) {
        "profile.native.json"
    } else {
        "profile.sb"
    };
    let files:Vec<_>=folders.iter().map(|folder|json!({"folder":folder,"brief":folder.join("brief"),"argv":folder.join("argv.json"),"profile":folder.join(profile),"stream":folder.join("stream.jsonl"),"stderr":folder.join("stderr"),"result":folder.join("result.json")})).collect();
    Ok(
        json!({"record":record,"files":files,"state":ledger::state(record.turn(),record.result(),record.verdict(),storage::busy(&record)?),
        "boundary":harness.map(|h|h.boundary),"loads":harness.map(|h|h.loads),
        "reported":record.result(),"checked":record.verdict().map(|v|json!({"outcome":v.outcome,"checked":v.checked})),"adopted":record.verdict().and_then(|v|v.adopted.as_deref()),
        "access_limits":"Restricted profiles deny reads of protected credential and other-harness paths, except required own state. A harness's own credentials remain readable by its shell tools; Claude Code also needs read-only access to the user's Library/Keychains for native login. Other harnesses keep Keychains denied. Git configuration, hooks and redirection controls stay read-only; declared write roots and private temp remain writable. Open removes filesystem restrictions. Network-off is OS-enforced only for Codex; outer harnesses disable web tools by tool policy and retain network for their model connection. Restricted Linux execution and build-cache compatibility are not covered."}),
    )
}
pub fn log(id: &str, lines: usize) -> Result<Vec<String>> {
    anyhow::ensure!((1..=100000).contains(&lines), "lines must be 1..100000");
    let record = storage::record(id)?;
    let turn = record.turn().context("task has no turn")?;
    let run = record.run().context("task has no run")?;
    let path = storage::directory(id, turn.attempt, turn.n)?.join("stream.jsonl");
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    let size = file.metadata()?.len();
    anyhow::ensure!(
        size <= 64 * 1024 * 1024,
        "stream snapshot exceeds 64 MiB; read the private raw stream with task open: {}",
        path.display()
    );
    let mut source = String::new();
    file.take(size).read_to_string(&mut source)?;
    let source = crate::conversation::mask(&source);
    let mut presentation = String::new();
    let harness = harness::get(&run.harness)?;
    for line in source.lines() {
        let text = match serde_json::from_str::<Value>(line) {
            Ok(value) => {
                let mut stream = Stream::default();
                harness.consume(&value, &mut stream);
                if !stream.progress.is_empty() {
                    stream.progress
                } else if !stream.summary.is_empty() {
                    stream.summary
                } else {
                    value["type"]
                        .as_str()
                        .unwrap_or("route accounting")
                        .to_owned()
                }
            }
            Err(_) => line.to_owned(),
        };
        presentation.push_str(&text);
        presentation.push('\n');
    }
    let masked = crate::conversation::mask(&presentation);
    let mut output: Vec<_> = masked
        .lines()
        .rev()
        .take(lines)
        .map(str::to_owned)
        .collect();
    output.reverse();
    Ok(output)
}

// libc marks musl's time_t deprecated (its width is changing); gmtime_r still takes it.
#[allow(deprecated)]
fn limit_time(value: &Value) -> String {
    if let Some(epoch) = value.as_u64().and_then(|t| libc::time_t::try_from(t).ok()) {
        let mut fields = std::mem::MaybeUninit::<libc::tm>::uninit();
        // SAFETY: gmtime_r initializes the provided tm on success; both pointers stay valid.
        if !unsafe { libc::gmtime_r(&epoch, fields.as_mut_ptr()) }.is_null() {
            // SAFETY: the successful gmtime_r call initialized every tm field read here.
            let fields = unsafe { fields.assume_init() };
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                fields.tm_year + 1900,
                fields.tm_mon + 1,
                fields.tm_mday,
                fields.tm_hour,
                fields.tm_min,
                fields.tm_sec
            );
        }
    }
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}
pub fn render(rows: &[Value]) -> String {
    let mut text =
        String::from("TASK      STATE         AGE    TURNS  TOKENS I/O    WORKER / GOAL\n");
    for row in rows {
        let id = row["id"].as_str().unwrap_or_default();
        let quiet = row["quiet_s"]
            .as_u64()
            .map(|s| {
                if s < 60 {
                    format!(" · quiet {s}s")
                } else {
                    format!(" · quiet {}m", s / 60)
                }
            })
            .unwrap_or_default();
        text.push_str(&format!(
            "{:<8}  {:<12}  {:>4}s  {:>5}  {:<12}  {}{}\n          {}\n",
            &id[..id.len().min(8)],
            row["state"].as_str().unwrap_or("unknown"),
            row["age_s"].as_u64().unwrap_or_default(),
            row["turns"].as_u64().unwrap_or_default(),
            format!(
                "{}/{}",
                row["tokens"]["input"]
                    .as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into()),
                row["tokens"]["output"]
                    .as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into())
            ),
            row["worker"].as_str().unwrap_or_default(),
            quiet,
            row["goal"].as_str().unwrap_or_default()
        ));
        text.push_str(&format!(
            "          reported={} checked={} adopted={}\n",
            row["reported"].as_str().unwrap_or("-"),
            row["checked"].as_str().unwrap_or("-"),
            row["adopted"].as_str().unwrap_or("-")
        ));
        if let Some(phase) = row["phase"]["kind"].as_str() {
            let age = now().saturating_sub(row["phase_since"].as_u64().unwrap_or_else(now)) / 60;
            let label = match phase {
                "tool" => format!(
                    "tool {} {age}m",
                    row["phase"]["name"].as_str().unwrap_or("tool")
                ),
                "waiting_heavy" => "waiting: heavy queue".into(),
                "waiting_lock" => format!(
                    "waiting: lock {}",
                    row["phase"]["name"].as_str().unwrap_or_default()
                ),
                "limited" => format!("limited until {}", limit_time(&row["phase"]["until"])),
                _ => String::new(),
            };
            if !label.is_empty() {
                text.push_str(&format!("          {label}\n"));
            }
        }
        if let Some(progress) = row["progress"].as_str().filter(|p| !p.is_empty()) {
            text.push_str(&format!("          {progress}\n"));
        }
        if let Some(question) = row["question"].as_str() {
            text.push_str(&format!("          Needs input: {question}\n"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_duration_is_visible_without_replacing_running_state() {
        let mut row = json!({"id":"12345678", "state":"running", "quiet_s":17 * 60});
        let text = render(&[row.clone()]);
        assert!(text.contains("running") && text.contains("quiet 17m"));
        row["quiet_s"] = json!(3);
        assert!(render(&[row.clone()]).contains("quiet 3s"));
        row["quiet_s"] = Value::Null;
        assert!(!render(&[row]).contains("quiet"));
    }
}
