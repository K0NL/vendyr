//! Checking whether a newer release exists, and installing it when asked.
//!
//! The project's public home is asked for its latest release, and the tag is
//! compared with the version this program was built as. The check itself
//! downloads nothing: one request, to one address, with no sign-in, carrying
//! the program's name and version and nothing about the person running it.
//!
//! Installing happens only when asked for. The release's archive is fetched
//! from the project's own pages, checked against the checksum published
//! beside it, and the program inside swapped in for this one.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Where the latest release is described. The project's GitHub home is
/// public, so this needs no token. Without one GitHub answers 60 questions
/// an hour from one network address, which a check at start stays far under.
const LATEST_URL: &str = "https://api.github.com/repos/K0NL/vendyr/releases/latest";

/// The only place a release link is allowed to lead.
const PROJECT_PAGES: &str = "https://github.com/K0NL/vendyr/";

/// Where to send someone when the answer names no usable page of its own.
pub const RELEASES_PAGE: &str = "https://github.com/K0NL/vendyr/releases";

/// How the Windows archive of a release ends its name.
const ARCHIVE_SUFFIX: &str = "-win64.zip";

/// A published release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The tag, as published: `v0.5.2`.
    pub tag: String,
    /// The page describing it.
    pub page: String,
    /// Where its Windows archive can be fetched, when it has one.
    pub archive: Option<String>,
    /// Where that archive's SHA-256 is published.
    pub checksum: Option<String>,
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

/// Whether an address in the service's answer may be used: inside the
/// project itself, and nothing but an address.
fn trusted(url: &str) -> bool {
    url.starts_with(PROJECT_PAGES) && !url.contains(char::is_whitespace)
}

/// The release described by the service's answer.
///
/// Links are only believed when they point into the project itself. The page
/// is opened in a browser on a click and the archive is installed, so an
/// answer that named some other address must not be able to send anyone, or
/// anything, there.
pub fn parse_release(json: &str) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = v.get("tag_name")?.as_str()?.trim();
    parse_version(tag)?;
    let page = v.get("html_url").and_then(|s| s.as_str()).filter(|url| trusted(url)).unwrap_or(RELEASES_PAGE);

    let files = v.get("assets").and_then(|a| a.as_array());
    let asset = |suffix: &str| -> Option<String> {
        files?.iter().find_map(|file| {
            let name = file.get("name")?.as_str()?;
            let url = file.get("browser_download_url")?.as_str()?;
            (name.ends_with(suffix) && trusted(url)).then(|| url.to_string())
        })
    };
    Some(Release {
        tag: tag.to_string(),
        page: page.to_string(),
        archive: asset(ARCHIVE_SUFFIX),
        checksum: asset(&format!("{ARCHIVE_SUFFIX}.sha256")),
    })
}

fn client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("vendyr/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| e.to_string())
}

/// The latest release, whatever version this program is.
pub async fn latest() -> Result<Release, String> {
    let resp = client(15)?
        .get(LATEST_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|_| "could not reach github.com".to_string())?;
    if !resp.status().is_success() {
        return Err(refusal(resp.status().as_u16(), resp.headers().get("x-ratelimit-remaining").and_then(|v| v.to_str().ok())));
    }
    let body = resp.text().await.map_err(|_| "the answer was cut short".to_string())?;
    parse_release(&body).ok_or_else(|| "the answer was not a release".to_string())
}

/// Why the question went unanswered. GitHub turns away a network address
/// that has asked too often in the hour; that is worth saying as what it is,
/// since it passes by itself.
fn refusal(status: u16, remaining: Option<&str>) -> String {
    if status == 429 || (status == 403 && remaining.map(str::trim) == Some("0")) {
        "github.com has had too many requests from this network for now; try again in an hour".to_string()
    } else {
        format!("github.com answered {status}")
    }
}

/// Ask for the latest release. `Ok(Some)` when it is newer than `current`,
/// `Ok(None)` when this is the latest, `Err` when the question could not be
/// answered.
pub async fn check(current: &str) -> Result<Option<Release>, String> {
    let latest = latest().await?;
    Ok(is_newer(&latest.tag, current).then_some(latest))
}

// ---------------------------------------------------------------------------
// Installing a release
// ---------------------------------------------------------------------------

/// The first 64 hex digits of a checksum file ("<hash>  <name>").
fn parse_checksum(text: &str) -> Option<String> {
    let word = text.split_whitespace().next()?;
    (word.len() == 64 && word.chars().all(|c| c.is_ascii_hexdigit())).then(|| word.to_lowercase())
}

