//! Bounded reads for the verifier's stdin and coverage file.
//!
//! A stream past the cap is an error, not an allocation of the rest of it.
//! One extra byte is read so a stream that stops exactly on the cap — which
//! is still a complete input — is not refused, and so a stream one byte over
//! can be told from one that ended on the cap. The extra byte is not scanned.

use std::borrow::Cow;
use std::io::{BufRead, Read};
use std::time::{Duration, Instant};

/// The most bytes `dcverify check` will accept on stdin or from a coverage
/// file, and the most it will read back from a binary path the diff did not
/// hunk.
///
/// 32 MiB, the same cap as the Go host's `gitDiffLimit`. A read larger than
/// this is refused with `exceeds N bytes` and is not scanned: a partial scan
/// must not look like a complete one. A buffer of exactly this size is
/// accepted. Valid UTF-8 stays borrowed ([`decode_lossy`]); only a lossy
/// decode allocates a second copy.
pub const MAX_CHECK_BYTES: usize = 32 << 20;

/// Default maximum byte size for a single file section in `dcverify check-stream`
/// (4 MiB). Any file section exceeding this limit is skipped, recorded in
/// `files_skipped`, and marks `scan_complete: false`.
pub const DEFAULT_MAX_FILE_BYTES: usize = 4 << 20;

/// Default overall wall-clock deadline for one `dcverify check-stream` pass.
pub const DEFAULT_STREAM_DEADLINE: Duration = Duration::from_secs(120);

/// One framed file section yielded by [`DiffSectionReader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamSection {
    /// Complete unified diff bytes for one `diff --git` section, bounded to
    /// `max_file_bytes`.
    Section(Vec<u8>),
    /// A file section that exceeded `max_file_bytes` and was skipped rather
    /// than buffered into RAM.
    Skipped {
        path: String,
        bytes: usize,
        cap: usize,
    },
}

/// Streaming per-file framing reader for unified `git diff` streams.
///
/// Reads one `diff --git ` file section at a time while keeping memory
/// strictly bounded to `max_file_bytes` per file, even if a hostile file
/// contains a single multi-megabyte line with no newline. Enforces an overall
/// wall-clock deadline on every read.
pub struct DiffSectionReader<R: BufRead> {
    reader: R,
    max_file_bytes: usize,
    deadline_at: Instant,
    eof: bool,
    saw_any_section: bool,
    saw_non_empty_preamble: bool,
    /// First line of the next section when discovered while terminating the
    /// previous section.
    pending_header: Option<Vec<u8>>,
}

impl<R: BufRead> DiffSectionReader<R> {
    pub fn new(reader: R, max_file_bytes: usize, deadline: Duration) -> Self {
        Self {
            reader,
            max_file_bytes: max_file_bytes.max(1),
            deadline_at: Instant::now() + deadline,
            eof: false,
            saw_any_section: false,
            saw_non_empty_preamble: false,
            pending_header: None,
        }
    }

