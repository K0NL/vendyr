//! DASH MPD parsing for Crunchyroll manifests.
//!
//! Port of the reference Python MPD module onto roxmltree, including correct
//! handling of `r="-1"` timelines (repeat until the next explicit timestamp),
//! KID extraction, PSSH discovery and CDN mirror selection.

use roxmltree::{Document, Node};

const WIDEVINE_SCHEME: &str = "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed";

/// One audio/video representation with its segment URLs.
#[derive(Debug, Clone)]
pub struct Track {
    pub base_url: String,
    pub representation_id: String,
    pub init_url: String,
    pub media_urls: Vec<String>,
    pub bandwidth: u64,
}

/// A subtitle track declared in the MPD (fallback; playback JSON is preferred).
#[derive(Debug, Clone)]
pub struct MpdSubtitle {
    pub locale: String,
    pub url: String,
}

/// The parsed manifest.
#[derive(Debug)]
pub struct Mpd {
    pub video: Track,
    pub audio: Vec<Track>,
    pub audio_locales: Vec<String>,
    pub subtitles: Vec<MpdSubtitle>,
    pub pssh: Option<String>,
    pub kids: Vec<[u8; 16]>,
    pub duration_seconds: f64,
}

fn clean_name(n: Node) -> String {
    n.tag_name().name().rsplit('}').next().unwrap_or("").to_lowercase()
}

fn attr(node: Node, name: &str) -> String {
    node.attributes()
        .filter(|a| a.name().rsplit('}').next().unwrap_or("").eq_ignore_ascii_case(name))
        .next()
        .map(|a| a.value().to_string())
        .unwrap_or_default()
}

/// How a manifest's segment addresses are completed. The two services differ
/// on both counts, so each says which it is rather than sharing a guess.
#[derive(Debug, Clone, Copy)]
pub struct Addressing<'a> {
    /// What relative segment urls are relative to; empty when the manifest
    /// carries absolute BaseURLs of its own.
    pub base: &'a str,
    /// Digits a plain `$Number$` is zero-padded to; 0 writes it as it is.
    pub number_width: usize,
}

impl<'a> Addressing<'a> {
    /// HIDIVE: segment urls are relative to the manifest's own address, and
    /// `$Number$` is a plain integer (1.m4s, 2.m4s, ...); padding 404s.
    pub fn hidive(base: &'a str) -> Self {
        Addressing { base, number_width: 0 }
    }

    /// Crunchyroll, exactly as Sylarys addressed it: absolute BaseURLs in the
    /// manifest, and `$Number$` padded to five digits.
    pub fn crunchyroll() -> Addressing<'static> {
        Addressing { base: "", number_width: 5 }
    }
}

/// Build a URL from a base, a representation ID and a file template.
pub fn build_url(base: &str, representation_id: &str, file: &str, part_num: Option<i64>, number_width: usize) -> String {
    let mut file = file.to_string();
    if let Some(n) = part_num {
        file = file.replace("$Number%05d$", &format!("{n:05}"));
        file = file.replace("$Number$", &format!("{n:0number_width$}"));
    }
    base.to_string() + &file.replace("$RepresentationID$", representation_id)
}

/// Parse an ISO-8601 DASH duration such as ``PT23M23.251S``.
pub fn parse_dash_duration(value: &str) -> Option<f64> {
    let v = value.trim();
    if !v.starts_with('P') { return None; }
    let mut days = 0.0;
    let mut secs = 0.0;
    let mut rest = &v[1..];
    if let Some(idx) = rest.find('T') { days = rest[..idx].trim_end_matches('D').parse().unwrap_or(0.0); rest = &rest[idx + 1..]; }
    let mut num = String::new();
    let mut unit_secs = 0.0;
    for ch in rest.chars() {
        match ch {
            'H' => { unit_secs += num.parse::<f64>().unwrap_or(0.0) * 3600.0; num.clear(); }
            'M' => { unit_secs += num.parse::<f64>().unwrap_or(0.0) * 60.0; num.clear(); }
            'S' => { unit_secs += num.parse::<f64>().unwrap_or(0.0); num.clear(); }
            c => {
                if c.is_ascii_digit() || c == '.' { num.push(c); }
            }
        }
    }
    secs = unit_secs;
    Some(days * 86400.0 + secs)
}

