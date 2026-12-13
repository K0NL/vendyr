//! Crunchyroll authentication: `etp_rt` cookie -> OAuth bearer access token,
//! with a cached token that refreshes itself before expiry.

use crate::config::Config;
use crate::http::USER_AGENT;
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const TOKEN_URL: &str = "https://www.crunchyroll.com/auth/v1/token";
/// Basic auth identifying the web client; CR ignores which client we claim
/// here as long as the grant + cookie are valid.
const BASIC: &str = "Basic bm9haWhkZXZtXzZpeWcwYThsMHE6";

fn default_expires_in() -> u64 {
    300
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(rename = "access_token")]
    access_token: String,
    #[serde(rename = "expires_in", default = "default_expires_in")]
    expires_in: u64,
}

pub struct AuthClient {
    http: reqwest::Client,
    etp_rt: String,
    device_id: String,
    cache: Mutex<Option<CachedToken>>,
    /// A token that belongs to no account: enough to search and list
    /// episodes while signed out, never enough to play one.
    anonymous: Mutex<Option<CachedToken>>,
    /// Newest `etp_rt` issued by a token refresh (Crunchyroll rotates the
    /// cookie: the old one dies as soon as a new one is handed out).
    rotated: Mutex<Option<String>>,
}

struct CachedToken {
    token: String,
    expires_at: Instant,
}

impl AuthClient {
    pub fn new(cfg: &Config, http: reqwest::Client) -> Self {
        Self {
            http,
            etp_rt: cfg.etp_rt.trim().to_string(),
            device_id: cfg.device_id.clone(),
            cache: Mutex::new(None),
            anonymous: Mutex::new(None),
            rotated: Mutex::new(None),
        }
    }

    /// Take (and clear) the rotated `etp_rt` cookie, if the token refresh
    /// handed us a fresh one. Persists it into vendyr.json when it differs
    /// from the saved value, so the next run still works.
    pub async fn persist_rotation(&self) -> Option<String> {
        let new = self.rotated.lock().await.take();
        if let Some(newc) = &new {
            if !newc.is_empty() && Config::load().etp_rt != *newc {
                crate::config::update(|cfg| cfg.etp_rt = newc.clone());
            }
        }
        new.filter(|c| !c.is_empty())
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Whether an account cookie is configured at all.
    pub fn has_cookie(&self) -> bool {
        !self.etp_rt.is_empty()
    }

    /// A token for whatever is being asked: the account's when a cookie is
    /// configured, otherwise an anonymous one, which the catalogue accepts.
    ///
    /// A cookie that has stopped working does not take browsing down with
    /// it: the anonymous token stands in, and the download, which asks for
    /// the account's own token, is where the dead cookie is reported.
    pub async fn token(&self) -> Result<String, String> {
        if self.has_cookie() {
            if let Ok(token) = self.account_token().await {
                return Ok(token);
            }
        }
        self.anonymous_token().await
    }

    /// Returns a valid access token for the account, refreshing via the
    /// etp_rt cookie when the cached one is within 30s of expiry.
    pub async fn account_token(&self) -> Result<String, String> {
        {
            let guard = self.cache.lock().await;
            if let Some(c) = guard.as_ref() {
                if Instant::now() + Duration::from_secs(30) < c.expires_at {
                    return Ok(c.token.clone());
                }
            }
        }
        let (token, expires_in) = self.fetch_token().await?;
        let mut guard = self.cache.lock().await;
        *guard = Some(CachedToken {
            expires_at: Instant::now() + Duration::from_secs(expires_in.min(600)),
            token: token.clone(),
        });
        Ok(token)
    }

    async fn anonymous_token(&self) -> Result<String, String> {
        let mut guard = self.anonymous.lock().await;
        if let Some(c) = guard.as_ref() {
            if Instant::now() + Duration::from_secs(30) < c.expires_at {
                return Ok(c.token.clone());
            }
        }
        let resp = self
            .http
            .post(TOKEN_URL)
            .header(reqwest::header::AUTHORIZATION, BASIC)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .body("grant_type=client_id")
            .send()
            .await
            .map_err(|e| format!("auth request failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("anonymous auth failed: HTTP {0}: {1}", status.as_u16(), text.trim()));
        }
        let parsed: TokenResponse = serde_json::from_str(&text).map_err(|e| format!("bad auth response: {e}"))?;
        if parsed.access_token.is_empty() {
            return Err("auth response had no access_token".into());
        }
        *guard = Some(CachedToken {
            expires_at: Instant::now() + Duration::from_secs(parsed.expires_in.clamp(60, 600)),
            token: parsed.access_token.clone(),
        });
        Ok(parsed.access_token)
    }

    async fn fetch_token(&self) -> Result<(String, u64), String> {
        if self.etp_rt.is_empty() {
            return Err("no etp_rt cookie configured (pass --cookie or set it in vendyr.json)".into());
        }
        let body = format!(
            "grant_type=etp_rt_cookie&device_id={}&device_type=Chrome+on+Windows",
            self.device_id
        );
        let resp = self
            .http
            .post(TOKEN_URL)
            .header(reqwest::header::AUTHORIZATION, BASIC)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::COOKIE, format!("device_id={}; etp_rt={}", self.device_id, self.etp_rt))
            .body(body)
            .send()
            .await
            .map_err(|e| format!("auth request failed: {e}"))?;

        let status = resp.status();
        // Crunchyroll rotates etp_rt on every refresh: the fresh value rides
        // back in Set-Cookie and the one we sent is now dead. Capture it
        // before consuming the body (headers() must be read while resp lives).
        let mut fresh: Option<String> = None;
        for cookie in resp.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(value) = cookie.to_str() {
                for part in value.split(';') {
                    let part = part.trim();
                    if let Some(v) = part.strip_prefix("etp_rt=") {
                        if !v.is_empty() {
                            fresh = Some(v.to_string());
                        }
                    }
                }
            }
        }
        if let Some(f) = fresh {
            *self.rotated.lock().await = Some(f);
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        match status.as_u16() {
            200 => {}
            400 | 401 | 403 => {
                return Err(format!(
                    "Crunchyroll rejected the etp_rt cookie (HTTP {0}): {1}",
                    status.as_u16(),
                    text.trim()
                ));
            }
            _ => return Err(format!("auth failed: HTTP {0}: {1}", status.as_u16(), text.trim())),
        }

        let parsed: TokenResponse = serde_json::from_str(&text).map_err(|e| format!("bad auth response: {e}"))?;
        if parsed.access_token.is_empty() {
            return Err("auth response had no access_token".into());
        }
        let expires = if parsed.expires_in == 0 { 300 } else { parsed.expires_in };
        Ok((parsed.access_token, expires))
    }
}