    /// Reads the next `diff --git` section from the stream.
    ///
    /// Returns `Ok(None)` at clean EOF, `Ok(Some(StreamSection))` for each
    /// file section, or `Err(msg)` on I/O failure, wall-clock deadline expiry,
    /// or non-diff preamble without any `diff --git` header.
    pub fn next_section(&mut self) -> Result<Option<StreamSection>, String> {
        let mut section_buf: Vec<u8> = Vec::new();
        let mut section_bytes: usize = 0;
        let mut overflowed = false;
        let mut in_section = false;
        let mut in_hunk = false;
        let mut current_path = String::new();

        if let Some(header) = self.pending_header.take() {
            in_section = true;
            self.saw_any_section = true;
            let header_text = decode_lossy(&header);
            if let Some(rest) = header_text
                .trim_end_matches(['\n', '\r'])
                .strip_prefix("diff --git ")
            {
                current_path = crate::git_header_path(rest).unwrap_or_default();
            }
            section_bytes = header.len();
            if section_bytes > self.max_file_bytes {
                overflowed = true;
            } else {
                section_buf = header;
            }
        }

        // Reusable line buffer capped to max_file_bytes (or 64 KiB when
        // already overflowed) so an adversarial line without `\n` cannot
        // exhaust memory.
        let mut line_buf: Vec<u8> = Vec::new();
        const OVERFLOW_PREFIX_CAP: usize = 4096;

        while !self.eof {
            if Instant::now() >= self.deadline_at {
                return Err("diff stream exceeded wall-clock deadline".to_string());
            }

            line_buf.clear();
            let mut line_total_len: usize = 0;
            let mut line_truncated = false;
            let cap_for_line = if in_section && overflowed {
                OVERFLOW_PREFIX_CAP
            } else if in_section {
                self.max_file_bytes.saturating_sub(section_bytes) + 1
            } else {
                self.max_file_bytes + 1
            };

            // Read one line (up to and including `\n` or EOF) using chunked
            // fill_buf/consume so a line with no newline never allocates
            // past `cap_for_line`.
            loop {
                if Instant::now() >= self.deadline_at {
                    return Err("diff stream exceeded wall-clock deadline".to_string());
                }
                let avail = match self.reader.fill_buf() {
                    Ok([]) => {
                        self.eof = true;
                        break;
                    }
                    Ok(buf) => buf,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("reading the diff stream: {e}")),
                };

                let (take, saw_nl) = match avail.iter().position(|&b| b == b'\n') {
                    Some(pos) => (pos + 1, true),
                    None => (avail.len(), false),
                };

                let chunk = &avail[..take];
                line_total_len = line_total_len.saturating_add(chunk.len());
                if !line_truncated {
                    let room = cap_for_line.saturating_sub(line_buf.len());
                    if chunk.len() <= room {
                        line_buf.extend_from_slice(chunk);
                    } else {
                        line_buf.extend_from_slice(&chunk[..room]);
                        line_truncated = true;
                    }
                }
                self.reader.consume(take);
                if saw_nl {
                    break;
                }
            }

            if line_total_len == 0 && self.eof {
                break;
            }

            let is_new_section = line_buf.starts_with(b"diff --git ");
            if is_new_section {
                if in_section {
                    // Save this header for the next call and yield the completed section.
                    self.pending_header = Some(line_buf);
                    if overflowed {
                        return Ok(Some(StreamSection::Skipped {
                            path: current_path,
                            bytes: section_bytes,
                            cap: self.max_file_bytes,
                        }));
                    }
                    return Ok(Some(StreamSection::Section(section_buf)));
                }
                in_section = true;
                self.saw_any_section = true;
                in_hunk = false;
                let header_text = decode_lossy(&line_buf);
                if let Some(rest) = header_text
                    .trim_end_matches(['\n', '\r'])
                    .strip_prefix("diff --git ")
                {
                    current_path = crate::git_header_path(rest).unwrap_or_default();
                }
                section_bytes = line_total_len;
                if line_truncated || section_bytes > self.max_file_bytes {
                    overflowed = true;
                    section_buf.clear();
                    section_buf.shrink_to_fit();
                } else {
                    section_buf.extend_from_slice(&line_buf);
                }
                continue;
            }

            if !in_section {
                if line_buf.iter().any(|b| !b.is_ascii_whitespace()) {
                    self.saw_non_empty_preamble = true;
                }
                continue;
            }

            // Track authoritative post-image path from headers before hunks so
            // even a skipped file carries its exact path.
            if !in_hunk && !line_truncated {
                let text = decode_lossy(&line_buf);
                let trimmed = text.trim_end_matches(['\n', '\r']);
                if let Some(rest) = trimmed.strip_prefix("rename to ") {
                    current_path = rest.to_string();
                } else if let Some(rest) = trimmed.strip_prefix("copy to ") {
                    current_path = rest.to_string();
                } else if let Some(rest) = trimmed.strip_prefix("+++ ") {
                    if rest != "/dev/null" {
                        let clean = rest
                            .strip_prefix("b/")
                            .or_else(|| rest.strip_prefix("a/"))
                            .unwrap_or(rest);
                        if !clean.starts_with('"') {
                            current_path = clean.split('\t').next().unwrap_or(clean).to_string();
                        }
                    }
                } else if trimmed.starts_with("@@") {
                    in_hunk = true;
                }
            }

            section_bytes = section_bytes.saturating_add(line_total_len);
            if !overflowed {
                if line_truncated || section_bytes > self.max_file_bytes {
                    overflowed = true;
                    section_buf = Vec::new();
                } else {
                    section_buf.extend_from_slice(&line_buf);
                }
            }
        }