/// The episode's length in seconds as the manifest states it, or zero.
///
/// The manifest's root carries it as `mediaPresentationDuration`. This used
/// to look for an attribute called `duration`, which the root never has, so
/// the length was always zero: the encoding stage could not report progress,
/// and nothing could tell where the episode ended.
fn presentation_duration(root: Node) -> f64 {
    ["mediaPresentationDuration", "duration"]
        .iter()
        .find_map(|name| parse_dash_duration(&attr(root, name)))
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .unwrap_or(0.0)
}

/// The length a manifest states, in seconds, or zero if it cannot be read.
pub fn manifest_duration(xml: &str) -> f64 {
    Document::parse(xml)
        .map(|doc| presentation_duration(doc.root_element()))
        .unwrap_or(0.0)
}

/// Dig out the CENC PSSH string from the manifest.
/// Handles all CR MPD variants: ContentProtection under Period, AdaptationSet
/// or Representation, with <cenc:pssh> children or inline pssh attributes.
pub fn get_pssh(xml: &str) -> Option<String> {
    let doc = Document::parse(xml).ok()?;

    fn extract_from_cp(cp: Node) -> Option<String> {
        for child in cp.children() {
            let tag = clean_name(child);
            if tag.contains("pssh") {
                if let Some(t) = child.text() {
                    let t = t.trim();
                    if !t.is_empty() { return Some(t.to_string()); }
                }
            }
        }
        for a in cp.attributes() {
            let val = a.value();
            if val.trim().starts_with("AAAA") {
                return Some(val.trim().to_string());
            }
        }
        None
    }

    // pass 1: prefer the Widevine-specific ContentProtection by schemeIdUri
    for elem in doc.descendants() {
        if clean_name(elem) == "contentprotection"
            && attr(elem, "schemeiduri").to_lowercase().contains(WIDEVINE_SCHEME)
        {
            if let Some(r) = extract_from_cp(elem) { return Some(r); }
        }
    }
    // pass 2: any ContentProtection anywhere
    for elem in doc.descendants() {
        if clean_name(elem) == "contentprotection" {
            if let Some(r) = extract_from_cp(elem) { return Some(r); }
        }
    }
    None
}

/// Extract every CENC default_KID declared by an MPD element tree.
pub fn get_kids(xml: &str) -> Vec<[u8; 16]> {
    let mut result: Vec<[u8; 16]> = Vec::new();
    let doc = match Document::parse(xml) { Ok(d) => d, Err(_) => return result };
    for elem in doc.descendants() {
        for a in elem.attributes() {
            if a.name().rsplit('}').next().unwrap_or("").to_lowercase() != "default_kid" { continue; }
            let value = a.value();
            let cleaned: String = value.chars().filter(|c| c.is_ascii_hexdigit()).collect();
            if cleaned.len() != 32 { continue; }
            let mut kid = [0u8; 16];
            for i in 0..16 {
                kid[i] = u8::from_str_radix(&cleaned[i * 2..i * 2 + 2], 16).unwrap_or(0);
            }
            if !result.contains(&kid) { result.push(kid); }
        }
    }
    result
}

/// Collect BaseURL candidates for a representation (rep first, then adaptation set).
fn collect_base_urls(rep: Node, adaptation_set: Node) -> Vec<String> {
    let mut urls = Vec::new();
    for child in rep.children() {
        if clean_name(child) == "basurl" || clean_name(child) == "baseurl" {
            if let Some(t) = child.text().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
                if !urls.contains(&t) { urls.push(t); }
            }
        }
    }
    if urls.is_empty() {
        for child in adaptation_set.children() {
            if clean_name(child) == "basurl" || clean_name(child) == "baseurl" {
                if let Some(t) = child.text().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
                    if !urls.contains(&t) { urls.push(t); }
                }
            }
        }
    }
    urls
}

