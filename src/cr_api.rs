//! Crunchyroll API: playback, episode metadata, seasons and series resolution.

use crate::cr_auth::AuthClient;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

// ---------------------------------------------------------------------------
// Playback
// ---------------------------------------------------------------------------

/// A downloadable subtitle track from the playback response.
#[derive(Debug, Clone, Deserialize)]
pub struct SubtitleEntry {
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub format: String,
    /// Crunchyroll includes placeholder entries (e.g. locale "none") that
    /// have no url — default it and skip empty urls downstream.
    #[serde(default)]
    pub url: String,
}

/// The `drm` object from a playback response: which DRM and where to license.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DrmInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "drmUrl")]
    pub drm_url: String,
}

/// Parsed /playback/v3 response.
#[derive(Debug, Deserialize)]
pub struct PlaybackStream {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub drm: DrmInfo,
    #[serde(default)]
    pub subtitles: HashMap<String, SubtitleEntry>,
    #[serde(default)]
    pub captions: HashMap<String, SubtitleEntry>,
    #[serde(default)]
    pub token: String,
    #[serde(default, deserialize_with = "deserialize_error")]
    pub error: String,
    #[serde(default)]
    pub reason: String,
}

/// The playback endpoint's "error" field is polymorphic: a string message on
/// failure, but CR also returns false/null/0 when playback is fine.
fn deserialize_error<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => {
            if n.as_i64() == Some(0) { Ok(String::new()) } else { Ok(n.to_string()) }
        }
        _ => Ok(String::new()),
    }
}

/// Fetch the playback stream for an episode GUID.
pub async fn get_episode(auth: &AuthClient, content_id: &str) -> Result<PlaybackStream, String> {
    let token = auth.token().await?;
    match request_playback(auth, &token, content_id).await {
        Ok(stream) => {
            if stream.error.contains("TOO_MANY_ACTIVE_STREAMS") {
                let n = purge_all_streams(auth).await;
                if n > 0 {
                    let token2 = auth.token().await?;
                    return request_playback(auth, &token2, content_id).await;
                }
            }
            Ok(stream)
        }
        Err(e) => {
            // The session cap comes back as an error: purge orphaned
            // sessions and retry once. This used to look for wording that
            // request_playback had already rewritten, so it never matched.
            if crate::http::is_stream_limit_message(&e) {
                let n = purge_all_streams(auth).await;
                if n > 0 {
                    let token2 = auth.token().await?;
                    return request_playback(auth, &token2, content_id).await;
                }
            }
            Err(e)
        }
    }
}

async fn request_playback(auth: &AuthClient, token: &str, content_id: &str) -> Result<PlaybackStream, String> {
    let url = format!(
        "https://www.crunchyroll.com/playback/v3/{}/web/chrome/play",
        content_id
    );
    // every one of these counts against the service's allowance, whether or
    // not it succeeds, so it is counted before it is sent
    crate::pacer::note_request();
    let resp = auth
        .http()
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| format!("playback request failed: {e}"))?;

    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        if crate::http::is_stream_limit(status.as_u16(), &text) {
            return Err(crate::http::STREAM_LIMIT_MESSAGE.to_string());
        }
        if status.as_u16() == 429 {
            crate::pacer::note_refusal();
        }
        return Err(format!("playback failed: HTTP {0}: {1}", status.as_u16(), text.trim()));
    }

    let stream: PlaybackStream = serde_json::from_str(&text).map_err(|e| {
        let _ = std::fs::write("playback_dump.json", &text);
        format!("bad playback response: {e} (raw response saved to playback_dump.json)")
    })?;
    if !stream.error.is_empty() {
        let reason = if stream.reason.is_empty() { String::new() } else { format!(" ({})", stream.reason) };
        return Err(format!("playback error: {}{reason}", stream.error));
    }
    Ok(stream)
}

/// The skip markers Crunchyroll's own player uses for an episode: where its
/// intro, credits, recap and preview fall.
///
/// They are published as a plain file per episode, with no sign-in, and
/// fetching one is not a playback request, so it does not count against the
/// request limit. Plenty of episodes have none; that, and any failure to
/// fetch, both come back as an empty list, since a file without chapters is
/// still a good file.
pub async fn get_skip_markers(http: &reqwest::Client, guid: &str) -> Vec<crate::chapters::Marker> {
    let url = format!("https://static.crunchyroll.com/skip-events/production/{guid}.json");
    let Ok(resp) = http.get(&url).send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    match resp.text().await {
        Ok(text) => crate::chapters::parse_markers(&text),
        Err(_) => Vec::new(),
    }
}

