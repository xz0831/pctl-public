// Main baseline 45825fca6c3cb47dcf26673ba47f6c03bb6c8ea6.
// Only the hide sink and return value are instrumented to expose original byte coverage.
fn main_masked_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    const PREFIXES: [&str; 13] = [
        "sk-ant-",
        "sk-proj-",
        "github_pat_",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxs-",
        "AKIA",
        "AIza",
    ];
    const NAMES: [&str; 6] = ["key", "token", "secret", "password", "passwd", "pwd"];
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_');
    let value = |c: u8| word(c) || matches!(c, b'+' | b'/' | b'=' | b'.');
    let run = |from: usize, ok: &dyn Fn(u8) -> bool| {
        (from..b.len()).find(|&j| !ok(b[j])).unwrap_or(b.len())
    };
    let (mut out, mut i, mut copied) = (String::with_capacity(text.len()), 0, 0);
    let mut hide = |out: &mut String, copied: &mut usize, start: usize, end: usize, keep: usize| {
        if end > start + keep {
            spans.push((start + keep, end));
        }
        out.push_str(&text[*copied..start + keep]);
        out.push_str("…[masked]");
        *copied = end;
    };
    // The line a `-----BEGIN ` is in: where its newline is (the end if none) and where its last
    // "PRIVATE KEY" starts, found once per line rather than at each `-----BEGIN ` in it (a long
    // run of them with no newline was quadratic).
    let mut line: Option<(usize, Option<usize>)> = None;
    while i < b.len() {
        let boundary = i == 0 || !word(b[i - 1]);
        let begin = b[i..].starts_with(b"-----BEGIN ");
        if begin && line.is_none_or(|(nl, _)| nl <= i) {
            let nl = text[i..].find('\n').map_or(b.len(), |h| i + h);
            line = Some((nl, text[i..nl].rfind("PRIVATE KEY").map(|k| i + k)));
        }
        if begin
            && let Some((nl, Some(key))) = line
            && nl < b.len()
            && key >= i
        {
            let head = nl - i;
            let end = text[i..]
                .find("-----END ")
                .and_then(|e| text[i + e..].find('\n').map(|n| i + e + n))
                .unwrap_or(b.len());
            hide(&mut out, &mut copied, i, end, head);
            i = end;
            continue;
        }
        if boundary && let Some(p) = PREFIXES.iter().find(|p| b[i..].starts_with(p.as_bytes())) {
            let end = run(i + p.len(), &|c| word(c));
            if end - i - p.len() >= 16 {
                hide(&mut out, &mut copied, i, end, p.len());
                i = end;
                continue;
            }
        }
        if boundary && b[i..].starts_with(b"sk-") {
            let end = run(i + 3, &|c| word(c));
            if end - i - 3 >= 20 {
                hide(&mut out, &mut copied, i, end, 3);
                i = end;
                continue;
            }
        }
        // A bearer token, after the word.
        if boundary && b.len() - i > 7 && b[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
            let end = run(i + 7, &|c| value(c) || c == b'~');
            if end - i - 7 >= 16 {
                hide(&mut out, &mut copied, i, end, 7);
                i = end;
                continue;
            }
        }
        // A JWT: three base64url parts, the first two JSON (`eyJ`).
        if boundary && b[i..].starts_with(b"eyJ") {
            let end = run(i, &|c| word(c) || c == b'.');
            if end - i >= 30 && text[i..end].matches('.').count() >= 2 {
                hide(&mut out, &mut copied, i, end, 3);
                i = end;
                continue;
            }
        }
        // A password in a URL (`scheme://user:pass@host`): the user part ends at `@` before any `/`.
        if b[i..].starts_with(b"://") {
            let from = i + 3;
            let stop = (from..b.len())
                .find(|&j| matches!(b[j], b'/' | b'@' | b' ' | b'\n' | b'"' | b'\''))
                .unwrap_or(b.len());
            if stop < b.len()
                && b[stop] == b'@'
                && let Some(colon) = text[from..stop].find(':')
            {
                let pass = from + colon + 1;
                if stop > pass {
                    hide(&mut out, &mut copied, pass, stop, 0);
                    i = stop;
                    continue;
                }
            }
        }
        if matches!(b[i], b'=' | b':') {
            // The name before it, past a closing quote: does it end in one of the secret words?
            let mut k = i;
            while k > 0 && matches!(b[k - 1], b' ' | b'"' | b'\'') {
                k -= 1;
            }
            let name_start = (0..k).rev().find(|&j| !word(b[j])).map_or(0, |j| j + 1);
            let name = text[name_start..k].to_ascii_lowercase();
            // The name first: scanning the value at every '=' of a long run of them is quadratic.
            if NAMES.iter().any(|n| name.ends_with(n)) {
                let mut v = i + 1;
                while v < b.len() && matches!(b[v], b' ' | b'"' | b'\'') {
                    v += 1;
                }
                let end = run(v, &|c| value(c));
                if end - v >= 16 {
                    hide(&mut out, &mut copied, v, end, 0);
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    spans
}
