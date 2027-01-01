//! MCP 2.0's modern transport: one self-contained HTTP POST per exchange.
//!
//! # Why this transport exists at all
//!
//! Protocol revision `2026-07-28` is not reachable over stdio. The `initialize`
//! handshake tops out at `2025-11-25` — verified in the reference SDK, whose
//! `HANDSHAKE_PROTOCOL_VERSIONS` deliberately excludes the modern revision
//! because it does not use a handshake at all. A modern request carries its own
//! protocol version, client info and capabilities in `_meta` and is answered in
//! the same exchange: no session id, no negotiation, nothing retained between
//! requests.
//!
//! `ttlMs` / `cacheScope` are written by the shared dispatcher, not here: they
//! are required fields of `ListToolsResult` and `DiscoverResult` in this
//! revision. What is true of this transport is that they are always *read* —
//! the Python server sets them correctly and every version its handshake can
//! negotiate sieves them back out, so a client that reaches them is a client
//! that got here.
//!
//! # Dispatch is shared
//!
//! Everything below the envelope is [`crate::mcp::handle_method`] — the same
//! function stdio calls, which in turn is the same `dispatch` the socket
//! protocol calls. This module owns the HTTP envelope and nothing else. Three
//! transports, one answer.
//!
//! # Read-only pages
//!
//! Two exact paths answer `GET`: [`MAP_PREVIEW_PATH`] and [`CODE_GRAPH_PATH`].
//! They return the already-built repo map / code graph rendered by
//! `devmap_query::host`, for the repository [`StoreSlot::open_for_call`]
//! resolves (using an optional `repo_path` query parameter on shared
//! multi-workspace servers, with pinned servers still enforcing their pin).
//! Every other request, `GET /` included, is still the `405` below. See
//! [`origin_is_acceptable`] for why a GET needs more than the POST path did.
//!
//! # Binding
//!
//! Loopback by default, and the bind address is the caller's to choose. A code
//! index is a map of a private repository; serving it on a routable interface
//! publishes that map to the network. [`serve_http`] does not stop a caller from
//! binding elsewhere — that is a deployment decision — but it refuses
//! cross-origin browser requests regardless, because those are the ones the user
//! never intended to make.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{header, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};

use crate::admission::Admission;
use crate::mcp::{
    handle_method, is_accepted_notification, StoreSlot, META_PROTOCOL_VERSION,
    MODERN_PROTOCOL_VERSIONS,
};
// The codes are the shared ones. `-32020` and `-32022` are allocated by the
// specification out of a range it reserves for itself, so they belong with the
// rest of the taxonomy rather than in whichever module happened to need them
// first; a private copy here would be a second declaration of a number that only
// works if there is exactly one of it.
use crate::mcp::codes::{
    HEADER_MISMATCH, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND,
    PARSE_ERROR, UNSUPPORTED_PROTOCOL_VERSION,
};

/// Largest request body accepted, in bytes.
///
/// The same 1 MB the other two transports allow, for the same reason: `preview`
/// carries file content. Enforced against `Content-Length` *and* while
/// streaming, because a chunked request can claim nothing and send everything.
const MAX_BODY_BYTES: u64 = 1024 * 1024;

/// Ceiling on one exchange, end to end.
///
/// Longer than the 30s tool-call budget inside `handle_method` so that a call
/// which times out internally still gets to report that as a tool error, rather
/// than having the connection cut from under it and the agent left with a
/// transport failure it cannot interpret.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(45);

/// How long a connection may stay idle before being dropped.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the body of one request may take to arrive.
///
/// `header_read_timeout` bounds the *headers*; nothing bounded the body, so
/// `Content-Length: 4096` followed by four bytes and silence held a connection
/// — and one of the ceiling's permits — forever. Generous against a real
/// client on a loopback socket, and a megabyte that has not arrived in ten
/// seconds is an abandoned connection rather than a slow one.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Ceiling on connections served at once.
///
/// The same 64 the socket transport allows, for the same reason it states: an
/// accepted connection may buffer up to [`MAX_BODY_BYTES`] before any
/// validation runs, so a flood of them converts directly into task memory
/// nothing bounds. This transport had no ceiling at all — one `tokio::spawn`
/// per accept, for as many accepts as the kernel would give it.
const MAX_CONCURRENT_HTTP_CONNECTIONS: usize = 64;

/// How long the shed response has to reach a peer before it is abandoned.
///
/// The shed path exists to keep the accept loop honest, so it must not become
/// its own way to hold a connection: it writes a fixed answer and closes, reads
/// no body, touches no store, and gives up if even that cannot be delivered.
const SHED_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a client is asked to wait before trying again, in seconds.
///
/// A number, not a date: a client's clock is not ours to trust, and the value
/// only has to be long enough that a retrying herd does not arrive together.
const RETRY_AFTER_SECS: u64 = 1;

/// The one media type this endpoint reads and writes.
const JSON_MEDIA_TYPE: &str = "application/json";

/// Headers the revision requires a client to mirror out of the request body.
///
/// Lower-case because `Request::headers` is looked up case-insensitively but
/// these strings are also what the refusal messages name, and a client reading
/// "add MCP-Protocol-Version" should be able to search the spec for it.
const PROTOCOL_VERSION_HEADER: &str = "MCP-Protocol-Version";
const METHOD_HEADER: &str = "Mcp-Method";
const NAME_HEADER: &str = "Mcp-Name";

/// `-32021 MissingRequiredClientCapability`, named so [`status_for`] can map it.
///
/// This server never emits it — it needs no client capability to answer any of
/// its tools, and emitting it would name a requirement that does not exist. It
/// is in the table because the table is a mapping from *the specification's*
/// codes to statuses, and a code missing from it would fall through to `500`,
/// which is the wrong answer to give about a request the client could fix.
const MISSING_REQUIRED_CLIENT_CAPABILITY: i64 = -32021;

