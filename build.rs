//! Puts the source commit into the version: `pctl 0.8.0 (39a1745)`, so the person can tell which
//! build runs. A source tree without git (a release ZIP's source) can set PCTL_COMMIT.
use std::process::Command;

#[path = "build_support/poh_closes.rs"]
mod poh_closes;

fn main() {
    poh_closes::check(std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
    // Any rerun-if line turns off Cargo's default "rerun when a file changes", so name what the
    // commit and the '+changes' mark depend on: the sources, and git's HEAD, branch ref and index.
    println!("cargo:rerun-if-env-changed=PCTL_COMMIT");
    for path in ["src", "crates", "Cargo.toml", "Cargo.lock", "build_support"] {
        println!("cargo:rerun-if-changed={path}");
    }
    let git_path = |p: &str| {
        let out = Command::new("git")
            .args(["rev-parse", "--git-path", p])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let branch = Command::new("git")
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    for p in ["HEAD", "index", "packed-refs"]
        .into_iter()
        .map(String::from)
        .chain(branch)
        .filter_map(|p| git_path(&p))
    {
        println!("cargo:rerun-if-changed={p}");
    }
    let commit = std::env::var("PCTL_COMMIT")
        .ok()
        .filter(|c| !c.is_empty())
        .or_else(|| {
            let out = Command::new("git")
                .args(["rev-parse", "--short=7", "HEAD"])
                .output()
                .ok()?;
            let sha = String::from_utf8(out.stdout).ok()?.trim().to_string();
            if !out.status.success() || sha.is_empty() {
                return None;
            }
            let clean = Command::new("git")
                .args([
                    "diff",
                    "--quiet",
                    "HEAD",
                    "--",
                    "src",
                    "crates",
                    "Cargo.toml",
                    "Cargo.lock",
                ])
                .status()
                .is_ok_and(|s| s.success());
            Some(if clean { sha } else { format!("{sha}+changes") })
        });
    println!(
        "cargo:rustc-env=PCTL_COMMIT={}",
        commit.as_deref().unwrap_or("unknown")
    );
}
