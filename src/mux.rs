//! FFmpeg muxing: decrypted MP4 streams + subtitles -> MKV with metadata.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// A specific ffmpeg chosen by the user; None falls back to discovery.
static OVERRIDE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// Point every ffmpeg call at one binary for the rest of the run. A blank or
/// non-existent path clears the override rather than breaking every call.
pub fn set_ffmpeg_override(path: Option<&str>) {
    let chosen = path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    if let Ok(mut w) = OVERRIDE.write() {
        *w = chosen;
    }
}

/// Container and codec choices for the mux step.
pub struct MuxOptions<'a> {
    /// "mkv" or "mp4".
    pub container: &'a str,
    /// Some(bitrate) re-encodes audio to AAC; None copies the original.
    pub audio_bitrate: Option<&'a str>,
    /// ffmpeg encoder id, or "copy" to remux the video untouched.
    pub video_encoder: &'a str,
    /// Constant-quality value for the video encoder.
    pub video_crf: &'a str,
    /// Encoder preset.
    pub video_preset: &'a str,
    /// Encoded bit depth, "8" or "10".
    pub video_bit_depth: &'a str,
    /// Extra arguments spliced in just before the output path.
    pub extra_args: &'a str,
    /// Length of the episode in seconds, for turning ffmpeg's progress into a
    /// fraction. Zero when unknown.
    pub duration_secs: f64,
    /// An ffmpeg metadata file holding the chapters to write, if any.
    pub chapters: Option<&'a Path>,
    /// Font files to embed for the subtitles. Matroska only; ignored for MP4,
    /// which has nowhere to put them.
    pub fonts: &'a [PathBuf],
}

/// Video encoders worth offering, as (ffmpeg id, dropdown label).
///
/// Deliberately limited to what has been verified end to end. `ffmpeg
/// -encoders` also advertises Intel and AMD encoders, but each vendor wants a
/// different constant-quality flag, and offering untested ones would just fail
/// at mux time. The Extra args box covers anything exotic.
pub const ENCODERS: &[(&str, &str)] = &[
    ("copy", "Copy (no re-encode)"),
    ("h264_nvenc", "H.264 (GPU, NVIDIA)"),
    ("hevc_nvenc", "H.265 (GPU, NVIDIA)"),
    ("av1_nvenc", "AV1 (GPU, NVIDIA)"),
    ("libx264", "H.264 (CPU, x264)"),
    ("libx265", "H.265 (CPU, x265)"),
];

/// The encoders this machine can actually run.
///
/// ffmpeg lists every encoder compiled into it, including ones for hardware
/// that is not present, so the only reliable test is encoding a frame.
pub fn probe_encoders() -> Vec<(String, String)> {
    ENCODERS
        .iter()
        .filter(|(id, _)| *id == "copy" || encoder_works(id))
        .map(|(id, label)| (id.to_string(), label.to_string()))
        .collect()
}