/// JSON-RPC error code to HTTP status.
///
/// Mirrors the reference SDK's `ERROR_CODE_HTTP_STATUS`. The spec makes the
/// `400`/`404` mapping a MUST, which is why this is a table rather than a blanket
/// `200 with an error body`: a client distinguishes "this server does not have
/// that method" from "that method failed" by status, and collapsing both to 200
/// makes an unimplemented method look like a broken one.
fn status_for(code: i64) -> StatusCode {
    match code {
        PARSE_ERROR
        | INVALID_REQUEST
        | INVALID_PARAMS
        | HEADER_MISMATCH
        | MISSING_REQUIRED_CLIENT_CAPABILITY
        | UNSUPPORTED_PROTOCOL_VERSION => StatusCode::BAD_REQUEST,
        METHOD_NOT_FOUND => StatusCode::NOT_FOUND,
        // -32603 and anything unrecognised: the request was well-formed and the
        // server failed to answer it, which is a 500 and not the client's fault.
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The answer to a connection there is no permit for.
///
/// Shedding is a *response*, not a dropped accept, and that is the whole
/// choice here. Pausing the accept loop — which is what the socket transport
/// does, correctly, for a local peer on a Unix socket — pushes excess
/// connections into the kernel listen backlog, and an overrun backlog resets
/// them. To an HTTP client a reset on connect and a reset on read are
/// indistinguishable from a dead server: there is nothing in either to act on,
/// so every client retries blind, at whatever interval it happens to use. A
/// `503` carrying `Retry-After` is a thing an HTTP client already knows how to
/// obey, and it says which of the two possible facts is true — "busy now" and
/// not "gone".
///
/// Written by hand rather than through hyper because the point is to answer
/// without building a connection to answer over: no header parsing, no body
/// read, no service, no store handle.
fn shed_response() -> Vec<u8> {
    let body = serde_json::to_vec(&rpc_error_body(
        None,
        INTERNAL_ERROR,
        format!(
            "this server is already serving its ceiling of \
{MAX_CONCURRENT_HTTP_CONNECTIONS} concurrent connections and shed this one; \
retry in {RETRY_AFTER_SECS}s"
        ),
    ))
    .unwrap_or_else(|_| b"{}".to_vec());
    let mut response = format!(
        "HTTP/1.1 503 Service Unavailable\r\n\
Content-Type: application/json\r\n\
Content-Length: {}\r\n\
Retry-After: {RETRY_AFTER_SECS}\r\n\
X-Content-Type-Options: nosniff\r\n\
Connection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(&body);
    response
}

/// The read-only repo map page.
pub const MAP_PREVIEW_PATH: &str = "/map_preview.html";
/// The read-only code graph page.
pub const CODE_GRAPH_PATH: &str = "/code_graph.html";

/// Policy on the HTML pages. The page needs its own inline script and style and
/// nothing else: no network (`connect-src 'none'`), no framing, no forms, no
/// `<base>`. A hostile name that somehow became markup still could not call out.
const PAGE_CSP: &str =
    "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
img-src data:; connect-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'";

fn page_response(
    status: StatusCode,
    content_type: &'static str,
    body: String,
) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_SECURITY_POLICY, PAGE_CSP)
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

/// Fixed LRU capacity for rendered live preview HTML pages.
const PAGE_CACHE_CAPACITY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PageCacheKey {
    repo_root: PathBuf,
    generation_id: u32,
    path: &'static str,
}

/// Small bounded LRU cache for live-rendered `/map_preview.html` and
/// `/code_graph.html` payloads, keyed by `(repo_root, generation_id, path)`.
#[derive(Debug)]
struct PageRenderCache {
    capacity: usize,
    entries: VecDeque<(PageCacheKey, String)>,
}

impl PageRenderCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: VecDeque::with_capacity(capacity.max(1)),
        }
    }

    fn get(&mut self, key: &PageCacheKey) -> Option<String> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let html = entry.1.clone();
        self.entries.push_back(entry);
        Some(html)
    }

    fn insert(&mut self, key: PageCacheKey, html: String) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back((key, html));
    }
}

fn render_live_page_from_store(
    live_store: &devmap_store::Store,
    repo_root: &std::path::Path,
    generation_id: u32,
    path: &'static str,
) -> Result<Option<String>, (StatusCode, String)> {
    let Some(analysis) = live_store
        .latest_analysis()
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
    else {
        return Ok(None);
    };
    let extractions = live_store
        .latest_extractions()
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let edges = live_store
        .latest_edges(0.0)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
        .into_iter()
        .map(devmap_query::resolved_edge_from_stored)
        .collect::<anyhow::Result<Vec<_>>>()
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let status = live_store
        .status("http")
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let head_sha = live_store
        .latest_generation_head()
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
        .unwrap_or_else(|| devmap_store::UNAVAILABLE_HEAD.to_string());
    let freshness = devmap_query::FreshnessInfo {
        head_sha,
        generation_id,
        pending_count: status.pending_count,
        stamped: devmap_query::StampedFreshness::default(),
    };
    if path == MAP_PREVIEW_PATH {
        let (_manifest, json_str) = devmap_query::generate_manifest_with_edges(
            &extractions,
            &analysis,
            freshness,
            &edges,
            Some(repo_root),
        );
        let map: Value = serde_json::from_str(&json_str)
            .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
        let fingerprint = devmap_query::fingerprint_for(&map);
        Ok(Some(devmap_query::render_map_preview_html(
            &map,
            &fingerprint,
        )))
    } else {
        let root_str = repo_root.to_string_lossy();
        let graph = devmap_query::build_code_graph_value(
            &extractions,
            &analysis,
            &edges,
            &freshness,
            Some(root_str.as_ref()),
        )
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
        Ok(Some(devmap_query::viz::render_html(
            &graph,
            &devmap_query::viz::VizOptions::default(),
        )))
    }
}

/// Plain-text media type for preview page error responses.
const PAGE_TEXT_MEDIA_TYPE: &str = "text/plain; charset=utf-8";

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_query_value(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == 0 {
            return Err("invalid percent-encoding in repo_path query parameter".to_string());
        }
        if byte == b'%' {
            if i + 2 >= bytes.len() {
                return Err("invalid percent-encoding in repo_path query parameter".to_string());
            }
            let (Some(hi), Some(lo)) = (
                decode_hex_nibble(bytes[i + 1]),
                decode_hex_nibble(bytes[i + 2]),
            ) else {
                return Err("invalid percent-encoding in repo_path query parameter".to_string());
            };
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return Err("invalid percent-encoding in repo_path query parameter".to_string());
            }
            out.push(decoded);
            i += 3;
            continue;
        }
        out.push(byte);
        i += 1;
    }
    String::from_utf8(out)
        .map_err(|_| "invalid UTF-8 in percent-decoded repo_path query parameter".to_string())
}

/// Extract an optional `repo_path` query parameter from a preview page URI.
///
/// Unrelated query parameters are ignored. Returns `Err(message)` when
/// `repo_path` repeats, is empty, or contains invalid percent-encoding or UTF-8.
fn parse_repo_path_query(query: Option<&str>) -> Result<Option<String>, String> {
    let Some(query) = query else {
        return Ok(None);
    };
    let mut found: Option<String> = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (pair, None),
        };
        if key != "repo_path" {
            continue;
        }
        if found.is_some() {
            return Err("duplicate repo_path query parameter".to_string());
        }
        let decoded = percent_decode_query_value(value.unwrap_or(""))?;
        if decoded.is_empty() {
            return Err("repo_path query parameter must not be empty".to_string());
        }
        found = Some(decoded);
    }
    Ok(found)
}