fn sha256_of(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The files an update leaves beside the program while it works, and after.
struct Places {
    exe: PathBuf,
    archive: PathBuf,
    incoming: PathBuf,
    previous: PathBuf,
}

impl Places {
    fn beside(exe: &Path) -> Places {
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        Places {
            exe: exe.to_path_buf(),
            archive: dir.join("vendyr-update.zip"),
            incoming: dir.join("vendyr.new.exe"),
            previous: dir.join("vendyr.old.exe"),
        }
    }
}

/// Remove what an earlier update left behind: the program it replaced, which
/// could not be deleted while it was still running, and any half-fetched
/// archive.
pub fn clean_leftovers(exe: &Path) {
    let places = Places::beside(exe);
    for stale in [&places.previous, &places.archive, &places.incoming] {
        let _ = std::fs::remove_file(stale);
    }
}

/// Fetch a release, check it, and put its program in place of `exe`.
///
/// `progress` is told how far the download is, from 0 to 1. The running
/// program cannot be overwritten on Windows but can be renamed, so it is
/// moved aside and the new one takes its name; the old one is removed the
/// next time the program starts. If anything fails before that swap, `exe`
/// is left exactly as it was.
pub async fn install(release: &Release, exe: &Path, progress: impl Fn(f32)) -> Result<(), String> {
    let archive_url = release.archive.as_deref().ok_or("this release has no Windows download")?;
    let checksum_url = release.checksum.as_deref().ok_or("this release publishes no checksum to check the download against")?;
    let places = Places::beside(exe);

    let expected = client(30)?
        .get(checksum_url)
        .send()
        .await
        .map_err(|e| format!("could not fetch the checksum: {e}"))?
        .error_for_status()
        .map_err(|e| format!("could not fetch the checksum: {e}"))?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    let expected = parse_checksum(&expected).ok_or("the published checksum could not be read")?;

    let mut resp = client(30 * 60)?
        .get(archive_url)
        .send()
        .await
        .map_err(|e| format!("could not fetch the update: {e}"))?
        .error_for_status()
        .map_err(|e| format!("could not fetch the update: {e}"))?;
    let total = resp.content_length().filter(|n| *n > 0);
    let mut file = File::create(&places.archive).map_err(|e| format!("cannot write beside the program: {e}"))?;
    let mut got = 0u64;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                file.write_all(&chunk).map_err(|e| e.to_string())?;
                got += chunk.len() as u64;
                if let Some(total) = total {
                    progress((got as f32 / total as f32).clamp(0.0, 1.0));
                }
            }
            Ok(None) => break,
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(&places.archive);
                return Err(format!("the download was cut short: {e}"));
            }
        }
    }
    drop(file);

    let outcome = unpack_and_swap(&places, &expected);
    let _ = std::fs::remove_file(&places.archive);
    if outcome.is_err() {
        let _ = std::fs::remove_file(&places.incoming);
    }
    outcome
}

fn unpack_and_swap(places: &Places, expected_sha: &str) -> Result<(), String> {
    let actual = sha256_of(&places.archive)?;
    if actual != expected_sha {
        return Err("the download does not match its published checksum, so it was not installed".into());
    }

    let mut archive = File::open(&places.archive).map_err(|e| e.to_string())?;
    let entries = zip::entries(&mut archive)?;
    let named = |wanted: &str| {
        entries.iter().find(|e| e.name == wanted || e.name.ends_with(&format!("/{wanted}")))
    };
    let program = named("vendyr.exe").ok_or("the download has no vendyr.exe in it")?;
    zip::extract(&mut archive, program, &places.incoming)?;

    // ffmpeg is large and rarely changes, so it is only unpacked when this
    // copy has none of its own.
    if let (Some(dir), Some(ffmpeg)) = (places.exe.parent(), named("bin/ffmpeg.exe")) {
        let dest = dir.join("bin").join("ffmpeg.exe");
        if !dest.exists() {
            let _ = std::fs::create_dir_all(dir.join("bin"));
            if zip::extract(&mut archive, ffmpeg, &dest).is_err() {
                let _ = std::fs::remove_file(&dest);
            }
        }
    }
    drop(archive);

    let _ = std::fs::remove_file(&places.previous);
    std::fs::rename(&places.exe, &places.previous)
        .map_err(|e| format!("could not move the running program aside: {e}"))?;
    if let Err(e) = std::fs::rename(&places.incoming, &places.exe) {
        // put the old one back, so there is still a program to run
        let _ = std::fs::rename(&places.previous, &places.exe);
        return Err(format!("could not put the new program in place: {e}"));
    }
    Ok(())
}

