//! Versioned, length-prefixed framed stdio RPC protocol (`dc-stdio-rpc/1`).
//!
//! Shared by `devmap`, `dcstore`, `dcverify`, and `dcgrep` so all four
//! component boundaries speak one wire framing, one mandatory startup version
//! handshake, and one `ok`/`error` response envelope.
//!
//! Security and robustness invariants preserved from `dcstore` and `dcverify`:
//! - **Bounded reads**: headers are capped at [`MAX_HEADER_BYTES`], payloads at
//!   `max_frame_bytes` (default [`DEFAULT_MAX_FRAME_BYTES`]), and memory
//!   follows arrived bytes via `Read::take` rather than trusting declared
//!   lengths up front.
//! - **Secret-safe errors**: framing, UTF-8, and JSON parse errors never echo
//!   raw payload bytes (which may contain lease tokens or diff secrets).
//! - **Secret-safe panic hook**: [`install_secret_safe_panic_hook`] reports
//!   only file:line on stderr, never panic message contents.

use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::process::ExitCode;

use crate::cli::quote;

/// Canonical protocol identifier negotiated in the startup handshake.
pub const PROTOCOL_NAME: &str = "dc-stdio-rpc";

/// Current wire framing and envelope major version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Wire header prefix (`DC-RPC/<version> <KIND>`).
pub const HEADER_PREFIX: &str = "DC-RPC/";

/// Maximum bytes allowed for a header line (frame header or byte-length line).
pub const MAX_HEADER_BYTES: usize = 64;

/// Default maximum payload bytes per frame (32 MiB, matching `dcverify`'s diff cap).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Installs a panic hook that prints only `file:line`, never the panic payload.
///
/// Mirrors `dcverify`'s panic hook so a string-slicing or parse panic never
/// copies a diff secret or lease token onto stderr.
pub fn install_secret_safe_panic_hook(component: &'static str) {
    std::panic::set_hook(Box::new(move |info| {
        let place = match info.location() {
            Some(at) => format!("{}:{}", at.file(), at.line()),
            None => "an unknown location".to_string(),
        };
        let _ = writeln!(std::io::stderr(), "{component} panicked at {place}");
    }));
}

/// Metadata advertised by a component in the `READY` handshake reply.
#[derive(Debug, Clone)]
pub struct ServerInfo<'a> {
    pub component: &'a str,
    pub component_version: &'a str,
    pub capabilities: &'a [&'a str],
    pub methods: &'a [&'a str],
}

/// Parsed frame header (`DC-RPC/<version> <KIND>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameHeader {
    pub version: u32,
    pub kind: String,
}

/// One decoded RPC request from a `DC-RPC/1 REQ` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcRequest {
    pub id: Option<String>,
    pub method: String,
    pub args: Vec<String>,
    pub stdin: Option<String>,
    pub stdin_base64: Option<String>,
    pub cwd: Option<String>,
}

impl RpcRequest {
    /// Returns the raw stdin bytes for this request, decoding `stdin_base64`
    /// when supplied or falling back to `stdin`'s UTF-8 bytes.
    pub fn stdin_bytes(&self) -> Result<Vec<u8>, String> {
        if let Some(b64) = &self.stdin_base64 {
            return decode_base64(b64);
        }
        Ok(self
            .stdin
            .as_deref()
            .map(|s| s.as_bytes().to_vec())
            .unwrap_or_default())
    }
}

/// Outcome returned by a component's RPC request handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcOutcome {
    /// Command completed and produced a raw JSON document (object/value).
    /// Note: business conflicts (such as `dcstore` lease contention) are `Ok`
    /// outcomes carrying their component JSON payload, distinct from fatal
    /// errors.
    Ok(String),
    /// Command failed fatally or was rejected before producing a report.
    Err { code: &'static str, message: String },
}

impl RpcOutcome {
    pub fn err(code: &'static str, message: impl Into<String>) -> Self {
        Self::Err {
            code,
            message: message.into(),
        }
    }
}

/// Framing read failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// Framing or header violation. Message never echoes raw payload bytes.
    Protocol(String),
    /// Underlying I/O error.
    Io(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Protocol(msg) | FrameError::Io(msg) => f.write_str(msg),
        }
    }
}