fn encoder_works(id: &str) -> bool {
    let mut cmd = Command::new(ffmpeg_bin());
    cmd.args([
        "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
        "nullsrc=s=256x144", "-frames:v", "1", "-c:v", id, "-f", "null", "-",
    ]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// Split a command-line fragment into arguments, honouring double quotes so a
/// path with spaces survives.
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Locate the ffmpeg binary: the user's override, then bundled
/// `bin/ffmpeg.exe` next to the executable, then whatever is on PATH.
pub fn ffmpeg_bin() -> PathBuf {
    if let Ok(r) = OVERRIDE.read() {
        if let Some(p) = r.as_ref() {
            return p.clone();
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // Only this platform's own name. Under WSL a Windows ffmpeg.exe
            // can be started from Linux, but it cannot see Linux paths, so
            // finding one must not count as finding ffmpeg.
            let names: [&str; 2] = if cfg!(windows) {
                ["bin/ffmpeg.exe", "ffmpeg.exe"]
            } else {
                ["bin/ffmpeg", "ffmpeg"]
            };
            for name in names {
                let p = dir.join(name);
                if p.exists() {
                    return p;
                }
            }
        }
    }
    PathBuf::from("ffmpeg")
}

/// Mux video + any number of audio tracks (original + dubs) + any number of
/// subtitles into the chosen container, embedding metadata.
///
/// Each entry of `subtitles` is (path, language tag, display title).
pub fn mux_tracks(
    output: &Path,
    video: &Path,
    audios: &[&Path],
    subtitles: &[(&Path, &str, &str)],
    audio_langs: &[&str],
    title: &str,
    series: &str,
    season: i64,
    episode: i64,
    opts: &MuxOptions,
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg_bin());
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        // a machine-readable progress report on stdout, in place of the
        // human one ffmpeg would otherwise draw on stderr
        "-nostats",
        "-progress",
        "pipe:1",
        "-i",
        video.to_string_lossy().as_ref(),
    ]);

    for a in audios {
        cmd.args(["-i", a.to_string_lossy().as_ref()]);
    }
    for (path, _, _) in subtitles {
        cmd.args(["-i", path.to_string_lossy().as_ref()]);
    }
    // The chapters come in as one more input, after every stream-bearing one,
    // so the stream numbering above is unaffected.
    if let Some(chapters) = opts.chapters {
        cmd.args(["-f", "ffmetadata", "-i", chapters.to_string_lossy().as_ref()]);
    }

    cmd.args(["-map", "0:v:0"]);
    for i in 0..audios.len() {
        cmd.args(["-map", &format!("{}:a:0", i + 1)]);
    }
    for i in 0..subtitles.len() {
        cmd.args(["-map", &format!("{}:s:0", audios.len() + 1 + i)]);
    }
    if opts.chapters.is_some() {
        cmd.args(["-map_chapters", &(audios.len() + 1 + subtitles.len()).to_string()]);
    }

    let mp4 = opts.container.eq_ignore_ascii_case("mp4");

    let enc = opts.video_encoder.trim();
    if enc.is_empty() || enc.eq_ignore_ascii_case("copy") {
        cmd.args(["-c:v", "copy"]);
    } else {
        cmd.args(["-c:v", enc]);
        let q = opts.video_crf.trim();
        if !q.is_empty() {
            // NVENC spells constant quality -cq; the CPU encoders use -crf.
            cmd.args([if enc.contains("nvenc") { "-cq" } else { "-crf" }, q]);
        }
        let p = opts.video_preset.trim();
        if !p.is_empty() {
            cmd.args(["-preset", p]);
        }
        // 10-bit is worth having even from an 8-bit source: the banding it
        // avoids is mostly the encoder's own quantisation, not the source's.
        // NVENC takes the semi-planar p010le; the CPU encoders want planar.
        if opts.video_bit_depth.trim() == "10" {
            let pix = if enc.contains("nvenc") { "p010le" } else { "yuv420p10le" };
            cmd.args(["-pix_fmt", pix]);
        }
    }

    match opts.audio_bitrate.map(str::trim).filter(|b| !b.is_empty()) {
        Some(rate) => cmd.args(["-c:a", "aac", "-b:a", rate]),
        None => cmd.args(["-c:a", "copy"]),
    };
    if mp4 {
        cmd.args(["-movflags", "+faststart"]);
    }

    // Tag each audio track with its locale when we know it.
    for (i, lang) in audio_langs.iter().enumerate() {
        cmd.args([&format!("-metadata:s:a:{i}"), &format!("language={lang}")]);
    }

    if !subtitles.is_empty() {
        // MKV takes ASS and keeps its styling; MP4 only carries timed text,
        // so positioning and fonts are flattened on the way in.
        cmd.args(["-c:s", if mp4 { "mov_text" } else { "ass" }]);
        // Titles matter here: without them a player shows several identically
        // named tracks and leaves you guessing which is which.
        for (i, (_, lang, title)) in subtitles.iter().enumerate() {
            cmd.args([&format!("-metadata:s:s:{i}"), &format!("language={lang}")]);
            cmd.args([&format!("-metadata:s:s:{i}"), &format!("title={title}")]);
        }
    }

    if !mp4 {
        // Each attached file becomes a stream of its own, after the mapped
        // ones. Players pick fonts out by this type, so it is always given.
        let fonts = opts.fonts.iter().filter_map(|f| Some((f, crate::fonts::mime_type(f)?)));
        for (i, (font, mime)) in fonts.enumerate() {
            cmd.args(["-attach", font.to_string_lossy().as_ref()]);
            cmd.args([&format!("-metadata:s:t:{i}"), &format!("mimetype={mime}")]);
        }
    }

    cmd.args(["-metadata", &format!("title={title}")]);
    cmd.args(["-metadata", &format!("series={series}")]);
    cmd.args(["-metadata", "purl=https://www.crunchyroll.com/"]);
    if season > 0 {
        cmd.args(["-metadata", &format!("season_number={season}")]);
    }
    if episode > 0 {
        cmd.args(["-metadata", &format!("episode_number={episode}")]);
    }

    for a in split_args(opts.extra_args) {
        cmd.arg(a);
    }

    cmd.arg(output.to_string_lossy().as_ref());

    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("failed to run ffmpeg: {e}"))?;

    // stderr is drained on its own thread: left unread, a chatty ffmpeg fills
    // the pipe and stalls while we are still waiting on stdout
    let stderr = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });

    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(done) = progress_fraction(&line, opts.duration_secs) {
                crate::progress::stage_progress(done);
            }
        }
    }

    let status = child.wait().map_err(|e| format!("failed to wait for ffmpeg: {e}"))?;
    let err = err_reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("ffmpeg mux failed: {}", err.trim()));
    }
    Ok(())
}

