//! HIDIVE (IMGG/DICE) authentication.
//!
//! Two ways in, both validated against the live API in Dec 2026:
//!
//! * **Guest checkin** — `POST /api/v2/login/guest/checkin` with the public
//!   web API key returns `authorisationToken` + `refreshToken` with no
//!   account at all. Tokens are short-lived (10 min access token); the
//!   refresh token lasts ~60 days.
//! * **Email/password** — `POST /api/v2/login` with credentials, same token
//!   shape. Needed for anything subscription-gated; guest tokens only reach
//!   free/preview content.
//!
//! Like sylarys' `etp_rt` handling, the *refresh* token is what gets
//! persisted to vendyr.json; the access token is cached in memory and
//! re-fetched from the refresh token when it expires. The password itself is
//! never written to disk.

use crate::config::Config;
use crate::http::USER_AGENT;
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const API: &str = "https://hidive.api.onvesper.com/api";
const API_KEY: &str = "857a1e5d-e35e-4fdf-805b-a87b6f8364bf";
const APP_VAR: &str = "6.0.1.bbf09a2";
const REALM: &str = "dce.hidive";

#[derive(Debug, Deserialize)]
pub struct TokenPair {
    #[serde(rename = "authorisationToken")]
    pub authorisation_token: String,
    #[serde(rename = "refreshToken")]
    pub refresh_token: String,
}

/// First 300 chars of a response body, for error messages.
pub fn truncate(s: &str) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(300).collect();
    if chars.next().is_some() {
        head + "..."
    } else {
        head
    }
}

/// How long the access token has left, read from its own `exp` claim.
fn jwt_time_left(token: &str) -> Option<Duration> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let exp = serde_json::from_slice::<serde_json::Value>(&raw).ok()?.get("exp")?.as_u64()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(exp.saturating_sub(now)))
}

fn persist_access(token: &str) {
    if Config::load().hidive_access_token != token {
        crate::config::update(|cfg| cfg.hidive_access_token = token.to_string());
    }
}

#[derive(Debug)]
struct CachedToken {
    token: String,
    expires_at: Instant,
}

pub struct HidiveAuth {
    http: reqwest::Client,
    /// Persisted in vendyr.json (this is the long-lived secret, same role as etp_rt).
    pub refresh_token: String,
    cache: Mutex<Option<CachedToken>>,
    /// Fresh (refreshToken, authorisationToken) pair after a rotation, ready to persist.
    rotated: Mutex<Option<(String, String)>>,
}

impl HidiveAuth {
    pub fn new(cfg: &Config, http: reqwest::Client) -> Self {
        // A saved access token is what lets a cold start refresh: the endpoint
        // wants it in the header next to the refresh token, expired or not.
        let saved = cfg.hidive_access_token.trim();
        let cache = (!saved.is_empty()).then(|| CachedToken {
            token: saved.to_string(),
            expires_at: Instant::now() + jwt_time_left(saved).unwrap_or(Duration::ZERO),
        });
        Self {
            http,
            refresh_token: cfg.hidive_refresh_token.trim().to_string(),
            cache: Mutex::new(cache),
            rotated: Mutex::new(None),
        }
    }

