//! HIDIVE content API: Algolia search, series/season/episode listing, and
//! the playback-context chain. All endpoint paths and response shapes below
//! were verified against the live API on 2026-12-12.
//!
//! Chain: search (Algolia) -> series -> season -> episode
//! (`/v4/vod/{id}?includePlaybackDetails=URL` gives `playerUrlCallback`) ->
//! playback JSON (DASH manifest URL + DRM jwt) -> MPD (Widevine/PlayReady
//! PSSH inside).

use serde::Deserialize;

const API: &str = "https://hidive.api.onvesper.com/api";
const ALGOLIA_HOST: &str = "https://h99xldr8mj-dsn.algolia.net";
const ALGOLIA_APP_ID: &str = "H99XLDR8MJ";
/// Public search key embedded in the HIDIVE web bundle; safe to ship.
const ALGOLIA_KEY: &str = "e55ccb3db0399eabe2bfc37a0314c346";
const ALGOLIA_INDEX: &str = "prod-dce.hidive-livestreaming-events";

#[derive(Debug, Deserialize)]
pub struct Series {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "longDescription", default)]
    pub long_description: String,
    /// The wide artwork, 16:9.
    #[serde(rename = "coverUrl", default)]
    pub cover_url: String,
    /// The tall artwork, 3:4.
    #[serde(rename = "posterUrl", default)]
    pub poster_url: String,
    #[serde(default)]
    pub seasons: Vec<SeriesSeason>,
}

/// One series from a search, with what is needed to show it.
#[derive(Debug, Clone)]
pub struct SeriesHit {
    pub id: u64,
    pub title: String,
    pub description: String,
    pub cover_url: String,
    pub seasons: u32,
}

/// The same picture at another size. The image host resizes on request when
/// the size is put where "original" sits in the address.
pub fn sized(url: &str, width: u32, height: u32) -> String {
    url.replacen("/original/", &format!("/{width}x{height}/"), 1)
}

#[derive(Debug, Deserialize)]
pub struct SeriesSeason {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub episode_count: u32,
}

#[derive(Debug, Deserialize)]
pub struct Episode {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub duration: u32,
    /// "AVAILABLE", or "NOT_AVAILABLE" for an episode that is listed ahead
    /// of its release.
    #[serde(rename = "onlinePlayback", default)]
    pub online_playback: String,
    #[serde(rename = "computedReleases", default)]
    pub computed_releases: Vec<ComputedRelease>,
    #[serde(rename = "episodeInformation", default)]
    pub episode_information: Option<EpisodeInformation>,
}

#[derive(Debug, Deserialize)]
pub struct ComputedRelease {
    /// When the episode comes out, as an ISO date and time.
    #[serde(default)]
    pub date: String,
}

#[derive(Debug, Deserialize)]
pub struct EpisodeInformation {
    #[serde(rename = "seasonNumber", default)]
    pub season_number: i64,
    #[serde(rename = "episodeNumber", default)]
    pub episode_number: i64,
}

impl Episode {
    /// Whether the episode can be played yet, as far as the listing says.
    pub fn is_released(&self) -> bool {
        !self.online_playback.eq_ignore_ascii_case("NOT_AVAILABLE")
    }

    /// When an unreleased episode comes out, if the listing says.
    pub fn release_date(&self) -> Option<&str> {
        self.computed_releases.iter().map(|r| r.date.trim()).find(|d| !d.is_empty())
    }
}

#[derive(Debug, Deserialize)]
pub struct SeasonPage {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub episodes: Vec<Episode>,
    #[serde(default)]
    paging: Paging,
}

