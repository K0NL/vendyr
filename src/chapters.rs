//! Crunchyroll's skip markers (intro, credits, recap, preview), carried into
//! the finished file as chapters.
//!
//! The service's own player knows where an episode's intro and credits are
//! and offers to skip them. A downloaded file loses that unless it is written
//! into the container. Chapters are the standard place: they are named, timed
//! sections that players list, and that skip tools match by name.

/// One marked stretch of an episode, in seconds from its start.
#[derive(Debug, Clone, PartialEq)]
pub struct Marker {
    pub kind: String,
    pub start: f64,
    pub end: f64,
}

/// One chapter of the finished file, in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter {
    pub start_ms: u64,
    pub end_ms: u64,
    pub title: String,
}

/// What the stretches between markers are called.
const FILLER: &str = "Episode";

/// A gap shorter than this is folded into the chapter after it. A chapter a
/// fraction of a second long is noise in a player's chapter list.
const MIN_GAP_MS: u64 = 1000;

/// The markers in Crunchyroll's skip-events document, earliest first.
///
/// The document is an object with one entry per marker (`intro`, `credits`,
/// and so on) beside some bookkeeping fields. Anything with a numeric
/// `start` and `end` is taken as a marker, so a kind added later still comes
/// through; everything else is ignored.
pub fn parse_markers(json: &str) -> Vec<Marker> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str(json) else {
        return Vec::new();
    };
    let mut out: Vec<Marker> = map
        .iter()
        .filter_map(|(key, v)| {
            let start = v.get("start")?.as_f64()?;
            let end = v.get("end")?.as_f64()?;
            let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or(key);
            Some(Marker { kind: kind.to_string(), start, end })
        })
        .collect();
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    out
}

/// The chapter name for a kind of marker. These are the words skip tools look
/// for; an unfamiliar kind keeps its own name, capitalised.
fn title_for(kind: &str) -> String {
    match kind.trim().to_lowercase().as_str() {
        "intro" => "Intro".to_string(),
        "credits" => "Credits".to_string(),
        "recap" => "Recap".to_string(),
        "preview" => "Preview".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => "Marker".to_string(),
            }
        }
    }
}

/// A complete chapter list from the markers: each marker becomes a chapter,
/// and the stretches between them become "Episode" chapters, so the list
/// covers the whole file with no holes.
///
/// `duration_secs` is the episode's length, or zero if unknown. With it,
/// markers are kept inside the episode and a closing chapter runs to the
/// end. Without it, the list simply stops at the last marker. No markers
/// means no chapters at all: one chapter spanning everything says nothing.
pub fn build_chapters(markers: &[Marker], duration_secs: f64) -> Vec<Chapter> {
    let total = (duration_secs.is_finite() && duration_secs > 0.0)
        .then(|| (duration_secs * 1000.0).round() as u64);

    let mut spans: Vec<(u64, u64, String)> = markers
        .iter()
        .filter_map(|m| {
            if !m.start.is_finite() || !m.end.is_finite() {
                return None;
            }
            let mut start = (m.start.max(0.0) * 1000.0).round() as u64;
            let mut end = (m.end.max(0.0) * 1000.0).round() as u64;
            if let Some(t) = total {
                start = start.min(t);
                end = end.min(t);
            }
            (end > start).then(|| (start, end, title_for(&m.kind)))
        })
        .collect();
    spans.sort_by_key(|s| (s.0, s.1));

    let mut out: Vec<Chapter> = Vec::new();
    let mut cursor = 0u64;
    for (start, end, title) in spans {
        // two markers that overlap: the later one starts where the earlier ended
        let mut start = start.max(cursor);
        if end <= start {
            continue;
        }
        if start - cursor >= MIN_GAP_MS {
            out.push(Chapter { start_ms: cursor, end_ms: start, title: FILLER.to_string() });
        } else {
            start = cursor;
        }
        out.push(Chapter { start_ms: start, end_ms: end, title });
        cursor = end;
    }

    if let (Some(t), false) = (total, out.is_empty()) {
        if t.saturating_sub(cursor) >= MIN_GAP_MS {
            out.push(Chapter { start_ms: cursor, end_ms: t, title: FILLER.to_string() });
        } else if let Some(last) = out.last_mut() {
            last.end_ms = last.end_ms.max(t);
        }
    }
    out
}

/// The chapters as an ffmpeg metadata file, which ffmpeg reads as one more
/// input and copies into the output.
pub fn to_ffmetadata(chapters: &[Chapter]) -> String {
    let mut text = String::from(";FFMETADATA1\n");
    for c in chapters {
        text.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={}\n",
            c.start_ms,
            c.end_ms,
            escape(&c.title)
        ));
    }
    text
}

