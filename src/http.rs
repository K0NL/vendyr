//! Shared HTTP helpers.

pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

/// A browser-like client used for every request, to either service.
pub fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("failed to build http client")
}

/// Locale aliases so "en" / "eng" / "日本語" etc. all resolve to CR locales.
pub fn normalize_locale(raw: &str) -> String {
    let k = raw.trim().to_lowercase();
    let alias = match k.as_str() {
        "en" | "eng" | "english" => "en-US",
        "de" | "deu" | "ger" | "german" | "deutsch" => "de-DE",
        "fr" | "fra" | "fre" | "french" | "francais" => "fr-FR",
        "es" | "spa" | "spanish" | "espanol" => "es-419",
        "es-es" => "es-ES",
        "pt" | "por" | "portuguese" | "pt-br" => "pt-BR",
        "pt-pt" => "pt-PT",
        "it" | "ita" | "italian" => "it-IT",
        "ru" | "rus" | "russian" => "ru-RU",
        "ar" | "ara" | "arabic" => "ar-SA",
        "ja" | "jpn" | "japanese" => "ja-JP",
        "hi" | "hin" | "hindi" => "hi-IN",
        "id" | "ind" | "indonesian" => "id-ID",
        "vi" | "vie" | "vietnamese" | "tieng viet" => "vi-VN",
        "th" | "tha" | "thai" => "th-TH",
        "tr" | "tur" | "turkish" | "turkce" => "tr-TR",
        "pl" | "pol" | "polish" => "pl-PL",
        "ko" | "kor" | "korean" => "ko-KR",
        // Canonical form is a lowercase language and an uppercase region, so
        // that a round-trip through the config still matches the dropdown.
        other => {
            return match other.split_once('-') {
                Some((lang, region)) => format!("{lang}-{}", region.to_uppercase()),
                None => other.to_string(),
            }
        }
    };
    alias.to_string()
}

/// True when the response body marks a KAT-3002 stream-limit error.
pub fn is_stream_limit(status: u16, text: &str) -> bool {
    matches!(status, 400 | 403 | 409 | 420 | 429)
        && (text.contains("KAT-3002") || text.contains("\"code\": 3002") || text.contains("\"code\":\"KAT-3002\""))
}

/// What a refused playback request is reported as when the cause is the cap
/// on active sessions. The code that raises it and the code that reacts to it
/// share this one string: they used to carry their own wording, and when the
/// two drifted apart the reaction silently stopped firing.
pub const STREAM_LIMIT_MESSAGE: &str = "Crunchyroll stream limit reached (KAT-3002): too many active streams. Close other players/devices, wait a bit, or purge orphaned sessions.";

/// Whether an error means the active-session cap was hit, in any of the forms
/// it reaches us: our own message, the service's error name, or a bare 420.
pub fn is_stream_limit_message(e: &str) -> bool {
    e.contains("KAT-3002") || e.contains("TOO_MANY_ACTIVE_STREAMS") || e.contains("HTTP 420")
}

/// Whether an error means the service turned the request away for now, with
/// too many sessions open or too many requests made, rather than failing for
/// a reason that belongs to the episode itself. These pass if left alone.
pub fn is_refusal(e: &str) -> bool {
    let lower = e.to_lowercase();
    is_stream_limit_message(e)
        || e.contains("HTTP 429")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    #[test]
    fn the_message_we_raise_is_one_we_recognise() {
        // the exact mismatch that left the session purge unable to fire
        assert!(is_stream_limit_message(STREAM_LIMIT_MESSAGE));
        assert!(is_refusal(STREAM_LIMIT_MESSAGE));
    }

    #[test]
    fn every_form_of_the_session_cap_is_recognised() {
        assert!(is_stream_limit_message("playback error: TOO_MANY_ACTIVE_STREAMS"));
        assert!(is_stream_limit_message("playback failed: HTTP 420: slow down"));
        assert!(is_stream_limit(420, "{\"code\":\"KAT-3002\"}"));
    }

    #[test]
    fn rate_limits_are_refusals_whichever_request_hit_them() {
        assert!(is_refusal("playback failed: HTTP 429: Too Many Requests"));
        assert!(is_refusal("episode info failed: HTTP 429: "));
        assert!(is_refusal("license request failed: HTTP 429: rate limit exceeded"));
        assert!(is_refusal("HIDIVE rejected the token (HTTP 429): slow down"));
    }

    #[test]
    fn failures_that_belong_to_the_episode_are_not_refusals() {
        for e in [
            "playback failed: HTTP 404: not found",
            "playback failed: HTTP 403: premium only",
            "video download: segment 12 failed",
            "could not decrypt this episode with any of the 11 bundled device(s)",
            "ffmpeg mux failed: Invalid data found",
            // a number that merely contains 420 or 429 must not match
            "video download: got 4290 of 5000 bytes",
        ] {
            assert!(!is_refusal(e), "{e} should not be treated as a refusal");
        }
    }
}
