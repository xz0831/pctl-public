use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
    process::Stdio,
};

#[derive(Clone, Copy)]
enum Failure {
    Open,
    ReadOnly,
    Unreadable,
    Large,
    Unavailable,
}

impl Failure {
    fn error(self) -> anyhow::Error {
        anyhow::anyhow!(match self {
            Self::ReadOnly => "Hermes store is read-only",
            Self::Large => "Hermes store query exceeds the chunk limit",
            Self::Unavailable => "Hermes store reader unavailable",
            Self::Open | Self::Unreadable => "Hermes store unreadable",
        })
    }
}

/// Only trusted reader SQL is supplied. Query-only blocks data writes; no checkpoint-on-close
/// prevents SQLite's last-connection maintenance from changing database or WAL data.
pub(super) fn query(db: &Path, sql: &str) -> anyhow::Result<String> {
    let result = attempt(db.as_os_str(), sql, true);
    let result = match result {
        Err(Failure::Open) if wal(db) => {
            let path = db.canonicalize().map_err(|_| Failure::Open.error())?;
            let mut uri = String::from("file:");
            for byte in path.as_os_str().as_bytes() {
                if byte.is_ascii_alphanumeric() || b"/-._~".contains(byte) {
                    uri.push(char::from(*byte));
                } else {
                    use std::fmt::Write;
                    write!(&mut uri, "%{byte:02X}").expect("writing a string");
                }
            }
            uri.push_str("?mode=rw");
            // mode=rw cannot create the source if it disappeared after canonicalization.
            // This may create auxiliary SHM or an empty WAL, but never source data.
            attempt(std::ffi::OsStr::new(&uri), sql, false)
        }
        result => result,
    };
    result.map_err(Failure::error)
}

fn wal(db: &Path) -> bool {
    let mut header = [0; 20];
    File::open(db)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && &header[..16] == b"SQLite format 3\0"
        && header[18..20] == [2, 2]
}

