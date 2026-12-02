//! Shared Anthropic API client utilities.
//!
//! Centralizes header construction, static token provider, and API URL constant
//! used by `extractor.rs`, `triple_extractor.rs`, and `HaikuIntentClassifier`.

use crate::extractor::TokenProvider;
use reqwest::header::HeaderMap;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Default Anthropic API URL.
pub const DEFAULT_ANTHROPIC_API_URL: &str = "https://api.anthropic.com";

/// Static token provider — wraps a fixed string. For backward compatibility.
pub struct StaticToken(pub String);

impl TokenProvider for StaticToken {
    fn get_token(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.0.clone())
    }
}

/// macOS-keychain-backed OAuth token provider.
///
/// Reads the Claude Code OAuth credentials from the login keychain via
/// `security find-generic-password` and returns the current `accessToken`.
/// Because the keychain entry is rotated in place by the Claude Code session,
/// every call observes the freshest token — this is what lets a long-running
/// ingest (e.g. full 10-conversation LoCoMo, >56min) survive token expiry
/// instead of 401-ing on the constructor-time token like `StaticToken` does.
///
/// A short TTL cache avoids spawning the `security` subprocess (~50ms) on
/// every extraction request while still refreshing well within the OAuth
/// token's ~1h lifetime.
pub struct KeychainTokenProvider {
    service: String,
    account: String,
    cache_ttl: Duration,
    cache: Mutex<KeychainCache>,
}

#[derive(Default)]
struct KeychainCache {
    token: Option<String>,
    fetched_at: Option<Instant>,
}

impl KeychainTokenProvider {
    /// Default Claude Code keychain service/account, 30-minute cache TTL.
    pub fn claude_code() -> Self {
        // Account = the login name (Claude Code stores it under $USER).
        // launchd gives HOME but not USER, so fall back to the home dir name.
        let account = ["USER", "LOGNAME"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .or_else(|| std::env::var("HOME").ok().and_then(|h| std::path::Path::new(&h).file_name().map(|n| n.to_string_lossy().into_owned())))
            .unwrap_or_else(|| "Claude Code".to_string());
        Self::new("Claude Code-credentials", &account, Duration::from_secs(1800))
    }

    /// Construct with explicit keychain coordinates and cache TTL.
    pub fn new(service: &str, account: &str, cache_ttl: Duration) -> Self {
        Self {
            service: service.to_string(),
            account: account.to_string(),
            cache_ttl,
            cache: Mutex::new(KeychainCache::default()),
        }
    }

    fn read_keychain(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let out = Command::new("security")
            .args([
                "find-generic-password",
                "-s",
                &self.service,
                "-a",
                &self.account,
                "-w",
            ])
            .output()?;

        if !out.status.success() {
            return Err(format!(
                "keychain read failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .into());
        }

        let raw = String::from_utf8_lossy(&out.stdout);
        let raw = raw.trim();
        let creds: KeychainCreds = serde_json::from_str(raw)
            .map_err(|e| format!("keychain credential JSON malformed: {e}"))?;
        Ok(creds.claude_ai_oauth.access_token)
    }
}

impl TokenProvider for KeychainTokenProvider {
    fn get_token(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        // Fast path: cache hit within TTL.
        if let Ok(guard) = self.cache.lock() {
            if let (Some(t), Some(ts)) = (&guard.token, guard.fetched_at) {
                if ts.elapsed() < self.cache_ttl {
                    return Ok(t.clone());
                }
            }
        }

        // Slow path: re-read keychain. Don't hold the lock across the
        // `security` subprocess — release, fetch, re-acquire.
        let fresh = self.read_keychain()?;
        if let Ok(mut guard) = self.cache.lock() {
            guard.token = Some(fresh.clone());
            guard.fetched_at = Some(Instant::now());
        }
        Ok(fresh)
    }
}

#[derive(serde::Deserialize)]
struct KeychainCreds {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: OauthBlock,
}

#[derive(serde::Deserialize)]
struct OauthBlock {
    #[serde(rename = "accessToken")]
    access_token: String,
}

/// Build request headers for Anthropic API calls.
///
/// Handles both OAuth (Claude Max) and API key authentication modes.
pub fn build_anthropic_headers(token: &str, is_oauth: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();

    headers.insert("anthropic-version", "2023-06-01".parse().unwrap());
    headers.insert("content-type", "application/json".parse().unwrap());

    if is_oauth {
        // OAuth mode — mimic Claude Code stealth headers
        headers.insert(
            "anthropic-beta",
            "claude-code-20250219,oauth-2025-04-20".parse().unwrap(),
        );
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token).parse().unwrap(),
        );
        headers.insert(
            reqwest::header::USER_AGENT,
            // Keep in step with the CC CLI actually installed on the host. The
            // API gates newly released models on this version, and a stale value
            // fails only on those models, which looks like a bad model id.
            "claude-cli/2.1.258 (external, cli)".parse().unwrap(),
        );
        headers.insert("x-app", "cli".parse().unwrap());
        headers.insert(
            "anthropic-dangerous-direct-browser-access",
            "true".parse().unwrap(),
        );
    } else {
        // API key mode
        headers.insert("x-api-key", token.parse().unwrap());
    }

    headers
}
