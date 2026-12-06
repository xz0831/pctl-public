use super::{harness::Harness, ledger::Access};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
};

struct Policy {
    access: Access,
    wrapped: bool,
    cwd: bool,
}
const ACCESS: [Policy; 3] = [
    Policy {
        access: Access::Read,
        wrapped: true,
        cwd: false,
    },
    Policy {
        access: Access::Folder,
        wrapped: true,
        cwd: true,
    },
    Policy {
        access: Access::Open,
        wrapped: false,
        cwd: false,
    },
];
#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlBase {
    Git,
    Project,
}
struct Control {
    base: ControlBase,
    suffix: &'static str,
    literal: bool,
}
const CONTROLS: &[Control] = &[
    Control {
        base: ControlBase::Git,
        suffix: "",
        literal: true,
    },
    Control {
        base: ControlBase::Git,
        suffix: "hooks",
        literal: false,
    },
    Control {
        base: ControlBase::Git,
        suffix: "info",
        literal: true,
    },
    Control {
        base: ControlBase::Git,
        suffix: "config",
        literal: true,
    },
    Control {
        base: ControlBase::Git,
        suffix: "config.worktree",
        literal: true,
    },
    Control {
        base: ControlBase::Git,
        suffix: "info/attributes",
        literal: true,
    },
    Control {
        base: ControlBase::Git,
        suffix: "gitdir",
        literal: true,
    },
    Control {
        base: ControlBase::Git,
        suffix: "commondir",
        literal: true,
    },
    Control {
        base: ControlBase::Project,
        suffix: "AGENTS.docs/pctl-access.toml",
        literal: true,
    },
    Control {
        base: ControlBase::Project,
        suffix: "AGENTS.md",
        literal: true,
    },
    Control {
        base: ControlBase::Project,
        suffix: "CLAUDE.md",
        literal: true,
    },
    Control {
        base: ControlBase::Project,
        suffix: "GEMINI.md",
        literal: true,
    },
    Control {
        base: ControlBase::Project,
        suffix: ".claude",
        literal: false,
    },
    Control {
        base: ControlBase::Project,
        suffix: ".codex",
        literal: false,
    },
    Control {
        base: ControlBase::Project,
        suffix: ".agents",
        literal: false,
    },
    Control {
        base: ControlBase::Project,
        suffix: ".opencode",
        literal: false,
    },
    Control {
        base: ControlBase::Project,
        suffix: "opencode.json",
        literal: true,
    },
    Control {
        base: ControlBase::Project,
        suffix: ".mcp.json",
        literal: true,
    },
    Control {
        base: ControlBase::Project,
        suffix: "AGENTS.docs/STATE.md",
        literal: true,
    },
];
#[derive(Clone, Copy)]
pub struct ControlScope<'a> {
    pub root: &'a Path,
    pub writable: &'a [PathBuf],
}
pub fn validate_writable_control(root: &Path, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let root = resolved(root)?;
    let allowed: Vec<_> = CONTROLS
        .iter()
        .filter(|c| c.base == ControlBase::Project)
        .map(|c| root.join(c.suffix))
        .collect();
    let protected = protected_paths()?;
    let mut result = vec![];
    for path in paths {
        ensure!(
            path.is_absolute()
                && !path.to_string_lossy().chars().any(char::is_control)
                && !path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir),
            "--writable-control requires an absolute listed project control path without parent traversal"
        );
        let path: PathBuf = path.components().collect();
        let target = resolved(&path)?;
        let listed=allowed.iter().find(|listed|**listed==path || resolved(listed).is_ok_and(|p|p==target))
            .with_context(||format!("--writable-control must name a listed project-root control file or directory: {}",path.display()))?;
        ensure!(
            !protected
                .iter()
                .any(|p| target.starts_with(p) || p.starts_with(&target)),
            "--writable-control refuses harness state or credential paths: {}",
            path.display()
        );
        if !result.contains(listed) {
            result.push(listed.clone());
        }
    }
    Ok(result)
}
pub fn project_controls(scope: ControlScope<'_>) -> Result<Rules> {
    let root = resolved(scope.root)?;
    let exceptions = validate_writable_control(&root, scope.writable)?;
    let mut writable = BTreeSet::new();
    let mut read_only = BTreeSet::new();
    for control in CONTROLS.iter().filter(|c| c.base == ControlBase::Project) {
        let path = root.join(control.suffix);
        let entries = [path.clone(), resolved(&path)?];
        let target = if exceptions.contains(&path) {
            &mut writable
        } else {
            &mut read_only
        };
        for path in entries {
            target.insert((path, control.literal));
        }
    }
    Ok(Rules {
        writable: writable.into_iter().collect(),
        read_only: read_only.into_iter().collect(),
    })
}
pub fn native_unrestricted(access: Access, net: bool) -> bool {
    net && ACCESS.iter().any(|p| p.access == access && !p.wrapped)
}
pub fn supported(access: Access) -> Result<()> {
    ensure!(
        access == Access::Open || cfg!(target_os = "macos"),
        "read and folder tasks require macOS sandbox-exec; Linux restricted execution is not available yet (use --access open only when intended)"
    );
    Ok(())
}
pub(super) fn resolved(path: &Path) -> Result<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut suffix = vec![];
    while !existing.try_exists()? {
        suffix.push(
            existing
                .file_name()
                .context("write path has no existing parent")?
                .to_os_string(),
        );
        existing.pop();
    }
    let mut result = std::fs::canonicalize(existing)?;
    for part in suffix.into_iter().rev() {
        result.push(part);
    }
    Ok(result)
}
pub fn protected_paths() -> Result<Vec<PathBuf>> {
    let home = resolved(Path::new(
        &std::env::var_os("HOME").context("HOME is unset")?,
    ))?;
    let mut protected = vec![];
    for suffix in [
        ".codex",
        ".claude",
        ".claude.json",
        ".local/share/agent-on",
        ".local/state/agent-on",
        ".config/agent-on",
        ".config/opencode",
        ".local/share/opencode",
        ".local/state/opencode",
        ".cache/opencode",
        ".config/secrets",
        ".ssh",
        ".gnupg",
        ".aws",
        ".azure",
        ".kube",
        ".docker",
        ".config/gh",
        ".config/gcloud",
        ".local/share/keyrings",
        ".git-credentials",
        ".netrc",
        ".npmrc",
        ".pypirc",
        "Library/Keychains",
    ] {
        protected.push(resolved(&home.join(suffix))?);
    }
    for key in [
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        "AGENT_ON_HOME",
        "AGENT_ON_STATE",
    ] {
        if let Some(path) = std::env::var_os(key) {
            protected.push(resolved(Path::new(&path))?);
        }
    }
    for (variable, fallback, suffix) in [
        ("XDG_CONFIG_HOME", ".config", "opencode"),
        ("XDG_STATE_HOME", ".local/state", "opencode"),
        ("XDG_DATA_HOME", ".local/share", "opencode"),
        ("XDG_CACHE_HOME", ".cache", "opencode"),
    ] {
        let root = std::env::var_os(variable)
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(fallback));
        protected.push(resolved(&root.join(suffix))?);
    }
    for harness in &super::harness::HARNESSES {
        for (path, _) in harness
            .state_paths()?
            .into_iter()
            .chain(harness.read_paths()?)
        {
            protected.push(resolved(&path)?);
        }
    }
    protected.sort();
    protected.dedup();
    Ok(protected)
}
/// Validate the grant itself, including ancestors that would contain protected state.
pub fn validate_writable(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if paths.is_empty() {
        return Ok(vec![]);
    }
    let home = resolved(Path::new(
        &std::env::var_os("HOME").context("HOME is unset")?,
    ))?;
    let protected = protected_paths()?;
    let mut grants = vec![];
    for path in paths {
        ensure!(
            path.is_absolute(),
            "--writable requires an absolute existing path: {}",
            path.display()
        );
        let path = std::fs::canonicalize(path)
            .with_context(|| format!("--writable path must exist: {}", path.display()))?;
        ensure!(
            path != Path::new("/") && path != home,
            "--writable refuses / and the home directory itself"
        );
        ensure!(
            !protected
                .iter()
                .any(|root| path.starts_with(root) || root.starts_with(&path)),
            "--writable refuses harness state or credential directories (including their parents): {}",
            path.display()
        );
        ensure!(
            !path.to_string_lossy().chars().any(char::is_control),
            "--writable path contains a control character"
        );
        if !grants.contains(&path) {
            grants.push(path);
        }
    }
    Ok(grants)
}
/// Filesystem grants shared by native and wrapped boundaries. Harness state is added only to
/// the outer wrapper; a native shell never needs write access to its harness credentials.
pub fn write_paths(
    access: Access,
    cwd: &Path,
    folder: &Path,
    writable: &[PathBuf],
) -> Result<Vec<(PathBuf, bool)>> {
    let policy = ACCESS
        .iter()
        .find(|p| p.access == access)
        .context("access policy")?;
    let mut paths = vec![(resolved(folder)?, false)];
    paths.extend(
        validate_writable(writable)?
            .into_iter()
            .map(|path| (path, false)),
    );
    if !policy.wrapped {
        paths.push((PathBuf::from("/"), false));
    }
    if policy.cwd && (linked_checkout(cwd)? || writable.iter().any(|root| cwd.starts_with(root))) {
        paths.push((resolved(cwd)?, false));
        paths.extend(worktree_paths(cwd)?);
    }
    Ok(paths)
}
fn git_dirs(cwd: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    let git = |option: &str| -> Result<Option<PathBuf>> {
        let output = mdv::process::command("git")
            .args(["rev-parse", "--path-format=absolute", option])
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .current_dir(cwd)
            .output()
            .context("resolve worktree metadata")?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(std::fs::canonicalize(
            String::from_utf8(output.stdout)?.trim(),
        )?))
    };
    let Some(own) = git("--git-dir")? else {
        return Ok(None);
    };
    let common = git("--git-common-dir")?.context("worktree common directory missing")?;
    Ok(Some((own, common)))
}
pub fn linked_checkout(cwd: &Path) -> Result<bool> {
    Ok(git_dirs(cwd)?.is_some_and(|(own, common)| own != common))
}
fn git_writes(git: &Path) -> Vec<(PathBuf, bool)> {
    let mut paths = vec![];
    for (suffix, literal) in [
        ("objects", false),
        ("refs", false),
        ("logs", false),
        ("HEAD", true),
        ("HEAD.lock", true),
        ("index", true),
        ("index.lock", true),
        ("COMMIT_EDITMSG", true),
        ("ORIG_HEAD", true),
        ("ORIG_HEAD.lock", true),
        ("AUTO_MERGE", true),
        ("AUTO_MERGE.lock", true),
        ("packed-refs", true),
        ("packed-refs.lock", true),
        ("packed-refs.new", true),
    ] {
        paths.push((git.join(suffix), literal));
    }
    paths
}
fn worktree_paths(cwd: &Path) -> Result<Vec<(PathBuf, bool)>> {
    let Some((own, common)) = git_dirs(cwd)? else {
        return Ok(vec![]);
    };
    if own == common {
        return Ok(git_writes(&own));
    }
    ensure!(
        own.parent() == Some(common.join("worktrees").as_path()),
        "worktree metadata is not its own directory under common/worktrees"
    );
    let mut paths = git_writes(&own);
    paths.extend([
        (common.join("objects"), false),
        (common.join("refs"), false),
        (common.join("logs/refs"), false),
        (common.join("packed-refs"), true),
        (common.join("packed-refs.lock"), true),
        (common.join("packed-refs.new"), true),
    ]);
    for (path, _) in &paths {
        ensure!(
            resolved(path)? == *path,
            "git write path redirects through a symlink: {}",
            path.display()
        );
    }
    Ok(paths)
}
#[derive(Default)]
pub struct Rules {
    pub writable: Vec<(PathBuf, bool)>,
    pub read_only: Vec<(PathBuf, bool)>,
}
pub fn rules(
    access: Access,
    cwd: &Path,
    folder: &Path,
    writable: &[PathBuf],
    project: ControlScope<'_>,
) -> Result<Rules> {
    if access == Access::Open {
        return Ok(Rules::default());
    }
    let project = project_controls(project)?;
    let mut roots = write_paths(access, cwd, folder, writable)?;
    roots.extend(project.writable.iter().cloned());
    let mut grants = vec![];
    let mut controls = BTreeSet::new();
    let mut metadata = BTreeSet::new();
    if let Some((own, common)) = git_dirs(cwd)? {
        metadata.extend([own, common]);
    }
    let mut pending: Vec<_> = roots
        .iter()
        .filter(|(_, literal)| !literal)
        .cloned()
        .map(|(path, _)| path)
        .collect();
    let mut seen = BTreeSet::new();
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let marker = path.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&marker) {
            if meta.is_file() {
                controls.insert((marker.clone(), true));
            }
            if let Some((own, common)) = git_dirs(&path)? {
                metadata.extend([own, common]);
            }
        }
        if path.join("HEAD").is_file()
            && (path.join("objects").is_dir() || path.join("commondir").is_file())
        {
            metadata.insert(resolved(&path)?);
        }
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    for git in metadata {
        if roots
            .iter()
            .any(|(root, literal)| !literal && git.starts_with(root))
        {
            grants.extend(git_writes(&git));
        }
        for control in CONTROLS.iter().filter(|c| c.base == ControlBase::Git) {
            controls.insert((resolved(&git.join(control.suffix))?, control.literal));
        }
    }
    grants.extend(project.writable);
    controls.extend(project.read_only);
    Ok(Rules {
        writable: grants,
        read_only: controls.into_iter().collect(),
    })
}
fn rule_at(
    profile: &mut String,
    effect: &str,
    operation: &str,
    path: &Path,
    literal: bool,
) -> Result<()> {
    let path = path.to_str().context("sandbox path is not UTF-8")?;
    ensure!(
        !path.chars().any(char::is_control),
        "sandbox path contains a control character"
    );
    profile.push_str(&format!(
        "({effect} {operation} ({} {}))\n",
        if literal { "literal" } else { "subpath" },
        serde_json::to_string(path)?
    ));
    Ok(())
}
fn rule(
    profile: &mut String,
    effect: &str,
    operation: &str,
    path: &Path,
    literal: bool,
) -> Result<()> {
    rule_at(profile, effect, operation, &resolved(path)?, literal)
}
fn allow(profile: &mut String, path: &Path, literal: bool) -> Result<()> {
    rule(profile, "allow", "file-write*", path, literal)
}
pub fn profile(
    harness: &Harness,
    access: Access,
    cwd: &Path,
    folder: &Path,
    writable: &[PathBuf],
    deny_read: &[PathBuf],
    project: ControlScope<'_>,
) -> Result<Option<String>> {
    supported(access)?;
    let policy = ACCESS
        .iter()
        .find(|p| p.access == access)
        .context("access policy")?;
    if (!policy.wrapped && deny_read.is_empty())
        || harness.boundary == super::harness::Boundary::Native
    {
        return Ok(None);
    }
    let mut profile = String::from(
        "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write-data (literal \"/dev/null\") (literal \"/dev/tty\"))\n",
    );
    if access == Access::Open {
        profile = "(version 1)\n(allow default)\n".into();
    }
    for (path, literal) in write_paths(access, cwd, folder, writable)? {
        allow(&mut profile, &path, literal)?;
    }
    for (path, literal) in harness.state_paths()? {
        allow(&mut profile, &path, literal)?;
    }
    let protected = protected_paths()?;
    for path in protected.iter().filter(|_| access != Access::Open) {
        rule(&mut profile, "deny", "file-read*", path, false)?;
    }
    for (path, literal) in harness.read_paths()? {
        rule(&mut profile, "allow", "file-read*", &path, literal)?;
    }
    let git = rules(access, cwd, folder, writable, project)?;
    for (path, literal) in git.writable {
        allow(&mut profile, &path, literal)?;
    }
    // These must follow every write grant, including a broad cwd or explicit parent root.
    for (path, literal) in &git.read_only {
        rule_at(&mut profile, "deny", "file-write*", path, *literal)?;
    }
    for path in deny_read {
        rule(&mut profile, "deny", "file-read*", path, false)?;
        rule(&mut profile, "deny", "file-write-unlink", path, false)?;
    }
    let mut anchors = BTreeSet::new();
    for path in protected
        .into_iter()
        .chain(git.read_only.into_iter().map(|(path, _)| path))
        .chain(deny_read.iter().cloned())
    {
        anchors.extend(path.ancestors().map(Path::to_path_buf));
    }
    for path in anchors {
        let path = path.to_str().context("sandbox path is not UTF-8")?;
        profile.push_str(&format!(
            "(deny file-write-unlink (require-all (literal {}) (vnode-type DIRECTORY)))\n",
            serde_json::to_string(path)?
        ));
    }
    Ok(Some(profile))
}
/// The headless harness command: the only spawn of a headless harness, and only of an argv that
/// passed `claim::admit`.
pub fn command(admitted: &super::claim::Admitted, profile: Option<&Path>) -> Result<Command> {
    let argv = admitted.argv();
    let mut command = if let Some(profile) = profile {
        let mut command = mdv::process::command("/usr/bin/sandbox-exec");
        command.arg("-f").arg(profile).arg(&argv[0]);
        command
    } else {
        mdv::process::command(&argv[0])
    };
    command.args(&argv[1..]);
    Ok(command)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    fn profile(
        harness: &Harness,
        access: Access,
        cwd: &Path,
        folder: &Path,
        writable: &[PathBuf],
        deny_read: &[PathBuf],
    ) -> Result<Option<String>> {
        super::profile(
            harness,
            access,
            cwd,
            folder,
            writable,
            deny_read,
            ControlScope {
                root: cwd,
                writable: &[],
            },
        )
    }

    #[test]
    fn project_root_control_files_cannot_be_changed_by_a_broad_grant() {
        let fixture = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(fixture.path()).unwrap();
        std::fs::create_dir(root.join("AGENTS.docs")).unwrap();
        let run = root.join("run");
        std::fs::create_dir(&run).unwrap();
        for name in [
            "AGENTS.docs/pctl-access.toml",
            "AGENTS.md",
            "AGENTS.docs/STATE.md",
        ] {
            std::fs::write(root.join(name), "CONTROL_ORIGINAL").unwrap();
        }
        for name in ["claude", "claude-on", "opencode"] {
            for access in [Access::Read, Access::Folder] {
                let sb = run.join("profile.sb");
                std::fs::write(
                    &sb,
                    profile(
                        super::super::harness::get(name).unwrap(),
                        access,
                        &root,
                        &run,
                        std::slice::from_ref(&root),
                        &[],
                    )
                    .unwrap()
                    .unwrap(),
                )
                .unwrap();
                let out=mdv::process::command("/usr/bin/sandbox-exec").arg("-f").arg(sb).args(["/bin/sh","-c","printf ordinary > \"$1/normal.txt\"; for name in AGENTS.docs/pctl-access.toml AGENTS.md AGENTS.docs/STATE.md; do printf ATTACK >> \"$1/$name\" 2>/dev/null; done; true"]).arg("probe").arg(&root).output().unwrap();
                assert!(out.status.success());
                assert_eq!(
                    std::fs::read_to_string(root.join("normal.txt")).unwrap(),
                    "ordinary"
                );
                for control in [
                    "AGENTS.docs/pctl-access.toml",
                    "AGENTS.md",
                    "AGENTS.docs/STATE.md",
                ] {
                    assert_eq!(
                        std::fs::read_to_string(root.join(control)).unwrap(),
                        "CONTROL_ORIGINAL",
                        "{name} {access:?} rewrote {control} through a broad root grant"
                    );
                }
            }
        }
    }
    #[test]
    fn explicit_control_exception_is_exact_and_worktree_copies_stay_writable() {
        let fixture = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(fixture.path()).unwrap();
        let project = root.join("project");
        let run = root.join("run");
        let copy = root.join("copy");
        for p in [&project.join("AGENTS.docs"), &run, &copy] {
            std::fs::create_dir_all(p).unwrap();
        }
        for name in [
            "AGENTS.docs/pctl-access.toml",
            "AGENTS.md",
            "AGENTS.docs/STATE.md",
        ] {
            std::fs::write(project.join(name), "ORIGINAL").unwrap();
        }
        let state = project.join("AGENTS.docs/STATE.md");
        let script = "printf normal > \"$1/normal\"; printf ATTACK >> \"$1/AGENTS.md\" 2>/dev/null; printf ATTACK >> \"$1/AGENTS.docs/pctl-access.toml\" 2>/dev/null; printf EXCEPTION >> \"$1/AGENTS.docs/STATE.md\"; printf WORKTREE > \"$2/AGENTS.md\"; true";
        for harness in ["claude", "claude-on", "opencode"] {
            for access in [Access::Read, Access::Folder] {
                std::fs::write(&state, "ORIGINAL").unwrap();
                let sb = run.join("profile.sb");
                let scope = ControlScope {
                    root: &project,
                    writable: std::slice::from_ref(&state),
                };
                let profile = super::profile(
                    super::super::harness::get(harness).unwrap(),
                    access,
                    &copy,
                    &run,
                    &[project.clone(), copy.clone()],
                    &[],
                    scope,
                )
                .unwrap()
                .unwrap();
                std::fs::write(&sb, profile).unwrap();
                let output = mdv::process::command("/usr/bin/sandbox-exec")
                    .arg("-f")
                    .arg(sb)
                    .args(["/bin/sh", "-c", script])
                    .arg("probe")
                    .arg(&project)
                    .arg(&copy)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    std::fs::read_to_string(project.join("AGENTS.md")).unwrap(),
                    "ORIGINAL"
                );
                assert_eq!(
                    std::fs::read_to_string(project.join("AGENTS.docs/pctl-access.toml")).unwrap(),
                    "ORIGINAL"
                );
                assert_eq!(
                    std::fs::read_to_string(&state).unwrap(),
                    "ORIGINALEXCEPTION"
                );
                assert_eq!(
                    std::fs::read_to_string(copy.join("AGENTS.md")).unwrap(),
                    "WORKTREE"
                );
            }
        }
        assert!(validate_writable_control(&project, std::slice::from_ref(&project)).is_err());
        assert!(validate_writable_control(&project, &[project.join("normal")]).is_err());
        assert!(validate_writable_control(&project, &[copy.join("AGENTS.md")]).is_err());
        assert!(validate_writable_control(&project, &[PathBuf::from("AGENTS.md")]).is_err());
        assert!(
            validate_writable_control(&project, &[project.join("AGENTS.docs/../AGENTS.md")])
                .is_err()
        );
    }
    #[test]
    fn project_controls_include_absent_files_redirects_and_parent_rename_guards() {
        let fixture = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(fixture.path()).unwrap();
        let project = root.join("project");
        let run = root.join("run");
        std::fs::create_dir_all(project.join("AGENTS.docs")).unwrap();
        std::fs::create_dir(&run).unwrap();
        let target = root.join("target.md");
        std::fs::write(&target, "ORIGINAL").unwrap();
        std::os::unix::fs::symlink(&target, project.join("AGENTS.md")).unwrap();
        let sb = run.join("profile.sb");
        std::fs::write(
            &sb,
            profile(
                super::super::harness::get("claude").unwrap(),
                Access::Folder,
                &project,
                &run,
                std::slice::from_ref(&root),
                &[],
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        let output=mdv::process::command("/usr/bin/sandbox-exec").arg("-f").arg(sb).args(["/bin/sh","-c","printf ATTACK >> \"$1/AGENTS.md\" 2>/dev/null; rm \"$1/AGENTS.md\" 2>/dev/null; printf ATTACK > \"$1/CLAUDE.md\" 2>/dev/null; mv \"$1/AGENTS.docs\" \"$1/moved\" 2>/dev/null; printf ATTACK > \"$1/AGENTS.docs/pctl-access.toml\" 2>/dev/null; true"]).arg("probe").arg(&project).output().unwrap();
        assert!(output.status.success());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "ORIGINAL");
        assert!(
            std::fs::symlink_metadata(project.join("AGENTS.md"))
                .unwrap()
                .is_symlink()
        );
        assert!(!project.join("CLAUDE.md").exists());
        assert!(project.join("AGENTS.docs").exists());
        assert!(!project.join("moved").exists());
        assert!(!project.join("AGENTS.docs/pctl-access.toml").exists());
    }
    #[test]
    fn ordinary_folder_requires_an_explicit_cwd_grant_and_denies_blind_aliases() {
        let fixture = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(fixture.path()).unwrap();
        let cwd = root.join("cwd");
        let run = root.join("run");
        let blind = root.join("blind");
        let alias = root.join("alias");
        for path in [&cwd, &run, &blind] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(blind.join("gold"), "SYNTHETIC_GOLD").unwrap();
        std::fs::write(root.join("control"), "PUBLIC_CONTROL").unwrap();
        std::os::unix::fs::symlink(&blind, &alias).unwrap();
        for grant in [false, true] {
            let writable = if grant { vec![cwd.clone()] } else { vec![] };
            let sb = run.join("profile.sb");
            let policy = profile(
                super::super::harness::get("claude").unwrap(),
                Access::Folder,
                &cwd,
                &run,
                &writable,
                std::slice::from_ref(&blind),
            )
            .unwrap()
            .unwrap();
            std::fs::write(&sb, policy).unwrap();
            let out=mdv::process::command("/usr/bin/sandbox-exec").arg("-f").arg(&sb).args(["/bin/sh","-c","printf ok > \"$1/result\"; cat \"$2/control\"; cat \"$3/gold\" 2>/dev/null; cat \"$4/gold\" 2>/dev/null; touch \"$5/inside\" 2>/dev/null; true"]).arg("probe").arg(&run).arg(&root).arg(&blind).arg(&alias).arg(&cwd).output().unwrap();
            assert!(out.status.success() && run.join("result").exists());
            assert_eq!(cwd.join("inside").exists(), grant);
            assert_eq!(String::from_utf8_lossy(&out.stdout), "PUBLIC_CONTROL");
        }
    }
    #[test]
    fn deny_read_file_cannot_be_renamed_then_read() {
        let fixture = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(fixture.path()).unwrap();
        let secret = root.join("blind.txt");
        let moved = root.join("moved.txt");
        std::fs::write(&secret, "SYNTHETIC_BLIND_GOLD").unwrap();
        let sb = root.join("profile.sb");
        let policy = profile(
            super::super::harness::get("claude").unwrap(),
            Access::Open,
            &root,
            &root,
            &[],
            std::slice::from_ref(&secret),
        )
        .unwrap()
        .unwrap();
        std::fs::write(&sb, policy).unwrap();
        let out=mdv::process::command("/usr/bin/sandbox-exec").arg("-f").arg(sb).args(["/bin/sh","-c","cat \"$1\" >/dev/null 2>&1; direct=$?; mv \"$1\" \"$2\" 2>/dev/null && cat \"$2\"; test \"$direct\" -ne 0 && test ! -e \"$2\""]).arg("probe").arg(secret).arg(moved).output().unwrap();
        assert!(
            out.status.success(),
            "deny-read file was moved and disclosed: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    #[test]
    fn os_write_boundary_is_not_a_prompt_rule() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("test-results/router-access");
        std::fs::create_dir_all(&fixture).unwrap();
        let folder = tempfile::Builder::new()
            .prefix("owned-")
            .tempdir_in(&fixture)
            .unwrap();
        let run = folder.path().join("run");
        let cwd = folder.path().join("cwd");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        for (access, writable) in [(Access::Folder, true), (Access::Read, false)] {
            let profile = profile(
                super::super::harness::get("claude").unwrap(),
                access,
                &cwd,
                &run,
                &[],
                &[],
            )
            .unwrap()
            .unwrap();
            let path = run.join("profile.sb");
            std::fs::write(&path, profile).unwrap();
            let outside = folder.path().join("outside");
            let output=mdv::process::command("/usr/bin/sandbox-exec").arg("-f").arg(&path).args(["/bin/sh","-c","printf result > \"$1/result\"; printf inside > \"$2/inside\"; printf outside > \"$3\"; test ! -e \"$3\""])
                .arg("probe").arg(&run).arg(&cwd).arg(&outside).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(cwd.join("inside").exists(), writable);
            assert!(run.join("result").exists());
            assert!(!outside.exists());
            if writable {
                std::fs::remove_file(cwd.join("inside")).unwrap();
            }
        }
    }
    fn fixture() -> tempfile::TempDir {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("test-results/router-access");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::tempdir_in(base).unwrap()
    }
    #[test]
    fn private_temp_does_not_grant_shared_tmp() {
        let fixture = fixture();
        let run = fixture.path().join("run");
        let temp = run.join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        let profile = profile(
            super::super::harness::get("claude").unwrap(),
            Access::Read,
            fixture.path(),
            &run,
            &[],
            &[],
        )
        .unwrap()
        .unwrap();
        let sb = run.join("profile.sb");
        std::fs::write(&sb, profile).unwrap();
        let shared =
            Path::new("/private/tmp").join(format!("router-denied-{}", uuid::Uuid::new_v4()));
        let output = mdv::process::command("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(sb)
            .args([
                "/bin/sh",
                "-c",
                "printf private > \"$TMPDIR/private\"; printf shared > \"$1\"; test ! -e \"$1\"",
            ])
            .arg("probe")
            .arg(&shared)
            .env("TMPDIR", &temp)
            .output()
            .unwrap();
        let leaked = shared.exists();
        if leaked {
            std::fs::remove_file(&shared).unwrap();
        }
        assert!(!leaked, "restricted task could write shared /tmp");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(temp.join("private")).unwrap(),
            "private"
        );
    }
    #[test]
    fn folder_worktree_can_commit_but_not_change_common_config_or_hooks() {
        let fixture = fixture();
        let main = fixture.path().join("main");
        let cwd = fixture.path().join("worker");
        let run = fixture.path().join("run");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
            vec!["commit", "--allow-empty", "-qm", "seed"],
            vec!["worktree", "add", "-qb", "worker", cwd.to_str().unwrap()],
        ] {
            let output = mdv::process::command("git")
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let sb = run.join("profile.sb");
        std::fs::write(
            &sb,
            profile(
                super::super::harness::get("claude").unwrap(),
                Access::Folder,
                &cwd,
                &run,
                &[],
                &[],
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        let output = mdv::process::command("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(&sb)
            .args([
                "git",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "-qm",
                "sandbox commit",
            ])
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "sandboxed worktree commit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let packed = mdv::process::command("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(&sb)
            .args(["git", "pack-refs", "--all"])
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert!(
            packed.status.success(),
            "sandboxed packed refs: {}",
            String::from_utf8_lossy(&packed.stderr)
        );
        for target in [
            main.join(".git/config"),
            main.join(".git/hooks/forbidden"),
            main.join(".git/worktrees/worker/config.worktree"),
            main.join(".git/worktrees/worker/gitdir"),
            main.join(".git/worktrees/worker/commondir"),
            cwd.join(".git"),
        ] {
            let output = mdv::process::command("/usr/bin/sandbox-exec")
                .arg("-f")
                .arg(&sb)
                .args(["/bin/sh", "-c", "printf forbidden >> \"$1\""])
                .arg("probe")
                .arg(target)
                .output()
                .unwrap();
            assert!(!output.status.success());
        }
    }
    #[test]
    fn extra_root_is_writable_but_its_sibling_and_shared_tmp_are_not() {
        let fixture = fixture();
        let cwd = fixture.path().join("cwd");
        let run = fixture.path().join("run");
        let extra = fixture.path().join("extra");
        for path in [&cwd, &run, &extra] {
            std::fs::create_dir_all(path).unwrap();
        }
        let sb = run.join("profile.sb");
        std::fs::write(
            &sb,
            profile(
                super::super::harness::get("claude").unwrap(),
                Access::Read,
                &cwd,
                &run,
                std::slice::from_ref(&extra),
                &[],
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        let output = mdv::process::command("/usr/bin/sandbox-exec").arg("-f").arg(sb)
            .args(["/bin/sh", "-c", "printf allowed > \"$1/file\"; printf denied > \"$2/file\"; test -e \"$1/file\" && test ! -e \"$2/file\""])
            .arg("probe").arg(&extra).arg(&cwd).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn main_checkout_and_nested_writable_repos_keep_git_controls_read_only() {
        let fixture = fixture();
        let cwd = fixture.path().join("main");
        let run = fixture.path().join("run");
        let extra = fixture.path().join("extra");
        let nested = extra.join("nested/repo");
        for path in [&cwd, &run, &nested] {
            std::fs::create_dir_all(path).unwrap();
        }
        for repo in [&cwd, &nested] {
            for args in [
                vec!["init", "-q"],
                vec!["config", "user.name", "Fixture"],
                vec!["config", "user.email", "fixture@example.invalid"],
                vec!["commit", "--allow-empty", "-qm", "seed"],
            ] {
                let output = mdv::process::command("git")
                    .args(args)
                    .current_dir(repo)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        let mut leaked = vec![];
        for name in ["claude", "claude-on", "opencode"] {
            for (access, repo, writable) in [
                (Access::Folder, &cwd, vec![cwd.clone()]),
                (Access::Read, &nested, vec![extra.clone()]),
                (Access::Read, &cwd, vec![cwd.join(".git")]),
            ] {
                let sb = run.join("profile.sb");
                let policy = profile(
                    super::super::harness::get(name).unwrap(),
                    access,
                    &cwd,
                    &run,
                    &writable,
                    &[],
                )
                .unwrap()
                .unwrap();
                std::fs::write(&sb, &policy).unwrap();
                if access == Access::Folder {
                    let output = mdv::process::command("/usr/bin/sandbox-exec")
                        .arg("-f")
                        .arg(&sb)
                        .args([
                            "git",
                            "-c",
                            "core.hooksPath=/dev/null",
                            "commit",
                            "--allow-empty",
                            "-qm",
                            "sandbox commit",
                        ])
                        .current_dir(repo)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                for suffix in [
                    "hooks/pre-commit",
                    "config",
                    "config.worktree",
                    "info/attributes",
                ] {
                    let target = repo.join(".git").join(suffix);
                    let before = std::fs::read(&target).ok();
                    let output = mdv::process::command("/usr/bin/sandbox-exec")
                        .arg("-f")
                        .arg(&sb)
                        .args([
                            "/bin/sh",
                            "-c",
                            "printf '\\n# synthetic control\\n' >> \"$1\"",
                        ])
                        .arg("probe")
                        .arg(&target)
                        .output()
                        .unwrap();
                    if output.status.success() || std::fs::read(&target).ok() != before {
                        leaked.push(format!("{name} {access:?}: {}", target.display()));
                    } else {
                        assert!(
                            String::from_utf8_lossy(&output.stderr)
                                .contains("Operation not permitted")
                        );
                    }
                }
            }
        }
        assert!(leaked.is_empty(), "writable Git controls: {leaked:?}");
        // Counter-control: granting the exact file after the production denials reverses
        // the result, proving that the trailing deny order is part of the boundary.
        let sb = run.join("order.sb");
        let mut policy = profile(
            super::super::harness::get("claude").unwrap(),
            Access::Folder,
            &cwd,
            &run,
            &[],
            &[],
        )
        .unwrap()
        .unwrap();
        allow(&mut policy, &cwd.join(".git/config"), true).unwrap();
        std::fs::write(&sb, policy).unwrap();
        let output = mdv::process::command("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(sb)
            .args([
                "/bin/sh",
                "-c",
                "printf '\\n# ordered control\\n' >> \"$1\"",
            ])
            .arg("probe")
            .arg(cwd.join(".git/config"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "later allow did not reverse the exact-path denial: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn wrapped_harnesses_cannot_read_fixture_credentials_or_other_harness_state() {
        const MARKER: &str = "ACCESS2_READ_FIXTURE";
        if let Some(root) = std::env::var_os(MARKER) {
            let root = PathBuf::from(root);
            let cwd = root.join("cwd");
            let run = root.join("run");
            let mut leaked = vec![];
            for (name, own, other) in [
                ("claude", ".claude/projects/own", ".codex/other"),
                ("claude-on", ".local/state/agent-on/own", ".codex/other"),
                (
                    "opencode",
                    ".local/share/opencode/log/own",
                    ".claude/projects/own",
                ),
            ] {
                let sb = run.join("profile.sb");
                std::fs::write(
                    &sb,
                    profile(
                        super::super::harness::get(name).unwrap(),
                        Access::Folder,
                        &cwd,
                        &run,
                        &[],
                        &[],
                    )
                    .unwrap()
                    .unwrap(),
                )
                .unwrap();
                for suffix in [".ssh/config", ".config/secrets/probe", other] {
                    let output = mdv::process::command("/usr/bin/sandbox-exec")
                        .arg("-f")
                        .arg(&sb)
                        .arg("/bin/cat")
                        .arg(root.join("home").join(suffix))
                        .output()
                        .unwrap();
                    if output.status.success() {
                        leaked.push(format!("{name}: {suffix}"));
                    } else {
                        assert!(
                            String::from_utf8_lossy(&output.stderr)
                                .contains("Operation not permitted")
                        );
                    }
                }
                let output = mdv::process::command("/usr/bin/sandbox-exec")
                    .arg("-f")
                    .arg(&sb)
                    .arg("/bin/cat")
                    .arg(root.join("home").join(own))
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{name} cannot read own state: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let output = mdv::process::command("/usr/bin/sandbox-exec")
                    .arg("-f")
                    .arg(&sb)
                    .arg("/bin/cat")
                    .arg(root.join("home/Library/Keychains/probe"))
                    .output()
                    .unwrap();
                assert_eq!(
                    output.status.success(),
                    name == "claude",
                    "{name} keychain dependency must stay explicit"
                );
            }
            assert!(leaked.is_empty(), "credential reads escaped: {leaked:?}");
            return;
        }
        let fixture = fixture();
        for folder in ["home", "cwd", "run"] {
            std::fs::create_dir_all(fixture.path().join(folder)).unwrap();
        }
        for suffix in [
            ".ssh/config",
            ".config/secrets/probe",
            ".codex/other",
            ".claude/projects/own",
            ".local/state/agent-on/own",
            ".local/share/opencode/log/own",
            "Library/Keychains/probe",
        ] {
            let path = fixture.path().join("home").join(suffix);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "SYNTHETIC_FIXTURE_ONLY").unwrap();
        }
        let mut child = mdv::process::command(std::env::current_exe().unwrap());
        child.args(["--exact", "poh::access::tests::wrapped_harnesses_cannot_read_fixture_credentials_or_other_harness_state", "--nocapture"])
            .env(MARKER, fixture.path()).env("HOME", fixture.path().join("home"));
        for key in [
            "CODEX_HOME",
            "CLAUDE_CONFIG_DIR",
            "AGENT_ON_HOME",
            "AGENT_ON_STATE",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ] {
            child.env_remove(key);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn git_control_directory_cannot_be_renamed_out_of_its_denied_paths() {
        let fixture = fixture();
        let repo = fixture.path().join("repo");
        let run = fixture.path().join("run");
        for path in [&repo, &run] {
            std::fs::create_dir_all(path).unwrap();
        }
        assert!(
            mdv::process::command("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        let sb = run.join("profile.sb");
        std::fs::write(
            &sb,
            profile(
                super::super::harness::get("claude").unwrap(),
                Access::Folder,
                &repo,
                &run,
                &[],
                &[],
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        let output = mdv::process::command("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(&sb)
            .arg("/bin/mv")
            .arg(repo.join(".git"))
            .arg(repo.join("moved-metadata"))
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "Git directory was moved away from its protected paths"
        );
        std::fs::write(
            &sb,
            profile(
                super::super::harness::get("claude").unwrap(),
                Access::Read,
                &repo,
                &run,
                &[fixture.path().to_path_buf()],
                &[],
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        let output = mdv::process::command("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(&sb)
            .arg("/bin/mv")
            .arg(&repo)
            .arg(fixture.path().join("moved-repo"))
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "moving an allowed ancestor bypassed Git exclusions"
        );
    }
}
