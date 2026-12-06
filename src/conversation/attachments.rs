use super::{Block, Part, Raw, Role, Turn};
use crate::Core;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    ffi::CString,
    fs::{File, Metadata, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::Path,
};

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Display {
    reference: String,
    filename: String,
    bytes: u64,
    mime: Option<&'static str>,
    revision: String,
}

fn footer(text: &str) -> Option<(&str, Vec<(&str, String)>)> {
    let (prefix, lines) = text.rsplit_once("\n\nAttached files:\n")?;
    let lines: Vec<_> = lines
        .strip_suffix('\n')
        .unwrap_or(lines)
        .split('\n')
        .collect();
    if lines.is_empty() || lines.len() > 10 {
        return None;
    }
    let files = lines
        .into_iter()
        .map(|line| Some((line, serde_json::from_str::<String>(line).ok()?)))
        .collect::<Option<Vec<_>>>()?;
    Some((prefix, files))
}

fn revision(meta: &Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    )
}

fn private(meta: &Metadata, directory: bool) -> Result<()> {
    // SAFETY: geteuid has no arguments and only reads the process's effective identity.
    let owner = unsafe { libc::geteuid() };
    ensure!(
        meta.uid() == owner
            && meta.permissions().mode() & 0o077 == 0
            && if directory {
                meta.is_dir()
            } else {
                meta.is_file() && meta.nlink() == 1
            },
        "attachment must be privately owned"
    );
    Ok(())
}

fn child(parent: &File, name: &str, directory: bool) -> Result<File> {
    let name = CString::new(name)?;
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | if directory {
            libc::O_DIRECTORY
        } else {
            libc::O_NONBLOCK
        };
    // SAFETY: parent is open and name is NUL-terminated; the returned descriptor is owned once.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    ensure!(
        fd >= 0,
        "attachment unavailable: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: openat returned a new descriptor, owned only by this File.
    let file = unsafe { File::from_raw_fd(fd) };
    private(&file.metadata()?, directory)?;
    Ok(file)
}

fn mime(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if header.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if header.get(4..8) == Some(b"ftyp") {
        let brands = header[8..].as_chunks::<4>().0;
        if brands.iter().any(|b| matches!(b, b"avif" | b"avis")) {
            Some("image/avif")
        } else if brands
            .iter()
            .any(|b| matches!(b, b"heic" | b"heix" | b"hevc" | b"hevx"))
        {
            Some("image/heic")
        } else if brands.iter().any(|b| matches!(b, b"mif1" | b"msf1")) {
            Some("image/heif")
        } else {
            None
        }
    } else {
        None
    }
}

fn open(core: &Core, agent: &str, reference: &str) -> Result<(File, Display)> {
    ensure!(
        uuid::Uuid::parse_str(agent).is_ok(),
        "invalid attachment owner"
    );
    let id = Path::new(reference)
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid attachment reference")?;
    let pieces: Vec<_> = id.splitn(3, '-').collect();
    ensure!(
        pieces.len() == 3
            && !pieces[0].is_empty()
            && pieces[0].len() <= 20
            && pieces[0].bytes().all(|c| c.is_ascii_digit())
            && pieces[1].len() == 32
            && pieces[1].bytes().all(|c| c.is_ascii_hexdigit())
            && !pieces[2].is_empty()
            && pieces[2].len() <= 120
            && pieces[2]
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')),
        "invalid attachment reference"
    );
    let expected = core.state.join("uploads").join(agent).join(id);
    ensure!(
        expected.as_os_str().as_bytes() == reference.as_bytes(),
        "attachment is outside this session"
    );
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(&core.state)?;
    private(&root.metadata()?, true)?;
    let uploads = child(&root, "uploads", true)?;
    let folder = child(&uploads, agent, true)?;
    let mut file = child(&folder, id, false)?;
    let meta = file.metadata()?;
    ensure!(
        meta.len() <= crate::bridge::MAX_UPLOAD as u64,
        "attachment too large"
    );
    let mut header = [0; 32];
    let n = file.read(&mut header)?;
    let revision = revision(&meta);
    ensure!(
        revision == self::revision(&file.metadata()?),
        "attachment changed"
    );
    let display = Display {
        reference: reference.into(),
        filename: pieces[2].into(),
        bytes: meta.len(),
        mime: mime(&header[..n]),
        revision,
    };
    Ok((file, display))
}