/// Render one of the read-only pages for the repository the slot resolves.
///
/// The repository and live store come from [`StoreSlot::open_for_call`], the
/// same resolution an MCP call uses (honouring optional `repo_path` and
/// enforcing any server pin), so this cannot reach a repository the slot would
/// not answer for. When a committed SQLite generation exists, the page is
/// rendered directly from the live store and cached by
/// `(repo_root, generation_id, path)`. Only when no store generation exists
/// does this fall back to [`devmap_query::host::FilesystemArtifactProvider`].
async fn serve_page(
    store: Arc<StoreSlot>,
    cache: Arc<Mutex<PageRenderCache>>,
    path: &'static str,
    repo_path: Option<String>,
) -> Response<Full<Bytes>> {
    use devmap_query::host::{ArtifactError, ArtifactProvider, FilesystemArtifactProvider};
    let rendered = tokio::time::timeout(
        EXCHANGE_TIMEOUT,
        tokio::task::spawn_blocking(move || -> Result<String, (StatusCode, String)> {
            let (live_store, repo) = store
                .open_for_call(repo_path.as_deref())
                .map_err(|message| (StatusCode::NOT_FOUND, message))?;
            let generation_id = live_store
                .latest_generation_id()
                .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
            if let Some(gen_id) = generation_id {
                let key = PageCacheKey {
                    repo_root: repo.root.clone(),
                    generation_id: gen_id,
                    path,
                };
                if let Some(cached) = crate::lock_recover(&cache).get(&key) {
                    return Ok(cached);
                }
                if let Some(html) =
                    render_live_page_from_store(&live_store, &repo.root, gen_id, path)?
                {
                    crate::lock_recover(&cache).insert(key, html.clone());
                    return Ok(html);
                }
            }
            let provider = FilesystemArtifactProvider::for_repo(repo.root);
            let html = if path == MAP_PREVIEW_PATH {
                provider.repo_map_html()
            } else {
                provider.code_graph_html(&devmap_query::viz::VizOptions::default())
            };
            html.map_err(|error| match error {
                ArtifactError::Missing { .. } => (
                    StatusCode::NOT_FOUND,
                    format!("{error}. Build it with `devmap build --manifest`."),
                ),
                other => (StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
            })
        }),
    )
    .await;
    match rendered {
        Ok(Ok(Ok(html))) => page_response(StatusCode::OK, "text/html; charset=utf-8", html),
        Ok(Ok(Err((status, message)))) => page_response(status, PAGE_TEXT_MEDIA_TYPE, message),
        Ok(Err(_)) => page_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            PAGE_TEXT_MEDIA_TYPE,
            "the page renderer stopped unexpectedly".to_string(),
        ),
        Err(_) => page_response(
            StatusCode::GATEWAY_TIMEOUT,
            PAGE_TEXT_MEDIA_TYPE,
            format!(
                "rendering exceeded {}s and was abandoned",
                EXCHANGE_TIMEOUT.as_secs()
            ),
        ),
    }
}

fn json_response(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| {
        // Serializing a Value we just built cannot fail in practice; if it
        // somehow does, a fixed valid error body is better than a panic that
        // drops the connection with no explanation.
        br#"{"jsonrpc":"2.0","error":{"code":-32603,"message":"response serialization failed"}}"#
            .to_vec()
    });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, JSON_MEDIA_TYPE)
        // This endpoint is not for browsers. Saying so explicitly stops a page
        // from reading a response it managed to send.
        .header("X-Content-Type-Options", "nosniff")
        .body(Full::new(Bytes::from(bytes)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::from_static(b"{}"))))
}

/// `202 Accepted`, empty, which is the whole of a notification's answer.
///
/// "If the server accepts it, the server MUST return HTTP status code
/// `202 Accepted` with no body." A JSON-RPC frame here would carry `id: null`
/// for a message that has no id, and the revision states the id "MUST NOT be
/// `null`" — a response the client is required to reject, for a message it was
/// never going to correlate.
fn accepted() -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .header("X-Content-Type-Options", "nosniff")
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

/// Bound and sanitise a method name before it is placed in a refusal.
///
/// The body limit is 1 MiB, so the method can be almost that large. Echoing it
/// whole would hand that cost back to the client, and a raw control character
/// has no place in a message a log line will print.
fn refusal_method(method: &str) -> String {
    const MAX_CHARS: usize = 64;
    let mut shown = String::new();
    for ch in method.chars().take(MAX_CHARS) {
        if ch.is_control() {
            shown.push('\u{FFFD}');
        } else {
            shown.push(ch);
        }
    }
    if method.chars().nth(MAX_CHARS).is_some() {
        shown.push('\u{2026}');
    }
    shown
}

fn rpc_error_body(id: Option<Value>, code: i64, message: impl Into<String>) -> Value {
    debug_assert!(
        !crate::mcp::codes::is_reserved_and_undefined(code),
        "code {code} is in the range the MCP specification reserves for itself and is not \
one of the codes it defines"
    );
    let error = json!({"code": code, "message": message.into()});
    match id {
        Some(id) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": error
        }),
        None => json!({
            "jsonrpc": "2.0",
            "error": error
        }),
    }
}

/// Refuse a request whose `Origin` names a site.
///
/// DNS-rebinding is the attack this closes: a page the user is browsing resolves
/// a hostname to 127.0.0.1 and then POSTs to this port from JavaScript, reading
/// the user's private code graph. A local MCP endpoint has no browser client, so
/// any request carrying a site `Origin` is one the user did not intend.
///
/// Absent origins pass — that is the non-browser client this exists for.
/// **`null` also passes, and `null` is not only a non-browser client:** a
/// sandboxed iframe, a `data:` URL and a `file://` page all send `Origin: null`,
/// so this check alone does not keep a browser out. Three other properties do,
/// and because the safety rests on their conjunction rather than on this
/// function, `a_browser_cannot_reach_this_endpoint_even_with_a_null_origin`
/// pins them:
///
/// 1. **POST only, and `application/json` only.** Those two together are what
///    make the request non-simple, so a browser must preflight with `OPTIONS`,
///    which is answered `405` — the real request never leaves the browser. The
///    method alone is not enough: a POST with `Content-Type: text/plain` is a
///    simple request and is sent without a preflight, which is why
///    [`content_type_is_json`] is load-bearing rather than tidy.
/// 2. **No CORS headers, ever.** Without `Access-Control-Allow-Origin` the
///    response is unreadable cross-origin even where a request does go out.
/// 3. **`Host` must not name a routable host on a loopback listener**
///    ([`host_is_acceptable`]) — the rebinding case that reaches here with
///    `Origin: null`.
///
/// Adding an `OPTIONS` handler, any `Access-Control-Allow-*` header, or a
/// relaxation of the content type would therefore reopen the hole this closes,
/// which is exactly what that test fails on.
///
/// # The two read-only GET pages
///
/// A `GET` is a CORS-*simple* request, so property 1 does **not** hold for
/// [`MAP_PREVIEW_PATH`] and [`CODE_GRAPH_PATH`]: a hostile page can send one
/// without a preflight. What keeps it from reading the answer is the rest:
///
/// * **No CORS headers, ever** (property 2): a cross-origin `fetch` gets an
///   opaque response.
/// * **`Host` check** (property 3): a rebound `evil.example` resolving to the
///   loopback listener is refused before routing, which is the only way a page
///   could become same-origin with this server.
/// * **`Origin` check**: this function runs before routing, so any request
///   carrying a site `Origin` is refused, whichever path and verb. That includes
///   the served page's own origin, so the page can never `POST` to MCP.
/// * **Response hardening**, new with these pages: a `Content-Security-Policy`
///   with `default-src 'none'` and `connect-src 'none'` (the page, and anything
///   injected into it, can fetch nothing), `frame-ancestors 'none'` and
///   `X-Frame-Options: DENY` (no embedding), `nosniff`, `Cache-Control:
///   no-store` and `Referrer-Policy: no-referrer`.
///
/// Nothing here widens the bind address, the repository set (the slot's own
/// resolution) or the write surface (there is none).
fn origin_is_acceptable(request: &Request<Incoming>) -> bool {
    match request.headers().get(header::ORIGIN) {
        None => true,
        Some(origin) => matches!(origin.to_str(), Ok("null")),
    }
}

