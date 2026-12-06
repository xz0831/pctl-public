//! Every suite sets test mode before it builds an environment, so each pctl it starts runs in test
//! mode (`TESTING_PCTL=1`): no config in the real home, no real browser. Python suites import
//! `tests/suite_harness.py`; JavaScript suites import `tests/browser_chrome.mjs`.
use std::{fs, path::PathBuf};

#[test]
fn private_stores_and_manual_exceptions_keep_their_lifetimes() {
    let output = std::process::Command::new("python3")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/suite_environment_test.py"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A suite file that starts pctl without setting test mode first.
fn unguarded(name: &str, text: &str) -> bool {
    if name.ends_with(".mjs") && name != "browser_chrome.mjs" && text.contains("PCTL_STANDALONE") {
        return !text.contains("'./browser_chrome.mjs'");
    }
    let suite = text
        .lines()
        .any(|l| l.contains("add_argument(") && l.contains("--bin"));
    if !name.ends_with(".py") || !suite {
        return false;
    }
    let import = text
        .lines()
        .position(|l| l.trim() == "import suite_harness");
    let environ = text.lines().position(|l| l.contains("os.environ"));
    import.is_none() || environ.is_some_and(|e| import.is_some_and(|i| e < i))
}

#[test]
fn every_suite_sets_test_mode_before_its_environment() {
    let tests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut missing = vec![];
    for entry in fs::read_dir(&tests).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if unguarded(&name, &fs::read_to_string(entry.path()).unwrap_or_default()) {
            missing.push(name);
        }
    }
    missing.sort();
    let set = |file: &str, line: &str| fs::read_to_string(tests.join(file)).unwrap().contains(line);
    assert!(set("suite_harness.py", "os.environ['TESTING_PCTL'] = '1'"));
    assert!(set("browser_chrome.mjs", "process.env.TESTING_PCTL = '1';"));
    assert!(
        missing.is_empty(),
        "set test mode first (suite_harness / browser_chrome.mjs) in: {}",
        missing.join(", ")
    );
}

#[test]
fn a_suite_is_found_whatever_its_quotes_and_language() {
    let py = "import os\np.add_argument(\"--bin\", required=True)\nENV = dict(os.environ)\n";
    assert!(unguarded("x_integration.py", py), "double-quoted --bin");
    let js = "import fs from 'node:fs';\nObject.assign(env,{PCTL_STANDALONE:'1'});\n";
    assert!(unguarded("x_browser.mjs", js), "a JavaScript suite");
    let guarded = "import {startChrome} from './browser_chrome.mjs';\nObject.assign(env,{PCTL_STANDALONE:'1'});\n";
    assert!(!unguarded("x_browser.mjs", guarded));
    assert!(!unguarded(
        "browser_chrome.mjs",
        "process.env.PCTL_STANDALONE"
    ));
}