/// Reads a single bounded newline-terminated line, returning `Ok(None)` on
/// clean EOF before the first byte.
fn read_bounded_line(reader: &mut impl BufRead, what: &str) -> Result<Option<String>, FrameError> {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                if raw.is_empty() {
                    return Ok(None);
                }
                return Err(FrameError::Protocol(format!(
                    "stream ended mid-{what} header"
                )));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if byte[0] == b'\r' {
                    continue;
                }
                raw.push(byte[0]);
                if raw.len() > MAX_HEADER_BYTES {
                    return Err(FrameError::Protocol(format!(
                        "{what} header exceeded {MAX_HEADER_BYTES} bytes without a newline"
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(FrameError::Io(format!("reading {what} header: {e}"))),
        }
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|_| FrameError::Protocol(format!("{what} header is not valid UTF-8")))
}

/// Parses a frame header line of the form `DC-RPC/<version> <KIND>`.
pub fn parse_frame_header(line: &str) -> Result<FrameHeader, FrameError> {
    let rest = line.strip_prefix(HEADER_PREFIX).ok_or_else(|| {
        FrameError::Protocol(format!("frame header must start with {HEADER_PREFIX:?}"))
    })?;
    let (ver_str, kind) = rest.split_once(' ').ok_or_else(|| {
        FrameError::Protocol("frame header missing space before frame kind".to_string())
    })?;
    let version: u32 = ver_str.parse().map_err(|_| {
        FrameError::Protocol("frame header version is not a valid unsigned integer".to_string())
    })?;
    if kind.is_empty() || !kind.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') {
        return Err(FrameError::Protocol(
            "frame header kind must be uppercase ASCII".to_string(),
        ));
    }
    Ok(FrameHeader {
        version,
        kind: kind.to_string(),
    })
}

/// Reads one length-prefixed frame: `<HEADER>\n<BYTE_LEN>\n<PAYLOAD>`.
///
/// Returns `Ok(None)` on clean EOF before a frame starts.
pub fn read_frame(
    reader: &mut impl BufRead,
    max_frame_bytes: usize,
) -> Result<Option<(FrameHeader, String)>, FrameError> {
    let Some(header_line) = read_bounded_line(reader, "frame")? else {
        return Ok(None);
    };
    let header = parse_frame_header(&header_line)?;
    let len_line = read_bounded_line(reader, "length")?
        .ok_or_else(|| FrameError::Protocol("stream ended before length header".to_string()))?;
    let len: usize = len_line.trim().parse().map_err(|_| {
        FrameError::Protocol("frame length header is not a valid byte count".to_string())
    })?;
    if len > max_frame_bytes {
        return Err(FrameError::Protocol(format!(
            "frame declares {len} bytes, over the {max_frame_bytes} byte cap"
        )));
    }
    // Memory follows the bytes that actually arrive, not the declared length.
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take(len as u64)
        .read_to_end(&mut buf)
        .map_err(|e| FrameError::Io(format!("reading frame payload: {e}")))?;
    if buf.len() != len {
        return Err(FrameError::Protocol(format!(
            "frame payload ended after {} of {len} bytes",
            buf.len()
        )));
    }
    // Secret-safe: never echo raw bytes on UTF-8 failure.
    let payload = String::from_utf8(buf)
        .map_err(|_| FrameError::Protocol("frame payload is not valid UTF-8".to_string()))?;
    Ok(Some((header, payload)))
}

/// Writes one length-prefixed frame and flushes the writer.
pub fn write_frame(
    writer: &mut impl Write,
    version: u32,
    kind: &str,
    payload: &str,
) -> std::io::Result<()> {
    write!(
        writer,
        "{HEADER_PREFIX}{version} {kind}\n{}\n",
        payload.len()
    )?;
    writer.write_all(payload.as_bytes())?;
    writer.flush()
}

fn format_string_array(items: &[&str]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&quote(item));
    }
    out.push(']');
    out
}

fn ready_payload(info: &ServerInfo<'_>) -> String {
    format!(
        "{{\"ok\":true,\"protocol\":{},\"version\":{},\"component\":{},\"component_version\":{},\"capabilities\":{},\"methods\":{}}}",
        quote(PROTOCOL_NAME),
        PROTOCOL_VERSION,
        quote(info.component),
        quote(info.component_version),
        format_string_array(info.capabilities),
        format_string_array(info.methods),
    )
}

fn version_mismatch_payload(requested_version: u32) -> String {
    let msg = format!(
        "unsupported stdio-rpc version {requested_version}; supported versions: [{PROTOCOL_VERSION}]"
    );
    format!(
        "{{\"ok\":false,\"status\":\"error\",\"code\":\"unsupported_version\",\"error\":{},\"supported_versions\":[{}],\"requested_version\":{}}}",
        quote(&msg),
        PROTOCOL_VERSION,
        requested_version
    )
}