/// How much of the output is written, from one line of ffmpeg's `-progress`
/// report. `None` for every other line, and when the episode's length is
/// unknown, since there is then nothing to measure against.
fn progress_fraction(line: &str, duration_secs: f64) -> Option<f32> {
    let micros: f64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    if duration_secs <= 0.0 || micros < 0.0 {
        return None;
    }
    Some((micros / 1_000_000.0 / duration_secs).clamp(0.0, 1.0) as f32)
}

#[cfg(test)]
mod progress_tests {
    use super::progress_fraction;

    #[test]
    fn a_progress_line_becomes_a_fraction_of_the_episode() {
        assert_eq!(progress_fraction("out_time_us=765000000", 1530.0), Some(0.5));
        assert_eq!(progress_fraction("out_time_us=1530000000", 1530.0), Some(1.0));
    }

    #[test]
    fn other_lines_and_unusable_values_are_ignored() {
        assert_eq!(progress_fraction("frame=1200", 1530.0), None);
        assert_eq!(progress_fraction("out_time_us=N/A", 1530.0), None);
        assert_eq!(progress_fraction("out_time_us=765000000", 0.0), None, "no known length");
        assert_eq!(progress_fraction("out_time_us=-5", 1530.0), None);
    }

    #[test]
    fn running_past_the_stated_length_stops_at_the_end() {
        assert_eq!(progress_fraction("out_time_us=9999000000", 1530.0), Some(1.0));
    }
}

