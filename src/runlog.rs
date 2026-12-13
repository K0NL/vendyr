//! A plain-text record of each run, kept beside the executable as
//! `sylarys.log`.
//!
//! The window shows an error for a few seconds and then moves on, which left
//! nothing to read once a queue had failed. Every line is scrubbed of anything
//! that could carry a credential before it is written.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Past this size the log is set aside as `sylarys.log.old` and started again.
const MAX_BYTES: u64 = 1024 * 1024;

/// Longest line worth keeping; an error can quote a whole response body.
const MAX_LINE: usize = 1500;

/// A run of this many token-like characters is treated as a secret. The
/// account cookie is 36 characters and session tokens are far longer, while
/// ordinary words, episode ids and file names fall short of it.
const SECRET_RUN: usize = 32;

fn log_path() -> PathBuf {
    crate::config::config_path().join("vendyr.log")
}

/// Append one line, stamped with the local time. Any failure is ignored:
/// keeping a log must never be the reason a download stops.
pub fn line(text: &str) {
    let path = log_path();
    rotate_if_large(&path);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}  {}", timestamp(), scrub(text));
    }
}

fn rotate_if_large(path: &Path) {
    let too_big = std::fs::metadata(path).map(|m| m.len() > MAX_BYTES).unwrap_or(false);
    if too_big {
        let old = path.with_extension("log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(path, &old);
    }
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '=' | '+' | '/' | '~')
}

/// Make a line safe to keep on disk.
///
/// Three things are removed: the query string of any URL, since signed links
/// carry their signature there; whatever follows `Bearer`; and any long run
/// of token-like characters, which covers cookies and session tokens however
/// they happen to be quoted. Line breaks are flattened so one event stays one
/// line.
pub fn scrub(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();

    let mut out = String::with_capacity(flat.len());
    for (i, word) in flat.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&scrub_word(word));
    }

    // a bearer token is the word after "Bearer", whatever its length
    let mut cleaned = String::with_capacity(out.len());
    let mut redact_next = false;
    for (i, word) in out.split(' ').enumerate() {
        if i > 0 {
            cleaned.push(' ');
        }
        if redact_next && !word.is_empty() {
            cleaned.push_str("[redacted]");
            redact_next = false;
        } else {
            cleaned.push_str(word);
            if word.trim_matches(|c: char| !c.is_ascii_alphabetic()).eq_ignore_ascii_case("bearer") {
                redact_next = true;
            }
        }
    }

    if cleaned.chars().count() > MAX_LINE {
        let mut cut: String = cleaned.chars().take(MAX_LINE).collect();
        cut.push_str(" [...]");
        cut
    } else {
        cleaned
    }
}

/// Scrub one space-separated word: drop a URL's query string, then blank any
/// long token-like run that is left.
fn scrub_word(word: &str) -> String {
    let word = match (word.find("http://").or_else(|| word.find("https://")), word.find('?')) {
        (Some(at), Some(q)) if q > at => {
            // keep any closing punctuation that followed the link
            let tail: String = word[q..]
                .chars()
                .rev()
                .take_while(|c| matches!(c, ')' | ']' | '"' | '\'' | ',' | '.' | ';' | ':'))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{}?[query removed]{tail}", &word[..q])
        }
        _ => word.to_string(),
    };

    let mut out = String::with_capacity(word.len());
    let mut run = String::new();
    // a NUL marks the end, so the last run is flushed like any other
    for c in word.chars().chain(std::iter::once('\0')) {
        if is_token_char(c) {
            run.push(c);
            continue;
        }
        if looks_secret(&run) {
            out.push_str("[redacted]");
        } else {
            out.push_str(&run);
        }
        run.clear();
        if c != '\0' {
            out.push(c);
        }
    }
    out
}

/// A long run is only a secret if it is not plainly a path or a link, both of
/// which are made of the same characters and are worth being able to read.
fn looks_secret(run: &str) -> bool {
    if run.chars().count() < SECRET_RUN {
        return false;
    }
    // links and paths are long too, but their pieces are short
    let longest_piece = run
        .split(|c| c == '/' || c == '.')
        .map(|p| p.chars().count())
        .max()
        .unwrap_or(0);
    longest_piece >= SECRET_RUN
}

#[cfg(windows)]
fn timestamp() -> String {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(st: *mut SystemTime);
    }
    let mut st = SystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        millis: 0,
    };
    // SAFETY: GetLocalTime only writes the eight fields of the struct it is given.
    unsafe { GetLocalTime(&mut st) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.year, st.month, st.day, st.hour, st.minute, st.second
    )
}

