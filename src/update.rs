//! Checking whether a newer release exists.
//!
//! The project's public home is asked for its latest release, and the tag is
//! compared with the version this program was built as. Nothing is
//! downloaded or installed: the most this does is offer to open the release
//! page in a browser.
//!
//! One request, to one address, with no sign-in. It carries the program's
//! name and version and nothing about the person running it.

/// Where the latest release is described. The project's GitLab home is
/// public, so this needs no token; the GitHub copy is private and would.
const LATEST_URL: &str = "https://gitlab.com/api/v4/projects/K0NL1%2Fsylarys/releases/permalink/latest";

/// The only place a release link is allowed to lead.
const PROJECT_PAGES: &str = "https://gitlab.com/K0NL1/sylarys/";

/// Where to send someone when the answer names no usable page of its own.
pub const RELEASES_PAGE: &str = "https://gitlab.com/K0NL1/sylarys/-/releases";

/// A published release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The tag, as published: `v0.5.2`.
    pub tag: String,
    /// The page describing it.
    pub page: String,
}

/// `v0.5.2` or `0.5.2` as numbers. A missing part counts as zero, and
/// anything after a `-` or `+` (a pre-release or build label) is ignored.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(p) => p.parse().ok()?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(p) => p.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Whether `candidate` is a later version than `current`. A version that
/// cannot be read is never treated as newer: a tag we do not understand is
/// not a reason to tell someone to update.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(c), Some(now)) => c > now,
        _ => false,
    }
}

/// The release described by the service's answer.
///
/// The page link is only believed when it points into the project itself.
/// It is opened in a browser on a click, so an answer that named some other
/// address must not be able to send anyone there.
pub fn parse_release(json: &str) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = v.get("tag_name")?.as_str()?.trim();
    parse_version(tag)?;
    let page = v
        .get("_links")
        .and_then(|l| l.get("self"))
        .and_then(|s| s.as_str())
        .filter(|url| url.starts_with(PROJECT_PAGES) && !url.contains(char::is_whitespace))
        .unwrap_or(RELEASES_PAGE);
    Some(Release { tag: tag.to_string(), page: page.to_string() })
}

/// Ask for the latest release. `Ok(Some)` when it is newer than `current`,
/// `Ok(None)` when this is the latest, `Err` when the question could not be
/// answered.
pub async fn check(current: &str) -> Result<Option<Release>, String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("sylarys/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(LATEST_URL)
        .send()
        .await
        .map_err(|_| "could not reach gitlab.com".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("gitlab.com answered {}", resp.status().as_u16()));
    }
    let body = resp.text().await.map_err(|_| "the answer was cut short".to_string())?;
    let latest = parse_release(&body).ok_or("the answer was not a release")?;
    Ok(is_newer(&latest.tag, current).then_some(latest))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The fields of a real answer that matter, with the rest left out.
    const ANSWER: &str = r#"{
        "name": "v0.5.1 - Skip markers as chapters",
        "tag_name": "v0.5.1",
        "upcoming_release": false,
        "_links": {"self": "https://gitlab.com/K0NL1/sylarys/-/releases/v0.5.1"}
    }"#;

    #[test]
    fn versions_are_read_with_or_without_the_v() {
        assert_eq!(parse_version("v0.5.2"), Some((0, 5, 2)));
        assert_eq!(parse_version("0.5.2"), Some((0, 5, 2)));
        assert_eq!(parse_version(" V1.0 "), Some((1, 0, 0)));
        assert_eq!(parse_version("2"), Some((2, 0, 0)));
        assert_eq!(parse_version("v1.2.3-beta.1"), Some((1, 2, 3)));
        assert_eq!(parse_version("v1.2.3+build7"), Some((1, 2, 3)));
    }

    #[test]
    fn things_that_are_not_versions_are_not_read_as_one() {
        for text in ["", "v", "latest", "v1.x", "1.2.3.4", "v-1", "1..2"] {
            assert_eq!(parse_version(text), None, "{text:?}");
        }
    }

    #[test]
    fn later_means_later_as_numbers_not_as_text() {
        assert!(is_newer("v0.5.2", "0.5.1"));
        assert!(is_newer("v0.10.0", "0.9.9")); // "10" sorts before "9" as text
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(!is_newer("v0.5.1", "0.5.1"));
        assert!(!is_newer("v0.5.0", "0.5.1"));
    }

    #[test]
    fn a_tag_that_cannot_be_read_is_never_an_update() {
        assert!(!is_newer("nightly", "0.5.1"));
        assert!(!is_newer("v9.9.9", "unknown"));
    }

    #[test]
    fn the_release_is_read_from_the_real_answer() {
        assert_eq!(
            parse_release(ANSWER),
            Some(Release {
                tag: "v0.5.1".to_string(),
                page: "https://gitlab.com/K0NL1/sylarys/-/releases/v0.5.1".to_string(),
            })
        );
    }

    #[test]
    fn a_link_that_leaves_the_project_is_replaced_with_the_releases_page() {
        for link in [
            "https://example.com/sylarys/-/releases/v9.9.9",
            "https://gitlab.com/someone-else/sylarys/-/releases/v9.9.9",
            "http://gitlab.com/K0NL1/sylarys/-/releases/v9.9.9",
            "file:///C:/Windows/System32/calc.exe",
            "https://gitlab.com/K0NL1/sylarys/ --flag",
        ] {
            let json = format!(r#"{{"tag_name":"v9.9.9","_links":{{"self":"{link}"}}}}"#);
            assert_eq!(parse_release(&json).unwrap().page, RELEASES_PAGE, "{link}");
        }
        // and with no link at all
        assert_eq!(parse_release(r#"{"tag_name":"v9.9.9"}"#).unwrap().page, RELEASES_PAGE);
    }

    #[test]
    fn an_answer_that_is_not_a_release_gives_nothing() {
        assert_eq!(parse_release(""), None);
        assert_eq!(parse_release("<html>Sign in</html>"), None);
        assert_eq!(parse_release(r#"{"message":"404 Not Found"}"#), None);
        assert_eq!(parse_release(r#"{"tag_name":"nightly"}"#), None);
        assert_eq!(parse_release(r#"{"tag_name":42}"#), None);
    }
}