/// Escape the characters the metadata format gives meaning to.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '=' | ';' | '#' | '\\' | '\n') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// The marked chapters in a line for the status bar and the log, such as
/// `Intro 0:00-1:30, Credits 22:12-23:42`. The filler chapters are left out.
pub fn describe(chapters: &[Chapter]) -> String {
    let clock = |ms: u64| format!("{}:{:02}", ms / 60_000, (ms / 1000) % 60);
    chapters
        .iter()
        .filter(|c| c.title != FILLER)
        .map(|c| format!("{} {}-{}", c.title, clock(c.start_ms), clock(c.end_ms)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(kind: &str, start: f64, end: f64) -> Marker {
        Marker { kind: kind.to_string(), start, end }
    }

    fn names(chapters: &[Chapter]) -> Vec<(&str, u64, u64)> {
        chapters.iter().map(|c| (c.title.as_str(), c.start_ms, c.end_ms)).collect()
    }

    // The shape of the real document, with made-up titles and ids.
    const DOCUMENT: &str = r#"{
        "credits": {"approverId":"x","distributionNumber":"S1 E1","end":1422,"start":1332,"title":"A Show","seriesId":"GSERIES","new":false,"type":"credits"},
        "intro": {"approverId":"x","distributionNumber":"S1 E1","end":90,"start":0,"title":"A Show","seriesId":"GSERIES","new":false,"type":"intro"},
        "lastUpdate": "2024-02-03T07:00:56.249Z",
        "mediaId": "GEPISODE"
    }"#;

    #[test]
    fn markers_are_read_from_the_document_and_the_bookkeeping_is_ignored() {
        assert_eq!(
            parse_markers(DOCUMENT),
            [marker("intro", 0.0, 90.0), marker("credits", 1332.0, 1422.0)]
        );
    }

    #[test]
    fn a_document_that_is_not_what_we_expect_yields_no_markers() {
        assert!(parse_markers("").is_empty());
        assert!(parse_markers("[]").is_empty());
        assert!(parse_markers(r#"{"mediaId":"G1","lastUpdate":"x"}"#).is_empty());
        assert!(parse_markers("<html>not found</html>").is_empty());
    }

    #[test]
    fn a_kind_we_have_not_seen_still_comes_through_under_its_own_name() {
        let m = parse_markers(r#"{"postcredits":{"start":1500.5,"end":1560}}"#);
        assert_eq!(m, [marker("postcredits", 1500.5, 1560.0)]);
        assert_eq!(build_chapters(&m, 0.0)[1].title, "Postcredits");
    }

    #[test]
    fn markers_and_the_stretches_between_them_cover_the_whole_episode() {
        let chapters = build_chapters(&parse_markers(DOCUMENT), 1610.5);
        assert_eq!(
            names(&chapters),
            [
                ("Intro", 0, 90_000),
                ("Episode", 90_000, 1_332_000),
                ("Credits", 1_332_000, 1_422_000),
                ("Episode", 1_422_000, 1_610_500),
            ]
        );
        // no holes and no overlaps
        assert!(chapters.windows(2).all(|w| w[0].end_ms == w[1].start_ms));
    }

    #[test]
    fn an_episode_that_opens_with_a_recap_gets_all_four_names() {
        let m = [
            marker("recap", 0.0, 45.0),
            marker("intro", 45.0, 135.0),
            marker("credits", 1300.0, 1390.0),
            marker("preview", 1390.0, 1420.0),
        ];
        let titles: Vec<String> = build_chapters(&m, 1420.0).into_iter().map(|c| c.title).collect();
        assert_eq!(titles, ["Recap", "Intro", "Episode", "Credits", "Preview"]);
    }

    #[test]
    fn no_markers_means_no_chapters() {
        assert!(build_chapters(&[], 1400.0).is_empty());
    }

    #[test]
    fn without_a_known_length_the_list_stops_at_the_last_marker() {
        let chapters = build_chapters(&[marker("intro", 60.0, 150.0)], 0.0);
        assert_eq!(names(&chapters), [("Episode", 0, 60_000), ("Intro", 60_000, 150_000)]);
    }

    #[test]
    fn markers_past_the_end_or_back_to_front_are_dropped_or_trimmed() {
        let m = [
            marker("intro", 0.0, 90.0),
            marker("credits", 1300.0, 9999.0), // runs past the end
            marker("preview", 500.0, 400.0),   // ends before it starts
            marker("recap", f64::NAN, 10.0),
        ];
        assert_eq!(
            names(&build_chapters(&m, 1400.0)),
            [("Intro", 0, 90_000), ("Episode", 90_000, 1_300_000), ("Credits", 1_300_000, 1_400_000)]
        );
    }

    #[test]
    fn overlapping_markers_do_not_produce_overlapping_chapters() {
        let m = [marker("recap", 0.0, 60.0), marker("intro", 50.0, 140.0)];
        let chapters = build_chapters(&m, 0.0);
        assert_eq!(names(&chapters), [("Recap", 0, 60_000), ("Intro", 60_000, 140_000)]);
    }

    #[test]
    fn a_sliver_of_a_gap_is_folded_in_rather_than_made_a_chapter() {
        // 0.4s before the intro, and 0.3s left after the credits
        let m = [marker("intro", 0.4, 90.0), marker("credits", 1300.0, 1399.7)];
        assert_eq!(
            names(&build_chapters(&m, 1400.0)),
            [("Intro", 0, 90_000), ("Episode", 90_000, 1_300_000), ("Credits", 1_300_000, 1_400_000)]
        );
    }

    #[test]
    fn the_metadata_file_is_what_ffmpeg_expects() {
        let chapters = build_chapters(&[marker("intro", 0.0, 90.0)], 100.0);
        assert_eq!(
            to_ffmetadata(&chapters),
            ";FFMETADATA1\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=90000\ntitle=Intro\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=90000\nEND=100000\ntitle=Episode\n"
        );
        assert_eq!(escape("a=b;c#d"), "a\\=b\\;c\\#d");
    }

    #[test]
    fn the_status_line_lists_the_markers_and_leaves_out_the_filler() {
        let chapters = build_chapters(&parse_markers(DOCUMENT), 1610.0);
        assert_eq!(describe(&chapters), "Intro 0:00-1:30, Credits 22:12-23:42");
    }
}
