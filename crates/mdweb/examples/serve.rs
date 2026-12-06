//! Test harness only; pctl web replaces this listener and HTTP adapter.
use mdweb::{Ctx, DocMeta, Req, handle};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

fn connection(mut stream: TcpStream, folder: &Path, state: &Path, base: &str) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        bytes.push(byte[0]);
        if bytes.len() > 16384 {
            return Err(io::Error::other("header limit"));
        }
    }
    let head = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split_whitespace();
    let method = first.next().ok_or_else(|| io::Error::other("method"))?;
    let url = first.next().ok_or_else(|| io::Error::other("url"))?;
    let mut headers = Vec::new();
    let mut length = None;
    for line in lines.filter(|line| !line.is_empty()) {
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::other("header"))?;
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err(io::Error::other("no chunked bodies in harness"));
        }
        if key.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(io::Error::other("duplicate length"));
            }
            length = Some(value.trim().parse::<usize>().map_err(io::Error::other)?);
        }
        headers.push((key, value.trim()));
    }
    let length = length.unwrap_or(0);
    if length > 8192 {
        return Err(io::Error::other("body limit"));
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    let allowed = |p: &Path| p.starts_with(folder);
    let mut ask = |request: &mdv::threads::AskRequest| {
        let saved = (|| -> io::Result<()> {
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(state.join("asks.jsonl"))?;
            writeln!(
                log,
                "{}",
                serde_json::json!({"req_id":request.req_id, "path":request.path,
                "question":request.question, "quote":request.quote,"recipient":request.recipient.name})
            )
        })();
        match saved {
            Ok(()) => mdv::threads::AskOutcome::Delivered("도달".into()),
            Err(e) => mdv::threads::AskOutcome::Failed(e.to_string()),
        }
    };
    let mut ctx = Ctx {
        base: Some(base),
        frame_ancestors: &[],
        home: state,
        allowed: &allowed,
        doc: Some(DocMeta {
            title: "Fixture",
            project: "fixture",
            host: "",
        }),
        converter: None,
        recipient: None,
        ask: &mut ask,
    };
    let req = Req {
        method,
        url: url
            .strip_prefix(base)
            .map(|url| if url.is_empty() { "/" } else { url })
            .unwrap_or("/not-found"),
        headers: &headers,
        body: &body,
    };
    let reply = handle(&req, &mut ctx);
    let (status, headers, body) = match reply {
        Some(reply) => (reply.status, reply.headers, reply.body),
        None => (
            404,
            vec![("Content-Type", "text/plain".into())],
            b"not found".to_vec(),
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    )?;
    for (key, value) in headers {
        write!(stream, "{key}: {value}\r\n")?;
    }
    stream.write_all(b"\r\n")?;
    stream.write_all(&body)
}

fn main() -> io::Result<()> {
    let folder = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or_else(|| io::Error::other("usage: serve FIXTURE_FOLDER"))?,
    )
    .canonicalize()?;
    if !folder.is_dir() {
        return Err(io::Error::other("fixture folder required"));
    }
    let state = std::env::temp_dir().join(format!("mdweb-serve-{}", mdv::threads::new_id()));
    fs::DirBuilder::new().mode(0o700).create(&state)?;
    let state = state.canonicalize()?;
    let fake = state.join("recipient.sh");
    fs::write(
        &fake,
        r#"#!/bin/sh
case "$1 $2" in
'session list') printf '%s\n' '[{"name":"fixture-main","project":"fixture","agent_id":"a","run_id":"r","process":"running"}]' ;;
'session get') printf '%s\n' '{"name":"fixture-main","project":"fixture","agent_id":"a","run_id":"r","process":"running"}' ;;
*) exit 1 ;;
esac
"#,
    )?;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))?;
    // SAFETY: startup is single-threaded; every command and store belongs to this harness.
    unsafe {
        std::env::set_var("HOME", &state);
        std::env::set_var("MDV_THREADS_FILE", state.join("threads.jsonl"));
        std::env::set_var("PCTL_BIN", &fake);
    }
    let base = std::env::args().nth(2).unwrap_or_default();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    println!(
        "{}",
        serde_json::json!({"address":format!("http://{}{base}",listener.local_addr()?),
        "state":state,"threads":state.join("threads.jsonl"),"asks":state.join("asks.jsonl")})
    );
    io::stdout().flush()?;
    // shortcut: sequential connections suffice for browser fixtures; pctl supplies its own adapter.
    for stream in listener.incoming().flatten() {
        let _ = connection(stream, &folder, &state, &base);
    }
    Ok(())
}