#[cfg(unix)]
fn timestamp() -> String {
    // SAFETY: time() accepts a null pointer, and localtime_r only writes the
    // struct it is handed. A zeroed tm is a valid one to hand it.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(not(any(windows, unix)))]
fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("t+{secs}")
}

#[cfg(test)]
mod tests {
    use super::scrub;

    // Made-up values in the shapes the real ones take.
    const COOKIE: &str = "0a1b2c3d-4e5f-6a7b-8c9d-0e1f2a3b4c5d";
    const JWT: &str = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ0ZXN0LXVzZXItMDAwMSIsImV4cCI6MTcwMDAwMDAwMH0.c2lnbmF0dXJlLXBsYWNlaG9sZGVyLTAwMDAwMDAwMDAwMA";

    #[test]
    fn a_signed_link_loses_its_query_string_but_keeps_its_address() {
        let line = format!(
            "manifest fetch failed: error sending request for url (https://cdn.example.test/evs3/abc/manifest.mpd?Policy={JWT}&Signature=abc123&Key-Pair-Id=K1)"
        );
        let out = scrub(&line);
        assert!(out.contains("https://cdn.example.test/evs3/abc/manifest.mpd?[query removed])"), "{out}");
        assert!(!out.contains("Policy") && !out.contains("Signature") && !out.contains(JWT), "{out}");
    }

    #[test]
    fn a_bearer_token_is_removed_whatever_its_length() {
        assert_eq!(scrub("sent Authorization: Bearer abc123 to the server"), "sent Authorization: Bearer [redacted] to the server");
        assert!(!scrub(&format!("header was Bearer {JWT}")).contains("eyJ"));
    }

    #[test]
    fn a_cookie_or_token_is_removed_however_it_is_quoted() {
        for line in [
            format!("auth failed: HTTP 401: {{\"etp_rt\":\"{COOKIE}\"}}"),
            format!("cookie={COOKIE}; path=/"),
            format!("token '{JWT}' was rejected"),
        ] {
            let out = scrub(&line);
            assert!(!out.contains(COOKIE) && !out.contains(JWT), "leaked in: {out}");
            assert!(out.contains("[redacted]"), "{out}");
        }
    }

    #[test]
    fn ordinary_lines_are_left_readable() {
        for line in [
            "episode 3/11: S01E03 — Black Wolf Nightslayer",
            "  FAILED: playback failed: HTTP 429: Too Many Requests",
            "  stage: Downloading en-US audio",
            "Crunchyroll stream limit reached (KAT-3002): too many active streams.",
            "  finished: E:\\Tv\\Some Show (2023)\\Season 01\\S01E03 - A Title [en-US+ja-JP].mkv",
            "subtitle tracks offered: de-DE, en-US, en-US (cc), es-419, fr-FR, pt-BR",
        ] {
            assert_eq!(scrub(line), line);
        }
    }

    #[test]
    fn a_long_path_or_link_is_not_mistaken_for_a_secret() {
        let line = "wrote C:/Users/someone/AppData/Local/Temp/sylarys_G50UZVMG7/video_segs/segment_00042.m4s";
        assert_eq!(scrub(line), line);
        let link = "fetching https://www.crunchyroll.com/playback/v3/G50UZVMG7/web/chrome/play";
        assert_eq!(scrub(link), link);
    }

    #[test]
    fn a_line_lands_in_the_file_stamped_and_scrubbed() {
        let path = super::log_path();
        let marker = format!("log-self-test-{}", std::process::id());
        super::line(&format!("{marker} sent Bearer abc123"));
        let text = std::fs::read_to_string(&path).expect("the log file should exist");
        let written = text.lines().rev().find(|l| l.contains(&marker)).expect("our line");
        assert!(written.ends_with("sent Bearer [redacted]"), "{written}");
        // "2026-12-08 12:45:05  ..." : a date, a time, then the text
        let stamp: Vec<&str> = written.splitn(3, ' ').collect();
        assert_eq!(stamp[0].len(), 10, "{written}");
        assert_eq!(stamp[1].len(), 8, "{written}");
        // leave the build folder as it was found
        let kept: String = text.lines().filter(|l| !l.contains(&marker)).map(|l| format!("{l}
")).collect();
        if kept.is_empty() {
            let _ = std::fs::remove_file(&path);
        } else {
            let _ = std::fs::write(&path, kept);
        }
    }

    #[test]
    fn a_multi_line_error_becomes_one_line_and_a_huge_one_is_cut() {
        assert_eq!(scrub("first\nsecond\r\nthird"), "first second  third");
        let huge = "x ".repeat(5000);
        assert!(scrub(&huge).ends_with("[...]"));
        assert!(scrub(&huge).chars().count() < 1600);
    }
}