/// Start the program afresh, for after an update. The caller then exits.
pub fn relaunch(exe: &Path) -> Result<(), String> {
    std::process::Command::new(exe)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("updated, but could not restart: {e}"))
}

/// Reading a ZIP archive: enough of the format to list what is inside and
/// take a file out, checking it against the checksum the archive records.
mod zip {
    use super::*;

    pub struct Entry {
        pub name: String,
        method: u16,
        crc32: u32,
        packed: u64,
        size: u64,
        header_at: u64,
    }

    fn u16_at(b: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([b[at], b[at + 1]])
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    /// Every file the archive lists, read from its directory at the end.
    pub fn entries(file: &mut File) -> Result<Vec<Entry>, String> {
        let bad = |what: &str| format!("the download is not a usable archive ({what})");
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        // the directory's end record sits in the last 22 bytes, or a little
        // earlier if the archive carries a comment
        let tail_len = len.min(22 + 65_535);
        let mut tail = vec![0u8; tail_len as usize];
        file.seek(SeekFrom::Start(len - tail_len)).map_err(|e| e.to_string())?;
        file.read_exact(&mut tail).map_err(|e| e.to_string())?;
        let end = (0..tail.len().saturating_sub(21))
            .rev()
            .find(|&i| tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
            .ok_or_else(|| bad("no directory"))?;
        let count = u16_at(&tail, end + 10) as usize;
        let dir_size = u32_at(&tail, end + 12) as u64;
        let dir_at = u32_at(&tail, end + 16) as u64;
        if dir_at == u32::MAX as u64 || dir_at + dir_size > len {
            return Err(bad("directory out of range"));
        }

        let mut dir = vec![0u8; dir_size as usize];
        file.seek(SeekFrom::Start(dir_at)).map_err(|e| e.to_string())?;
        file.read_exact(&mut dir).map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(count);
        let mut at = 0usize;
        for _ in 0..count {
            if at + 46 > dir.len() || dir[at..at + 4] != [0x50, 0x4b, 0x01, 0x02] {
                return Err(bad("damaged directory"));
            }
            let name_len = u16_at(&dir, at + 28) as usize;
            let extra_len = u16_at(&dir, at + 30) as usize;
            let comment_len = u16_at(&dir, at + 32) as usize;
            if at + 46 + name_len > dir.len() {
                return Err(bad("damaged directory"));
            }
            let (packed, size) = (u32_at(&dir, at + 20), u32_at(&dir, at + 24));
            if packed == u32::MAX || size == u32::MAX {
                return Err(bad("files too large"));
            }
            out.push(Entry {
                name: String::from_utf8_lossy(&dir[at + 46..at + 46 + name_len]).replace('\\', "/"),
                method: u16_at(&dir, at + 10),
                crc32: u32_at(&dir, at + 16),
                packed: packed as u64,
                size: size as u64,
                header_at: u32_at(&dir, at + 42) as u64,
            });
            at += 46 + name_len + extra_len + comment_len;
        }
        Ok(out)
    }

    /// Write one file from the archive to `dest`, whole and checked, or not at all.
    pub fn extract(file: &mut File, entry: &Entry, dest: &Path) -> Result<(), String> {
        let bad = |what: &str| format!("could not unpack {}: {what}", entry.name);
        let mut header = [0u8; 30];
        file.seek(SeekFrom::Start(entry.header_at)).map_err(|e| e.to_string())?;
        file.read_exact(&mut header).map_err(|e| bad(&e.to_string()))?;
        if header[..4] != [0x50, 0x4b, 0x03, 0x04] {
            return Err(bad("damaged entry"));
        }
        let skip = u16_at(&header, 26) as i64 + u16_at(&header, 28) as i64;
        file.seek(SeekFrom::Current(skip)).map_err(|e| e.to_string())?;

        let packed = Read::take(&mut *file, entry.packed);
        let mut source: Box<dyn Read + '_> = match entry.method {
            0 => Box::new(packed),
            8 => Box::new(flate2::read::DeflateDecoder::new(packed)),
            other => return Err(bad(&format!("unsupported compression {other}"))),
        };

        let mut out = File::create(dest).map_err(|e| bad(&e.to_string()))?;
        let mut crc = flate2::Crc::new();
        let mut written = 0u64;
        let mut buf = vec![0u8; 1 << 20];
        let copied = loop {
            match source.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    crc.update(&buf[..n]);
                    written += n as u64;
                    if let Err(e) = out.write_all(&buf[..n]) {
                        break Err(e.to_string());
                    }
                }
                Err(e) => break Err(e.to_string()),
            }
        };
        drop(out);
        let sound = copied.and_then(|_| {
            (written == entry.size && crc.sum() == entry.crc32).then_some(()).ok_or_else(|| "it did not unpack intact".to_string())
        });
        if let Err(why) = sound {
            let _ = std::fs::remove_file(dest);
            return Err(bad(&why));
        }
        Ok(())
    }

    /// A small archive built by hand, for the tests.
    #[cfg(test)]
    pub fn build(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut directory: Vec<u8> = Vec::new();
        for (name, data, deflate) in files {
            let mut crc = flate2::Crc::new();
            crc.update(data);
            let packed: Vec<u8> = if *deflate {
                let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(data).unwrap();
                enc.finish().unwrap()
            } else {
                data.to_vec()
            };
            let header_at = out.len() as u32;
            let method: u16 = if *deflate { 8 } else { 0 };
            let mut common: Vec<u8> = Vec::new();
            common.extend(20u16.to_le_bytes()); // version needed
            common.extend(0u16.to_le_bytes()); // flags
            common.extend(method.to_le_bytes());
            common.extend(0u32.to_le_bytes()); // time and date
            common.extend(crc.sum().to_le_bytes());
            common.extend((packed.len() as u32).to_le_bytes());
            common.extend((data.len() as u32).to_le_bytes());
            common.extend((name.len() as u16).to_le_bytes());
            common.extend(0u16.to_le_bytes()); // extra

            out.extend([0x50, 0x4b, 0x03, 0x04]);
            out.extend(&common);
            out.extend(name.as_bytes());
            out.extend(&packed);

            directory.extend([0x50, 0x4b, 0x01, 0x02]);
            directory.extend(20u16.to_le_bytes()); // made by
            directory.extend(&common);
            directory.extend(0u16.to_le_bytes()); // comment
            directory.extend(0u16.to_le_bytes()); // disk
            directory.extend(0u16.to_le_bytes()); // internal attributes
            directory.extend(0u32.to_le_bytes()); // external attributes
            directory.extend(header_at.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let dir_at = out.len() as u32;
        out.extend(&directory);
        out.extend([0x50, 0x4b, 0x05, 0x06]);
        out.extend(0u32.to_le_bytes()); // disk numbers
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((directory.len() as u32).to_le_bytes());
        out.extend(dir_at.to_le_bytes());
        out.extend(0u16.to_le_bytes()); // comment
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The fields of a real answer that matter (GitHub's, for v0.8.3 on
    // 2026-12-18), with the rest left out.
    const ANSWER: &str = r#"{
        "url": "https://api.github.com/repos/K0NL/vendyr/releases/1",
        "html_url": "https://github.com/K0NL/vendyr/releases/tag/v0.8.3",
        "tag_name": "v0.8.3",
        "name": "v0.8.3 - Plugins that find films and shows",
        "draft": false,
        "prerelease": false,
        "assets": [
            {"name": "vendyr-v0.8.3-win64.zip",
             "url": "https://api.github.com/repos/K0NL/vendyr/releases/assets/1",
             "size": 55444344,
             "digest": "sha256:681f0e35228779350fda1466eb49e5494f1fb9e8b68ae5a8d9c25a927f01c290",
             "browser_download_url": "https://github.com/K0NL/vendyr/releases/download/v0.8.3/vendyr-v0.8.3-win64.zip"},
            {"name": "vendyr-v0.8.3-win64.zip.sha256",
             "url": "https://api.github.com/repos/K0NL/vendyr/releases/assets/2",
             "size": 91,
             "browser_download_url": "https://github.com/K0NL/vendyr/releases/download/v0.8.3/vendyr-v0.8.3-win64.zip.sha256"}
        ]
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
    fn the_release_is_read_from_the_real_answer_with_its_downloads() {
        assert_eq!(
            parse_release(ANSWER),
            Some(Release {
                tag: "v0.8.3".to_string(),
                page: "https://github.com/K0NL/vendyr/releases/tag/v0.8.3".to_string(),
                archive: Some("https://github.com/K0NL/vendyr/releases/download/v0.8.3/vendyr-v0.8.3-win64.zip".to_string()),
                checksum: Some(
                    "https://github.com/K0NL/vendyr/releases/download/v0.8.3/vendyr-v0.8.3-win64.zip.sha256".to_string()
                ),
            })
        );
    }

    #[test]
    fn a_link_that_leaves_the_project_is_replaced_with_the_releases_page() {
        for link in [
            "https://example.com/K0NL/vendyr/releases/tag/v9.9.9",
            "https://github.com/someone-else/vendyr/releases/tag/v9.9.9",
            "https://github.com/K0NL/vendyr-other/releases/tag/v9.9.9",
            "http://github.com/K0NL/vendyr/releases/tag/v9.9.9",
            "https://gitlab.com/K0NL1/vendyr/-/releases/v9.9.9",
            "file:///C:/Windows/System32/calc.exe",
            "https://github.com/K0NL/vendyr/ --flag",
        ] {
            let json = format!(r#"{{"tag_name":"v9.9.9","html_url":"{link}"}}"#);
            assert_eq!(parse_release(&json).unwrap().page, RELEASES_PAGE, "{link}");
        }
        // and with no link at all
        assert_eq!(parse_release(r#"{"tag_name":"v9.9.9"}"#).unwrap().page, RELEASES_PAGE);
    }

    #[test]
    fn a_download_that_leaves_the_project_is_never_offered() {
        for link in [
            "https://example.com/vendyr-v9.9.9-win64.zip",
            "https://github.com/someone-else/vendyr/releases/download/v9.9.9/vendyr-v9.9.9-win64.zip",
            "http://github.com/K0NL/vendyr/releases/download/v9.9.9/vendyr-v9.9.9-win64.zip",
            "https://gitlab.com/K0NL1/vendyr/-/releases/v9.9.9/downloads/vendyr-v9.9.9-win64.zip",
        ] {
            let json = format!(
                r#"{{"tag_name":"v9.9.9","assets":[{{"name":"vendyr-v9.9.9-win64.zip","browser_download_url":"{link}"}}]}}"#
            );
            assert_eq!(parse_release(&json).unwrap().archive, None, "{link}");
        }
        // a release with no downloads is still a release, just not an installable one
        let bare = parse_release(r#"{"tag_name":"v9.9.9"}"#).unwrap();
        assert_eq!((bare.archive, bare.checksum), (None, None));
    }

    #[test]
    fn an_answer_that_is_not_a_release_gives_nothing() {
        assert_eq!(parse_release(""), None);
        assert_eq!(parse_release("<html>Sign in</html>"), None);
        assert_eq!(parse_release(r#"{"message":"Not Found","status":"404"}"#), None);
        // the other site's shape is not read as a release with downloads by accident
        let gitlab = parse_release(r#"{"tag_name":"v9.9.9","assets":{"links":[{"name":"vendyr-v9.9.9-win64.zip","direct_asset_url":"https://github.com/K0NL/vendyr/x.zip"}]}}"#).unwrap();
        assert_eq!(gitlab.archive, None);
        assert_eq!(parse_release(r#"{"tag_name":"nightly"}"#), None);
        assert_eq!(parse_release(r#"{"tag_name":42}"#), None);
    }

    #[test]
    fn being_turned_away_for_asking_too_often_is_said_as_that() {
        assert!(refusal(403, Some("0")).contains("too many requests"));
        assert!(refusal(429, None).contains("too many requests"));
        assert_eq!(refusal(403, Some("41")), "github.com answered 403");
        assert_eq!(refusal(404, None), "github.com answered 404");
        assert_eq!(refusal(500, Some("0")), "github.com answered 500");
    }

    #[test]
    fn a_checksum_file_gives_its_hash_and_nothing_else_does() {
        let hash = "2b874e42733ac00f804648ba660667751f576b2b17f37a35523c99bd3d7f2e13";
        assert_eq!(parse_checksum(&format!("{hash}  vendyr-v0.6.0-win64.zip\n")).as_deref(), Some(hash));
        assert_eq!(parse_checksum(&hash.to_uppercase()).as_deref(), Some(hash));
        assert_eq!(parse_checksum("<html>not found</html>"), None);
        assert_eq!(parse_checksum(&hash[..40]), None);
        assert_eq!(parse_checksum(""), None);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vendyr_update_test_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn files_come_out_of_an_archive_as_they_went_in() {
        let dir = scratch("unzip");
        let big: Vec<u8> = (0..200_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect();
        let bytes = zip::build(&[
            ("vendyr-v9/vendyr.exe", b"the new program", true),
            ("vendyr-v9/bin/ffmpeg.exe", &big, true),
            ("vendyr-v9/notes.txt", b"stored as it is", false),
        ]);
        let path = dir.join("a.zip");
        std::fs::write(&path, &bytes).unwrap();
        let mut file = File::open(&path).unwrap();
        let entries = zip::entries(&mut file).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["vendyr-v9/vendyr.exe", "vendyr-v9/bin/ffmpeg.exe", "vendyr-v9/notes.txt"]);

        for (entry, want) in entries.iter().zip([&b"the new program"[..], &big[..], &b"stored as it is"[..]]) {
            let out = dir.join("out.bin");
            zip::extract(&mut file, entry, &out).unwrap();
            assert!(std::fs::read(&out).unwrap() == want, "{} came out changed", entry.name);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_archive_is_refused_and_leaves_nothing_behind() {
        let dir = scratch("damaged");
        let mut bytes = zip::build(&[("vendyr.exe", &[7u8; 5000], true)]);
        // spoil a byte of the packed data, past the 30-byte header and the name
        bytes[45] ^= 0xff;
        let path = dir.join("a.zip");
        std::fs::write(&path, &bytes).unwrap();
        let mut file = File::open(&path).unwrap();
        let entries = zip::entries(&mut file).unwrap();
        let out = dir.join("vendyr.new.exe");
        assert!(zip::extract(&mut file, &entries[0], &out).is_err());
        assert!(!out.exists(), "a file that did not unpack intact must not be left to be run");

        std::fs::write(&path, b"this is not an archive at all").unwrap();
        assert!(zip::entries(&mut File::open(&path).unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_checked_download_replaces_the_program_and_keeps_the_old_one_aside() {
        let dir = scratch("swap");
        let exe = dir.join("vendyr.exe");
        std::fs::write(&exe, b"old program").unwrap();
        let places = Places::beside(&exe);
        std::fs::write(&places.archive, zip::build(&[("vendyr-v9/vendyr.exe", b"new program", true)])).unwrap();
        let sha = sha256_of(&places.archive).unwrap();

        unpack_and_swap(&places, &sha).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new program");
        assert_eq!(std::fs::read(&places.previous).unwrap(), b"old program");
        assert!(!places.incoming.exists());

        clean_leftovers(&exe);
        assert!(!places.previous.exists() && !places.archive.exists());
        assert_eq!(std::fs::read(&exe).unwrap(), b"new program");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_download_that_fails_its_checksum_changes_nothing() {
        let dir = scratch("mismatch");
        let exe = dir.join("vendyr.exe");
        std::fs::write(&exe, b"old program").unwrap();
        let places = Places::beside(&exe);
        std::fs::write(&places.archive, zip::build(&[("vendyr.exe", b"tampered", true)])).unwrap();

        let wrong = "0".repeat(64);
        assert!(unpack_and_swap(&places, &wrong).unwrap_err().contains("checksum"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old program");
        assert!(!places.incoming.exists() && !places.previous.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_is_unpacked_only_when_this_copy_has_none() {
        let dir = scratch("ffmpeg");
        let exe = dir.join("vendyr.exe");
        let archive = zip::build(&[("v/vendyr.exe", b"new", true), ("v/bin/ffmpeg.exe", b"bundled ffmpeg", true)]);

        std::fs::write(&exe, b"old").unwrap();
        let places = Places::beside(&exe);
        std::fs::write(&places.archive, &archive).unwrap();
        unpack_and_swap(&places, &sha256_of(&places.archive).unwrap()).unwrap();
        assert_eq!(std::fs::read(dir.join("bin").join("ffmpeg.exe")).unwrap(), b"bundled ffmpeg");

        // a copy that already has one keeps its own
        std::fs::write(dir.join("bin").join("ffmpeg.exe"), b"my own build").unwrap();
        std::fs::write(&places.archive, &archive).unwrap();
        unpack_and_swap(&places, &sha256_of(&places.archive).unwrap()).unwrap();
        assert_eq!(std::fs::read(dir.join("bin").join("ffmpeg.exe")).unwrap(), b"my own build");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