/// Expand a DASH SegmentTimeline into segment numbers, handling `r="-1"`.
pub fn expand_timeline(as_set: Node) -> Vec<i64> {
    let mut segment_template = None;
    let mut timeline_element = None;
    let mut start_number: i64 = 1;
    let mut timescale: i64 = 1;
    for elem in as_set.descendants() {
        match clean_name(elem).as_str() {
            "segmenttemplate" if segment_template.is_none() => {
                if let Some(sn) = attr(elem, "startnumber").parse().ok() { start_number = sn; }
                if let Some(ts) = attr(elem, "timescale").parse().ok() { timescale = ts; }
                segment_template = Some(elem);
            }
            _ => {}
        }
    }
    if let Some(tmpl) = segment_template {
        for tl in tmpl.children().filter(|n| clean_name(*n) == "segmenttimeline") {
            timeline_element = Some(tl);
            break;
        }
    }
    if timeline_element.is_none() {
        timeline_element = as_set.descendants().find(|n| clean_name(*n) == "segmenttimeline");
    }
    let timeline = match timeline_element { Some(t) => t, None => return Vec::new() };

    let s_elements: Vec<Node> = timeline
        .children()
        .filter(|n| clean_name(*n) == "s")
        .collect();

    let mut result = Vec::new();
    let mut seg_num = start_number;
    let mut current_time: Option<i64> = None;

    for index in 0..s_elements.len() {
        let s = s_elements[index];
        let duration: i64 = match attr(s, "d").parse() { Ok(d) => d, Err(_) => continue };
        if let Some(t) = attr(s, "t").parse().ok() {
            current_time = Some(t);
        } else if current_time.is_none() {
            current_time = Some(0);
        }
        let mut repeat: i64 = attr(s, "r").parse().unwrap_or(0);
        if repeat < 0 {
            let next_time = s_elements.get(index + 1).and_then(|n| attr(*n, "t").parse::<i64>().ok());
            let has_explicit_next_time = next_time.is_some();
            let boundary = match next_time {
                Some(t) => Some(t),
                None => None, // no period duration known: keep a single segment
            };
            if let (Some(ct), Some(nt)) = (current_time, boundary) {
                if nt > ct {
                    if has_explicit_next_time {
                        repeat = (nt - ct) / duration;
                    } else {
                        repeat = (nt - ct + duration - 1) / duration;
                    }
                    repeat = (repeat - 1).max(0);
                } else {
                    repeat = 0;
                }
            } else {
                repeat = 0;
            }
        }
        for _ in 0..=(repeat.max(0)) {
            result.push(seg_num);
            seg_num += 1;
            if let Some(t) = current_time.as_mut() { *t += duration; }
        }
    }
    result
}

fn rep_height(rep: Node) -> i64 {
    let h: i64 = attr(rep, "height").parse().unwrap_or(0);
    if h > 0 { return h; }
    let id = attr(rep, "id");
    let digits: String = id.chars().filter(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        if let Ok(v) = digits.parse::<i64>() {
            if matches!(v, 240 | 360 | 480 | 720 | 1080 | 1440 | 2160) { return v; }
        }
    }
    0
}