/// Refuse a request that reached a loopback listener under a routable name.
///
/// The second line against DNS rebinding, and the one that catches what
/// [`origin_is_acceptable`] cannot: a sandboxed iframe, a `data:` URL and a
/// `file://` page all send `Origin: null`, which that function accepts by
/// design. A page that resolved `evil.example` to 127.0.0.1 still has to send
/// `Host: evil.example`, and nothing can legitimately reach a loopback socket
/// under a public name — the name does not resolve to 127.0.0.1 for anyone whose
/// resolver has not been steered.
///
/// Scoped to loopback listeners on purpose. The module's contract is that the
/// bind address is the caller's to choose, and a deployment that binds a
/// routable interface has a real hostname that must keep working; refusing every
/// unfamiliar `Host` would break it for a threat it does not have.
///
/// IP literals pass. Rebinding needs a *name* for the browser to resolve, and a
/// caller that already knows the socket address is not being steered to it.
fn host_is_acceptable(request: &Request<Incoming>, local: Option<SocketAddr>) -> bool {
    if !local.is_some_and(|addr| addr.ip().is_loopback()) {
        return true;
    }
    let Some(host) = request.headers().get(header::HOST) else {
        // HTTP/1.1 requires a Host; hyper rejects a request without one before
        // this point, and HTTP/2 synthesises it from `:authority`. Absent here
        // means there is nothing to steer, so there is nothing to refuse.
        return true;
    };
    let Ok(host) = host.to_str() else {
        return false;
    };
    let name = strip_port(host);
    name.parse::<std::net::IpAddr>().is_ok()
        || name.eq_ignore_ascii_case("localhost")
        || name.to_ascii_lowercase().ends_with(".localhost")
}

/// The host portion of an authority, with the port and any IPv6 brackets gone.
fn strip_port(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        // `[::1]:8080` — the colons inside the brackets are the address.
        return rest.split(']').next().unwrap_or(rest);
    }
    match authority.rsplit_once(':') {
        Some((host, _)) => host,
        None => authority,
    }
}

/// Whether the body's media type is the one this endpoint reads.
///
/// Enforcing this is half of what keeps a browser out, and the half the module
/// header claims without checking. A POST with `Content-Type: text/plain` is a
/// CORS-*simple* request: no preflight, so it is never stopped by the `OPTIONS`
/// refusal, and `Origin: null` from a sandboxed page reaches the handler and
/// runs. Requiring `application/json` is what makes every browser request
/// non-simple and therefore preflighted — and the preflight is answered `405`.
///
/// Absent counts as wrong. A `fetch` with a typeless `Blob` body sends no
/// `Content-Type` at all, so treating "absent" as "probably JSON" would leave
/// the same hole open under a different shape.
fn content_type_is_json(request: &Request<Incoming>) -> bool {
    request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let essence = value.split(';').next().unwrap_or("").trim();
            essence.eq_ignore_ascii_case(JSON_MEDIA_TYPE)
        })
}

/// Whether the client said it can read what this endpoint sends.
///
/// This transport answers with `application/json` and has no SSE stream, so a
/// client whose `Accept` excludes JSON would be handed a body it declared it
/// could not parse. An absent header is `*/*` per RFC 9110 and passes.
///
/// The most specific matching range decides, and `q=0` on it is a refusal rather
/// than a match — a client that writes `application/json;q=0` has said the one
/// thing this endpoint produces is unacceptable, and answering anyway would be
/// reading its header as decoration.
fn accepts_json(request: &Request<Incoming>) -> bool {
    let Some(accept) = request.headers().get(header::ACCEPT) else {
        return true;
    };
    let Ok(accept) = accept.to_str() else {
        return false;
    };
    if accept.trim().is_empty() {
        return true;
    }
    // (specificity, quality) of the best match so far. Specificity: 2 for
    // `application/json`, 1 for `application/*`, 0 for `*/*`.
    let mut best: Option<(u8, f32)> = None;
    for range in accept.split(',') {
        let mut parts = range.split(';');
        let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let specificity = match essence.as_str() {
            JSON_MEDIA_TYPE => 2,
            "application/*" => 1,
            "*/*" => 0,
            _ => continue,
        };
        let quality = parts
            .filter_map(|parameter| {
                let (key, value) = parameter.split_once('=')?;
                key.trim().eq_ignore_ascii_case("q").then_some(value)
            })
            .next()
            .and_then(|value| value.trim().parse::<f32>().ok())
            .unwrap_or(1.0);
        if best.is_none_or(|(seen, _)| specificity > seen) {
            best = Some((specificity, quality));
        }
    }
    match best {
        Some((_, quality)) => quality > 0.0,
        None => false,
    }
}

