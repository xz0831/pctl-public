//! A harness's own update menu at a session's first start (Codex: `Update available · A → B`) is
//! taken, not skipped: pctl picks the update, waits for the updater, and starts the harness again
//! with the same command line. A computer is never left on an older harness than before: an
//! updater that resolves an older "latest" has the release links it moved put back.
use crate::Core;
use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// The update menus pctl knows: harness, the line that names the versions, the row that takes it.
pub(crate) const MENUS: [(&str, &str, &str); 1] =
    [("codex", "Update available · ", "1. Update now")];
/// The menu comes within a second or two of the start; a ready prompt ends the look sooner.
pub(crate) const MENU_WAIT: Duration = Duration::from_secs(10);
/// The updater downloads a release.
pub(crate) const UPDATE_WAIT: Duration = Duration::from_secs(300);
pub(crate) const POLL: Duration = Duration::from_millis(200);
/// Set by the app and the bridge, which answer people and must not wait on an updater: there a
/// first start's update runs on a thread.
pub static IN_BACKGROUND: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Menu {
    pub harness: &'static str,
    pub from: String,
    pub to: String,
}

/// The update menu on a screen (plain text), if one is there.
pub fn menu(screen: &str) -> Option<Menu> {
    MENUS.iter().find_map(|(harness, head, take)| {
        if !screen.contains(take) {
            return None;
        }
        let names = screen.lines().find_map(|l| l.trim().strip_prefix(head))?;
        let (from, to) = names.split_once('→')?;
        Some(Menu {
            harness,
            from: from.trim().into(),
            to: to.trim().into(),
        })
    })
}

/// The first `1.2.3`-like word of a version line (`codex-cli 0.164.0` → [0, 164, 0]).
pub(crate) fn version(text: &str) -> Option<Vec<u64>> {
    text.split_whitespace().find_map(|w| {
        let w = w.trim_start_matches('v');
        let parts: Vec<u64> = w
            .split('.')
            .map(|p| p.parse().ok())
            .collect::<Option<_>>()?;
        (parts.len() >= 2).then_some(parts)
    })
}
pub(crate) fn shown(v: &[u64]) -> String {
    v.iter().map(u64::to_string).collect::<Vec<_>>().join(".")
}