fn ok_envelope(id: Option<&str>, result_raw_json: &str) -> String {
    let trimmed = result_raw_json.trim();
    let result_json = if trimmed.is_empty() { "{}" } else { trimmed };
    match id {
        Some(id) => format!(
            "{{\"ok\":true,\"id\":{},\"status\":\"ok\",\"result\":{}}}",
            quote(id),
            result_json
        ),
        None => format!("{{\"ok\":true,\"status\":\"ok\",\"result\":{result_json}}}"),
    }
}

fn err_envelope(id: Option<&str>, code: &str, message: &str) -> String {
    match id {
        Some(id) => format!(
            "{{\"ok\":false,\"id\":{},\"status\":\"error\",\"code\":{},\"error\":{}}}",
            quote(id),
            quote(code),
            quote(message)
        ),
        None => format!(
            "{{\"ok\":false,\"status\":\"error\",\"code\":{},\"error\":{}}}",
            quote(code),
            quote(message)
        ),
    }
}

/// Serves versioned framed stdio RPC requests over `stdin`/`stdout` until EOF.
pub fn serve_stdio<F>(info: &ServerInfo<'_>, max_frame_bytes: usize, handler: F) -> ExitCode
where
    F: FnMut(&RpcRequest) -> RpcOutcome,
{
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    serve_stream(&mut reader, &mut writer, info, max_frame_bytes, handler)
}

/// Stream-generic version of [`serve_stdio`] for deterministic unit testing.
pub fn serve_stream<R, W, F>(
    reader: &mut R,
    writer: &mut W,
    info: &ServerInfo<'_>,
    max_frame_bytes: usize,
    mut handler: F,
) -> ExitCode
where
    R: BufRead,
    W: Write,
    F: FnMut(&RpcRequest) -> RpcOutcome,
{
    // Step 1: Mandatory startup version handshake.
    let (header, payload) = match read_frame(reader, max_frame_bytes) {
        Ok(None) => return ExitCode::SUCCESS,
        Ok(Some(frame)) => frame,
        Err(err) => {
            let _ = write_frame(
                writer,
                PROTOCOL_VERSION,
                "ERR",
                &err_envelope(None, "framing_error", &err.to_string()),
            );
            return ExitCode::from(2);
        }
    };

    if header.kind != "HELLO" {
        let _ = write_frame(
            writer,
            PROTOCOL_VERSION,
            "ERR",
            &err_envelope(
                None,
                "handshake_required",
                "first frame must be a HELLO handshake",
            ),
        );
        return ExitCode::from(2);
    }

    if header.version != PROTOCOL_VERSION {
        let _ = write_frame(
            writer,
            PROTOCOL_VERSION,
            "ERR",
            &version_mismatch_payload(header.version),
        );
        return ExitCode::from(2);
    }

    match parse_hello_payload(&payload) {
        Ok(hello) => {
            if let Some(proto) = hello.protocol.as_deref()
                && proto != PROTOCOL_NAME
            {
                let _ = write_frame(
                    writer,
                    PROTOCOL_VERSION,
                    "ERR",
                    &err_envelope(
                        None,
                        "invalid_handshake",
                        "unsupported protocol name in HELLO handshake",
                    ),
                );
                return ExitCode::from(2);
            }
            if let Some(ver) = hello.version
                && ver != PROTOCOL_VERSION
            {
                let _ = write_frame(
                    writer,
                    PROTOCOL_VERSION,
                    "ERR",
                    &version_mismatch_payload(ver),
                );
                return ExitCode::from(2);
            }
        }
        Err(msg) => {
            let _ = write_frame(
                writer,
                PROTOCOL_VERSION,
                "ERR",
                &err_envelope(None, "invalid_handshake", &msg),
            );
            return ExitCode::from(2);
        }
    }

    if write_frame(writer, PROTOCOL_VERSION, "READY", &ready_payload(info)).is_err() {
        return ExitCode::from(2);
    }

    // Step 2: Request loop until clean EOF.
    loop {
        let (header, payload) = match read_frame(reader, max_frame_bytes) {
            Ok(None) => return ExitCode::SUCCESS,
            Ok(Some(frame)) => frame,
            Err(err) => {
                let _ = write_frame(
                    writer,
                    PROTOCOL_VERSION,
                    "ERR",
                    &err_envelope(None, "framing_error", &err.to_string()),
                );
                return ExitCode::from(2);
            }
        };

        if header.version != PROTOCOL_VERSION {
            let _ = write_frame(
                writer,
                PROTOCOL_VERSION,
                "ERR",
                &version_mismatch_payload(header.version),
            );
            return ExitCode::from(2);
        }

        if header.kind != "REQ" {
            let _ = write_frame(
                writer,
                PROTOCOL_VERSION,
                "ERR",
                &err_envelope(
                    None,
                    "invalid_request",
                    "expected REQ frame after handshake",
                ),
            );
            continue;
        }

        let request = match parse_rpc_request(&payload) {
            Ok(req) => req,
            Err(msg) => {
                if write_frame(
                    writer,
                    PROTOCOL_VERSION,
                    "ERR",
                    &err_envelope(None, "invalid_request", &msg),
                )
                .is_err()
                {
                    return ExitCode::from(2);
                }
                continue;
            }
        };

        let outcome = handler(&request);
        let write_result = match outcome {
            RpcOutcome::Ok(result_json) => write_frame(
                writer,
                PROTOCOL_VERSION,
                "OK",
                &ok_envelope(request.id.as_deref(), &result_json),
            ),
            RpcOutcome::Err { code, message } => write_frame(
                writer,
                PROTOCOL_VERSION,
                "ERR",
                &err_envelope(request.id.as_deref(), code, &message),
            ),
        };
        if write_result.is_err() {
            return ExitCode::from(2);
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal dependency-free strict JSON parser for Hello and RpcRequest.
// Never echoes raw input bytes in error messages (secret-safe).
// ---------------------------------------------------------------------------

struct HelloPayload {
    protocol: Option<String>,
    version: Option<u32>,
}

fn parse_hello_payload(input: &str) -> Result<HelloPayload, String> {
    let mut parser = JsonParser::new(input);
    let obj = parser.parse_object()?;
    parser.expect_eof()?;
    let mut protocol = None;
    let mut version = None;
    for (k, v) in obj {
        match k.as_str() {
            "protocol" => match v {
                JsonValue::String(s) => protocol = Some(s),
                _ => return Err("HELLO field \"protocol\" must be a string".to_string()),
            },
            "version" => match v {
                JsonValue::Number(n) => {
                    let parsed = n
                        .parse::<u32>()
                        .map_err(|_| "HELLO field \"version\" must be an unsigned integer")?;
                    version = Some(parsed);
                }
                _ => return Err("HELLO field \"version\" must be a number".to_string()),
            },
            _ => {}
        }
    }
    Ok(HelloPayload { protocol, version })
}

/// Parses an RPC request JSON object.
pub fn parse_rpc_request(input: &str) -> Result<RpcRequest, String> {
    let mut parser = JsonParser::new(input);
    let obj = parser.parse_object()?;
    parser.expect_eof()?;
    let mut id = None;
    let mut method = None;
    let mut args = Vec::new();
    let mut stdin = None;
    let mut stdin_base64 = None;
    let mut cwd = None;

    for (k, v) in obj {
        match k.as_str() {
            "id" => match v {
                JsonValue::String(s) => id = Some(s),
                JsonValue::Number(n) => id = Some(n),
                JsonValue::Null => {}
                _ => return Err("request field \"id\" must be a string or number".to_string()),
            },
            "method" => match v {
                JsonValue::String(s) if !s.trim().is_empty() => method = Some(s),
                _ => return Err("request field \"method\" must be a non-empty string".to_string()),
            },
            "args" => match v {
                JsonValue::Array(items) => {
                    for item in items {
                        match item {
                            JsonValue::String(s) => args.push(s),
                            _ => {
                                return Err(
                                    "request field \"args\" must contain only strings".to_string()
                                );
                            }
                        }
                    }
                }
                JsonValue::Null => {}
                _ => return Err("request field \"args\" must be an array of strings".to_string()),
            },
            "stdin" => match v {
                JsonValue::String(s) => stdin = Some(s),
                JsonValue::Null => {}
                _ => return Err("request field \"stdin\" must be a string".to_string()),
            },
            "stdin_base64" => match v {
                JsonValue::String(s) => stdin_base64 = Some(s),
                JsonValue::Null => {}
                _ => return Err("request field \"stdin_base64\" must be a string".to_string()),
            },
            "cwd" => match v {
                JsonValue::String(s) => cwd = Some(s),
                JsonValue::Null => {}
                _ => return Err("request field \"cwd\" must be a string".to_string()),
            },
            _ => {}
        }
    }

    let method =
        method.ok_or_else(|| "request is missing required \"method\" string field".to_string())?;
    Ok(RpcRequest {
        id,
        method,
        args,
        stdin,
        stdin_base64,
        cwd,
    })
}

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool,
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object,
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect_eof(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err("unexpected trailing tokens in JSON payload".to_string())
        }
    }

    fn parse_object(&mut self) -> Result<Vec<(String, JsonValue)>, String> {
        self.skip_ws();
        if self.peek() != Some(b'{') {
            return Err("JSON payload must be an object".to_string());
        }
        self.pos += 1;
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(entries);
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':' after object key".to_string());
            }
            self.pos += 1;
            let value = self.parse_value(0)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(entries);
                }
                _ => return Err("expected ',' or '}' in JSON object".to_string()),
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > 64 {
            return Err("JSON nesting depth exceeded".to_string());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b'{') => self.parse_object().map(|_| JsonValue::Object),
            Some(b'[') => self.parse_array(depth + 1).map(JsonValue::Array),
            Some(b't') => self.expect_literal(b"true").map(|()| JsonValue::Bool),
            Some(b'f') => self.expect_literal(b"false").map(|()| JsonValue::Bool),
            Some(b'n') => self.expect_literal(b"null").map(|()| JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number().map(JsonValue::Number),
            _ => Err("unexpected token in JSON payload".to_string()),
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Vec<JsonValue>, String> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(items);
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(items);
                }
                _ => return Err("expected ',' or ']' in JSON array".to_string()),
            }
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("invalid JSON literal".to_string())
        }
    }

    fn parse_number(&mut self) -> Result<String, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') = self.peek() {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid JSON number".to_string())?;
        if s.is_empty() || s == "-" {
            return Err("invalid JSON number".to_string());
        }
        Ok(s.to_string())
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected JSON string".to_string());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated string escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err("invalid UTF-16 surrogate pair in string".to_string());
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid UTF-16 low surrogate in string".to_string());
                            }
                            let combined = 0x10000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            let ch = char::from_u32(combined)
                                .ok_or_else(|| "invalid unicode scalar in string".to_string())?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(u32::from(code))
                                .ok_or_else(|| "invalid unicode scalar in string".to_string())?;
                            out.push(ch);
                        }
                    }
                    _ => return Err("unknown escape sequence in JSON string".to_string()),
                }
            } else if b < 0x20 {
                return Err("unescaped control character in JSON string".to_string());
            } else {
                // Advance one UTF-8 character safely.
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid UTF-8 in JSON string".to_string())?;
                let ch = rest
                    .chars()
                    .next()
                    .ok_or_else(|| "unterminated JSON string".to_string())?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".to_string())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| "truncated \\u escape in JSON string".to_string())?;
        self.pos += 4;
        let hex = std::str::from_utf8(slice)
            .map_err(|_| "invalid \\u escape in JSON string".to_string())?;
        u16::from_str_radix(hex, 16).map_err(|_| "invalid hex in \\u escape".to_string())
    }
}