/// Decode the `=?base64?…?=` sentinel a client uses for a header value that
/// cannot be written as plain ASCII.
///
/// Needed for correctness, not completeness. `Mcp-Name` mirrors `params.name`,
/// which is whatever the model asked for: a call to `devmap_søk` forces a
/// conforming client to encode the header, and a server that compared the
/// encoded form to the raw body value would answer `HeaderMismatch` for a
/// request whose only fault is that the tool does not exist. Wrong error, wrong
/// recovery.
///
/// Returns `None` for a malformed encoding rather than falling back to the raw
/// text: a value we could not decode is a value we did not check, and a check
/// that could not run must not report what a check that passed reports.
fn decode_header_value(value: &str) -> Option<String> {
    let Some(encoded) = value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    else {
        return Some(value.to_string());
    };
    // RFC 4648 sections 3.2–3.5: padding belongs only at the end, the
    // encoded quantum is four characters, and unused pad bits are zero.
    // Stopping at the first '=' accepted an arbitrary suffix as a checked
    // header, even when it contained characters outside the base64 alphabet.
    if !encoded.len().is_multiple_of(4) {
        return None;
    }
    let unpadded = encoded.trim_end_matches('=');
    if encoded.len() - unpadded.len() > 2 {
        return None;
    }
    let mut bytes = Vec::with_capacity(encoded.len() * 3 / 4);
    let mut accumulator: u32 = 0;
    let mut bits: u32 = 0;
    for byte in unpadded.bytes() {
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        accumulator = (accumulator << 6) | u32::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((accumulator >> bits) as u8);
        }
    }
    if accumulator & ((1 << bits) - 1) != 0 {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Read the body, refusing anything over [`MAX_BODY_BYTES`].
///
/// Checked twice on purpose. `Content-Length` catches the honest oversized
/// request before a byte is buffered; the streaming accumulator catches the
/// chunked request that declares nothing and sends a gigabyte, which is the one
/// a `Content-Length` check alone lets through.
async fn read_body(request: Request<Incoming>) -> Result<Bytes, (StatusCode, String)> {
    if let Some(declared) = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
    {
        if declared > MAX_BODY_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("body declares {declared} bytes, over the {MAX_BODY_BYTES}-byte limit"),
            ));
        }
    }

    let mut body = request.into_body();
    let mut collected = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|err| {
            (
                StatusCode::BAD_REQUEST,
                format!("request body could not be read: {err}"),
            )
        })?;
        if let Some(chunk) = frame.data_ref() {
            if collected.len() as u64 + chunk.len() as u64 > MAX_BODY_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("body exceeded the {MAX_BODY_BYTES}-byte limit mid-stream"),
                ));
            }
            collected.extend_from_slice(chunk);
        }
    }
    Ok(Bytes::from(collected))
}

/// One mirrored header, with "present but unreadable" kept distinct from
/// "absent".
///
/// Collapsing the two would let a header carrying bytes we could not decode be
/// treated as a header the client never sent — a check that could not run
/// reporting what a check that ran and passed reports.
enum HeaderRead {
    Absent,
    Value(String),
    Undecodable,
}

impl HeaderRead {
    fn from(request: &Request<Incoming>, name: &str) -> Self {
        match request.headers().get(name) {
            None => Self::Absent,
            Some(raw) => match raw.to_str().ok().and_then(decode_header_value) {
                Some(value) => Self::Value(value),
                None => Self::Undecodable,
            },
        }
    }
}

/// The headers this revision requires a client to mirror out of the body.
///
/// Read before the body is consumed, because `read_body` takes the request.
struct MirroredHeaders {
    protocol_version: HeaderRead,
    method: HeaderRead,
    name: HeaderRead,
}

impl MirroredHeaders {
    fn read(request: &Request<Incoming>) -> Self {
        Self {
            protocol_version: HeaderRead::from(request, PROTOCOL_VERSION_HEADER),
            method: HeaderRead::from(request, METHOD_HEADER),
            name: HeaderRead::from(request, NAME_HEADER),
        }
    }

    /// Check the headers against the body they claim to describe.
    ///
    /// `None` when they agree. Otherwise the status and JSON-RPC error body to
    /// send, already carrying the request's own id so the client can match the
    /// failure to the call it made.
    ///
    /// The mismatch case is a security requirement, not a tidiness one: "this
    /// prevents potential security vulnerabilities when different components in
    /// the network rely on different sources of truth (e.g., a load balancer
    /// routing on the header value while the MCP server executes based on the
    /// body value)". A gateway that authorised `Mcp-Name: devmap_status` and
    /// forwarded a body calling `devmap_preview` is exactly that.
    ///
    /// Header/body *agreement* only. Whether the version they agree on is one
    /// this server serves, and whether the body's `_meta` carries the other
    /// fields the revision requires, is decided by `classify_era` in the
    /// `mcp_negotiation` crate, through the shared dispatcher — because those are properties of the request, not of HTTP,
    /// and while they lived here the stdio transport performed neither. The
    /// order still holds: a header that contradicts the body is answered before
    /// the version is judged, so a client is told its request is inconsistent
    /// before it is told to retry with a different version.
    fn check(&self, body: &Value, id: &Value, method: &str) -> Option<(StatusCode, Value)> {
        let mismatch = |message: String| {
            Some((
                StatusCode::BAD_REQUEST,
                rpc_error_body(Some(id.clone()), HEADER_MISMATCH, message),
            ))
        };

        // The version header first: it is the header an intermediary reads to
        // decide whether header/body validation applies at all, so a request
        // without it cannot be checked by anything downstream either.
        let version = match &self.protocol_version {
            HeaderRead::Absent => {
                return mismatch(format!(
                    "every request POST must carry {PROTOCOL_VERSION_HEADER}; this transport \
serves only {} and has no earlier revision to read a header-less request under.",
                    MODERN_PROTOCOL_VERSIONS.join(", ")
                ))
            }
            HeaderRead::Undecodable => {
                return mismatch(format!("{PROTOCOL_VERSION_HEADER} is not readable text"))
            }
            HeaderRead::Value(value) => value.as_str(),
        };

        // Compared only when the body states a version at all. A body that
        // states none is not a *mismatch* — there is nothing to mismatch — it is
        // a request missing a required field, which the dispatcher answers with
        // `-32602` as the revision requires. Reporting it here as a header fault
        // would send the client to look at its headers, which are fine.
        if let Some(stated) = body
            .pointer("/params/_meta")
            .and_then(|meta| meta.get(META_PROTOCOL_VERSION))
            .and_then(Value::as_str)
        {
            if stated != version {
                return mismatch(format!(
                    "{PROTOCOL_VERSION_HEADER} is {version} but params._meta.\
{META_PROTOCOL_VERSION} is {stated}; the header and the body must state the same revision."
                ));
            }
        }

        match &self.method {
            HeaderRead::Absent => {
                return mismatch(format!(
                    "{METHOD_HEADER} is required on every request and must carry the body's \
method, which here is '{method}'"
                ))
            }
            HeaderRead::Undecodable => {
                return mismatch(format!("{METHOD_HEADER} is not readable text"))
            }
            HeaderRead::Value(value) if value != method => {
                return mismatch(format!(
                    "{METHOD_HEADER} is '{value}' but the body calls '{method}'"
                ))
            }
            HeaderRead::Value(_) => {}
        }

        // `Mcp-Name` mirrors `params.name`, and is required exactly where that
        // field exists. `tools/call` is the only such method this server has.
        let named = body.pointer("/params/name").and_then(Value::as_str)?;
        match &self.name {
            HeaderRead::Absent => mismatch(format!(
                "{NAME_HEADER} is required on a request carrying params.name, which here is \
'{named}'"
            )),
            HeaderRead::Undecodable => mismatch(format!(
                "{NAME_HEADER} is not readable text; a value that cannot be written as plain \
ASCII is carried as =?base64?<utf-8>?="
            )),
            HeaderRead::Value(value) if value != named => mismatch(format!(
                "{NAME_HEADER} is '{value}' but the body names '{named}'"
            )),
            HeaderRead::Value(_) => None,
        }
    }
}