/// The harness program the command line runs (a bare name is looked up on PATH).
pub(crate) fn program(argv: &[String]) -> Option<PathBuf> {
    let first = argv
        .iter()
        .find(|x| x.as_str() != "env" && !x.contains('='))?;
    let p = Path::new(first);
    if p.components().count() > 1 {
        return Some(p.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(first))
        .find(|c| c.is_file())
}
/// What `<program> --version` says.
pub(crate) fn installed(program: &Path) -> Option<Vec<u64>> {
    let out = crate::child_command(program)
        .arg("--version")
        .output()
        .ok()?;
    version(&String::from_utf8_lossy(&out.stdout))
}

/// Every symlink on the way from `program` to the file it runs, with its target as written: the
/// launcher, and a `current` folder link an updater moves.
pub(crate) fn links(program: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut found: Vec<(PathBuf, PathBuf)> = vec![];
    let mut next = Some(program.to_path_buf());
    while let Some(p) = next.take() {
        let Some((link, target)) = p
            .ancestors()
            .find_map(|a| Some((a.to_path_buf(), fs::read_link(a).ok()?)))
        else {
            break;
        };
        if found.len() >= 32 || found.iter().any(|(l, _)| *l == link) {
            break;
        }
        let base = link.parent().map_or(target.clone(), |d| d.join(&target));
        let rest = p.strip_prefix(&link).unwrap_or(Path::new("")).to_path_buf();
        found.push((link, target));
        next = Some(if rest.as_os_str().is_empty() {
            base
        } else {
            base.join(rest)
        });
    }
    found
}
/// Point every link that moved back where it pointed before, each in one rename.
pub(crate) fn restore(before: &[(PathBuf, PathBuf)]) -> Result<Vec<String>> {
    let mut put_back = vec![];
    for (link, target) in before {
        if fs::read_link(link).ok().as_ref() == Some(target) {
            continue;
        }
        let name = link.file_name().unwrap_or_default().to_string_lossy();
        let tmp = link.with_file_name(format!(".{name}.pctl-restore"));
        let _ = fs::remove_file(&tmp);
        std::os::unix::fs::symlink(target, &tmp)?;
        fs::rename(&tmp, link)?;
        put_back.push(format!("{} -> {}", link.display(), target.display()));
    }
    Ok(put_back)
}

pub(crate) fn marker(core: &Core, agent_id: &str) -> PathBuf {
    core.state.join("updates").join(agent_id)
}
/// The line of an update in progress for this session (`codex 0.162.1 → 0.163.0`), while the
/// process doing it lives.
pub fn in_progress(core: &Core, agent_id: &str) -> Option<String> {
    let v: Value = serde_json::from_slice(&fs::read(marker(core, agent_id)).ok()?).ok()?;
    let pid = v["pid"].as_u64()?.to_string();
    crate::process_start_cached(&pid)?;
    v["line"].as_str().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_codex_menu_and_its_versions() {
        let screen = "\n  Update available · 0.162.1 → 0.163.0\n  Release notes: https://example.invalid\n› 1. Update now (runs `sh -c 'curl -fsSL https://example.invalid/install.sh | sh'`)\n  2. Skip\n  3. Skip until next version\n  enter continue · esc skip\n";
        assert_eq!(
            menu(screen),
            Some(Menu {
                harness: "codex",
                from: "0.162.1".into(),
                to: "0.163.0".into()
            })
        );
        assert_eq!(menu("› Ask Codex to do anything\n"), None);
        assert_eq!(
            menu("Update available · 0.1 → 0.2\n  2. Skip\n"),
            None,
            "no update row"
        );
        assert_eq!(version("codex-cli 0.164.0\n"), Some(vec![0, 164, 0]));
        assert_eq!(version("opencode v2.0.32"), Some(vec![2, 0, 32]));
        assert_eq!(version("2.1.309 (Claude Code)"), Some(vec![2, 1, 309]));
        assert!(version("0.163.0").unwrap() < version("0.164.0").unwrap());
        assert!(version("0.9.0").unwrap() < version("0.10.0").unwrap());
    }

    #[test]
    fn a_moved_release_link_is_put_back() {
        let d = tempfile::tempdir().unwrap();
        // Canonical: a temporary folder may sit under a linked one (/var on macOS).
        let root = &fs::canonicalize(d.path()).unwrap();
        for v in ["1.1.0", "1.2.0"] {
            fs::create_dir_all(root.join(format!("releases/{v}/bin"))).unwrap();
            fs::write(root.join(format!("releases/{v}/bin/tool")), v).unwrap();
        }
        let current = root.join("current");
        std::os::unix::fs::symlink(root.join("releases/1.2.0"), &current).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        let launcher = root.join("bin/tool");
        std::os::unix::fs::symlink(current.join("bin/tool"), &launcher).unwrap();
        let before = links(&launcher);
        assert_eq!(
            before.iter().map(|(l, _)| l.clone()).collect::<Vec<_>>(),
            [launcher.clone(), current.clone()]
        );
        // An updater moves `current` down; restoring puts that link, and only it, back.
        fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink(root.join("releases/1.1.0"), &current).unwrap();
        assert_eq!(fs::read_to_string(&launcher).unwrap(), "1.1.0");
        let put_back = restore(&before).unwrap();
        assert_eq!(put_back.len(), 1, "{put_back:?}");
        assert_eq!(fs::read_to_string(&launcher).unwrap(), "1.2.0");
        assert!(restore(&before).unwrap().is_empty(), "nothing moved now");
    }
}
