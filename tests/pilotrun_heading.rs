#[test]
fn brief_goal_uses_markdown_headings_instead_of_code_or_markup() {
    for (brief, expected) in [
        ("    # Indented code\n\n# Actual heading", "Actual heading"),
        (
            "````text\n~~~\n# Code, not a goal\n````\n# Actual heading",
            "Actual heading",
        ),
        (
            "# A **plain** [linked](https://example.invalid) goal",
            "A plain linked goal",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("project");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&project).unwrap();
        let file = root.path().join("brief.md");
        std::fs::write(&file, brief).unwrap();
        let output = mdv::process::command(env!("CARGO_BIN_EXE_pctl"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("PCTL_RUNTIME", "tmux")
            .args(["task", "start", "--brief"])
            .arg(file)
            .args([
                "--worker",
                "codex:synthetic:low",
                "--access",
                "open",
                "--cwd",
            ])
            .arg(&project)
            .arg("--project-root")
            .arg(&project)
            .arg("--dry-run")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let preview: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(preview["goal"], expected, "brief: {brief}");
    }
}

#[test]
fn goal_metadata_rule_leaves_descriptive_colons_and_explicit_goals() {
    for (explicit, brief, expected) in [
        (None, "# Fix: start timeout", Some("Fix: start timeout")),
        (
            None,
            "# routing_schema: 1\n# Actual goal",
            Some("Actual goal"),
        ),
        (
            Some("PILOT-FIXES-2: run side"),
            "# Heading",
            Some("PILOT-FIXES-2: run side"),
        ),
        (
            Some("routing_schema: 1"),
            "# Heading",
            Some("routing_schema: 1"),
        ),
        (Some("two\nlines"), "# Heading", None),
        (Some("bad\u{7}"), "# Heading", None),
        (
            Some(
                "a goal that deliberately exceeds the one hundred character limit because explicit goals must be refused rather than silently truncated",
            ),
            "# Heading",
            None,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let brief_file = root.path().join("brief.md");
        std::fs::write(&brief_file, brief).unwrap();
        let mut command = mdv::process::command(env!("CARGO_BIN_EXE_pctl"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("PCTL_RUNTIME", "tmux")
            .args(["task", "start", "--brief"])
            .arg(brief_file)
            .args([
                "--worker",
                "codex:synthetic:low",
                "--access",
                "open",
                "--cwd",
            ])
            .arg(root.path())
            .arg("--project-root")
            .arg(root.path())
            .arg("--dry-run");
        if let Some(value) = explicit {
            command.args(["--goal", value]);
        }
        let output = command.output().unwrap();
        if let Some(expected) = expected {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let preview: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(preview["goal"], expected);
        } else {
            assert!(
                !output.status.success(),
                "invalid explicit goal was accepted"
            );
        }
    }
}
