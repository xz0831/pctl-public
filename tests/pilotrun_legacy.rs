#[test]
fn ledger_error_does_not_block_unbound_queue_neighbors() {
    contract(&["--ledger-error"]);
}

#[test]
fn deferred_task_notices_obey_current_verdict_and_preserve_unbound_messages() {
    contract(&[]);
}

#[test]
fn follow_notices_survive_a_removed_working_directory() {
    contract(&["--follow-failures"]);
}

fn contract(extra: &[&str]) {
    let report = tempfile::tempdir().unwrap();
    let output = mdv::process::command("python3")
        .arg(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/pilotrun_legacy_notice.py"),
        )
        .args(["--bin", env!("CARGO_BIN_EXE_pctl"), "--report"])
        .arg(report.path().join("report.json"))
        .args(extra)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