fn build_track(rep: Node, as_set: Node, addressing: Addressing) -> Result<Track, String> {
    let fallback_base = addressing.base;
    let id = attr(rep, "id").to_string();
    let bandwidth: u64 = attr(rep, "bandwidth").parse().unwrap_or(0);
    let base_urls = collect_base_urls(rep, as_set);
    let base_url = base_urls.first().map(|s| s.as_str()).unwrap_or(fallback_base).to_string();

    let tmpl = rep
        .descendants()
        .find(|n| clean_name(*n) == "segmenttemplate")
        .or_else(|| as_set.descendants().find(|n| clean_name(*n) == "segmenttemplate"));
    let tmpl = match tmpl {
        Some(t) => t,
        None => {
            // Single-file progressive representation: <BaseURL> + <SegmentBase>
            // instead of a SegmentTemplate. Whole file is one "segment".
            let has_base = rep
                .descendants()
                .find(|n| clean_name(*n) == "segmentbase")
                .is_some()
                || as_set.descendants()
                    .find(|n| clean_name(*n) == "segmentbase")
                    .is_some();
            if has_base {
                let media_url = base_url.clone();
                return Ok(Track {
                    base_url,
                    representation_id: id,
                    init_url: String::new(),
                    media_urls: vec![media_url],
                    bandwidth,
                });
            }
            return Err("representation has no SegmentTemplate or SegmentBase".into());
        }
    };

    // CR puts initialization/media as attributes on <SegmentTemplate>;
    // fall back to child elements and <Initialization sourceURL="..."/>
    let init_file = {
        let from_attr = attr(tmpl, "initialization");
        if !from_attr.is_empty() {
            from_attr
        } else {
            tmpl.children()
                .find(|n| {
                    let tag = clean_name(*n);
                    tag == "initialization" || tag == "initialisation"
                })
                .and_then(|n| {
                    let src = attr(n, "sourceurl");
                    if !src.is_empty() {
                        Some(src)
                    } else {
                        n.text().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
                    }
                })
                .unwrap_or_default()
        }
    };
    let media_file = {
        let from_attr = attr(tmpl, "media");
        if !from_attr.is_empty() {
            from_attr
        } else {
            tmpl.children()
                .find(|n| clean_name(*n) == "media")
                .and_then(|n| n.text().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()))
                .unwrap_or_default()
        }
    };

    let init_url = if init_file.is_empty() { String::new() } else { build_url(&base_url, &id, &init_file, None, addressing.number_width) };
    let media_urls = if media_file.is_empty() {
        Vec::new()
    } else {
        expand_timeline(as_set)
            .into_iter()
            .map(|n| build_url(&base_url, &id, &media_file, Some(n), addressing.number_width))
            .collect()
    };

    Ok(Track { base_url, representation_id: id, init_url, media_urls, bandwidth })
}

/// Parse the MPD and return the manifest for the requested quality/languages.
pub fn parse_mpd(
    xml: &str,
    video_quality: &str,
    audio_langs: &[String],
    base: Addressing,
) -> Result<Mpd, String> {
    let doc = Document::parse(xml).map_err(|e| format!("MPD parse error: {e}"))?;
    let root = doc.root_element();

    let duration_seconds = presentation_duration(root);

    let mut video: Option<Track> = None;
    let mut audio: Vec<Track> = Vec::new();
    let mut audio_locales: Vec<String> = Vec::new();
    let mut subtitles: Vec<MpdSubtitle> = Vec::new();
    let mut wanted_sets: Vec<Node> = Vec::new();
    let mut wanted_locales: Vec<String> = Vec::new();
    let mut all_sets: Vec<Node> = Vec::new();
    let mut all_locales: Vec<String> = Vec::new();

    for set in root
        .descendants()
        .filter(|n| clean_name(*n) == "adaptationset")
    {
        let content_type = attr(set, "contenttype");
        let mime = attr(set, "mimetype");
        let lang = attr(set, "lang").to_string();

        if content_type == "video" || mime.starts_with("video/") {
            if video.is_none() {
                video = Some(select_video(set, video_quality, base)?);
            }
        } else if content_type == "audio" || mime.starts_with("audio/") {
            // prefer requested locales, in the order they were requested;
            // if none match, fall back to whatever the manifest carries
            let wanted = if lang.is_empty() {
                true
            } else {
                audio_langs.is_empty() || audio_langs.iter().any(|l| l.eq_ignore_ascii_case(&lang))
            };
            if wanted {
                wanted_sets.push(set);
                wanted_locales.push(lang.clone());
            }
            all_sets.push(set);
            all_locales.push(lang.clone());
        } else if "text".contains(&mime) || mime.contains("vtt") || content_type == "text" {
            for elem in set.descendants().filter(|n| clean_name(*n) == "baseurl") {
                if let Some(t) = elem.text().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
                    subtitles.push(MpdSubtitle { locale: if lang.is_empty() { "en-US".into() } else { lang.clone() }, url: t });
                    break;
                }
            }
        }
    }

    // first pass with the wanted locales
    for (set, lang) in wanted_sets.iter().zip(wanted_locales.iter()) {
        if let Ok(t) = select_audio(*set, base) {
            audio.push(t);
            if !lang.is_empty() { audio_locales.push(lang.clone()); }
        }
    }
    // fallback: take the first available audio track if the wanted ones are absent
    if audio.is_empty() {
        for (set, lang) in all_sets.iter().zip(all_locales.iter()) {
            if let Ok(t) = select_audio(*set, base) {
                audio.push(t);
                if !lang.is_empty() { audio_locales.push(lang.clone()); }
                break;
            }
        }
    }

    let video = video.ok_or("manifest has no video AdaptationSet")?;
    if audio.is_empty() {
        return Err("manifest has no audio AdaptationSet".into());
    }

    Ok(Mpd {
        video,
        audio,
        audio_locales,
        subtitles,
        pssh: get_pssh(xml),
        kids: get_kids(xml),
        duration_seconds,
    })
}