/// Best-effort purge of every active playback session (orphaned streams from
/// crashed/killed runs). Returns how many DELETEs we attempted.
pub async fn purge_all_streams(auth: &AuthClient) -> usize {
    let bearer = match auth.token().await {
        Ok(t) => t,
        Err(_) => return 0,
    };
    let text = {
        let resp = auth
            .http()
            .get("https://www.crunchyroll.com/playback/v2/history")
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {bearer}"))
            .send()
            .await;
        let resp = match resp { Ok(r) => r, Err(_) => return 0 };
        match resp.text().await { Ok(t) => t, Err(_) => return 0 }
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return 0,
    };
    let mut n = 0usize;
    if let Some(items) = value.get("data").and_then(|d| d.as_array()) {
        for item in items {
            let id = item
                .get("content")
                .and_then(|c| c.get("id"))
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let session = item
                .get("token")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    item.get("session")
                        .and_then(|s| s.get("id"))
                        .and_then(|v| v.as_str())
                })
                .unwrap_or("");
            if id.is_empty() || session.is_empty() {
                continue;
            }
            delete_stream(auth, id, session).await;
            n += 1;
        }
    }
    n
}

/// Delete a playback session so CR does not count it as "still playing".
pub async fn delete_stream(auth: &AuthClient, content_id: &str, token: &str) {
    let bearer = match auth.token().await {
        Ok(t) => t,
        Err(_) => return,
    };
    let _ = auth
        .http()
        .delete(format!("https://www.crunchyroll.com/playback/v1/token/{content_id}/{token}"))
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {bearer}"))
        .send()
        .await;
}

// ---------------------------------------------------------------------------
// Episode metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DubVersion {
    #[serde(default)]
    pub guid: String,
    #[serde(default, rename = "audio_locale")]
    pub audio_locale: String,
    #[serde(default)]
    pub locale: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct EpisodeMetadata {
    #[serde(default)]
    pub audio_locale: String,
    #[serde(default)]
    pub episode_number: i64,
    #[serde(default)]
    pub season_number: i64,
    #[serde(default)]
    pub series_title: String,
    #[serde(default)]
    pub versions: Vec<DubVersion>,
}

#[derive(Debug, Deserialize)]
pub struct EpisodeInfo {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub episode_metadata: EpisodeMetadata,
}

#[derive(Debug, Deserialize)]
struct CmsObjectsResponse {
    #[serde(default)]
    data: Vec<EpisodeInfo>,
}

/// Fetch title / episode numbers / dub versions for an episode GUID.
pub async fn get_episode_info(auth: &AuthClient, id: &str) -> Result<EpisodeInfo, String> {
    let token = auth.token().await?;
    let url = format!(
        "https://www.crunchyroll.com/content/v2/cms/objects/{id}?ratings=true&preferred_audio_language=ja-JP&locale=en-US"
    );
    let resp = auth
        .http()
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| format!("episode info request failed: {e}"))?;

    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("episode info failed: HTTP {0}: {1}", status.as_u16(), text.trim()));
    }
    let parsed: CmsObjectsResponse = serde_json::from_str(&text)
        .map_err(|e| format!("bad episode info response: {e}"))?;
    parsed
        .data
        .into_iter()
        .next()
        .ok_or_else(|| format!("episode info response had no data for {id}"))
}

// ---------------------------------------------------------------------------
// Seasons / series
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct SeasonListing {
    pub id: String,
    pub season_number: i64,
    pub title: String,
}

#[derive(Debug)]
pub struct EpisodeListing {
    pub id: String,
    pub title: String,
    /// Length in seconds, zero when the listing does not say.
    pub duration_secs: u32,
    /// When subscribers can first watch it, as an ISO date and time; blank
    /// when the listing does not say.
    pub available_from: String,
    pub season_number: i64,
    pub episode_number: i64,
    pub series_title: String,
    pub dub_guids: HashMap<String, String>, // audio_locale -> episode guid for that dub
}

