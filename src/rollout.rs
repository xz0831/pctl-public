use std::{
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub(crate) fn matches(name: &str, id: &str) -> bool {
    name.starts_with("rollout-")
        && (name.ends_with(&format!("-{id}.jsonl")) || name.ends_with(&format!("-{id}.jsonl.zst")))
}

pub(crate) fn compressed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

pub(crate) fn reader<'a>(
    path: &Path,
    file: impl Read + Send + 'a,
) -> io::Result<Box<dyn Read + Send + 'a>> {
    if compressed(path) {
        Ok(Box::new(Frames::new(file)))
    } else {
        Ok(Box::new(file))
    }
}

struct FrameInput<R> {
    source: BufReader<R>,
    prefix: std::io::Cursor<Vec<u8>>,
}

impl<R: Read> Read for FrameInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.prefix.read(buf)?;
        if n != 0 { Ok(n) } else { self.source.read(buf) }
    }
}

struct Frames<R: Read> {
    source: Option<FrameInput<R>>,
    decoder:
        Option<ruzstd::decoding::StreamingDecoder<FrameInput<R>, ruzstd::decoding::FrameDecoder>>,
}

impl<R: Read> Frames<R> {
    fn new(source: R) -> Self {
        Self {
            source: Some(FrameInput {
                source: BufReader::new(source),
                prefix: std::io::Cursor::new(Vec::new()),
            }),
            decoder: None,
        }
    }
}

impl<R: Read> Read for Frames<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(decoder) = &mut self.decoder {
                let n = decoder.read(buf)?;
                if n != 0 {
                    return Ok(n);
                }
                if let Some(expected) = decoder.decoder.get_checksum_from_data()
                    && decoder.decoder.get_calculated_checksum() != Some(expected)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "zstd checksum mismatch",
                    ));
                }
                self.source = Some(self.decoder.take().expect("decoder exists").into_inner());
            }
            let source = self.source.as_mut().expect("source exists");
            let mut magic = [0; 4];
            let n = source.read(&mut magic[..1])?;
            if n == 0 {
                return Ok(0);
            }
            source.read_exact(&mut magic[1..])?;
            let value = u32::from_le_bytes(magic);
            if (0x184d2a50..=0x184d2a5f).contains(&value) {
                let mut size = [0; 4];
                source.read_exact(&mut size)?;
                let len = u32::from_le_bytes(size) as u64;
                if io::copy(&mut source.take(len), &mut io::sink())? != len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated skippable frame",
                    ));
                }
                continue;
            }
            source.prefix = std::io::Cursor::new(magic.to_vec());
            let source = self.source.take().expect("source exists");
            self.decoder =
                Some(ruzstd::decoding::StreamingDecoder::new(source).map_err(io::Error::other)?);
        }
    }
}

fn last_timestamp(
    path: &Path,
    deadline: Option<std::time::Instant>,
) -> io::Result<Option<(u64, u32)>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut input = BufReader::new(reader(path, file)?);
    let mut line = Vec::new();
    let mut oversized = false;
    let mut last = None;
    loop {
        if deadline.is_some_and(|until| std::time::Instant::now() >= until) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "rollout selection timed out",
            ));
        }
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let end = chunk.iter().position(|b| *b == b'\n');
        let n = end.map_or(chunk.len(), |i| i + 1);
        if !oversized && line.len().saturating_add(n) <= 1024 * 1024 {
            line.extend_from_slice(&chunk[..n]);
        } else {
            line.clear();
            oversized = true;
        }
        input.consume(n);
        if end.is_some() {
            if !oversized && let Some(stamp) = record_timestamp(&line) {
                last = Some(stamp);
            }
            line.clear();
            oversized = false;
        }
    }
    if !oversized && let Some(stamp) = record_timestamp(&line) {
        last = Some(stamp);
    }
    Ok(last)
}

