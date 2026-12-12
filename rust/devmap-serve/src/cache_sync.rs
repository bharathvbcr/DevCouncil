//! Background encrypted remote DevMap cache sync coordinator for `devmap serve`.
//!
//! Security & fail-closed invariants:
//! - Relay bearer tokens (`GITPULSE_RELAY_TOKEN`) and E2EE encryption keys
//!   (`DEVMAP_CACHE_ENCRYPTION_KEY`) are held strictly in memory inside
//!   [`RedactedSecret`] wrappers that redact `Debug` output and zeroize their
//!   buffers on drop.
//! - Credentials are never written to disk, config files, logs, or child
//!   process `argv`; child `devmap cache pull|push` invocations receive them
//!   exclusively via environment variables after clearing inherited values.
//! - Plain `http://` relay URLs are permitted only for loopback hosts
//!   (`127.0.0.1`, `localhost`, `[::1]`); remote URLs must use `https://`.

use std::fmt;
use std::path::Path;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use devmap_extract::subprocess::{run_bounded, session_command, Bounds, Failure};
use serde::{Deserialize, Serialize};

/// Environment variable carrying the GitPulse Relay base URL.
pub const RELAY_URL_ENV: &str = "GITPULSE_RELAY_URL";
/// Environment variable carrying the GitPulse Relay bearer token (env only).
pub const RELAY_TOKEN_ENV: &str = "GITPULSE_RELAY_TOKEN";
/// Environment variable carrying the 32-byte Base64 E2EE cache encryption key (env only).
pub const CACHE_ENCRYPTION_KEY_ENV: &str = "DEVMAP_CACHE_ENCRYPTION_KEY";
/// Optional environment variable specifying `account` or `space` cache scope.
pub const CACHE_SCOPE_ENV: &str = "DEVMAP_CACHE_SCOPE";
/// Optional environment variable specifying the Team Space ID for `space` scope.
pub const CACHE_SPACE_ID_ENV: &str = "DEVMAP_CACHE_SPACE_ID";
/// Optional environment variable forwarding `X-Waylode-Crypto-Preview: ack`.
pub const CRYPTO_PREVIEW_ENV: &str = "WAYLODE_CRYPTO_PREVIEW";

/// Bounds on one `devmap cache pull|push` child: a whole encrypted bundle
/// transfer gets ten minutes before it is killed, and only the head of its
/// output is kept (stderr feeds the scrubbed error message; stdout is unused).
pub const CACHE_SYNC_CHILD_BOUNDS: Bounds = Bounds {
    deadline: Duration::from_secs(600),
    stdout_cap: 64 * 1024,
    stderr_cap: 64 * 1024,
};

/// Default debounce window after a drain commits a new generation before
/// pushing an updated encrypted cache bundle to the relay.
pub const DEFAULT_CACHE_PUSH_DEBOUNCE: Duration = Duration::from_secs(15);

/// Secret string wrapper that redacts `Debug` output and zeroizes its backing
/// buffer on drop without requiring an external zeroize crate.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for RedactedSecret {
    fn drop(&mut self) {
        // SAFETY: We overwrite every byte of the String's heap buffer with 0x00
        // (which is valid UTF-8) using volatile writes so the compiler cannot
        // elide the wipe before deallocation.
        unsafe {
            let bytes = self.0.as_bytes_mut();
            for byte in bytes.iter_mut() {
                std::ptr::write_volatile(byte, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.0.clear();
    }
}

/// Ephemeral in-memory credentials for background `devmap cache pull|push`.
#[derive(Clone)]
pub struct CacheSyncCredentials {
    pub relay_url: String,
    pub relay_token: RedactedSecret,
    pub encryption_key: RedactedSecret,
    pub scope: String,
    pub space_id: Option<String>,
    pub crypto_preview: bool,
}

impl fmt::Debug for CacheSyncCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheSyncCredentials")
            .field("relay_url", &self.relay_url)
            .field("relay_token", &self.relay_token)
            .field("encryption_key", &self.encryption_key)
            .field("scope", &self.scope)
            .field("space_id", &self.space_id)
            .field("crypto_preview", &self.crypto_preview)
            .finish()
    }
}

fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "localhost" || lower == "127.0.0.1" || lower == "[::1]" || lower == "::1"
}