async fn handle_request(
    store: Arc<StoreSlot>,
    page_cache: Arc<Mutex<PageRenderCache>>,
    local: Option<SocketAddr>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, !> {
    if !origin_is_acceptable(&request) {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            &rpc_error_body(
                None,
                INVALID_REQUEST,
                "cross-origin requests are refused: this endpoint serves a private code index \
and has no browser client",
            ),
        ));
    }

    if !host_is_acceptable(&request, local) {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            &rpc_error_body(
                None,
                INVALID_REQUEST,
                "this listener is on loopback and the request named a routable host: nothing \
can legitimately reach 127.0.0.1 under a public name, so this is a rebound request",
            ),
        ));
    }

    // Read-only pages: exact path match, with optional `repo_path` query
    // parameter. After the origin and host checks above, so a cross-origin or
    // rebound GET never reaches them.
    if request.method() == Method::GET {
        let page = match request.uri().path() {
            MAP_PREVIEW_PATH => Some(MAP_PREVIEW_PATH),
            CODE_GRAPH_PATH => Some(CODE_GRAPH_PATH),
            _ => None,
        };
        if let Some(page) = page {
            let repo_path = match parse_repo_path_query(request.uri().query()) {
                Ok(repo_path) => repo_path,
                Err(message) => {
                    return Ok(page_response(
                        StatusCode::BAD_REQUEST,
                        PAGE_TEXT_MEDIA_TYPE,
                        message,
                    ));
                }
            };
            return Ok(serve_page(store, page_cache, page, repo_path).await);
        }
    }

    if request.method() != Method::POST {
        // The modern transport is POST-only. A GET here is usually a client
        // reaching for the legacy SSE stream, so the message says which
        // transport this is rather than only which verb was wrong.
        //
        // `Allow` because RFC 9110 §15.5.6 makes it a MUST on a 405, and because
        // without it a client that got here has to guess.
        let body = rpc_error_body(
            None,
            INVALID_REQUEST,
            "this endpoint speaks the MCP 2026-07-28 single-exchange transport: one \
JSON-RPC request per POST. It has no SSE stream and no session.",
        );
        let mut response = json_response(StatusCode::METHOD_NOT_ALLOWED, &body);
        response
            .headers_mut()
            .insert(header::ALLOW, header::HeaderValue::from_static("POST"));
        return Ok(response);
    }

    if !content_type_is_json(&request) {
        return Ok(json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &rpc_error_body(
                None,
                INVALID_REQUEST,
                format!(
                    "this endpoint reads only {JSON_MEDIA_TYPE}. Requiring it is also what \
forces a browser to preflight, and the preflight is refused."
                ),
            ),
        ));
    }

    if !accepts_json(&request) {
        return Ok(json_response(
            StatusCode::NOT_ACCEPTABLE,
            &rpc_error_body(
                None,
                INVALID_REQUEST,
                format!(
                    "this endpoint answers with {JSON_MEDIA_TYPE} and has no SSE stream; the \
request's Accept header excludes it."
                ),
            ),
        ));
    }

    let headers = MirroredHeaders::read(&request);

    let body = match tokio::time::timeout(BODY_READ_TIMEOUT, read_body(request)).await {
        Ok(Ok(body)) => body,
        Ok(Err((status, message))) => {
            return Ok(json_response(
                status,
                &rpc_error_body(None, INVALID_REQUEST, message),
            ))
        }
        Err(_) => {
            return Ok(json_response(
                StatusCode::REQUEST_TIMEOUT,
                &rpc_error_body(
                    None,
                    INVALID_REQUEST,
                    format!(
                        "the request body was still incomplete after {}s and the exchange \
was abandoned",
                        BODY_READ_TIMEOUT.as_secs()
                    ),
                ),
            ))
        }
    };

    let text = match std::str::from_utf8(&body) {
        Ok(text) => text,
        Err(err) => {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                &rpc_error_body(None, PARSE_ERROR, format!("body is not valid UTF-8: {err}")),
            ))
        }
    };

    let parsed: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                &rpc_error_body(None, PARSE_ERROR, err.to_string()),
            ))
        }
    };

    // "The body of the HTTP POST MUST be a single JSON-RPC request or
    // notification." Named as the fault it is: an array reported as "no string
    // 'method'" sends a client looking for a missing field in a body that has no
    // fields, and batching is a thing the client may well believe it can do —
    // the stdio transport here does accept it.
    if !parsed.is_object() {
        return Ok(json_response(
            StatusCode::BAD_REQUEST,
            &rpc_error_body(
                None,
                INVALID_REQUEST,
                if parsed.is_array() {
                    "a batch is not a valid body for this transport: the MCP 2026-07-28 \
Streamable HTTP binding takes a single JSON-RPC request or notification per POST. Send one \
request per POST."
                } else {
                    "the body must be a single JSON-RPC request or notification object"
                },
            ),
        ));
    }

    // The id is recovered before dispatch so that an error can be reported
    // against it. A client matching responses to ids cannot use a frame whose id
    // is null, so losing the id turns a reportable failure into an unmatchable
    // one.
    //
    // Presence, not value: a body with no `id` member is a notification, and a
    // notification is answered `202` with nothing in it.
    let id = parsed.get("id").cloned();

    // The same narrowing stdio applies, for the same reason and in the same
    // words: "Requests MUST include a string or integer ID. Unlike base
    // JSON-RPC, the ID MUST NOT be `null`." Checked here too rather than only in
    // the dispatcher because the id is read by this layer — it is what the error
    // body is addressed to — so this layer is where an unusable one has to be
    // caught. The offending value is echoed so the client can still resolve the
    // call, exactly as on stdio.
    if let Some(ref req_id) = id {
        if let Some(fault) = crate::mcp::id_fault(req_id) {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                &rpc_error_body(
                    id,
                    INVALID_REQUEST,
                    format!(
                        "a request id must be a string or an integer and must not be null; this \
one is {fault}. The request was not run."
                    ),
                ),
            ));
        }
    }

    if parsed.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Ok(json_response(
            StatusCode::BAD_REQUEST,
            &rpc_error_body(id, INVALID_REQUEST, "jsonrpc must be \"2.0\""),
        ));
    }
    let method = match parsed.get("method").and_then(Value::as_str) {
        Some(method) => method.to_string(),
        None => {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                &rpc_error_body(id, INVALID_REQUEST, "request has no string 'method'"),
            ))
        }
    };

    // Only for requests. The revision states outright that "header requirements
    // for notification POSTs are not defined by this revision", and the `_meta`
    // protocol fields are specified for *client requests* — a notification that
    // carried neither would be refused for a rule that was never written.
    if let Some(ref req_id) = id {
        if let Some((status, body)) = headers.check(&parsed, req_id, &method) {
            return Ok(json_response(status, &body));
        }
    }

    // A missing id is a notification, not a request the caller declined to
    // correlate. Dispatching `tools/call` anyway runs the tool and then throws
    // the answer away as `202`, which skips the header mirror above: a gateway
    // that authorised one method never sees the header, and this server still
    // executes the body. That is the same refusal stdio already makes. Known
    // notifications still go through `handle_method` and are answered `202`.
    // Security: this narrows what a loopback client can execute. It does not
    // change origin or host checks, and it does not admit any new caller.
    if id.is_none() && !is_accepted_notification(&method) {
        let shown = refusal_method(&method);
        return Ok(json_response(
            StatusCode::BAD_REQUEST,
            &rpc_error_body(
                None,
                INVALID_REQUEST,
                format!(
                    "'{shown}' was not run: a body with no id is a notification, and the only \
            notifications this server accepts are notifications/initialized, \
            notifications/roots/list_changed, and notifications/cancelled"
                ),
            ),
        ));
    }

    let params = parsed.get("params").cloned();
    let outcome = match tokio::time::timeout(
        EXCHANGE_TIMEOUT,
        handle_method(&store, &method, params),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => {
            return Ok(json_response(
                StatusCode::GATEWAY_TIMEOUT,
                &rpc_error_body(
                    id,
                    INTERNAL_ERROR,
                    format!(
                        "exchange exceeded {}s and was abandoned",
                        EXCHANGE_TIMEOUT.as_secs()
                    ),
                ),
            ))
        }
    };

    match (outcome, id) {
        // "If the server accepts it, the server MUST return HTTP status code
        // 202 Accepted with no body."
        (Ok(_), None) => Ok(accepted()),
        // No cache hint is written here. `tools/list` and `server/discover`
        // carry their own `ttlMs`/`cacheScope` out of the shared dispatcher,
        // where they are required fields of `ListToolsResult` and
        // `DiscoverResult` rather than an HTTP decoration. This module used to
        // insert the same two values a second time on top of the ones
        // `discover_result` had already written — a second owner writing the
        // same field, which is one edit away from two owners writing different
        // ones.
        (Ok(result), Some(id)) => Ok(json_response(
            StatusCode::OK,
            &json!({"jsonrpc": "2.0", "id": id, "result": result}),
        )),
        // "If the server cannot accept it, it MUST return an HTTP error status
        // code. The HTTP response body MAY comprise a JSON-RPC error response
        // that has no `id`." An unknown notification method is the case: 202
        // would claim this server acted on something it discarded.
        (Err(err), id) => Ok(json_response(
            status_for(err.code()),
            &with_error_data(rpc_error_body(id, err.code(), err.message()), &err),
        )),
    }
}

