use std::path::Path;
use std::process::Output;

fn invoke(root: &Path, state: Option<&Path>, xdg: Option<&Path>, words: &[&str]) -> Output {
    invoke_runtime(root, state, xdg, words, "tmux")
}
fn invoke_runtime(
    root: &Path,
    state: Option<&Path>,
    xdg: Option<&Path>,
    words: &[&str],
    runtime: &str,
) -> Output {
    let mut command = mdv::process::command(env!("CARGO_BIN_EXE_pctl"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("PCTL_STATE", root.join("env-state"))
        .env("PCTL_RUNTIME", runtime)
        .env("PCTL_STANDALONE", "1")
        .current_dir(root);
    if let Some(xdg) = xdg {
        command.env("XDG_STATE_HOME", xdg);
    }
    if let Some(state) = state {
        command.arg("--state").arg(state);
    }
    command.args(words).output().unwrap()
}
fn refused(output: &Output) {
    assert!(
        !output.status.success(),
        "explicit --state silently accepted: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert!(
        error["error"].as_str().unwrap().contains("XDG_STATE_HOME"),
        "{error}"
    );
}

#[test]
fn explicit_state_refuses_poh_verbs_before_reads_or_writes() {
    for words in [
        vec!["task", "list", "--json"],
        vec![
            "task",
            "start",
            "--brief",
            "missing",
            "--worker",
            "codex:synthetic:low",
            "--access",
            "open",
        ],
        vec!["inbox", "--json"],
    ] {
        for runtime in ["tmux", "herdr"] {
            for use_xdg in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let state = root.path().join("isolated");
                let outside = root.path().join("outside");
                let result = invoke_runtime(
                    root.path(),
                    Some(&state),
                    use_xdg.then_some(outside.as_path()),
                    &words,
                    runtime,
                );
                refused(&result);
                assert!(!state.exists(), "refusal wrote state/feedback");
                assert!(!outside.exists(), "refusal touched POH state");
                assert!(
                    !root.path().join("home").exists(),
                    "refusal touched default POH state"
                );
            }
        }
    }
}

#[test]
fn explicit_state_checks_global_positions_and_physical_containment() {
    for form in [
        "after", "equals", "relative", "sibling", "symlink", "dotdot",
    ] {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("isolated");
        let outside = root.path().join("isolated-other");
        let mut xdg = outside.clone();
        match form {
            "symlink" => {
                std::fs::create_dir(&state).unwrap();
                std::fs::create_dir(&outside).unwrap();
                std::os::unix::fs::symlink(&outside, state.join("pctl")).unwrap();
                xdg = state.clone();
            }
            "dotdot" => {
                std::fs::create_dir(&state).unwrap();
                xdg = state.join("../isolated-other");
            }
            _ => {}
        }
        let result = match form {
            "after" => invoke(
                root.path(),
                None,
                Some(&xdg),
                &[
                    "task",
                    "stats",
                    "--json",
                    "--state",
                    state.to_str().unwrap(),
                ],
            ),
            "equals" => invoke(
                root.path(),
                None,
                Some(&xdg),
                &[
                    "task",
                    "stats",
                    "--json",
                    &format!("--state={}", state.display()),
                ],
            ),
            "relative" => invoke(
                root.path(),
                Some(Path::new("isolated")),
                Some(&xdg),
                &["task", "stats", "--json"],
            ),
            _ => invoke(
                root.path(),
                Some(&state),
                Some(&xdg),
                &["task", "stats", "--json"],
            ),
        };
        refused(&result);
        assert!(!outside.join("poh").exists() && !outside.join("pctl").exists());
        assert!(!state.join("feedback").exists());
    }
}

#[test]
fn contained_explicit_state_and_existing_environment_precedence_still_work() {
    for mode in [
        "contained",
        "ancestor",
        "relative",
        "alias",
        "environment",
        "default",
    ] {
        let root = tempfile::tempdir().unwrap();
        let xdg = root.path().join("isolated");
        let state = xdg.join("pctl");
        let explicit = match mode {
            "contained" => Some(state),
            "ancestor" => Some(xdg.clone()),
            "relative" => Some(std::path::PathBuf::from("isolated/pctl")),
            "alias" => {
                std::fs::create_dir(&xdg).unwrap();
                let alias = root.path().join("alias");
                std::os::unix::fs::symlink(&xdg, &alias).unwrap();
                Some(alias)
            }
            _ => None,
        };
        let result = invoke(
            root.path(),
            explicit.as_deref(),
            (mode != "default").then_some(xdg.as_path()),
            &["task", "stats", "--json"],
        );
        assert!(
            result.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(serde_json::from_slice::<serde_json::Value>(&result.stdout).is_ok());
        assert!(!root.path().join("env-state").exists());
    }
}

#[test]
fn explicit_state_on_other_verbs_does_not_acquire_a_poh_requirement() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("tmux-state");
    let output = invoke(
        root.path(),
        Some(&state),
        Some(&root.path().join("other")),
        &["theme", "--list"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.path().join("other").exists());
}

#[test]
fn tmux_project_list_keeps_explicit_private_state_without_xdg() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("tmux-state");
    let output = invoke(root.path(), Some(&state), None, &["project", "list"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!([])
    );
    assert!(state.join("registry.json").exists());
    for entry in std::fs::read_dir(root.path()).unwrap() {
        assert_eq!(
            entry.unwrap().path(),
            state,
            "project list wrote outside --state"
        );
    }
}

#[test]
fn herdr_projects_still_refuse_outside_poh_state_before_runtime_access() {
    for words in [
        vec!["project", "list"],
        vec!["project", "add", "--name", "my-project", "--root", "."],
        vec!["project", "main", "my-project", "proj-main"],
        vec!["project", "remove", "my-project"],
        vec![
            "project",
            "rename",
            "--project",
            "my-project",
            "--name",
            "other-project",
        ],
        vec!["project", "root", "my-project", "."],
    ] {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("isolated");
        let result = invoke_runtime(root.path(), Some(&state), None, &words, "herdr");
        refused(&result);
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }
}