    /// Seed the in-memory cache with a known access token (e.g. the one just
    /// returned by login). Without this, `token()` after a fresh login finds
    /// an empty cache and `refresh()` refuses because it can't pair a header
    /// token with the refresh token.
    pub async fn seed_cache(&self, token: &str) {
        let mut guard = self.cache.lock().await;
        *guard = Some(CachedToken {
            token: token.to_string(),
            expires_at: Instant::now() + jwt_time_left(token).unwrap_or(Duration::from_secs(570)),
        });
        drop(guard);
        persist_access(token);
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    fn client(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .header("X-Api-Key", API_KEY)
            .header("X-App-Var", APP_VAR)
            .header("realm", REALM)
            .header(reqwest::header::REFERER, "https://www.hidive.com/")
            .header(reqwest::header::ORIGIN, "https://www.hidive.com")
            .header(reqwest::header::USER_AGENT, USER_AGENT)
    }

    /// Guest checkin: no account needed. Returns a fresh token pair.
    pub async fn guest_checkin(&self) -> Result<TokenPair, String> {
        let resp = self
            .client(reqwest::Method::POST, &format!("{API}/v2/login/guest/checkin"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .map_err(|e| format!("guest checkin failed: {e}"))?;
        self.parse_tokens(resp).await
    }

    /// Email/password login. The password is used for this call only and is
    /// never stored; afterwards only the rotated tokens are persisted.
    ///
    /// The live API expects `{"id": ..., "secret": ...}` (aniDL's shape) —
    /// anything else gets "Unable to process JSON".
    pub async fn login(&self, email: &str, password: &str) -> Result<TokenPair, String> {
        let resp = self
            .client(reqwest::Method::POST, &format!("{API}/v2/login"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&serde_json::json!({
                "id": email,
                "secret": password,
            }))
            .send()
            .await
            .map_err(|e| format!("login failed: {e}"))?;
        self.parse_tokens(resp).await
    }

    /// Exchange the refresh token for a fresh access token.
    ///
    /// The live endpoint (verified against the API in Dec 2026) wants:
    ///   * `Authorization: Bearer <access_token>` — the *current* access token.
    ///     Putting the refresh token in the header gets "Error decoding bearer
    ///     token", and a guest token gets an exid mismatch because the header
    ///     token must share the refresh token's session id.
    ///   * body `{"refreshToken": <refresh_token>}`
    ///
    /// Rate limit (also verified): a refresh is rejected with 429 until the
    /// access token has <= 90 seconds of life left — "There were still N
    /// seconds left on this authorisation token. Please refresh not before
    /// there are 90 seconds left". Callers must check [`Self::refresh_soon`]
    /// first and only call this inside that window.
    ///
    /// The response carries only `authorisationToken` (+ missingInformationStatus);
    /// the refresh token is NOT rotated on this endpoint, so we keep the
    /// stored one and stash a (refresh, access) pair for persistence anyway.
    async fn refresh(&self) -> Result<String, String> {
        if self.refresh_token.is_empty() {
            return Err("no HIDIVE tokens configured (login once with --hidive-login, or use guest mode)".into());
        }
        // The header must carry the access token that pairs with the refresh
        // token (same session id). After a cold start we have none — the
        // caller is expected to have refreshed within the last-90s window,
        // in which case the cache still holds the old token.
        let header_token = {
            let guard = self.cache.lock().await;
            match guard.as_ref() {
                Some(c) => c.token.clone(),
                None => {
                    drop(guard);
                    return Err(
                        "no access token to pair with the refresh token; log in again with --hidive-login".into(),
                    );
                }
            }
        };
        let resp = self
            .client(reqwest::Method::POST, &format!("{API}/v2/token/refresh"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {header_token}"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&serde_json::json!({"refreshToken": self.refresh_token}))
            .send()
            .await
            .map_err(|e| format!("token refresh failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("HIDIVE token refresh failed: HTTP {}: {}", status.as_u16(), truncate(&text)));
        }
        #[derive(serde::Deserialize)]
        struct RefreshResponse {
            #[serde(rename = "authorisationToken")]
            authorisation_token: String,
        }
        let parsed: RefreshResponse = serde_json::from_str(&text)
            .map_err(|e| format!("bad refresh response: {e}: {}", truncate(&text)))?;
        let access = parsed.authorisation_token;
        // Refresh token isn't rotated by this endpoint; persist the pair we hold.
        let mut guard = self.rotated.lock().await;
        *guard = Some((self.refresh_token.clone(), access.clone()));
        Ok(access)
    }

    async fn parse_tokens(&self, resp: reqwest::Response) -> Result<TokenPair, String> {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("HIDIVE auth failed: HTTP {}: {}", status.as_u16(), truncate(&text)));
        }
        serde_json::from_str::<TokenPair>(&text).map_err(|e| format!("bad token response: {e}: {}", truncate(&text)))
    }

    /// A valid access token, refreshing when the cached one is within 30s of
    /// expiry. Access tokens last 10 minutes, so refreshes are rare.
    pub async fn token(&self) -> Result<String, String> {
        let still_valid = {
            let guard = self.cache.lock().await;
            match guard.as_ref() {
                Some(c) if Instant::now() + Duration::from_secs(30) < c.expires_at => return Ok(c.token.clone()),
                Some(c) if Instant::now() < c.expires_at => Some(c.token.clone()),
                _ => None,
            }
        };
        let token = match self.refresh().await {
            Ok(t) => t,
            // Refused in the token's last seconds (clocks disagree about the
            // 90s window): the one we hold still works, so use it.
            Err(e) => return still_valid.ok_or(e),
        };
        let mut guard = self.cache.lock().await;
        *guard = Some(CachedToken {
            expires_at: Instant::now() + jwt_time_left(&token).unwrap_or(Duration::from_secs(570)),
            token: token.clone(),
        });
        drop(guard);
        persist_access(&token);
        Ok(token)
    }

    /// Take (and clear) the rotated token pair after a refresh and persist it
    /// into vendyr.json, mirroring sylarys' etp_rt rotation handling.
    pub async fn persist_rotation(&self) -> Option<(String, String)> {
        let new = self.rotated.lock().await.take();
        if let Some((rt, _)) = &new {
            let mut cfg = Config::load();
            if cfg.hidive_refresh_token != *rt {
                cfg.hidive_refresh_token = rt.clone();
                Config::save(&cfg);
            }
        }
        new
    }
}