/// Attach the error's recovery data to the frame, when it has any.
///
/// `UnsupportedProtocolVersionError` is why this exists: `data.supported` is the
/// client's entire documented recovery path, and dropping it on the way out of
/// the dispatcher would turn a refusal the client can act on into one it can
/// only report. Omitted rather than written as `null` when there is none, so
/// "no recovery information" and "recovery information that is null" stay
/// distinguishable.
fn with_error_data(mut frame: Value, error: &crate::mcp::RpcError) -> Value {
    if let (Some(data), Some(object)) = (
        error.data(),
        frame.get_mut("error").and_then(Value::as_object_mut),
    ) {
        object.insert("data".to_string(), data.clone());
    }
    frame
}

/// Serve the modern transport on `addr` until the process ends.
///
/// `addr` is bound exactly as given and is never clamped. The module's contract
/// is that the bind address belongs to the caller, and the loopback default
/// lives a layer up in `dev map serve --http`, where a bare port becomes
/// `127.0.0.1:<port>`; hand this `0.0.0.0` and a private repository's index is
/// published on every interface. That is a deployment decision, not a mistake
/// this function is in a position to catch.
///
/// The bound address is logged rather than returned — the function serves until
/// the process ends, so there is no point at which it could hand anything back.
/// A caller that needs to know the port it got binds its own listener and calls
/// [`serve_http_on`] with it.
pub async fn serve_http(store: Arc<StoreSlot>, addr: SocketAddr) -> anyhow::Result<()> {
    // Named, because the errno alone is not actionable: `--http 8080` was
    // rewritten into a full address before it reached here, so "Address already
    // in use (os error 48)" reports a failure to bind something the operator
    // never typed and cannot go and look at.
    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|error| {
        anyhow::Error::new(error).context(format!("cannot serve MCP over HTTP on {addr}"))
    })?;
    let bound = listener.local_addr()?;
    tracing::info!("MCP 2.0 (2026-07-28) listening on http://{bound}");
    serve_http_on(store, listener).await
}

/// Serve on an already-bound listener.
pub async fn serve_http_on(
    store: Arc<StoreSlot>,
    listener: tokio::net::TcpListener,
) -> anyhow::Result<()> {
    serve_http_on_with_admission(
        store,
        listener,
        Admission::new(MAX_CONCURRENT_HTTP_CONNECTIONS),
    )
    .await
}

/// [`serve_http_on`] over a ceiling the caller owns.
///
/// The [`Admission`] is passed in rather than built here so a host running
/// several transports in one process can share one pool between them, and so a
/// test can observe `peak` and `shed` — a server that quietly refuses one
/// request in ten looks exactly like one that is merely busy.
pub async fn serve_http_on_with_admission(
    store: Arc<StoreSlot>,
    listener: tokio::net::TcpListener,
    admission: Admission,
) -> anyhow::Result<()> {
    let page_cache = Arc::new(Mutex::new(PageRenderCache::new(PAGE_CACHE_CAPACITY)));
    loop {
        let (stream, _peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                // One failed accept is not a reason to stop serving everyone
                // else; fd exhaustion is transient under load.
                tracing::warn!("MCP HTTP accept failed: {err}");
                continue;
            }
        };
        // The address this connection was accepted *on*, not the peer's. It is
        // what tells `host_is_acceptable` whether the listener is on loopback,
        // and therefore whether a `Host` naming a routable name could ever be
        // legitimate. Read per connection because a caller may bind anywhere.
        let local = stream.local_addr().ok();
        // Shed rather than wait. See `shed_response`: a paused accept loop is
        // indistinguishable from a dead server to an HTTP client, while a 503
        // with `Retry-After` is something it already knows how to obey.
        let Some(admitted) = admission.try_admit() else {
            tracing::warn!(
                "MCP HTTP shed a connection at the {}-connection ceiling ({} shed so far)",
                admission.limit(),
                admission.shed()
            );
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut stream = stream;
                let _ = tokio::time::timeout(SHED_WRITE_TIMEOUT, async {
                    if stream.write_all(&shed_response()).await.is_ok() {
                        close_http_stream(stream).await;
                    }
                })
                .await;
            });
            continue;
        };
        let store = Arc::clone(&store);
        let page_cache = Arc::clone(&page_cache);
        tokio::spawn(async move {
            let _admitted = admitted;
            let io = TokioIo::new(stream);
            let service = service_fn(move |request| {
                handle_request(Arc::clone(&store), Arc::clone(&page_cache), local, request)
            });
            let connection = http1::Builder::new()
                // hyper panics at connection setup if a timeout is configured
                // with no timer to drive it — "timeout `header_read_timeout`
                // set, but no timer set". Not a warning and not a fallback: every
                // accepted connection dies. Verified by running it.
                .timer(TokioTimer::new())
                .header_read_timeout(IDLE_TIMEOUT)
                .serve_connection(io, service);
            match connection.without_shutdown().await {
                Ok(parts) => close_http_stream(parts.io.into_inner()).await,
                Err(err) => tracing::debug!("MCP HTTP connection ended: {err}"),
            }
        });
    }
}