        if in_section {
            if overflowed {
                return Ok(Some(StreamSection::Skipped {
                    path: current_path,
                    bytes: section_bytes,
                    cap: self.max_file_bytes,
                }));
            }
            return Ok(Some(StreamSection::Section(section_buf)));
        }

        if !self.saw_any_section && self.saw_non_empty_preamble {
            return Err(
                "the diff could not be parsed at line 1: input contains content but no `diff --git` header; this is not a unified diff"
                    .to_string(),
            );
        }

        Ok(None)
    }
}

/// Reads at most [`MAX_CHECK_BYTES`] plus one detector byte.
///
/// `what` is the noun in the error (`the diff`, `the coverage file`). The
/// error names the cap and does not include the bytes that were read.
pub fn read_bounded(reader: impl Read, what: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    reader
        .take(MAX_CHECK_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading {what}: {e}"))?;
    if buf.len() > MAX_CHECK_BYTES {
        return Err(format!("{what} exceeds {MAX_CHECK_BYTES} bytes"));
    }
    Ok(buf)
}

/// Decodes `bytes` as UTF-8, borrowing them when they are already valid.
///
/// Invalid sequences become U+FFFD in an owned copy. Line breaks are not
/// inserted or removed, so a scanner's line numbers survive the substitution.
pub fn decode_lossy(bytes: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    struct Fill {
        left: u64,
        read: usize,
    }

    impl Read for Fill {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.left == 0 || buf.is_empty() {
                return Ok(0);
            }
            let n = buf.len().min(self.left as usize);
            buf[..n].fill(b'x');
            self.left -= n as u64;
            self.read += n;
            Ok(n)
        }
    }

    #[test]
    fn a_reader_claiming_a_gibibyte_stops_at_one_past_the_cap() {
        let mut src = Fill {
            left: 1 << 30,
            read: 0,
        };
        let err = read_bounded(&mut src, "the diff").unwrap_err();
        assert!(
            err.contains(&format!("exceeds {MAX_CHECK_BYTES} bytes")),
            "{err}"
        );
        assert!(src.read <= MAX_CHECK_BYTES + 1, "read {} bytes", src.read);
    }

    #[test]
    fn a_buffer_exactly_at_the_cap_is_accepted() {
        let mut src = Fill {
            left: MAX_CHECK_BYTES as u64,
            read: 0,
        };
        let got = read_bounded(&mut src, "the diff").expect("exact cap");
        assert_eq!(got.len(), MAX_CHECK_BYTES);
        assert_eq!(src.read, MAX_CHECK_BYTES);
    }

    #[test]
    fn valid_utf8_is_borrowed_and_a_bad_byte_is_owned() {
        let bytes = b"diff --git a/a b/a\n";
        assert!(matches!(decode_lossy(bytes), Cow::Borrowed(_)));
        let lossy = decode_lossy(b"SF:src/han\xffdler.rs\n");
        assert!(matches!(lossy, Cow::Owned(_)));
        assert!(lossy.contains('\u{FFFD}'));
    }
}