/// Validate a relay URL without adding a URL-parser dependency.
pub fn validate_relay_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("relay_url must not be empty".to_string());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("relay_url must not include query parameters or fragments".to_string());
    }
    let (is_http, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (true, rest)
    } else {
        return Err("relay_url must use https:// (or http:// on loopback)".to_string());
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("relay_url must have a valid host without embedded credentials".to_string());
    }
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    if host.is_empty() {
        return Err("relay_url host must not be empty".to_string());
    }
    if is_http && !is_loopback_host(&host) {
        return Err("plain http:// relay_url is permitted only for loopback hosts".to_string());
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn validate_secret_token(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if trimmed
        .bytes()
        .any(|b| b <= 0x1f || b == 0x7f || b == b'"' || b == b'\\')
    {
        return Err(format!("{label} contains invalid characters"));
    }
    Ok(trimmed.to_string())
}

fn validate_space_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err("space_id must be 1..=128 characters".to_string());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err("space_id contains invalid characters".to_string());
    }
    Ok(trimmed.to_string())
}

impl CacheSyncCredentials {
    pub fn validated(
        relay_url: &str,
        relay_token: &str,
        encryption_key: &str,
        scope: &str,
        space_id: Option<&str>,
        crypto_preview: bool,
    ) -> Result<Self, String> {
        let relay_url = validate_relay_url(relay_url)?;
        let token = validate_secret_token(relay_token, "relay_token")?;
        let key = validate_secret_token(encryption_key, "encryption_key")?;
        let normalized_scope = scope.trim().to_ascii_lowercase();
        let validated_space_id = match normalized_scope.as_str() {
            "account" => None,
            "space" => {
                let Some(raw_space) = space_id else {
                    return Err("space_id is required when scope is 'space'".to_string());
                };
                Some(validate_space_id(raw_space)?)
            }
            _ => return Err("scope must be 'account' or 'space'".to_string()),
        };
        Ok(Self {
            relay_url,
            relay_token: RedactedSecret::new(token),
            encryption_key: RedactedSecret::new(key),
            scope: normalized_scope,
            space_id: validated_space_id,
            crypto_preview,
        })
    }

    /// Attempt to read initial cache sync credentials from the daemon's environment.
    pub fn from_env() -> Option<Self> {
        let relay_url = std::env::var(RELAY_URL_ENV).ok()?;
        let relay_token = std::env::var(RELAY_TOKEN_ENV).ok()?;
        let encryption_key = std::env::var(CACHE_ENCRYPTION_KEY_ENV).ok()?;
        let space_id = std::env::var(CACHE_SPACE_ID_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty());
        let scope = std::env::var(CACHE_SCOPE_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if space_id.is_some() {
                    "space".to_string()
                } else {
                    "account".to_string()
                }
            });
        let crypto_preview = std::env::var(CRYPTO_PREVIEW_ENV)
            .ok()
            .is_some_and(|v| !v.trim().is_empty() && v.trim() != "0");
        Self::validated(
            &relay_url,
            &relay_token,
            &encryption_key,
            &scope,
            space_id.as_deref(),
            crypto_preview,
        )
        .ok()
    }
}

/// Scrub secret values and presigned URL query strings from any diagnostic string.
pub fn scrub_secrets(text: &str, creds: &CacheSyncCredentials) -> String {
    let mut cleaned = text.to_string();
    for secret in [creds.relay_token.as_str(), creds.encryption_key.as_str()] {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            cleaned = cleaned.replace(trimmed, "[REDACTED]");
        }
    }
    // Strip URL query strings (e.g. presigned R2/S3 signatures).
    let mut out = String::with_capacity(cleaned.len());
    let mut chars = cleaned.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '?' {
            out.push_str("?[REDACTED]");
            while let Some(&next) = chars.peek() {
                if next.is_whitespace() || matches!(next, '"' | '\'' | ')' | ']' | '}') {
                    break;
                }
                chars.next();
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheSyncPhase {
    Idle,
    Pulling,
    Pushing,
}

impl CacheSyncPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Pulling => "pulling",
            Self::Pushing => "pushing",
        }
    }

    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// Read-only status snapshot exposed in `IpcCommand::Status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheSyncSnapshot {
    pub active: bool,
    pub phase: String,
    pub credentials_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_pull_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_push_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_synced_generation: Option<u32>,
}

struct Inner {
    credentials: Option<CacheSyncCredentials>,
    phase: CacheSyncPhase,
    pull_requested: bool,
    last_pull_ok: Option<bool>,
    last_push_ok: Option<bool>,
    last_error: Option<String>,
    last_synced_generation: Option<u32>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            credentials: None,
            phase: CacheSyncPhase::Idle,
            pull_requested: false,
            last_pull_ok: None,
            last_push_ok: None,
            last_error: None,
            last_synced_generation: None,
        }
    }
}

/// Shared daemon state for ephemeral cache sync credentials and status.
pub struct CacheSyncState {
    inner: Mutex<Inner>,
    notify: tokio::sync::Notify,
}