fn attempt(db: &std::ffi::OsStr, sql: &str, readonly: bool) -> Result<String, Failure> {
    let mut command = crate::child_command("sqlite3");
    command.args(["-batch", "-bail", "-init", "/dev/null"]);
    if readonly {
        command.arg("-readonly");
    }
    let mut child = command
        .args([
            "-cmd",
            ".timeout 100",
            "-cmd",
            ".dbconfig no_ckpt_on_close on",
        ])
        .arg(db)
        .arg(format!("PRAGMA query_only=ON;\n{sql}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .spawn()
        .map_err(|_| Failure::Unavailable)?;
    let stderr = child.stderr.take().ok_or(Failure::Unreadable)?;
    let errors = std::thread::spawn(move || {
        let mut stderr = BufReader::new(stderr);
        let mut first = Vec::new();
        let _ = stderr.by_ref().take(4096).read_to_end(&mut first);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        first
    });
    let read = (|| {
        let mut stdout = BufReader::new(child.stdout.take().ok_or(Failure::Unreadable)?);
        let mut configured = Vec::new();
        stdout
            .by_ref()
            .take(128)
            .read_until(b'\n', &mut configured)
            .map_err(|_| Failure::Unreadable)?;
        if String::from_utf8_lossy(&configured).trim() != "no_ckpt_on_close on" {
            return Err(Failure::Unreadable);
        }
        let mut bytes = Vec::new();
        stdout
            .take(super::MAX_READ + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Failure::Unreadable)?;
        if bytes.len() as u64 > super::MAX_READ {
            return Err(Failure::Large);
        }
        Ok(bytes)
    })();
    if read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|_| Failure::Unreadable);
    let errors = errors.join().map_err(|_| Failure::Unreadable)?;
    let errors = String::from_utf8_lossy(&errors).to_ascii_lowercase();
    if errors.contains("unable to open database file") {
        return Err(Failure::Open);
    }
    if errors.contains("attempt to write a readonly database") {
        return Err(Failure::ReadOnly);
    }
    let bytes = read?;
    if !status?.success() {
        return Err(Failure::Unreadable);
    }
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Stdio};

    fn closed_wal() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.db");
        let out = crate::child_command("python3")
            .args(["-I", "-c", "import sqlite3,sys; db=sqlite3.connect(sys.argv[1]); db.executescript(\"PRAGMA journal_mode=WAL; CREATE TABLE messages(id INTEGER PRIMARY KEY,content TEXT); INSERT INTO messages VALUES(1,'private');\"); db.close()"])
            .arg(&db)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(!root.path().join("state.db-shm").exists());
        assert!(!root.path().join("state.db-wal").exists());
        root
    }

    fn data(db: &Path) -> (Vec<u8>, Vec<u8>) {
        let wal = db.with_file_name(format!("{}-wal", db.file_name().unwrap().to_string_lossy()));
        (fs::read(db).unwrap(), fs::read(wal).unwrap_or_default())
    }

    #[test]
    fn closed_wal_reads_without_a_holder_or_data_changes() {
        let root = closed_wal();
        let db = root.path().join("state.db");
        let original = data(&db);
        for _ in 0..3 {
            assert_eq!(
                query(&db, "SELECT content FROM messages;").unwrap(),
                "private"
            );
            assert_eq!(data(&db), original);
        }
    }
    #[test]
    fn query_only_refuses_insert_and_update_without_data_changes() {
        let root = closed_wal();
        let db = root.path().join("state.db");
        let original = data(&db);
        for sql in [
            "INSERT INTO messages VALUES(2,'private write');",
            "UPDATE messages SET content='private rewrite';",
        ] {
            let error = query(&db, sql).unwrap_err().to_string();
            assert_eq!(error, "Hermes store is read-only");
            assert_eq!(data(&db), original);
        }
    }

    struct Holder(std::process::Child);
    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_live_wal_keeps_its_data_and_uncommitted_rows_private() {
        use std::io::Write;
        let root = closed_wal();
        let db = root.path().join("state.db");
        let child = crate::child_command("sqlite3")
            .args(["-batch", "-init", "/dev/null"])
            .arg(&db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut holder = Holder(child);
        holder.0.stdin.as_mut().unwrap().write_all(
            b"PRAGMA wal_autocheckpoint=0; INSERT INTO messages VALUES(2,'committed'); BEGIN IMMEDIATE; INSERT INTO messages VALUES(3,'uncommitted'); SELECT 'held';\n"
        ).unwrap();
        let mut output = BufReader::new(holder.0.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(output.read_line(&mut line).unwrap() > 0);
            if line.trim() == "held" {
                break;
            }
        }
        let original = data(&db);
        assert!(!original.1.is_empty());
        for _ in 0..3 {
            assert_eq!(
                query(&db, "SELECT content FROM messages ORDER BY id;").unwrap(),
                "private\ncommitted"
            );
            assert_eq!(data(&db), original);
        }
        assert_eq!(
            query(&db, "INSERT INTO messages VALUES(4,'blocked');")
                .unwrap_err()
                .to_string(),
            "Hermes store is read-only"
        );
        assert_eq!(data(&db), original);
    }

    #[test]
    fn uri_names_are_literal_and_missing_sources_are_not_created() {
        let root = closed_wal();
        let db = root.path().join("literal ?#% state.db");
        fs::rename(root.path().join("state.db"), &db).unwrap();
        let original = data(&db);
        assert_eq!(
            query(&db, "SELECT content FROM messages;").unwrap(),
            "private"
        );
        assert_eq!(data(&db), original);
        let missing = root.path().join("missing.db");
        let error = query(&missing, "SELECT 1;").unwrap_err().to_string();
        assert_eq!(error, "Hermes store unreadable");
        assert!(!missing.exists());
        assert!(!error.contains(&*root.path().to_string_lossy()));
    }

    #[test]
    fn query_output_stops_at_the_chunk_limit() {
        let root = closed_wal();
        let db = root.path().join("state.db");
        let original = data(&db);
        let error = query(&db, "SELECT hex(zeroblob(33554433));")
            .unwrap_err()
            .to_string();
        assert_eq!(error, "Hermes store query exceeds the chunk limit");
        assert_eq!(data(&db), original);
    }
}