pub(crate) fn decorate(core: &Core, agent: &str, raws: &[Raw], turns: &mut [Turn]) {
    let mut used = 0;
    for turn in turns.iter_mut().filter(|t| t.role == Role::Person) {
        for (i, block) in turn.blocks.iter_mut().enumerate() {
            let Some(Part::Text(text)) = raws
                .get(turn.index)
                .and_then(|r| r.parts.get(turn.first + i))
            else {
                continue;
            };
            let Some((prefix, files)) = footer(text) else {
                continue;
            };
            let mut attachments = vec![];
            let mut unknown = vec![];
            for (line, reference) in files {
                if let Ok((_, display)) = open(core, agent, &reference) {
                    let size = serde_json::to_vec(&display).map_or(usize::MAX, |b| b.len());
                    if size <= 32 * 1024 - used {
                        used += size;
                        attachments.push(display);
                        continue;
                    }
                }
                unknown.push(line);
            }
            if attachments.is_empty() {
                continue;
            }
            let text = if unknown.is_empty() {
                prefix.into()
            } else {
                format!("{prefix}\n\nAttached files:\n{}", unknown.join("\n"))
            };
            *block = super::block(&Part::Text(text));
            if let Block::Text {
                attachments: target,
                ..
            } = block
            {
                *target = attachments;
            }
        }
    }
}