impl Default for CacheSyncState {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            notify: tokio::sync::Notify::new(),
        }
    }
}

impl CacheSyncState {
    /// Store ephemeral credentials in memory and optionally queue an attach-time pull.
    pub fn configure(&self, creds: CacheSyncCredentials, pull_on_attach: bool) -> bool {
        let mut inner = crate::lock_recover(&self.inner);
        let destination_changed = inner.credentials.as_ref().is_none_or(|prev| {
            prev.relay_url != creds.relay_url
                || prev.scope != creds.scope
                || prev.space_id != creds.space_id
        });
        if destination_changed {
            inner.last_pull_ok = None;
            inner.last_push_ok = None;
            inner.last_synced_generation = None;
        }
        inner.credentials = Some(creds);
        let queue_pull = pull_on_attach && (destination_changed || inner.last_pull_ok.is_none());
        if queue_pull {
            inner.pull_requested = true;
        }
        drop(inner);
        self.notify.notify_one();
        queue_pull
    }

    /// Seed credentials from process environment variables if present.
    pub fn seed_from_env(&self) -> bool {
        let Some(creds) = CacheSyncCredentials::from_env() else {
            return false;
        };
        self.configure(creds, true);
        true
    }

    pub fn credentials(&self) -> Option<CacheSyncCredentials> {
        crate::lock_recover(&self.inner).credentials.clone()
    }

    pub fn take_pull_request(&self) -> bool {
        let mut inner = crate::lock_recover(&self.inner);
        if inner.pull_requested {
            inner.pull_requested = false;
            true
        } else {
            false
        }
    }

    pub fn begin_pull(&self) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.phase = CacheSyncPhase::Pulling;
    }

    pub fn finish_pull(&self, outcome: Result<(), String>) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.phase = CacheSyncPhase::Idle;
        match outcome {
            Ok(()) => {
                inner.last_pull_ok = Some(true);
                inner.last_error = None;
            }
            Err(err) => {
                inner.last_pull_ok = Some(false);
                inner.last_error = Some(err);
            }
        }
    }

    pub fn begin_push(&self) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.phase = CacheSyncPhase::Pushing;
    }

    pub fn finish_push(&self, generation: Option<u32>, outcome: Result<(), String>) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.phase = CacheSyncPhase::Idle;
        match outcome {
            Ok(()) => {
                inner.last_push_ok = Some(true);
                inner.last_error = None;
                if let Some(gen_id) = generation {
                    inner.last_synced_generation = Some(gen_id);
                }
            }
            Err(err) => {
                inner.last_push_ok = Some(false);
                inner.last_error = Some(err);
            }
        }
    }

    pub fn last_synced_generation(&self) -> Option<u32> {
        crate::lock_recover(&self.inner).last_synced_generation
    }

    pub fn is_active(&self) -> bool {
        crate::lock_recover(&self.inner).phase.is_active()
    }

    pub fn snapshot(&self) -> CacheSyncSnapshot {
        let inner = crate::lock_recover(&self.inner);
        CacheSyncSnapshot {
            active: inner.phase.is_active(),
            phase: inner.phase.as_str().to_string(),
            credentials_configured: inner.credentials.is_some(),
            last_pull_ok: inner.last_pull_ok,
            last_push_ok: inner.last_push_ok,
            last_error: inner.last_error.clone(),
            last_synced_generation: inner.last_synced_generation,
        }
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }
}

/// Execution seam for running encrypted `devmap cache pull|push`.
pub trait CacheSyncRunner: Send + Sync {
    fn run_pull(&self, root: &Path, creds: &CacheSyncCredentials) -> Result<()>;
    fn run_push(&self, root: &Path, creds: &CacheSyncCredentials) -> Result<()>;
}

/// Default runner that invokes the current `devmap` executable with secrets
/// passed strictly through child process environment variables (never argv).
#[derive(Debug, Default)]
pub struct CliCacheSyncRunner;