/// Decodes standard RFC 4648 base64 (ignoring ASCII whitespace).
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        vals.push(b);
    }
    if !vals.len().is_multiple_of(4) {
        return Err("stdin_base64 length must be a multiple of 4".to_string());
    }
    let mut out = Vec::with_capacity((vals.len() / 4) * 3);
    for chunk in vals.as_chunks::<4>().0 {
        let mut buf = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                pad += 1;
                buf[i] = 0;
            } else if pad > 0 {
                return Err("stdin_base64 has non-padding byte after '='".to_string());
            } else {
                buf[i] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return Err("stdin_base64 contains invalid character".to_string()),
                };
            }
        }
        if pad > 2 {
            return Err("stdin_base64 has invalid padding".to_string());
        }
        out.push((buf[0] << 2) | (buf[1] >> 4));
        if pad < 2 {
            out.push((buf[1] << 4) | (buf[2] >> 2));
        }
        if pad == 0 {
            out.push((buf[2] << 6) | buf[3]);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_frame(version: u32, kind: &str, payload: &str) -> Vec<u8> {
        let mut out = Vec::new();
        write_frame(&mut out, version, kind, payload).unwrap();
        out
    }

    fn info() -> ServerInfo<'static> {
        ServerInfo {
            component: "test-comp",
            component_version: "0.2.5",
            capabilities: &["framed-rpc"],
            methods: &["ping", "echo"],
        }
    }

    #[test]
    fn handshake_and_request_response_round_trip() {
        let mut input = Vec::new();
        input.extend(make_frame(
            1,
            "HELLO",
            r#"{"protocol":"dc-stdio-rpc","version":1,"client":"unit-test"}"#,
        ));
        input.extend(make_frame(
            1,
            "REQ",
            r#"{"id":"req-1","method":"echo","args":["line1\nline2","quote\"here"],"stdin":"hello"}"#,
        ));

        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        let code = serve_stream(&mut reader, &mut output, &info(), 1024 * 1024, |req| {
            assert_eq!(req.id.as_deref(), Some("req-1"));
            assert_eq!(req.method, "echo");
            assert_eq!(req.args, vec!["line1\nline2", "quote\"here"]);
            assert_eq!(req.stdin.as_deref(), Some("hello"));
            RpcOutcome::Ok(r#"{"ok":true,"pong":1}"#.to_string())
        });
        assert_eq!(code, ExitCode::SUCCESS);

        let mut resp_reader = Cursor::new(output);
        let (h1, p1) = read_frame(&mut resp_reader, 1024 * 1024).unwrap().unwrap();
        assert_eq!(h1.version, 1);
        assert_eq!(h1.kind, "READY");
        assert!(p1.contains("\"component\":\"test-comp\""));
        assert!(p1.contains("\"version\":1"));

        let (h2, p2) = read_frame(&mut resp_reader, 1024 * 1024).unwrap().unwrap();
        assert_eq!(h2.version, 1);
        assert_eq!(h2.kind, "OK");
        assert!(p2.contains("\"id\":\"req-1\""));
        assert!(p2.contains("\"result\":{\"ok\":true,\"pong\":1}"));
    }

    #[test]
    fn unsupported_framing_version_returns_structured_negotiation_error() {
        let input = make_frame(99, "HELLO", r#"{"protocol":"dc-stdio-rpc","version":99}"#);
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        let code = serve_stream(&mut reader, &mut output, &info(), 1024 * 1024, |_| {
            panic!("handler must not run on version mismatch")
        });
        assert_eq!(code, ExitCode::from(2));

        let mut resp_reader = Cursor::new(output);
        let (h, p) = read_frame(&mut resp_reader, 1024 * 1024).unwrap().unwrap();
        assert_eq!(h.version, 1);
        assert_eq!(h.kind, "ERR");
        assert!(p.contains("\"code\":\"unsupported_version\""), "{p}");
        assert!(p.contains("\"supported_versions\":[1]"), "{p}");
        assert!(p.contains("\"requested_version\":99"), "{p}");
    }

    #[test]
    fn missing_handshake_is_refused() {
        let input = make_frame(1, "REQ", r#"{"method":"ping"}"#);
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        let code = serve_stream(&mut reader, &mut output, &info(), 1024 * 1024, |_| {
            panic!("handler must not run before handshake")
        });
        assert_eq!(code, ExitCode::from(2));

        let mut resp_reader = Cursor::new(output);
        let (h, p) = read_frame(&mut resp_reader, 1024 * 1024).unwrap().unwrap();
        assert_eq!(h.kind, "ERR");
        assert!(p.contains("\"code\":\"handshake_required\""), "{p}");
    }

    #[test]
    fn oversized_frame_is_refused_without_allocating_declared_length() {
        let mut reader = Cursor::new(b"DC-RPC/1 HELLO\n9999999999\n".to_vec());
        let err = read_frame(&mut reader, 1024).unwrap_err();
        assert!(err.to_string().contains("over the 1024 byte cap"));
    }

    #[test]
    fn non_utf8_payload_error_does_not_echo_secret_bytes() {
        let mut raw = b"DC-RPC/1 REQ\n15\n".to_vec();
        raw.extend_from_slice(b"secret-\xff-token!");
        let mut reader = Cursor::new(raw);
        let err = read_frame(&mut reader, 1024).unwrap_err();
        assert!(!err.to_string().contains("secret"));
        assert!(!err.to_string().contains("token"));
    }

    #[test]
    fn base64_stdin_decodes_raw_bytes() {
        let req = parse_rpc_request(r#"{"method":"check","stdin_base64":"YWJj/w=="}"#).unwrap();
        assert_eq!(req.stdin_bytes().unwrap(), vec![b'a', b'b', b'c', 0xff]);
    }
}