/// Sanitize a string for use as a filename.
pub fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod real_ffmpeg_tests {
    use super::*;
    use crate::progress::{self, GuiEvent};

    fn ffmpeg(args: &[&str]) {
        let ok = Command::new(ffmpeg_bin())
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "could not prepare a test clip: {args:?}");
    }

    /// Runs the real ffmpeg, so it is skipped where the bundled binary is not
    /// present. Launching ffmpeg is the one part of the progress reporting
    /// that nothing else can vouch for: a pipe read in the wrong order hangs.
    #[test]
    fn a_real_mux_writes_the_file_and_reports_its_progress() {
        // Windows ships its own ffmpeg; elsewhere the system's is used, as
        // the app itself does.
        if cfg!(windows) {
            let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin").join("ffmpeg.exe");
            if !bundled.is_file() {
                return;
            }
            set_ffmpeg_override(bundled.to_str());
        } else if !Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }

        let dir = std::env::temp_dir().join(format!("sylarys_muxtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("video.mp4");
        let audio = dir.join("audio.mp4");
        let p = |x: &Path| x.to_string_lossy().into_owned();
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=24:duration=20",
                 "-c:v", "libx264", "-preset", "ultrafast", &p(&video)]);
        ffmpeg(&["-f", "lavfi", "-i", "sine=frequency=440:duration=20", "-c:a", "aac", &p(&audio)]);

        // chapters as the pipeline would hand them over: an intro, the
        // episode, and credits, over the clip's twenty seconds
        let markers = [
            crate::chapters::Marker { kind: "intro".into(), start: 0.0, end: 4.0 },
            crate::chapters::Marker { kind: "credits".into(), start: 15.0, end: 19.0 },
        ];
        let chapter_file = dir.join("chapters.ffmeta");
        std::fs::write(
            &chapter_file,
            crate::chapters::to_ffmetadata(&crate::chapters::build_chapters(&markers, 20.0)),
        )
        .unwrap();

        // A subtitle track, and the fonts it names found on this computer:
        // whichever common family is installed, with all of its faces, so
        // several attachments go in beside the subtitle as in a real episode.
        let family = ["Arial", "DejaVu Sans", "Liberation Sans", "Noto Sans"]
            .into_iter()
            .find(|name| !crate::fonts::Library::system().files_for(name).is_empty())
            .unwrap_or("Arial");
        let script = dir.join("subs.ass");
        std::fs::write(
            &script,
            format!(
                "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
                 Format: Name, Fontname, Fontsize, PrimaryColour, Bold, Italic\n\
                 Style: Main,{family},24,&H00FFFFFF,0,0\n\n[Events]\n\
                 Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                 Dialogue: 0,0:00:01.00,0:00:05.00,Main,,0,0,0,,A line\n"
            ),
        )
        .unwrap();
        let named = crate::fonts::fonts_named(&std::fs::read_to_string(&script).unwrap());
        let font = crate::fonts::resolve(&named, crate::fonts::Library::system(), crate::fonts::fits).files;
        println!("REAL FFMPEG: script names {named:?}; embedding {} file(s)", font.len());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        progress::attach(tx);

        for (encoder, name) in [("copy", "copy.mkv"), ("libx264", "encode.mkv")] {
            let out = dir.join(name);
            let opts = MuxOptions {
                container: "mkv",
                audio_bitrate: None,
                video_encoder: encoder,
                video_crf: "30",
                // slow enough, and reported often enough, that an encode
                // cannot finish between two progress lines
                video_preset: "slow",
                video_bit_depth: "8",
                extra_args: "-stats_period 0.05",
                duration_secs: 20.0,
                chapters: Some(chapter_file.as_path()),
                fonts: &font,
            };
            progress::begin_episode();
            progress::stage("test", 0.0, 1.0);
            while rx.try_recv().is_ok() {}

            let subs = [(script.as_path(), "en-US", "en-US")];
            mux_tracks(&out, &video, &[audio.as_path()], &subs, &["en-US"], "T", "S", 1, 1, &opts)
                .unwrap_or_else(|e| panic!("{encoder} mux failed: {e}"));

            let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            assert!(size > 10_000, "{encoder}: output is {size} bytes");

            // read the finished file back: the chapters must be in it, named
            // and in order, and the streams must not have been disturbed
            let probe = Command::new(ffmpeg_bin())
                .args(["-hide_banner", "-i", &p(&out)])
                .output()
                .expect("ffmpeg runs");
            let info = String::from_utf8_lossy(&probe.stderr).into_owned();
            let titles: Vec<&str> = info
                .lines()
                .skip_while(|l| !l.contains("Chapter #0:0"))
                .take_while(|l| !l.contains("Stream #"))
                .filter_map(|l| l.trim().strip_prefix("title"))
                .map(|t| t.trim_start_matches([' ', ':']).trim())
                .collect();
            println!("REAL FFMPEG ({encoder}): chapters read back: {titles:?}");
            assert_eq!(titles, ["Intro", "Episode", "Credits", "Episode"], "{encoder}: {info}");
            assert_eq!(info.matches("Chapter #0:").count(), 4, "{encoder}: chapter count");
            assert!(info.contains("Video:") && info.contains("Audio:"), "{encoder}: streams missing");

            assert!(info.contains("Subtitle: ass"), "{encoder}: subtitle track missing: {info}");

            // every font must be in the file, byte for byte, under its own
            // name, and marked as a font so players pick it up
            assert_eq!(info.matches("Attachment:").count(), font.len(), "{encoder}: {info}");
            for (i, src) in font.iter().enumerate() {
                let name = src.file_name().unwrap().to_string_lossy().into_owned();
                assert!(info.contains(&name), "{encoder}: attachment not named {name}: {info}");
                let dumped = dir.join(format!("dumped-{encoder}-{i}.bin"));
                // ffmpeg writes the attachment and then complains that it was
                // given no output file, so its exit status says nothing here
                let _ = Command::new(ffmpeg_bin())
                    .args(["-hide_banner", "-loglevel", "error", "-y"])
                    .args([&format!("-dump_attachment:t:{i}"), &p(&dumped), "-i", &p(&out)])
                    .output();
                let (a, b) = (std::fs::read(&dumped).unwrap_or_default(), std::fs::read(src).unwrap());
                println!("REAL FFMPEG ({encoder}): font {i} read back: {name}, {} of {} bytes", a.len(), b.len());
                assert!(a == b, "{encoder}: embedded font differs from {}", src.display());
            }
            if !font.is_empty() {
                assert!(
                    info.contains("application/x-truetype-font") || info.contains("application/vnd.ms-opentype"),
                    "{encoder}: attachments not marked as fonts: {info}"
                );
            }

            let mut seen: Vec<f32> = Vec::new();
            while let Ok(e) = rx.try_recv() {
                if let GuiEvent::Stage { fraction, .. } = e {
                    seen.push(fraction);
                }
            }
            println!(
                "REAL FFMPEG ({encoder}): {size} bytes, {} reports, first {:?}, last {:?}",
                seen.len(), seen.first(), seen.last()
            );
            assert!(!seen.is_empty(), "{encoder}: ffmpeg reported no progress");
            assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{encoder}: progress went backwards");
            assert!(*seen.last().unwrap() > 0.9, "{encoder}: progress stopped at {:?}", seen.last());
            if encoder != "copy" {
                assert!(
                    seen.iter().any(|f| *f > 0.02 && *f < 0.98),
                    "an encode should be seen partway through, not only at its end"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