fn record_timestamp(line: &[u8]) -> Option<(u64, u32)> {
    let value = serde_json::from_slice::<serde_json::Value>(line).ok()?;
    let seconds = crate::find::transcripts::timestamp(&value["timestamp"])?;
    let fraction = value["timestamp"]
        .as_str()
        .and_then(|t| t.get(19..))
        .and_then(|s| s.strip_prefix('.'))
        .map(|s| {
            s.chars()
                .take_while(char::is_ascii_digit)
                .take(9)
                .collect::<String>()
        })
        .unwrap_or_default();
    let nanos = format!("{fraction:0<9}").parse().ok()?;
    Some((seconds, nanos))
}

pub(crate) fn choose_pair(a: PathBuf, b: PathBuf) -> Option<PathBuf> {
    choose_pair_before(a, b, None)
}

pub(crate) fn choose_pair_before(
    a: PathBuf,
    b: PathBuf,
    deadline: Option<std::time::Instant>,
) -> Option<PathBuf> {
    if compressed(&a) == compressed(&b) {
        return None;
    }
    choose_best(&[a, b], deadline)
}

pub(crate) fn choose_best(
    paths: &[PathBuf],
    deadline: Option<std::time::Instant>,
) -> Option<PathBuf> {
    if let [only] = paths {
        return Some(only.clone());
    }
    let mut best = None;
    for path in paths {
        if deadline.is_some_and(|until| std::time::Instant::now() >= until) {
            return None;
        }
        let stamp = match last_timestamp(path, deadline) {
            Ok(stamp) => stamp,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return None,
            Err(_) => continue,
        };
        let key = (stamp, !compressed(path), path.clone());
        if best.as_ref().is_none_or(|current| key > *current) {
            best = Some(key);
        }
    }
    best.map(|(_, _, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_concatenated_and_skippable_frames() {
        let compress = |s: &[u8]| {
            ruzstd::encoding::compress_to_vec(s, ruzstd::encoding::CompressionLevel::Fastest)
        };
        let mut input = compress(b"first");
        input.extend_from_slice(&0x184d2a50u32.to_le_bytes());
        input.extend_from_slice(&4u32.to_le_bytes());
        input.extend_from_slice(b"skip");
        input.extend(compress(b"second"));
        let mut output = Vec::new();
        Frames::new(input.as_slice())
            .read_to_end(&mut output)
            .unwrap();
        assert_eq!(output, b"firstsecond");
    }

    #[test]
    fn rejects_a_compressed_frame_with_a_wrong_checksum() {
        let mut data = ruzstd::encoding::compress_to_vec(
            &b"valid content"[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let last = data.len() - 1;
        data[last] ^= 1;
        let mut output = Vec::new();
        assert!(
            Frames::new(data.as_slice())
                .read_to_end(&mut output)
                .is_err()
        );
    }

    #[test]
    fn truncated_compressed_copy_falls_back_to_valid_plain() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("rollout-x-id.jsonl");
        let packed = dir.path().join("rollout-x-id.jsonl.zst");
        std::fs::write(&plain, b"{\"timestamp\":\"2026-01-02T00:00:00Z\"}\n").unwrap();
        let mut bytes = ruzstd::encoding::compress_to_vec(
            &b"{\"timestamp\":\"2026-01-03T00:00:00Z\"}\n"[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        bytes.truncate(bytes.len() - 1);
        std::fs::write(&packed, bytes).unwrap();
        assert_eq!(choose_pair(plain.clone(), packed), Some(plain));
    }

    #[test]
    fn selects_the_newer_last_record_in_either_direction() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("rollout-x-id.jsonl");
        let packed = dir.path().join("rollout-other-id.jsonl.zst");
        let record = |stamp: &str| format!("{{\"timestamp\":\"{stamp}\"}}\n");
        std::fs::write(&plain, record("2026-01-02T00:00:00Z")).unwrap();
        std::fs::write(
            &packed,
            ruzstd::encoding::compress_to_vec(
                record("2026-01-01T00:00:00Z").as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        assert_eq!(
            choose_pair(plain.clone(), packed.clone()),
            Some(plain.clone())
        );
        std::fs::write(
            &packed,
            ruzstd::encoding::compress_to_vec(
                record("2026-01-03T00:00:00Z").as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        assert_eq!(choose_pair(plain.clone(), packed.clone()), Some(packed));
    }
}
