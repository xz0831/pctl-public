//! A person asks the live listener for a short-lived code; credentials never enter argv.
use super::*;
use qrcodegen::{QrCode, QrCodeEcc};

const TOKEN_HELP: &str = "Set [web] token_file to the token file the running listener uses";

pub struct Login {
    pub url: String,
    pub expires: u64,
    pub rows: Vec<String>,
    pub loopback: bool,
}
pub fn issue(core: &Core, _documents: bool) -> Result<Login> {
    crate::action::Actor::from_env(core).require_session(core)?;
    let config = docs::Config::load();
    let listen = config
        .terminal_listen
        .as_deref()
        .context("configure [web] listen for PCTL mobile first")?;
    let addr: SocketAddr = listen
        .parse()
        .context("configured listener must be IP:PORT")?;
    ensure!(
        listen_allowed(addr.ip()),
        "listener must be loopback or tailnet"
    );
    let (code, expires) = login_code(addr)?;
    let origin = format!("http://{addr}");
    let url = format!(
        "{}/login#c={code}",
        origin.strip_suffix(":80").unwrap_or(&origin)
    );
    Ok(Login {
        rows: render(&url)?,
        url,
        expires,
        loopback: addr.ip().is_loopback(),
    })
}
/// A one-use login code from the running listener at `addr`, asked with the configured token (never
/// in argv), and when it expires.
pub fn login_code(addr: SocketAddr) -> Result<(String, u64)> {
    let config = docs::Config::load();
    let token = config.terminal_token_file.as_deref().context(TOKEN_HELP)?;
    let token = read_token(token).context(TOKEN_HELP)?;
    let origin = format!("http://{addr}");
    let origin = origin.strip_suffix(":80").unwrap_or(&origin);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .context("QR listener is not running")?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    write!(
        stream,
        "POST /api/qr HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nOrigin: {origin}\r\nX-PCTL: 1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    )?;
    let mut response = String::new();
    DeadlineReader {
        stream: &stream,
        deadline: Instant::now() + Duration::from_secs(4),
    }
    .take(16385)
    .read_to_string(&mut response)?;
    ensure!(response.len() <= 16384, "QR reply too large");
    let (head, body) = response
        .split_once("\r\n\r\n")
        .context("invalid QR reply")?;
    ensure!(
        head.lines()
            .next()
            .is_some_and(|l| l.starts_with("HTTP/1.1 200 ")),
        "QR request refused. {TOKEN_HELP}"
    );
    let value: Value = serde_json::from_str(body).context("invalid QR reply")?;
    let url = value["url"].as_str().context("QR URL missing")?;
    let code = url
        .strip_prefix(&format!("{origin}/login#c="))
        .context("QR URL refused")?;
    ensure!(
        code.len() == 64 && code.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid QR code"
    );
    let expires = value["expires"].as_u64().context("expiry missing")?;
    Ok((code.to_string(), expires))
}
fn render(url: &str) -> Result<Vec<String>> {
    let qr = QrCode::encode_text(url, QrCodeEcc::Medium)
        .map_err(|_| anyhow::anyhow!("QR URL too long"))?;
    let size = qr.size() + 8;
    let black =
        |x, y| x >= 4 && x < size - 4 && y >= 4 && y < size - 4 && qr.get_module(x - 4, y - 4);
    Ok((0..size)
        .step_by(2)
        .map(|y| {
            (0..size)
                .map(|x| match (black(x, y), black(x, y + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    _ => ' ',
                })
                .collect()
        })
        .collect())
}
pub fn print(core: &Core, documents: bool) -> Result<()> {
    let login = issue(core, documents)?;
    println!(
        "Scan within 60 seconds. {}",
        if login.loopback {
            "Loopback: a phone cannot reach this listener."
        } else {
            ""
        }
    );
    for row in login.rows {
        println!("\x1b[30;47m{row}\x1b[0m");
    }
    println!("{}", login.url);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn half_blocks_preserve_every_module_and_quiet_zone() {
        let text = "http://127.0.0.1:8080/login#c=abc";
        let qr = QrCode::encode_text(text, QrCodeEcc::Medium).unwrap();
        let rows = render(text).unwrap();
        for y in 0..qr.size() + 8 {
            for x in 0..qr.size() + 8 {
                let c = rows[y as usize / 2].chars().nth(x as usize).unwrap();
                let black = if y % 2 == 0 {
                    matches!(c, '█' | '▀')
                } else {
                    matches!(c, '█' | '▄')
                };
                assert_eq!(black, qr.get_module(x - 4, y - 4));
            }
        }
    }
}