/// Everything the download pipeline needs from a manifest.
pub struct Streams {
    pub video: Track,
    /// Audio tracks with their locales (empty locale = unknown).
    pub audio: Vec<(String, Track)>,
    pub pssh: Option<String>,
    pub kids: Vec<[u8; 16]>,
    pub duration_seconds: f64,
}

/// Parse a manifest into video + locale-tagged audio tracks.
pub fn parse_streams(xml: &str, video_quality: &str, audio_langs: &[String], base: Addressing) -> Result<Streams, String> {
    let m = parse_mpd(xml, video_quality, audio_langs, base)?;
    let mut audio: Vec<(String, Track)> = Vec::new();
    if let Ok(doc) = Document::parse(xml) {
        let mut fallback: Option<(String, Track)> = None;
        for set in doc
            .root_element()
            .descendants()
            .filter(|n| clean_name(*n) == "adaptationset")
        {
            let mime = attr(set, "mimetype");
            let content_type = attr(set, "contenttype");
            if !(content_type == "audio" || mime.starts_with("audio/")) {
                continue;
            }
            let lang = attr(set, "lang").to_string();
            let wanted = lang.is_empty()
                || audio_langs.is_empty()
                || audio_langs.iter().any(|l| l.eq_ignore_ascii_case(&lang));
            if let Ok(t) = select_audio(set, base) {
                if wanted {
                    audio.push((lang, t));
                } else if fallback.is_none() {
                    fallback = Some((lang, t));
                }
            }
        }
        // if the wanted languages are not in the manifest, keep whatever is there
        if audio.is_empty() {
            if let Some(fb) = fallback {
                audio.push(fb);
            }
        }
    }
    Ok(Streams {
        video: m.video,
        audio,
        pssh: m.pssh,
        kids: m.kids,
        duration_seconds: m.duration_seconds,
    })
}

/// Parse only the audio tracks of an MPD (used for dub-only downloads, where
/// the manifest may have no video AdaptationSet).
pub fn parse_audio_only(xml: &str, audio_langs: &[String], base: Addressing) -> Result<Vec<(String, Track)>, String> {
    let doc = Document::parse(xml).map_err(|e| format!("MPD parse error: {e}"))?;
    let mut audio: Vec<(String, Track)> = Vec::new();
    for set in doc
        .root_element()
        .descendants()
        .filter(|n| clean_name(*n) == "adaptationset")
    {
        let mime = attr(set, "mimetype");
        let content_type = attr(set, "contenttype");
        if !(content_type == "audio" || mime.starts_with("audio/")) {
            continue;
        }
        let lang = attr(set, "lang").to_string();
        let wanted = lang.is_empty()
            || audio_langs.is_empty()
            || audio_langs.iter().any(|l| l.eq_ignore_ascii_case(&lang));
        if wanted {
            if let Ok(t) = select_audio(set, base) {
                audio.push((lang, t));
            }
        }
    }
    if audio.is_empty() {
        return Err("manifest has no audio AdaptationSet".into());
    }
    Ok(audio)
}