/// Preserve early refusals when unread request bytes would otherwise trigger a
/// reset (especially on Windows). Both admitted and shed connections use this
/// bounded half-close. An admitted connection retains its permit until done.
async fn close_http_stream(mut stream: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let closed = tokio::time::timeout(Duration::from_secs(1), async {
        stream.shutdown().await?;
        tokio::io::copy(
            &mut stream.take(MAX_BODY_BYTES + 64 * 1024),
            &mut tokio::io::sink(),
        )
        .await
    })
    .await;
    if let Ok(Err(error)) = closed {
        tracing::debug!("MCP HTTP close ended: {error}");
    }
}

#[cfg(test)]
mod page_cache_tests {
    use super::{PageCacheKey, PageRenderCache, CODE_GRAPH_PATH, MAP_PREVIEW_PATH};
    use std::path::PathBuf;

    #[test]
    fn page_render_cache_evicts_least_recently_used_entry() {
        let mut cache = PageRenderCache::new(2);
        let k1 = PageCacheKey {
            repo_root: PathBuf::from("/repo/a"),
            generation_id: 1,
            path: MAP_PREVIEW_PATH,
        };
        let k2 = PageCacheKey {
            repo_root: PathBuf::from("/repo/a"),
            generation_id: 1,
            path: CODE_GRAPH_PATH,
        };
        let k3 = PageCacheKey {
            repo_root: PathBuf::from("/repo/a"),
            generation_id: 2,
            path: MAP_PREVIEW_PATH,
        };

        cache.insert(k1.clone(), "html-1".to_string());
        cache.insert(k2.clone(), "html-2".to_string());
        // Touch k1 so k2 becomes least-recently-used.
        assert_eq!(cache.get(&k1).as_deref(), Some("html-1"));
        // Inserting k3 evicts k2, keeping k1 and k3.
        cache.insert(k3.clone(), "html-3".to_string());
        assert_eq!(cache.get(&k2), None);
        assert_eq!(cache.get(&k1).as_deref(), Some("html-1"));
        assert_eq!(cache.get(&k3).as_deref(), Some("html-3"));
    }
}

#[cfg(test)]
mod preview_query_tests {
    use super::{
        parse_repo_path_query, serve_page, PageRenderCache, CODE_GRAPH_PATH, MAP_PREVIEW_PATH,
        PAGE_CACHE_CAPACITY, PAGE_TEXT_MEDIA_TYPE,
    };
    use crate::mcp::StoreSlot;
    use http_body_util::BodyExt;
    use hyper::{header, StatusCode};
    use std::sync::{Arc, Mutex};

    #[test]
    fn parse_repo_path_query_decodes_spaces_and_ignores_unrelated_params() {
        assert_eq!(parse_repo_path_query(None), Ok(None));
        assert_eq!(parse_repo_path_query(Some("")), Ok(None));
        assert_eq!(parse_repo_path_query(Some("root=/&foo=bar")), Ok(None));
        assert_eq!(
            parse_repo_path_query(Some("foo=1&repo_path=%2Ftmp%2Fmy%20repo%20dir&bar=2")),
            Ok(Some("/tmp/my repo dir".to_string()))
        );
        assert_eq!(
            parse_repo_path_query(Some("repo_path=/tmp/c++_repo")),
            Ok(Some("/tmp/c++_repo".to_string()))
        );
        assert_eq!(
            parse_repo_path_query(Some("repo_path=%2Ftmp%2Fcaf%C3%A9")),
            Ok(Some("/tmp/café".to_string()))
        );
    }

    #[test]
    fn parse_repo_path_query_rejects_empty_duplicate_and_invalid_percent_encoding() {
        for bad in [
            "repo_path=",
            "repo_path",
            "foo=1&repo_path=",
            "repo_path=/a&repo_path=/b",
            "repo_path=/a&foo=1&repo_path=/b",
            "repo_path=/a&repo_path=",
            "repo_path=/tmp/foo%",
            "repo_path=/tmp/foo%2",
            "repo_path=/tmp/foo%ZZ",
            "repo_path=/tmp/%FF",
            "repo_path=/tmp/%00bar",
        ] {
            assert!(
                parse_repo_path_query(Some(bad)).is_err(),
                "expected query {bad:?} to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn serve_page_rejects_mismatched_repo_path_on_pinned_server() {
        let base = std::env::temp_dir().join(format!(
            "devmap-http-pin-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let pinned_repo = base.join("pinned");
        let other_repo = base.join("other");
        std::fs::create_dir_all(&other_repo).expect("other dir");

        let db = devmap_extract::paths::store_path(&pinned_repo);
        std::fs::create_dir_all(db.parent().expect("state dir")).expect("state dir");
        let store = Arc::new(devmap_store::Store::open(&db).expect("file store"));
        let extractions = vec![devmap_extract::extract_file(
            "pinned_mod/main.py",
            "def pinned_fn():\n    return 1\n",
        )];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).expect("resolve");
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        store
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save generation");

        let slot = Arc::new(StoreSlot::ready(db, store));
        let cache = Arc::new(Mutex::new(PageRenderCache::new(PAGE_CACHE_CAPACITY)));

        for page in [MAP_PREVIEW_PATH, CODE_GRAPH_PATH] {
            let response = serve_page(
                Arc::clone(&slot),
                Arc::clone(&cache),
                page,
                Some(other_repo.to_string_lossy().into_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{page}");
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok()),
                Some(PAGE_TEXT_MEDIA_TYPE),
                "{page}"
            );
            let bytes = response
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes();
            let body = String::from_utf8_lossy(&bytes);
            assert!(
                body.contains("pin"),
                "expected pin refusal message for {page}, got: {body}"
            );
            assert!(!body.contains("<html"), "{body}");
        }

        // Omitting repo_path still serves the pinned repository normally.
        let ok_response = serve_page(
            Arc::clone(&slot),
            Arc::clone(&cache),
            MAP_PREVIEW_PATH,
            None,
        )
        .await;
        assert_eq!(ok_response.status(), StatusCode::OK);

        let _ = std::fs::remove_dir_all(&base);
    }
}