pub(crate) fn read(core: &Core, req: &Value) -> Result<Value> {
    let name = req["agent"]
        .as_str()
        .context("attachment session required")?;
    let expected = req
        .get("expected")
        .context("attachment identity required")?;
    ensure!(
        expected["conversation"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
            && expected["harness"].as_str().is_some_and(|s| !s.is_empty()),
        "attachment conversation required"
    );
    let _guard = crate::session::Expecting::enter(core, name, Some(expected))?;
    let registry = core.registry()?;
    let agent = core.by_name(&registry, name)?;
    let raws = super::read_fresh(
        &core.state,
        expected["harness"].as_str().unwrap(),
        agent.conversation.as_deref(),
        &agent.cwd,
        &agent.argv,
    )?
    .context("attachment transcript unavailable")?;
    let index = |key: &str| -> Result<usize> {
        usize::try_from(
            req[key]
                .as_u64()
                .with_context(|| format!("attachment {key} required"))?,
        )
        .context("attachment index too large")
    };
    let raw = raws
        .get(index("turn")?)
        .context("attachment turn unavailable")?;
    ensure!(
        raw.role == Role::Person,
        "attachment must belong to a person turn"
    );
    let Some(Part::Text(text)) = raw.parts.get(index("part")?) else {
        anyhow::bail!("attachment part unavailable")
    };
    let reference = req["reference"]
        .as_str()
        .context("attachment reference required")?;
    ensure!(
        footer(text).is_some_and(|(_, files)| files.iter().any(|(_, path)| path == reference)),
        "attachment not referenced by this part"
    );
    let (mut file, display) = open(core, &agent.id, reference)?;
    if req["action"] == "inspect" {
        core.by_name(&core.registry()?, name)?;
        return Ok(json!(display));
    }
    ensure!(
        req["action"] == "read" && req["revision"].as_str() == Some(display.revision.as_str()),
        "attachment changed; inspect again"
    );
    let offset = req["offset"]
        .as_u64()
        .context("attachment offset required")?;
    ensure!(offset <= display.bytes, "invalid attachment offset");
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![];
    file.by_ref()
        .take(crate::bridge::CLIP_PIECE as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        revision(&file.metadata()?) == display.revision
            && bytes.len() as u64 == (display.bytes - offset).min(crate::bridge::CLIP_PIECE as u64),
        "attachment changed during read"
    );
    core.by_name(&core.registry()?, name)?;
    Ok(
        json!({"revision":display.revision,"offset":offset,"bytes":display.bytes,"data":crate::app::term::base64(&bytes)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    };
    const ID: &str = "1793006300-fb11c913a76d4a0f8f2454054732a1fb-picture.png";

    fn original(core: &Core, agent: &str) -> std::path::PathBuf {
        let uploads = core.state.join("uploads");
        fs::DirBuilder::new().mode(0o700).create(&uploads).unwrap();
        let folder = uploads.join(agent);
        fs::DirBuilder::new().mode(0o700).create(&folder).unwrap();
        let path = folder.join(ID);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(b"\x89PNG\r\n\x1a\nprivate original")
            .unwrap();
        path
    }

    #[test]
    fn footer_is_strict_and_images_are_sniffed() {
        assert!(footer("Attached files:\n\"/outside\"").is_none());
        assert!(footer("x\n\nAttached files:\n\"/outside\"\nmore prose").is_none());
        assert!(
            footer(&format!(
                "x\n\nAttached files:\n{}",
                ["\"/a\""; 11].join("\n")
            ))
            .is_none()
        );
        assert_eq!(footer("x\n\nAttached files:\n\"/a\"").unwrap().0, "x");
        assert_eq!(mime(b"\xff\xd8\xfffixture"), Some("image/jpeg"));
        assert_eq!(mime(b"\0\0\0\x18ftypheic\0\0\0\0mif1"), Some("image/heic"));
        assert_eq!(mime(b"\0\0\0\x18ftypmif1\0\0\0\0avif"), Some("image/avif"));
        assert_eq!(mime(b"<svg onload=alert(1)>"), None);
    }

    #[test]
    fn originals_are_confined_to_private_owned_regular_files() {
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("state"), "tmux".into()).unwrap();
        let agent = uuid::Uuid::new_v4().to_string();
        let path = original(&core, &agent);
        let reference = path.to_str().unwrap();
        let (_, display) = open(&core, &agent, reference).unwrap();
        assert_eq!(display.filename, "picture.png");
        assert_eq!(display.mime, Some("image/png"));
        assert!(open(&core, &uuid::Uuid::new_v4().to_string(), reference).is_err());
        assert!(
            open(
                &core,
                &agent,
                &format!("{}/../{ID}", path.parent().unwrap().display())
            )
            .is_err()
        );
        let backup = path.with_extension("backup");
        fs::rename(&path, &backup).unwrap();
        symlink(&backup, &path).unwrap();
        assert!(open(&core, &agent, reference).is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&backup, &path).unwrap();
        assert!(open(&core, &agent, reference).is_err());
        fs::remove_file(&path).unwrap();
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a NUL-terminated fixture path; mkfifo creates only this owned fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open(&core, &agent, reference).is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&backup, &path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open(&core, &agent, reference).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let folder = path.parent().unwrap();
        let moved = core.state.join("retained");
        fs::rename(folder, &moved).unwrap();
        symlink(&moved, folder).unwrap();
        assert!(open(&core, &agent, reference).is_err());
        fs::remove_file(folder).unwrap();
        fs::rename(&moved, folder).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(open(&core, &agent, reference).is_err());
    }

    #[test]
    fn descriptors_remove_only_verified_person_footer_entries() {
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("state"), "tmux".into()).unwrap();
        let agent = uuid::Uuid::new_v4().to_string();
        let path = original(&core, &agent);
        let text = format!(
            "Hello.\n\nAttached files:\n{}\n\"/unknown/file.png\"",
            serde_json::to_string(path.to_str().unwrap()).unwrap()
        );
        let raws = vec![
            Raw {
                role: Role::Person,
                at: None,
                status: None,
                parts: vec![Part::Text(text.clone())],
            },
            Raw {
                role: Role::Agent,
                at: None,
                status: None,
                parts: vec![Part::Text(text)],
            },
        ];
        let (mut turns, _) = super::super::window(&raws, (0, 0), (2, 0), None);
        decorate(&core, &agent, &raws, &mut turns);
        let Block::Text { html, attachments } = &turns[0].blocks[0] else {
            panic!("text")
        };
        assert_eq!(attachments.len(), 1);
        assert!(!html.contains(path.to_str().unwrap()));
        assert!(html.contains("/unknown/file.png") && html.contains("Attached files:"));
        let Block::Text { html, attachments } = &turns[1].blocks[0] else {
            panic!("text")
        };
        assert!(attachments.is_empty() && html.contains(path.to_str().unwrap()));
    }

    #[test]
    fn reads_bind_person_part_conversation_and_file_revision_without_a_live_run() {
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("state"), "tmux".into()).unwrap();
        let project = core.register_project("example", temp.path()).unwrap();
        let store = temp.path().join("claude");
        let agent = core
            .register_agent(
                &project.id,
                "worker",
                temp.path(),
                vec![
                    "env".into(),
                    format!("CLAUDE_CONFIG_DIR={}", store.display()),
                    "claude".into(),
                ],
                "generic",
            )
            .unwrap();
        let conversation = uuid::Uuid::new_v4().to_string();
        let mut registry = core.registry().unwrap();
        registry
            .agents
            .iter_mut()
            .find(|a| a.id == agent.id)
            .unwrap()
            .conversation = Some(conversation.clone());
        core.save(&registry).unwrap();
        let path = original(&core, &agent.id);
        let folder = store.join("projects").join(crate::find::transcripts::slug(
            &fs::canonicalize(temp.path()).unwrap().to_string_lossy(),
        ));
        fs::create_dir_all(&folder).unwrap();
        let text = format!(
            "Hello.\n\nAttached files:\n{}",
            serde_json::to_string(path.to_str().unwrap()).unwrap()
        );
        let transcript = folder.join(format!("{conversation}.jsonl"));
        fs::write(&transcript, format!("{}\n{}\n", json!({"type":"user","sessionId":conversation,"message":{"role":"user","content":text}}), json!({"type":"assistant","sessionId":conversation,"message":{"role":"assistant","content":[{"type":"text","text":"unchanged tail ".repeat(20)}]}}))).unwrap();
        let req = json!({"agent":"worker","action":"inspect","turn":0,"part":0,"reference":path,"expected":{"agent_id":agent.id,"harness":"claude","conversation":conversation}});
        let display = read(&core, &req).unwrap();
        assert_eq!(display["mime"], "image/png");
        let mut chunk = req.clone();
        chunk["action"] = json!("read");
        chunk["revision"] = display["revision"].clone();
        chunk["offset"] = json!(0);
        assert_eq!(
            read(&core, &chunk).unwrap()["data"],
            crate::app::term::base64(&fs::read(&path).unwrap())
        );
        for (key, value) in [
            ("turn", json!(1)),
            ("part", json!(1)),
            ("reference", json!("/outside")),
            ("expected", Value::Null),
        ] {
            let mut bad = req.clone();
            bad[key] = value;
            assert!(read(&core, &bad).is_err(), "{key}");
        }
        let mut bad = req.clone();
        bad["expected"]["conversation"] = json!(uuid::Uuid::new_v4().to_string());
        assert!(read(&core, &bad).is_err());
        let mut bad = chunk.clone();
        bad["offset"] = json!(100000);
        assert!(read(&core, &bad).is_err());
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        assert!(
            read(&core, &chunk).is_err(),
            "old revision must reject changed bytes"
        );
        let old = fs::read_to_string(&transcript).unwrap();
        let rewritten = old.replace(
            path.to_str().unwrap(),
            &"x".repeat(path.to_str().unwrap().len()),
        );
        assert_eq!(old.len(), rewritten.len());
        assert_eq!(
            &old.as_bytes()[old.len() - 64..],
            &rewritten.as_bytes()[rewritten.len() - 64..]
        );
        fs::write(&transcript, format!("{rewritten}{}\n", json!({"type":"assistant","sessionId":conversation,"message":{"role":"assistant","content":[{"type":"text","text":"appended after rewrite"}]}}))).unwrap();
        assert!(
            !fs::read_to_string(&transcript)
                .unwrap()
                .contains(path.to_str().unwrap())
        );
        assert!(
            read(&core, &req).is_err(),
            "a reference removed by an equal-length earlier rewrite plus append must not remain authorized"
        );
    }
}