fn select_video(set: Node, quality: &str, base: Addressing) -> Result<Track, String> {
    let reps: Vec<Node> = set
        .children()
        .filter(|n| clean_name(*n) == "representation")
        .collect();
    let reps: Vec<Node> = if reps.is_empty() {
        set.descendants().filter(|n| clean_name(*n) == "representation").collect()
    } else { reps };
    if reps.is_empty() { return Err("video set has no Representations".into()); }

    let clean_q = quality.to_lowercase().trim().to_string();
    let digits: String = clean_q.chars().filter(|c| c.is_ascii_digit()).collect();

    let chosen = if digits.is_empty() || clean_q == "best" || clean_q == "auto" || clean_q == "max" {
        // highest resolution, then highest bandwidth
        reps.iter().copied().max_by_key(|r| (rep_height(*r), attr(*r, "bandwidth").parse::<u64>().unwrap_or(0)))
    } else {
        let target: i64 = digits.parse().unwrap_or(0);
        let mut candidates: Vec<Node> = reps.iter().copied().filter(|r| rep_height(*r) == target).collect();
        if candidates.is_empty() {
            // nearest at-or-below resolution
            let mut below: Vec<(i64, Node)> = reps.iter().copied().map(|r| (rep_height(r), r)).filter(|(h, _)| *h <= target && *h > 0).collect();
            below.sort_by_key(|(h, _)| -*h);
            if let Some((_, n)) = below.first() { candidates.push(*n); }
        }
        candidates
            .into_iter()
            .max_by_key(|r| attr(*r, "bandwidth").parse::<u64>().unwrap_or(0))
            .or(Some(reps[0]))
    };

    let rep = chosen.ok_or("no video Representation")?;
    build_track(rep, set, base)
}

fn select_audio(set: Node, base: Addressing) -> Result<Track, String> {
    let reps: Vec<Node> = set
        .children()
        .filter(|n| clean_name(*n) == "representation")
        .collect();
    let rep = reps.first().copied().ok_or("audio set has no Representations")?;
    build_track(rep, set, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The root element as the service really sends it, with the id shortened.
    const REAL_ROOT: &str = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" id="x"
        profiles="urn:mpeg:dash:profile:isoff-live:2011" type="static"
        mediaPresentationDuration="PT23M50.304S" minBufferTime="PT2S"
        xmlns:ns2="http://www.w3.org/1999/xlink"><Period/></MPD>"#;

    #[test]
    fn the_episode_length_is_read_from_the_real_root_element() {
        let doc = Document::parse(REAL_ROOT).unwrap();
        let secs = presentation_duration(doc.root_element());
        assert!((secs - 1430.304).abs() < 1e-6, "got {secs}");
    }

    #[test]
    fn the_length_can_be_read_without_parsing_the_tracks() {
        assert!((manifest_duration(REAL_ROOT) - 1430.304).abs() < 1e-6);
        assert_eq!(manifest_duration("not a manifest"), 0.0);
    }

    #[test]
    fn a_manifest_that_states_no_length_gives_zero() {
        for xml in [
            r#"<MPD type="static"><Period/></MPD>"#,
            r#"<MPD mediaPresentationDuration="soon"><Period/></MPD>"#,
            r#"<MPD mediaPresentationDuration="PT0S"><Period/></MPD>"#,
        ] {
            let doc = Document::parse(xml).unwrap();
            assert_eq!(presentation_duration(doc.root_element()), 0.0, "{xml}");
        }
    }

    #[test]
    fn build_url_replaces_number() {
        let padded = build_url("https://example.com/", "rep1", "seg-$Number$.mp4", Some(1), Addressing::crunchyroll().number_width);
        assert_eq!(padded, "https://example.com/seg-00001.mp4");
        let plain = build_url("https://example.com/", "rep1", "$Number$.m4s", Some(12), Addressing::hidive("").number_width);
        assert_eq!(plain, "https://example.com/12.m4s");
    }

    #[test]
    fn duration_parses() {
        assert_eq!(parse_dash_duration("PT23M23.251S"), Some(1403.251));
        assert_eq!(parse_dash_duration("P1DT1H1M1S"), Some(86400.0 + 3661.0));
        assert_eq!(parse_dash_duration("garbage"), None);
    }

    #[test]
    fn kids_extract() {
        let xml = r#"<MPD xmlns:cenc="urn:mpeg:cenc:2013"><Period><AdaptationSet cenc:default_KID="AB-CD-EF-01-23-45-67-89-AB-CD-EF-01-23-45-67-89"/></Period></MPD>"#;
        let kids = get_kids(xml);
        assert_eq!(kids.len(), 1);
        assert_eq!(kids[0][0], 0xAB);
    }
}