async fn paginate_cms(auth: &AuthClient, base_url: &str) -> Result<Vec<serde_json::Value>, String> {
    let mut items = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut start: u64 = 0;
    let limit: u64 = 100;
    let mut total: Option<u64> = None;
    for _ in 0..100 {
        let token = auth.token().await?;
        let page_url = format!("{base_url}&start={start}&limit={limit}");
        let resp = auth
            .http()
            .get(&page_url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| format!("cms listing failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("cms listing failed: HTTP {0}: {1}", status.as_u16(), text.trim()));
        }
        #[derive(Deserialize)]
        struct Page {
            #[serde(default)]
            data: Vec<serde_json::Value>,
            #[serde(default)]
            total: Option<u64>,
        }
        let page: Page = serde_json::from_str(&text)
            .map_err(|e| format!("bad cms response: {e}"))?;
        if let Some(t) = page.total {
            total = Some(t);
        }
        let fresh = page.data.len();
        for it in page.data {
            let id = it
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // skip duplicates (the CMS sometimes ignores `start` and repeats)
            if id.is_empty() || seen.insert(id) {
                items.push(it);
            }
        }
        start += limit;
        if fresh == 0 {
            break;
        }
        if let Some(t) = total {
            if start >= t {
                break;
            }
        }
    }
    Ok(items)
}

/// List all episodes of a season, sorted by episode number.
pub async fn get_season_episodes(auth: &AuthClient, season_id: &str) -> Result<Vec<EpisodeListing>, String> {
    let base = format!(
        "https://www.crunchyroll.com/content/v2/cms/seasons/{season_id}/episodes?preferred_audio_language=ja-JP&locale=en-US"
    );
    let items = paginate_cms(auth, &base).await?;
    let mut out = Vec::new();
    let mut out_seen: HashSet<String> = HashSet::new();
    for (idx, item) in items.iter().enumerate() {
        let meta = item.get("episode_metadata").cloned().unwrap_or(serde_json::Value::Null);
        // the CMS listing can include non-episode entries (collections, etc.)
        if meta.is_null() && item.get("episode_number").is_none() {
            continue;
        }
        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if !id.is_empty() && !out_seen.insert(id) {
            continue;
        }
        let ep_num = meta
            .get("episode_number")
            .and_then(|v| v.as_i64())
            .or_else(|| item.get("episode_number").and_then(|v| v.as_i64()))
            .unwrap_or(idx as i64 + 1);
        let season_num = meta
            .get("season_number")
            .and_then(|v| v.as_i64())
            .or_else(|| item.get("season_number").and_then(|v| v.as_i64()))
            .unwrap_or(1);
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let series_title = meta
            .get("series_title")
            .and_then(|v| v.as_str())
            .or_else(|| item.get("series_title").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();

        let mut dubs: HashMap<String, String> = HashMap::new();
        if let Some(versions) = meta.get("versions").and_then(|v| v.as_array()) {
            for v in versions {
                let guid = v.get("guid").and_then(|g| g.as_str()).unwrap_or("").to_string();
                let locale = v
                    .get("audio_locale")
                    .and_then(|g| g.as_str())
                    .unwrap_or("")
                    .to_string();
                if !guid.is_empty() && !locale.is_empty() {
                    dubs.insert(locale, guid);
                }
            }
        }

        let duration_secs = meta
            .get("duration_ms")
            .or_else(|| item.get("duration_ms"))
            .and_then(|v| v.as_u64())
            .map(|ms| (ms / 1000) as u32)
            .unwrap_or(0);

        let available_from = meta
            .get("premium_available_date")
            .or_else(|| item.get("premium_available_date"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        out.push(EpisodeListing {
            id: item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            title,
            duration_secs,
            available_from,
            season_number: season_num,
            episode_number: ep_num,
            series_title,
            dub_guids: dubs,
        });
    }
    out.sort_by_key(|e| (e.season_number, e.episode_number));
    Ok(out)
}

/// List seasons for a series.
pub async fn get_seasons(auth: &AuthClient, series_id: &str) -> Result<Vec<SeasonListing>, String> {
    let base = format!(
        "https://www.crunchyroll.com/content/v2/cms/series/{series_id}/seasons?preferred_audio_language=ja-JP&locale=en-US"
    );
    let items = paginate_cms(auth, &base).await?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<SeasonListing> = items
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if id.is_empty() || !seen.insert(id.clone()) {
                return None;
            }
            Some(SeasonListing {
                id,
                season_number: item.get("season_number").and_then(|v| v.as_i64()).unwrap_or(0),
                title: item.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            })
        })
        .collect();
    out.sort_by_key(|s| (s.season_number, s.title.clone()));
    Ok(out)
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

async fn get_value(auth: &AuthClient, url: &str, what: &str) -> Result<serde_json::Value, String> {
    let token = auth.token().await?;
    let resp = auth
        .http()
        .get(url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| format!("{what} failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("{what} failed: HTTP {0}: {1}", status.as_u16(), text.trim()));
    }
    serde_json::from_str(&text).map_err(|e| format!("bad {what} response: {e}"))
}

/// One series, with what is needed to show it.
#[derive(Debug, Clone, Default)]
pub struct SeriesCard {
    pub id: String,
    pub title: String,
    pub description: String,
    /// Address of the tall artwork at about the width asked for; blank if none.
    pub poster_tall: String,
    /// The wide artwork, small enough for a list row.
    pub thumb_wide: String,
    /// The wide artwork, large enough to sit behind a header.
    pub poster_wide: String,
    pub year: Option<i64>,
    pub seasons: Option<i64>,
    pub episodes: Option<i64>,
}

/// The address of one kind of artwork ("poster_tall", "poster_wide") at the
/// smallest size that is at least `min_width` across, or the largest there is.
fn image_url(item: &serde_json::Value, kind: &str, min_width: u64) -> String {
    let sizes = item
        .get("images")
        .and_then(|i| i.get(kind))
        .and_then(|k| k.get(0))
        .and_then(|s| s.as_array());
    let Some(sizes) = sizes else { return String::new() };
    let width = |s: &serde_json::Value| s.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
    let mut sorted: Vec<&serde_json::Value> = sizes.iter().collect();
    sorted.sort_by_key(|s| width(s));
    sorted
        .iter()
        .find(|s| width(s) >= min_width)
        .or(sorted.last())
        .and_then(|s| s.get("source"))
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string()
}

fn series_card(item: &serde_json::Value) -> Option<SeriesCard> {
    let id = item.get("id").and_then(|v| v.as_str()).filter(|id| !id.is_empty())?;
    // a search item keeps its counts under series_metadata; a series
    // looked up by id carries them itself
    let meta = item.get("series_metadata").unwrap_or(item);
    let number = |key: &str| meta.get(key).and_then(|v| v.as_i64()).filter(|n| *n > 0);
    Some(SeriesCard {
        id: id.to_string(),
        title: item.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string(),
        description: item.get("description").and_then(|v| v.as_str()).unwrap_or("").trim().to_string(),
        poster_tall: image_url(item, "poster_tall", 240),
        thumb_wide: image_url(item, "poster_wide", 320),
        poster_wide: image_url(item, "poster_wide", 800),
        year: number("series_launch_year"),
        seasons: number("season_count"),
        episodes: number("episode_count"),
    })
}

/// Search series by name, best match first, with artwork and descriptions.
pub async fn search_series_cards(auth: &AuthClient, query: &str) -> Result<Vec<SeriesCard>, String> {
    let url = format!(
        "https://www.crunchyroll.com/content/v2/discover/search?q={}&n=20&type=series&locale=en-US",
        urlencoding::encode(query)
    );
    let value = get_value(auth, &url, "search").await?;
    let mut out: Vec<SeriesCard> = Vec::new();
    for group in value.get("data").and_then(|d| d.as_array()).into_iter().flatten() {
        for item in group.get("items").and_then(|i| i.as_array()).into_iter().flatten() {
            let is_series = item.get("type").and_then(|v| v.as_str()).map_or(true, |t| t == "series");
            if let Some(card) = series_card(item).filter(|_| is_series) {
                if !out.iter().any(|seen| seen.id == card.id) {
                    out.push(card);
                }
            }
        }
    }
    Ok(out)
}

/// One series looked up by id, for a series reached by link rather than search.
pub async fn get_series_card(auth: &AuthClient, series_id: &str) -> Result<SeriesCard, String> {
    let url = format!("https://www.crunchyroll.com/content/v2/cms/series/{series_id}?locale=en-US");
    let value = get_value(auth, &url, "series lookup").await?;
    value
        .get("data")
        .and_then(|d| d.get(0))
        .and_then(series_card)
        .ok_or_else(|| format!("no series found for {series_id}"))
}

#[cfg(test)]
mod card_tests {
    use super::*;

    fn item() -> serde_json::Value {
        serde_json::json!({
            "id": "GG5H5XQX4",
            "title": " A Show ",
            "description": "About things.",
            "type": "series",
            "series_metadata": {"episode_count": 38, "season_count": 2, "series_launch_year": 2023},
            "images": {
                "poster_tall": [[
                    {"width": 60, "height": 90, "source": "tall-60"},
                    {"width": 240, "height": 360, "source": "tall-240"},
                    {"width": 480, "height": 720, "source": "tall-480"}
                ]],
                "poster_wide": [[
                    {"width": 1920, "height": 1080, "source": "wide-1920"},
                    {"width": 320, "height": 180, "source": "wide-320"},
                    {"width": 800, "height": 450, "source": "wide-800"}
                ]]
            }
        })
    }

    #[test]
    fn a_series_becomes_a_card_with_artwork_at_sensible_sizes() {
        let card = series_card(&item()).expect("a card");
        assert_eq!(card.id, "GG5H5XQX4");
        assert_eq!(card.title, "A Show");
        assert_eq!(card.poster_tall, "tall-240");
        assert_eq!(card.thumb_wide, "wide-320", "the smallest that is wide enough, whatever the order");
        assert_eq!(card.poster_wide, "wide-800");
        assert_eq!((card.year, card.seasons, card.episodes), (Some(2023), Some(2), Some(38)));
    }

    #[test]
    fn artwork_smaller_than_asked_for_is_better_than_none() {
        assert_eq!(image_url(&item(), "poster_tall", 5000), "tall-480");
        assert_eq!(image_url(&item(), "promo_image", 100), "");
    }

    #[test]
    fn an_item_without_an_id_is_not_a_series() {
        assert!(series_card(&serde_json::json!({"title": "x"})).is_none());
        let bare = series_card(&serde_json::json!({"id": "G1", "season_count": 3})).expect("a card");
        assert_eq!((bare.seasons, bare.year), (Some(3), None));
        assert_eq!(bare.poster_tall, "");
    }
}

// ---------------------------------------------------------------------------
// URL resolution
// ---------------------------------------------------------------------------

/// What kind of target a URL (or bare GUID) points at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UrlType {
    Episode,
    Season,
    Series,
}

/// figure out if the url is an episode, season, or series
pub fn parse_url_type(url: &str) -> Result<(UrlType, String), String> {
    let clean = url.split('?').next().unwrap_or(url).split('#').next().unwrap_or(url).trim();
    let parts: Vec<&str> = clean.split('/').filter(|p| !p.is_empty()).collect();

    // bare GUID / id
    if parts.len() == 1 && !clean.contains('.') && clean.len() >= 8 {
        return Ok((UrlType::Series, clean.to_string()));
    }
    // shorthand: "series/ID", "episode/ID", "watch/ID"
    if parts.len() == 2 && matches!(parts[0], "series" | "season" | "episode" | "watch") {
        let t = match parts[0] {
            "watch" | "episode" => UrlType::Episode,
            "season" => UrlType::Season,
            _ => UrlType::Series,
        };
        return Ok((t, parts[1].to_string()));
    }
    for (i, part) in parts.iter().enumerate() {
        if i + 1 < parts.len() {
            match *part {
                "watch" | "episode" => return Ok((UrlType::Episode, parts[i + 1].to_string())),
                "season" => return Ok((UrlType::Season, parts[i + 1].to_string())),
                "series" => return Ok((UrlType::Series, parts[i + 1].to_string())),
                _ => {}
            }
        }
    }
    Err(format!("could not determine episode/season/series from: {url}"))
}

/// If a URL or string embeds a GUID-style token (starts with GR), return it.
pub fn extract_guid(raw: &str) -> Option<String> {
    let token = raw
        .split('/')
        .filter_map(|p| p.split(['?', '#']).next())
        .find(|p| p.len() >= 8 && p.chars().all(|c| c.is_ascii_alphanumeric()))?
        .to_string();
    if token.starts_with("GR") { Some(token) } else { None }
}