#[derive(Debug, Default, Deserialize)]
struct Paging {
    #[serde(rename = "moreDataAvailable", default)]
    more_data_available: bool,
    /// Id of the last item on this page; the next page is asked for with it.
    #[serde(rename = "lastSeen", default)]
    last_seen: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct EpisodeDetail {
    #[serde(default)]
    pub title: String,
    /// Absolute URL that returns the playback JSON. Absent when the account
    /// cannot access the episode (geo/subscription).
    #[serde(rename = "playerUrlCallback", default)]
    pub player_url_callback: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Playback {
    #[serde(default)]
    pub dash: Vec<Dash>,
    /// Where the intro, credits and the like are, as the service's own
    /// player uses them to offer a skip. Kept as it came: the list may be
    /// null, and one odd entry must not cost the whole answer (see
    /// `chapters::hidive_markers`).
    #[serde(rename = "skipMarkers", default)]
    pub skip_markers: serde_json::Value,
    /// The same stretches under the words on the player's button.
    #[serde(rename = "extendedSkipMarkers", default)]
    pub extended_skip_markers: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct Dash {
    /// Signed DASH manifest URL (hdnea token, expires ~10 min).
    pub url: String,
    pub drm: DashDrm,
    #[serde(default)]
    pub subtitles: Vec<Subtitles>,
}

#[derive(Debug, Deserialize)]
pub struct DashDrm {
    /// Bearer token for the shield-drm license endpoint.
    #[serde(rename = "jwtToken")]
    pub jwt_token: String,
    /// License server URL, e.g. https://shield-drm.onvesper.com/api/v2/license
    pub url: String,
    #[serde(default)]
    pub key_systems: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Subtitles {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub format: String,
}

/// One Algolia hit for a series search.
#[derive(Debug, Deserialize)]
pub struct SearchHit {
    #[serde(rename = "objectID")]
    pub object_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub cover_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AlgoliaResponse {
    #[serde(default)]
    pub hits: Vec<AlgoliaHit>,
}

#[derive(Debug, Deserialize)]
struct AlgoliaHit {
    #[serde(rename = "objectID")]
    pub object_id: String,
    #[serde(default)]
    #[serde(rename = "type")]
    pub hit_type: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "coverUrl", default)]
    pub cover_url: String,
    #[serde(rename = "seasonsCount", default)]
    pub seasons_count: u32,
}

fn common_headers(token: &str) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    map.insert(reqwest::header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    map.insert("X-Api-Key", "857a1e5d-e35e-4fdf-805b-a87b6f8364bf".parse().unwrap());
    map.insert("X-App-Var", "6.0.1.bbf09a2".parse().unwrap());
    map.insert("realm", "dce.hidive".parse().unwrap());
    map.insert(reqwest::header::REFERER, "https://www.hidive.com/".parse().unwrap());
    map.insert(reqwest::header::ORIGIN, "https://www.hidive.com".parse().unwrap());
    map
}

async fn get_json<T: for<'de> Deserialize<'de>>(
    http: &reqwest::Client,
    token: &str,
    url: &str,
) -> Result<T, String> {
    let resp = http
        .get(url)
        .headers(common_headers(token))
        .send()
        .await
        .map_err(|e| format!("GET {url} failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    // Debug: with VENDYR_DEBUG_JSON set to a folder, every answer from the
    // API is saved there as it came, to see what a field looks like without
    // rebuilding. A playback answer holds short-lived keys: treat the folder
    // as private.
    if let Some(dir) = std::env::var_os("VENDYR_DEBUG_JSON") {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("answer-{n:02}.json")), &text);
    }
    if !status.is_success() {
        return Err(format!("GET {url}: HTTP {}: {}", status.as_u16(), crate::hidive_auth::truncate(&text)));
    }
    serde_json::from_str(&text).map_err(|e| format!("bad JSON from {url}: {e}"))
}

/// Search VOD series by name. Returns (seriesId, title) pairs.
pub async fn search_series(http: &reqwest::Client, token: &str, query: &str) -> Result<Vec<(u64, String)>, String> {
    let hits = search_series_detailed(http, token, query).await?;
    Ok(hits.into_iter().map(|h| (h.id, h.title)).collect())
}

/// Search VOD series by name, with each one's description and artwork.
pub async fn search_series_detailed(http: &reqwest::Client, _token: &str, query: &str) -> Result<Vec<SeriesHit>, String> {
    let body = serde_json::json!({
        "requests": [{
            "indexName": ALGOLIA_INDEX,
            "params": format!(
                "query={}&facetFilters=[\"type:VOD_SERIES\"]&hitsPerPage=20",
                urlencoding::encode(query)
            ),
        }]
    });
    let url = format!("{ALGOLIA_HOST}/1/indexes/*/queries?x-algolia-application-id={ALGOLIA_APP_ID}&x-algolia-api-key={ALGOLIA_KEY}");
    let resp = http
        .post(&url)
        .header("X-Algolia-Application-Id", ALGOLIA_APP_ID)
        .header("X-Algolia-API-Key", ALGOLIA_KEY)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("algolia search failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("algolia search: HTTP {}: {}", status.as_u16(), crate::hidive_auth::truncate(&text)));
    }
    #[derive(Deserialize)]
    struct QueriesResponse {
        #[serde(default)]
        results: Vec<AlgoliaResponse>,
    }
    let parsed: QueriesResponse = serde_json::from_str(&text).map_err(|e| format!("bad algolia response: {e}"))?;
    let mut out = Vec::new();
    for result in parsed.results {
        for hit in result.hits {
            // objectID looks like "VOD_SERIES_5298"
            let id = hit.object_id.trim_start_matches("VOD_SERIES_").parse::<u64>().ok();
            if let Some(id) = id {
                out.push(SeriesHit {
                    id,
                    title: hit.name,
                    description: hit.description,
                    cover_url: hit.cover_url,
                    seasons: hit.seasons_count,
                });
            }
        }
    }
    Ok(out)
}

pub async fn get_series(http: &reqwest::Client, token: &str, series_id: u64) -> Result<Series, String> {
    get_json(http, token, &format!("{API}/v4/series/{series_id}?rpp=20")).await
}

pub async fn get_season(http: &reqwest::Client, token: &str, season_id: u64) -> Result<SeasonPage, String> {
    // The API serves a season 25 episodes at a time (larger pages are
    // refused), so keep asking from the last one seen until it says that is
    // all. The cap only guards against a response that never says so.
    const MAX_PAGES: usize = 80;
    let first = format!("{API}/v4/season/{season_id}?rpp=25");
    let mut season: SeasonPage = get_json(http, token, &first).await?;
    for _ in 1..MAX_PAGES {
        let Some(last_seen) = season.paging.last_seen.filter(|_| season.paging.more_data_available) else {
            break;
        };
        let next: SeasonPage = get_json(http, token, &format!("{first}&lastSeen={last_seen}")).await?;
        if next.episodes.is_empty() {
            break;
        }
        season.paging = next.paging;
        for episode in next.episodes {
            if !season.episodes.iter().any(|e| e.id == episode.id) {
                season.episodes.push(episode);
            }
        }
    }
    Ok(season)
}

pub async fn get_episode(http: &reqwest::Client, token: &str, vod_id: u64) -> Result<EpisodeDetail, String> {
    get_json(
        http,
        token,
        &format!("{API}/v4/vod/{vod_id}?includePlaybackDetails=URL"),
    )
    .await
}

pub async fn get_playback(http: &reqwest::Client, token: &str, callback: &str) -> Result<Playback, String> {
    get_json(http, token, callback).await
}

/// Pull the Widevine PSSH (base64) out of a DASH manifest. The MPD carries
/// one `cenc:pssh` per representation per DRM system; any of them works.
pub fn widevine_pssh_from_mpd(mpd_xml: &str) -> Option<String> {
    use base64::Engine;
    const WV_SYSTEM: &[u8] = b"\xed\xef\x8b\xa9\x79\xd6\x4a\xce\xa3\xc8\x27\xdc\xd5\x1d\x21\xed";
    // Debug: when VENDYR_DEBUG_MPD is set, dump every PSSH's system id so parse
    // failures can be diagnosed without rebuilding.
    let debug = std::env::var("VENDYR_DEBUG_MPD").is_ok();
    let mut idx = 0;
    for cap in mpd_xml.match_indices("<cenc:pssh") {
        let rest = &mpd_xml[cap.0..];
        let open_end = rest.find('>')?;
        let body_start = cap.0 + open_end + 1;
        let close = mpd_xml[body_start..].find("</cenc:pssh>")?;
        let b64 = &mpd_xml[body_start..body_start + close];
        let raw = match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
            Ok(r) => r,
            Err(e) => {
                if debug {
                    eprintln!("pssh {idx}: decode fail: {e}");
                }
                return None;
            }
        };
        if debug {
            let sys = if raw.len() > 28 {
                raw[12..28].iter().map(|b| format!("{:02x}", b)).collect::<String>()
            } else {
                "short".into()
            };
            let eq = raw.len() > 28 && &raw[12..28] == WV_SYSTEM;
            let wvhex: String = WV_SYSTEM.iter().map(|b| format!("{:02x}", b)).collect();
            eprintln!("pssh {idx}: len {} sys {sys} eq={eq} const={wvhex} (len {})", raw.len(), WV_SYSTEM.len());
        }
        idx += 1;
        if raw.len() > 28 && &raw[12..28] == WV_SYSTEM {
            return Some(b64.trim().to_string());
        }
    }
    None
}
