//! `pctl keys`: the nine person-door keys, their collision check, and the install block.
//!
//! Every test works on a temporary copy of a fixture. The person's real Herdr config is never read
//! or written here.
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const BEGIN: &str = "# pctl keys begin";
const END: &str = "# pctl keys end";
const NINE: [&str; 9] = [
    "prefix+a",
    "prefix+t",
    "prefix+m",
    "prefix+shift+e",
    "prefix+u",
    "prefix+shift+m",
    "prefix+shift+q",
    "prefix+shift+o",
    "prefix+i",
];

fn pctl(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pctl"))
        .args(args)
        .output()
        .expect("run pctl")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/poh_keys")
        .join(name)
}

/// A copy of a fixture, so a test can never write into the repository.
fn copy(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::copy(fixture(name), &path).unwrap();
    path
}

fn defaults() -> String {
    fixture("herdr_defaults.toml").display().to_string()
}

/// The report line for one key, whatever the padding around it.
fn line_for(text: &str, key: &str) -> String {
    text.lines()
        .find(|line| line.starts_with(&format!("{key} ")))
        .unwrap_or_else(|| panic!("no line for {key}:\n{text}"))
        .to_string()
}

/// The config text with the pctl block removed, to compare the rest byte for byte.
fn outside_block(text: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        match line.trim_end_matches(['\n', '\r']).trim() {
            BEGIN => inside = true,
            END => inside = false,
            _ if !inside => out.push_str(line),
            _ => {}
        }
    }
    out
}

/// Real TOML parsing, not a lookalike: `tomllib` ships with python3, which the suite already uses.
fn toml(dir: &Path, text: &str) -> Value {
    let path = dir.join("block.toml");
    fs::write(&path, text).unwrap();
    let output = Command::new("python3")
        .args([
            "-c",
            "import json,sys,tomllib;print(json.dumps(tomllib.load(open(sys.argv[1],\"rb\"))))",
        ])
        .arg(&path)
        .output()
        .expect("run python3");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn printed_block_is_toml_with_nine_unique_keys() {
    let dir = tempfile::tempdir().unwrap();
    let output = pctl(&["keys"]);
    assert!(output.status.success());
    let parsed = toml(dir.path(), &stdout(&output));
    let entries = parsed["keys"]["command"].as_array().unwrap();
    assert_eq!(entries.len(), 9);
    let keys: Vec<&str> = entries
        .iter()
        .map(|entry| entry["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, NINE);
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 9, "keys are unique");
    for entry in entries {
        assert!(!entry["type"].as_str().unwrap().is_empty());
        assert!(entry["command"].as_str().is_some());
        assert!(entry["description"].as_str().is_some());
        let popup = entry["type"] == "popup";
        assert_eq!(entry.get("width").is_some(), popup);
        assert_eq!(entry.get("height").is_some(), popup);
    }
}

#[test]
fn against_the_real_default_keymap_every_key_is_free() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let output = pctl(&[
        "keys",
        "--check",
        "--config",
        config.to_str().unwrap(),
        "--defaults",
        &defaults(),
    ]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    for key in NINE {
        let line = line_for(&text, key);
        assert!(line.ends_with(" free"), "{line}");
    }
    assert_eq!(text.matches(" free").count(), 9, "{text}");
}

#[test]
fn a_user_binding_is_reported_and_skipped_while_eight_are_installed() {
    let dir = tempfile::tempdir().unwrap();
    let config = copy(dir.path(), "user_t.toml");
    let input = fs::read_to_string(&config).unwrap();
    let path = config.to_str().unwrap();

    let check = pctl(&[
        "keys",
        "--check",
        "--config",
        path,
        "--defaults",
        &defaults(),
    ]);
    let text = stdout(&check);
    assert!(!check.status.success(), "{text}");
    let line = line_for(&text, "prefix+t");
    assert!(
        line.contains("taken by user entry [keys] close_tab"),
        "{line}"
    );

    let json = pctl(&[
        "keys",
        "--check",
        "--config",
        path,
        "--defaults",
        &defaults(),
        "--json",
    ]);
    let parsed: Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(parsed["ok"], false);
    let taken = parsed["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["key"] == "prefix+t")
        .unwrap();
    assert_eq!(taken["status"], "taken_by_user");

    let install = pctl(&[
        "keys",
        "--install",
        "--config",
        path,
        "--defaults",
        &defaults(),
    ]);
    let text = stdout(&install);
    assert!(install.status.success(), "{text}");
    assert!(text.contains("skipped prefix+t"), "{text}");
    assert!(text.contains("8 of 9 keys written"), "{text}");

    let after = fs::read_to_string(&config).unwrap();
    assert!(
        after.contains("close_tab = \"prefix+t\""),
        "the person's line survives"
    );
    assert_eq!(
        after.matches("[[keys.command]]").count(),
        8,
        "prefix+t is not installed twice"
    );
    assert!(!after.contains("key = \"prefix+t\""));
    assert!(after.contains("key = \"prefix+a\""));
    assert_eq!(
        outside_block(&after),
        input,
        "every line outside the pctl block is byte-identical"
    );

    let backup = PathBuf::from(format!("{path}.pctl-bak"));
    assert_eq!(fs::read_to_string(&backup).unwrap(), input);
}

#[test]
fn a_default_binding_is_reported_and_fails_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let output = pctl(&[
        "keys",
        "--check",
        "--config",
        config.to_str().unwrap(),
        "--defaults",
        fixture("defaults_u.toml").to_str().unwrap(),
    ]);
    let text = stdout(&output);
    assert!(!output.status.success(), "{text}");
    let taken = line_for(&text, "prefix+u");
    assert!(taken.contains("taken by default clear_pane"), "{taken}");
    assert!(
        line_for(&text, "prefix+a").ends_with(" free"),
        "the other keys stay free: {text}"
    );
}

#[test]
fn installing_twice_leaves_the_file_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let config = copy(dir.path(), "user_t.toml");
    let input = fs::read_to_string(&config).unwrap();
    let path = config.to_str().unwrap();
    let args = [
        "keys",
        "--install",
        "--config",
        path,
        "--defaults",
        &defaults(),
    ];
    assert!(pctl(&args).status.success());
    let once = fs::read(&config).unwrap();
    assert!(pctl(&args).status.success());
    assert_eq!(fs::read(&config).unwrap(), once, "a rerun changes nothing");
    assert_eq!(outside_block(&String::from_utf8(once).unwrap()), input);
}

#[test]
fn an_installed_fixture_passes_herdrs_own_config_check() {
    if Command::new("herdr").arg("--version").output().is_err() {
        eprintln!("skipped loudly: `herdr` is not on PATH, so its config check did not run");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = copy(dir.path(), "user_t.toml");
    let path = config.to_str().unwrap();
    let install = pctl(&[
        "keys",
        "--install",
        "--config",
        path,
        "--defaults",
        &defaults(),
    ]);
    assert!(install.status.success(), "{}", stdout(&install));
    let output = Command::new("herdr")
        .arg("config")
        .arg("check")
        .env("HERDR_CONFIG_PATH", &config)
        .output()
        .expect("run herdr config check");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(text.contains("config: ok"), "{text}");
}