impl CliCacheSyncRunner {
    fn invoke(&self, subcommand: &str, root: &Path, creds: &CacheSyncCredentials) -> Result<()> {
        let exe = std::env::current_exe()
            .map_err(|err| anyhow!("cannot locate devmap executable for cache sync: {err}"))?;
        let mut cmd = session_command(&exe);
        cmd.current_dir(root);
        cmd.arg("--root")
            .arg(root)
            .arg("cache")
            .arg(subcommand)
            .arg("--json")
            .arg("--scope")
            .arg(&creds.scope);
        if let Some(space_id) = creds.space_id.as_deref() {
            cmd.arg("--space-id").arg(space_id);
        }
        // Clear any inherited values first, then inject strictly from in-memory credentials.
        cmd.env_remove(RELAY_URL_ENV);
        cmd.env_remove(RELAY_TOKEN_ENV);
        cmd.env_remove(CACHE_ENCRYPTION_KEY_ENV);
        cmd.env_remove(CRYPTO_PREVIEW_ENV);
        cmd.env(RELAY_URL_ENV, &creds.relay_url);
        cmd.env(RELAY_TOKEN_ENV, creds.relay_token.as_str());
        cmd.env(CACHE_ENCRYPTION_KEY_ENV, creds.encryption_key.as_str());
        if creds.crypto_preview {
            cmd.env(CRYPTO_PREVIEW_ENV, "1");
        }
        // Through the kernel's bounded runner: a relay that stalls must not
        // wedge the daemon's sync task, and a chatty child must not grow the
        // daemon's memory without limit.
        let output = run_bounded(&mut cmd, CACHE_SYNC_CHILD_BOUNDS).map_err(|failure| {
            let reason = match failure {
                Failure::Deadline { deadline, .. } => {
                    format!("exceeded {deadline:?} and was killed")
                }
                other => other.to_string(),
            };
            anyhow!(
                "devmap cache {subcommand} failed to run: {}",
                scrub_secrets(&reason, creds)
            )
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = scrub_secrets(stderr.trim(), creds);
            bail!(
                "devmap cache {subcommand} failed (exit {:?}): {}",
                output.status.code(),
                if detail.is_empty() {
                    "unknown error"
                } else {
                    detail.as_str()
                }
            );
        }
        Ok(())
    }
}

impl CacheSyncRunner for CliCacheSyncRunner {
    fn run_pull(&self, root: &Path, creds: &CacheSyncCredentials) -> Result<()> {
        self.invoke("pull", root, creds)
    }

    fn run_push(&self, root: &Path, creds: &CacheSyncCredentials) -> Result<()> {
        self.invoke("push", root, creds)
    }
}

pub fn default_runner() -> Arc<dyn CacheSyncRunner> {
    Arc::new(CliCacheSyncRunner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_secret_never_prints_value_in_debug() {
        let secret = RedactedSecret::new("super-secret-relay-token-12345");
        let rendered = format!("{secret:?}");
        assert_eq!(rendered, "[REDACTED]");
        assert!(!rendered.contains("super-secret"));
    }

    #[test]
    fn validate_relay_url_allows_https_and_loopback_http_only() {
        assert!(validate_relay_url("https://relay.waylode.dev/").is_ok());
        assert!(validate_relay_url("http://127.0.0.1:8787").is_ok());
        assert!(validate_relay_url("http://localhost:8787").is_ok());
        assert!(validate_relay_url("http://[::1]:8787").is_ok());
        assert!(validate_relay_url("http://relay.waylode.dev").is_err());
        assert!(validate_relay_url("https://user:pass@relay.waylode.dev").is_err());
        assert!(validate_relay_url("https://relay.waylode.dev?sig=1").is_err());
    }

    #[test]
    fn credentials_require_space_id_for_space_scope() {
        assert!(CacheSyncCredentials::validated(
            "https://relay.waylode.dev",
            "tok_abc",
            "a2V5X2Jhc2U2NA==",
            "space",
            None,
            false,
        )
        .is_err());
        let ok = CacheSyncCredentials::validated(
            "https://relay.waylode.dev",
            "tok_abc",
            "a2V5X2Jhc2U2NA==",
            "space",
            Some("space_123"),
            true,
        )
        .expect("valid space creds");
        assert_eq!(ok.space_id.as_deref(), Some("space_123"));
        let dbg = format!("{ok:?}");
        assert!(!dbg.contains("tok_abc"));
        assert!(!dbg.contains("a2V5X2Jhc2U2NA=="));
    }

    #[test]
    fn scrub_secrets_removes_tokens_keys_and_presigned_queries() {
        let creds = CacheSyncCredentials::validated(
            "https://relay.waylode.dev",
            "tok_secret_999",
            "enc_key_888",
            "account",
            None,
            false,
        )
        .expect("creds");
        let raw = "failed with tok_secret_999 and enc_key_888 at https://r2.example/obj?X-Amz-Signature=deadbeef done";
        let scrubbed = scrub_secrets(raw, &creds);
        assert!(!scrubbed.contains("tok_secret_999"));
        assert!(!scrubbed.contains("enc_key_888"));
        assert!(!scrubbed.contains("deadbeef"));
        assert!(scrubbed.contains("[REDACTED]"));
    }
}
