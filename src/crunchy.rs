//! The Crunchyroll pipeline, carried over from Sylarys unchanged in what it
//! does: etp_rt cookie -> access token -> playback API -> DASH MPD ->
//! Widevine license -> parallel segment download -> CENC decrypt -> FFmpeg mux
//! -> MKV with metadata, subtitles, chapters and optional dubs.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::{self, Config};
use crate::cr_api::{self, UrlType};
use crate::http::normalize_locale;
use crate::{cdms, chapters, cr_auth, cr_drm, decrypt, download, fonts, http, mpd, mux, naming, progress, VERSION};

/// How much of a decrypted track to decode when checking a content key.
const VALIDATE_SECONDS: u32 = 5;

/// Report a non-fatal problem. The release build has no console, so anything
/// printed only to stderr would vanish; mirror it into the GUI status line.
fn warn_step(msg: &str) {
    eprintln!("  {msg}");
    progress::emit(progress::GuiEvent::Status(msg.to_string()));
}

/// Where one episode's intermediate files live while it is being made.
pub fn work_dir(guid: &str) -> PathBuf {
    std::env::temp_dir().join(format!("vendyr_cr_{guid}"))
}

/// Let go of a playback session on the way out of a cancelled episode.
async fn api_release(auth: &cr_auth::AuthClient, guid: &str, video_token: &str) {
    cr_api::delete_stream(auth, guid, video_token).await;
}

/// `vendyr --cr ...`: the Sylarys command line, with the same options.
pub async fn run_cli(cli: Cli) -> Result<(), String> {
    let mut cfg = config::load();
    let started = Instant::now();

    // The device files are inside the program and have to be written out
    // before anything can use them, unless a set is already beside it.
    if cdms::list_bundled().is_empty() {
        cdms::ensure_bundled();
    }

    // Only the cookie is kept: the other options apply to this run alone, so
    // a one-off command does not rewrite what the window is set to.
    if let Some(cookie) = cli.cookie.clone() {
        cfg.etp_rt = cookie.trim().to_string();
        let saved = cfg.etp_rt.clone();
        config::update(|c| c.etp_rt = saved);
    }
    if let Some(out) = cli.output.clone() {
        cfg.output_dir = out;
    }
    if let Some(q) = cli.quality.clone() {
        cfg.video_quality = q;
    }
    if !cli.audio.is_empty() {
        cfg.audio_lang = normalize_locale(&cli.audio[0]);
    }
    if !cli.subs.is_empty() {
        cfg.subs_langs = if cli.subs.iter().any(|s| s.eq_ignore_ascii_case("none")) {
            Vec::new()
        } else {
            cli.subs.iter().map(|s| normalize_locale(s)).collect()
        };
    }
    if cli.dubs {
        cfg.include_dubs = true;
    }
    if cli.keep_raw {
        cfg.keep_raw = true;
    }
    if let Some(w) = &cli.wvd {
        cfg.wvd = Some(w.clone());
    }
    mux::set_ffmpeg_override(cfg.ffmpeg_path.as_deref());

    let auth = cr_auth::AuthClient::new(&cfg, http::build_client());

    if cli.check_token {
        let token = auth.account_token().await?;
        if auth.persist_rotation().await.is_some() {
            println!("cookie OK - access token obtained ({} chars); rotated etp_rt saved", token.len());
        } else {
            println!("cookie OK - access token obtained ({} chars)", token.len());
        }
        return Ok(());
    }

    if cli.targets.is_empty() {
        return Err("no target given (episode/season/series URL or GUID); see --help".into());
    }

    let output_dir = PathBuf::from(&cfg.output_dir);
    std::fs::create_dir_all(&output_dir).map_err(|e| format!("cannot create output dir: {e}"))?;

    let wvd = cr_drm::find_wvd(cli.wvd.as_deref().or(cfg.wvd.as_deref()))?;

    let mut jobs: Vec<(String, String)> = Vec::new(); // (episode_guid, label)
    for t in &cli.targets {
        if cli.direct_ids {
            jobs.push((t.clone(), t.clone()));
            continue;
        }
        let resolved = resolve_target(&auth, t, cli.season).await?;
        jobs.extend(resolved);
    }
    if jobs.is_empty() {
        return Err("no episodes found for the given target(s)".into());
    }
    println!("scheduling {} episode(s)\n", jobs.len());

    let mut ok_count = 0usize;
    let mut fail_count = 0usize;
    for (idx, (guid, _label)) in jobs.iter().enumerate() {
        println!("== episode {}/{} ==", idx + 1, jobs.len());
        match process_episode(&auth, &cfg, &wvd, &output_dir, &cli, guid).await {
            Ok(out) => {
                ok_count += 1;
                println!("  -> {}\n", out.display());
            }
            Err(e) => {
                fail_count += 1;
                eprintln!("  FAILED: {e}\n");
            }
        }
        // keep any rotated etp_rt cookie so the next run still works
        if auth.persist_rotation().await.is_some() {
            eprintln!("  note: saved a rotated etp_rt cookie\n");
        }
    }

    println!(
        "done in {:.1}s - {} ok, {} failed",
        started.elapsed().as_secs_f64(),
        ok_count,
        fail_count
    );
    if fail_count > 0 {
        Err("some episodes failed".into())
    } else {
        Ok(())
    }
}

/// Human-friendly queue label: "S01E03 — Title".
pub fn episode_label(e: &cr_api::EpisodeListing) -> String {
    let prefix = format!(
        "S{:02}E{:02}",
        e.season_number.max(0),
        e.episode_number.max(0)
    );
    let t = e.title.trim();
    if t.is_empty() {
        prefix
    } else {
        format!("{prefix} — {t}")
    }
}

pub async fn resolve_target(
    auth: &cr_auth::AuthClient,
    target: &str,
    season_hint: Option<i64>,
) -> Result<Vec<(String, String)>, String> {
    let target = target.trim();
    let (kind, id) = cr_api::parse_url_type(target)?;

    // dedupe by episode id so the same episode is never queued twice
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |out: &mut Vec<(String, String)>, e: &cr_api::EpisodeListing| {
        if seen.insert(e.id.clone()) {
            out.push((e.id.clone(), episode_label(e)));
        }
    };

    match kind {
        UrlType::Episode => Ok(vec![(id.clone(), id.clone())]),
        UrlType::Season => {
            let eps = cr_api::get_season_episodes(auth, &id).await?;
            let mut out = Vec::new();
            for e in &eps {
                push(&mut out, e);
            }
            progress::emit(progress::GuiEvent::Status(format!(
                "season resolved: {} unique episode(s)",
                out.len()
            )));
            Ok(out)
        }
        UrlType::Series => {
            let seasons = cr_api::get_seasons(auth, &id).await?;
            if seasons.is_empty() {
                return Err(format!(
                    "series '{id}' has no seasons on Crunchyroll — the ID may be wrong. \
                     Open the show on crunchyroll.com, copy the series link from the address bar, and try again."
                ));
            }
            println!("  series: {} season(s)", seasons.len());
            progress::emit(progress::GuiEvent::Status(format!(
                "series: {} season(s) listed — resolving episodes...",
                seasons.len()
            )));
            let mut out = Vec::new();
            for s in &seasons {
                if let Some(want) = season_hint {
                    if s.season_number != want {
                        continue;
                    }
                }
                let eps = cr_api::get_season_episodes(auth, &s.id).await?;
                for e in &eps {
                    push(&mut out, e);
                }
            }
            if out.is_empty() {
                return Err(format!(
                    "no episodes found for {target} — is the season number right?"
                ));
            }
            let n = out.len();
            progress::emit(progress::GuiEvent::Status(format!(
                "{n} unique episode(s) found"
            )));
            Ok(out)
        }
    }
}

pub async fn process_episode(
    auth: &cr_auth::AuthClient,
    cfg: &Config,
    wvd: &Path,
    output_dir: &Path,
    cli: &Cli,
    guid: &str,
) -> Result<PathBuf, String> {
    let t0 = Instant::now();
    if !auth.has_cookie() {
        return Err("Crunchyroll needs your etp_rt cookie to download; browsing works without it".into());
    }
    // asked for outright, so a cookie that no longer works says so here
    auth.account_token().await?;

    let encoding = {
        let e = cfg.video_encoder.trim();
        !e.is_empty() && !e.eq_ignore_ascii_case("copy")
    };
    let plan = StagePlan::for_run(encoding);
    progress::begin_episode();
    progress::stage("Preparing", 0.0, plan.video.0);

    // 1. metadata + playback -------------------------------------------
    let info = cr_api::get_episode_info(auth, guid).await?;
    let meta = &info.episode_metadata;
    let playback = cr_api::get_episode(auth, guid).await?;
    let manifest_url = playback.url.clone();
    if manifest_url.is_empty() {
        return Err("playback response contained no stream URL".into());
    }
    let video_token = playback.token.clone();

    println!(
        "  {} - S{:02}E{:02} \"{}\"",
        meta.series_title, meta.season_number, meta.episode_number, info.title
    );

    // 2. manifest --------------------------------------------------------
    progress::check_cancel()?;
    let bearer = format!("Bearer {}", auth.token().await?);
    let xml = auth
        .http()
        .get(&manifest_url)
        .header(reqwest::header::AUTHORIZATION, bearer)
        .send()
        .await
        .map_err(|e| format!("manifest fetch failed: {e}"))?
        .text()
        .await
        .map_err(|e| e.to_string())?;

    let wanted_audio = desired_audio_langs(cfg, cli);
    let streams = mpd::parse_streams(&xml, &cfg.video_quality, &wanted_audio, mpd::Addressing::crunchyroll())?;

    let pssh = streams
        .pssh
        .ok_or("manifest has no Widevine PSSH (stream may be unencrypted)")?
        .to_string();

    // 3. decryption devices to try ----------------------------------------
    //    The selected CDM goes first and the remaining bundled ones are
    //    fallbacks, since a revoked device is only detectable at decode time.
    let mut devices: Vec<PathBuf> = vec![wvd.to_path_buf()];
    for (_, path) in cdms::list_bundled() {
        if !devices.contains(&path) {
            devices.push(path);
        }
    }

    // 4. working directory -------------------------------------------------
    let tmp = work_dir(guid);
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;

    // 5. video: downloaded once, then decrypted with whichever device's key
    //    actually works. Only the key differs between attempts, so retrying
    //    never costs another download.
    progress::check_cancel()?;
    progress::stage("Downloading video", plan.video.0, plan.video.1);
    let video_raw = fetch_track_raw(auth, cfg, &tmp, "video", &streams.video)
        .await
        .map_err(|e| if progress::cancelled() { progress::CANCELLED.to_string() } else { format!("video: {e}") })?;
    let video_out = tmp.join("video.mp4");
    progress::stage("Decrypting video", plan.decrypt.0, plan.decrypt.1);

    let mut working: Option<(PathBuf, Vec<Vec<u8>>)> = None;
    let mut last_err = String::from("no decryption device available");
    for (n, device) in devices.iter().enumerate() {
        let name = device
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if n > 0 {
            let msg = format!("key failed; trying device {}/{}: {name}", n + 1, devices.len());
            println!("  {msg}");
            progress::emit(progress::GuiEvent::Status(msg));
        }
        let keys = match cr_drm::get_content_keys(
            auth, &pssh, guid, &video_token, &playback.drm.drm_url, device,
        )
        .await
        {
            Ok(k) if k.is_empty() => {
                last_err = format!("{name}: license returned no content keys");
                continue;
            }
            Ok(k) => k,
            Err(e) => {
                last_err = format!("{name}: {e}");
                continue;
            }
        };
        let candidates: Vec<Vec<u8>> = keys.into_iter().map(|(_, key)| key).collect();
        match decrypt_with_working_key(&video_raw, &candidates, &video_out, "video") {
            Ok(good) => {
                println!("  key verified with {name}");
                // keep the proven key first for the remaining tracks
                let mut ordered = vec![good.clone()];
                ordered.extend(candidates.into_iter().filter(|k| *k != good));
                working = Some((device.clone(), ordered));
                break;
            }
            Err(e) => last_err = format!("{name}: {e}"),
        }
    }

    let (working_device, key_candidates) = working.ok_or_else(|| {
        format!(
            "could not decrypt this episode with any of the {} bundled device(s) — \
             the CDMs are most likely revoked. Last attempt: {last_err}",
            devices.len()
        )
    })?;

    // 6. original audio ------------------------------------------------------
    progress::check_cancel()?;
    //    Every dub is its own episode GUID on Crunchyroll, so one manifest
    //    only ever carries a single audio locale. When that is not the
    //    requested one the audio has to come from the matching version;
    //    taking this manifest's track instead would quietly hand back the
    //    wrong language.
    let ep_tag = format!("S{:02}E{:02}", meta.season_number, meta.episode_number);
    let expected_audio = if cfg.include_dubs || cli.dubs {
        info.episode_metadata.versions.len()
    } else {
        desired_audio_langs(cfg, cli).len()
    }
    .max(1);
    let mut audio_slot = 0usize;
    let mut audio_files: Vec<PathBuf> = Vec::new();
    let mut audio_langs: Vec<String> = Vec::new();

    let want_audio = normalize_locale(&cfg.audio_lang);
    let manifest_lang = streams
        .audio
        .first()
        .map(|(l, _)| normalize_locale(l))
        .unwrap_or_default();
    let mismatch = !want_audio.is_empty()
        && !manifest_lang.is_empty()
        && !manifest_lang.eq_ignore_ascii_case(&want_audio);

    if mismatch {
        let version = info
            .episode_metadata
            .versions
            .iter()
            .find(|v| {
                !v.guid.is_empty()
                    && normalize_locale(&v.audio_locale).eq_ignore_ascii_case(&want_audio)
            })
            .map(|v| v.guid.clone());
        match version {
            Some(vguid) => {
                println!("  {want_audio} audio is on another version; fetching that");
                let a_tmp = tmp.join("audio_version");
                let _ = std::fs::remove_dir_all(&a_tmp);
                std::fs::create_dir_all(&a_tmp).map_err(|e| e.to_string())?;
                let (from, to) = plan.audio_share(audio_slot, expected_audio);
                progress::stage(&format!("Downloading {want_audio} audio"), from, to);
                audio_slot += 1;
                match download_dub(
                    auth, cfg, &a_tmp, &vguid, &working_device, &key_candidates, &want_audio,
                )
                .await
                {
                    Ok((p, secs)) => {
                        audio_files.push(p);
                        audio_langs.push(want_audio.clone());
                        println!("  audio {want_audio} ok");
                        report_length_mismatch(&want_audio, streams.duration_seconds, secs, &ep_tag);
                    }
                    Err(e) => warn_step(&format!("{want_audio} audio failed: {e}")),
                }
            }
            None => warn_step(&format!(
                "this episode has no {want_audio} audio; falling back to {manifest_lang}"
            )),
        }
    }

    if audio_files.is_empty() {
        if let Some((lang, track)) = streams.audio.first() {
            let audio_out = tmp.join("audio.mp4");
            let (from, to) = plan.audio_share(audio_slot, expected_audio);
            progress::stage(&format!("Downloading {lang} audio"), from, to);
            audio_slot += 1;
            let fetched = fetch_track_raw(auth, cfg, &tmp, "audio", track).await;
            match fetched
                .and_then(|raw| decrypt_with_working_key(&raw, &key_candidates, &audio_out, "audio"))
            {
                Ok(_) => {
                    audio_files.push(audio_out);
                    audio_langs.push(if lang.is_empty() {
                        want_audio.clone()
                    } else {
                        lang.clone()
                    });
                    println!("  audio {lang} ok");
                }
                Err(e) => warn_step(&format!("audio skipped: {e}")),
            }
        } else {
            warn_step("this manifest carries no audio track");
        }
    }

    // 7. dubs ----------------------------------------------------------------
    if progress::cancelled() {
        api_release(auth, guid, &video_token).await;
        return Err(progress::CANCELLED.to_string());
    }
    let wanted_dubs = collect_dub_guids(&info, cfg, cli, &audio_langs);

    // A wanted language that is this episode's own is already in the manifest
    // we are holding. Opening a second playback session on the same episode
    // to fetch it spent one of a limited number of requests on nothing: the
    // service allows about 48 an hour, and this was a third of them.
    let (own, wanted_dubs): (Vec<_>, Vec<_>) = wanted_dubs
        .into_iter()
        .partition(|(lang, dub_guid)| is_own_version(dub_guid, guid, lang, &manifest_lang));
    for (lang, _) in own {
        let Some((_, track)) = streams.audio.first() else { continue };
        let (from, to) = plan.audio_share(audio_slot, expected_audio);
        progress::stage(&format!("Downloading {lang} audio"), from, to);
        audio_slot += 1;
        let label = format!("audio_{lang}");
        let out = tmp.join(format!("{label}.mp4"));
        let fetched = fetch_track_raw(auth, cfg, &tmp, &label, track).await;
        match fetched.and_then(|raw| decrypt_with_working_key(&raw, &key_candidates, &out, &label)) {
            Ok(_) => {
                audio_files.push(out);
                audio_langs.push(lang.clone());
                println!("  audio {lang} ok (from this episode's own manifest)");
            }
            Err(e) => warn_step(&format!("{lang} audio skipped: {e}")),
        }
    }

    // Release this episode's playback session now that everything it serves
    // is down, so CR does not keep counting it as "still playing" (420 later).
    cr_api::delete_stream(auth, guid, &video_token).await;

    for (lang, dub_guid) in wanted_dubs {
        progress::check_cancel()?;
        let dub_tmp = tmp.join("dubs").join(lang.clone());
        let _ = std::fs::remove_dir_all(&dub_tmp);
        std::fs::create_dir_all(&dub_tmp).map_err(|e| e.to_string())?;
        let (from, to) = plan.audio_share(audio_slot, expected_audio);
        progress::stage(&format!("Downloading {lang} audio"), from, to);
        audio_slot += 1;

        match download_dub(
            auth, cfg, &dub_tmp, &dub_guid, &working_device, &key_candidates, &lang,
        )
        .await
        {
            Ok((p, secs)) => {
                audio_files.push(p);
                audio_langs.push(lang.clone());
                println!("  dub {lang} ok");
                report_length_mismatch(&lang, streams.duration_seconds, secs, &ep_tag);
            }
            Err(e) => warn_step(&format!("dub {lang} skipped: {e}")),
        }
    }

    // 8. subtitles -------------------------------------------------------------
    progress::check_cancel()?;
    //    (path, language tag, display title)
    let mut subs: Vec<(PathBuf, String, String)> = Vec::new();
    progress::stage("Fetching subtitles", plan.subs.0, plan.subs.1);
    if !cfg.subs_langs.is_empty() {
        let found = collect_subtitles(&playback, &cfg.subs_langs);

        // Always name what the episode carries, not only when nothing
        // matched: a language that genuinely has one track otherwise looks
        // exactly like one whose variants we failed to recognise.
        let mut avail: Vec<String> = playback
            .subtitles
            .keys()
            .map(|k| k.to_string())
            .chain(playback.captions.keys().map(|k| format!("{k} (cc)")))
            .collect();
        avail.sort();
        avail.dedup();
        let offered = format!("subtitle tracks offered: {}", avail.join(", "));
        println!("  {offered}");
        progress::emit(progress::GuiEvent::Status(offered));

        // Report each requested language the episode lacks on its own: with
        // two picked, "found some" would hide that one came back empty.
        for lang in missing_subtitle_langs(&found, &cfg.subs_langs) {
            warn_step(&format!("no {lang} subtitles on this episode"));
            progress::note(&format!("no {lang} subtitles"), &ep_tag);
        }

        if !found.is_empty() {
            let sub_tmp = tmp.join("subs");
            std::fs::create_dir_all(&sub_tmp).map_err(|e| e.to_string())?;
            for (i, (locale, url, from_captions)) in found.iter().enumerate() {
                // index the stem: two entries can share a locale across the
                // subtitles and captions maps
                let stem = format!("{i}_{locale}");
                match download_subtitle(auth, &sub_tmp, &stem, url).await {
                    Ok(p) => {
                        let lang = subtitle_lang_tag(locale);
                        // Crunchyroll ships dialogue and signs in one script,
                        // so a signs-only track has to be cut out of it. The
                        // captions are a transcript and have no signs to cut.
                        let signs = if *from_captions { None } else { write_signs_track(&p) };
                        subs.push((p, lang.clone(), subtitle_title(locale, *from_captions)));
                        if let Some(sp) = signs {
                            let title = format!("{lang} [Signs & Songs]");
                            subs.push((sp, lang, title));
                        }
                    }
                    Err(e) => warn_step(&format!("subtitle {locale} failed: {e}")),
                }
            }
            let names: Vec<&str> = subs.iter().map(|(_, _, t)| t.as_str()).collect();
            let line = format!("subtitles: {}", names.join(", "));
            println!("  {line}");
            progress::emit(progress::GuiEvent::Status(line));
        }
    }

    // 8b. skip markers ---------------------------------------------------------
    //     Where the intro, credits, recap and preview are, written into the
    //     file as chapters so a player can offer to skip them as the
    //     service's own does.
    let markers = cr_api::get_skip_markers(auth.http(), guid).await;
    let chapter_list = chapters::build_chapters(&markers, streams.duration_seconds);
    let chapters_file = if chapter_list.is_empty() {
        None
    } else {
        let path = tmp.join("chapters.ffmeta");
        std::fs::write(&path, chapters::to_ffmetadata(&chapter_list)).ok().map(|_| path)
    };
    let line = match &chapters_file {
        Some(_) => format!("skip markers: {}", chapters::describe(&chapter_list)),
        None => "skip markers: none published for this episode".to_string(),
    };
    println!("  {line}");
    progress::emit(progress::GuiEvent::Status(line));

    // 9. mux ------------------------------------------------------------------
    progress::check_cancel()?;
    let named = naming::Episode {
        series: &meta.series_title,
        season: meta.season_number,
        episode: meta.episode_number,
        title: &info.title,
    };
    let base = naming::stem(&cfg.name_template, &named);
    let output_dir = output_dir.join(naming::folder(&cfg.folders, &named));
    std::fs::create_dir_all(&output_dir).map_err(|e| format!("cannot create {}: {e}", output_dir.display()))?;

    // Goes on the end so the start of the name stays put: that is what the
    // queue matches against to spot episodes already downloaded.
    let tag = mux::sanitize_filename(cfg.name_tag.trim());
    let tag = if tag.is_empty() {
        String::new()
    } else {
        format!(" {tag}")
    };

    let ext = if cfg.container.eq_ignore_ascii_case("mp4") {
        "mp4"
    } else {
        "mkv"
    };

    let final_path = if audio_langs.len() > 1 {
        output_dir.join(format!("{base} [{}]{tag}.{ext}", audio_langs.join("+")))
    } else {
        output_dir.join(format!("{base}{tag}.{ext}"))
    };

    // Fonts the subtitles name, embedded so they look the same on a player
    // that does not have them. Only Matroska can carry attachments.
    let mut font_files: Vec<PathBuf> = Vec::new();
    if ext == "mkv" {
        let mut wanted: Vec<String> = Vec::new();
        for (path, _, _) in &subs {
            let is_ass = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("ass"));
            let Some(script) = is_ass.then(|| std::fs::read_to_string(path).ok()).flatten() else { continue };
            for name in fonts::fonts_named(&script) {
                if !wanted.iter().any(|w| w.eq_ignore_ascii_case(&name)) {
                    wanted.push(name);
                }
            }
        }
        if !wanted.is_empty() {
            let found = fonts::resolve(&wanted, fonts::Library::system(), fonts::fits);
            if !found.found.is_empty() {
                let line = format!(
                    "fonts embedded: {} ({} file(s))",
                    found.found.join(", "),
                    found.files.len()
                );
                println!("  {line}");
                progress::emit(progress::GuiEvent::Status(line));
            }
            for name in &found.missing {
                warn_step(&format!("subtitle font {name} is not on this computer, so it was not embedded"));
                progress::note(&format!("font {name} not found, so not embedded"), &ep_tag);
            }
            font_files = found.files;
        }
    }

    let audio_refs: Vec<&Path> = audio_files.iter().map(|p| p.as_path()).collect();
    let lang_refs: Vec<&str> = audio_langs.iter().map(|s| s.as_str()).collect();
    let sub_refs: Vec<(&Path, &str, &str)> = subs
        .iter()
        .map(|(p, l, t)| (p.as_path(), l.as_str(), t.as_str()))
        .collect();

    let mux_opts = mux::MuxOptions {
        container: ext,
        audio_bitrate: if cfg.audio_reencode {
            Some(cfg.audio_quality.as_str())
        } else {
            None
        },
        video_encoder: &cfg.video_encoder,
        video_crf: &cfg.video_crf,
        video_preset: &cfg.video_preset,
        video_bit_depth: &cfg.video_bit_depth,
        extra_args: &cfg.ffmpeg_extra,
        duration_secs: streams.duration_seconds,
        chapters: chapters_file.as_deref(),
        fonts: &font_files,
    };

    progress::stage(if encoding { "Encoding video" } else { "Muxing" }, plan.mux.0, plan.mux.1);

    let mux_result = mux::mux_tracks(
        &final_path,
        &video_out,
        &audio_refs,
        &sub_refs,
        &lang_refs,
        &info.title,
        &meta.series_title,
        meta.season_number,
        meta.episode_number,
        &mux_opts,
    );

    match mux_result {
        Ok(()) => {
            progress::stage_progress(1.0);
            if !cfg.keep_raw {
                let _ = std::fs::remove_dir_all(&tmp);
            } else {
                println!("  kept intermediates: {}", tmp.display());
            }
            println!("  done in {:.1}s", t0.elapsed().as_secs_f64());
            Ok(final_path)
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

/// How one episode's progress bar is shared out between the stages, each as
/// (start, end) on a 0..1 scale.
///
/// The shares are estimates of where the time goes, not measurements: a copy
/// spends nearly all of it downloading, while a re-encode spends most of it in
/// ffmpeg. What matters is that the bar keeps moving and ends at the end.
struct StagePlan {
    video: (f32, f32),
    decrypt: (f32, f32),
    audio: (f32, f32),
    subs: (f32, f32),
    mux: (f32, f32),
}

impl StagePlan {
    fn for_run(encoding: bool) -> Self {
        if encoding {
            StagePlan {
                video: (0.02, 0.24),
                decrypt: (0.24, 0.27),
                audio: (0.27, 0.36),
                subs: (0.36, 0.37),
                mux: (0.37, 1.0),
            }
        } else {
            StagePlan {
                video: (0.03, 0.58),
                decrypt: (0.58, 0.64),
                audio: (0.64, 0.86),
                subs: (0.86, 0.89),
                mux: (0.89, 1.0),
            }
        }
    }

    /// The stretch belonging to audio track `index` of `count`. A track
    /// beyond the expected count gets the last one's, rather than running
    /// off the end of the audio stretch.
    fn audio_share(&self, index: usize, count: usize) -> (f32, f32) {
        let count = count.max(1);
        let index = index.min(count - 1);
        let each = (self.audio.1 - self.audio.0) / count as f32;
        let from = self.audio.0 + each * index as f32;
        (from, from + each)
    }
}

fn desired_audio_langs(cfg: &Config, cli: &Cli) -> Vec<String> {
    let mut out = vec![cfg.audio_lang.clone()];
    for l in &cli.audio {
        let n = normalize_locale(l);
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// Pick dub GUIDs: every available version when --dubs is set, otherwise the
/// versions whose locale was explicitly requested via --audio.
fn collect_dub_guids(
    info: &cr_api::EpisodeInfo,
    cfg: &Config,
    cli: &Cli,
    already: &[String],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for v in &info.episode_metadata.versions {
        let lang = normalize_locale(&v.audio_locale);
        if lang.is_empty() || v.guid.is_empty() {
            continue;
        }
        // skip what we actually came away with, not what was asked for: the
        // two differ whenever the requested locale had to be fetched from
        // another version, or was unavailable
        if already.iter().any(|a| a.eq_ignore_ascii_case(&lang)) {
            continue;
        }
        let wanted = cfg.include_dubs
            || cli
                .audio
                .iter()
                .any(|l| normalize_locale(l).eq_ignore_ascii_case(&lang));
        if wanted {
            out.push((lang, v.guid.clone()));
        }
    }
    out
}

/// Whether a wanted audio version is the episode already being downloaded,
/// so its audio can come from the manifest in hand instead of a new request.
/// Both the id and the language must agree: the id alone would trust a
/// listing that might be wrong about which language this manifest carries.
fn is_own_version(version_guid: &str, episode_guid: &str, lang: &str, manifest_lang: &str) -> bool {
    !version_guid.is_empty()
        && version_guid == episode_guid
        && !manifest_lang.is_empty()
        && manifest_lang.eq_ignore_ascii_case(lang)
}

/// Download a track (init + segments) and concatenate it into one raw file.
async fn fetch_track_raw(
    auth: &cr_auth::AuthClient,
    cfg: &Config,
    dir: &Path,
    label: &str,
    track: &mpd::Track,
) -> Result<PathBuf, String> {
    let mut urls: Vec<String> = Vec::new();
    if !track.init_url.is_empty() {
        urls.push(track.init_url.clone());
    }
    if track.media_urls.is_empty() {
        return Err(format!("{label} track has no segment URLs"));
    }
    urls.extend(track.media_urls.iter().cloned());

    let seg_dir = dir.join(format!("{label}_segs"));
    let bearer = format!("Bearer {}", auth.token().await?);
    download::download_segments(&urls, &seg_dir, cfg.concurrency, Some(&bearer))
        .await
        .map_err(|e| format!("{label} download: {e}"))?;

    let ordered: Vec<PathBuf> = urls
        .iter()
        .enumerate()
        .map(|(i, u)| seg_dir.join(download::segment_name(u, i)))
        .collect();

    let raw = dir.join(format!("{label}_raw.mp4"));
    download::concat_files(&ordered, &raw).map_err(|e| format!("{label} concat: {e}"))?;
    Ok(raw)
}

/// Decrypt `raw` with the first candidate key that yields a decodable file,
/// returning that key so sibling tracks can try it first.
///
/// A revoked device still returns a well-formed license, and its key still
/// produces a structurally valid MP4 — only the payload is noise. Decoding is
/// what separates a working key from a dead one.
fn decrypt_with_working_key(
    raw: &Path,
    candidates: &[Vec<u8>],
    out: &Path,
    label: &str,
) -> Result<Vec<u8>, String> {
    let mut last = format!("{label}: no candidate keys to try");
    for key in candidates {
        if let Err(e) = decrypt::decrypt_file(raw, key, out) {
            last = format!("{label} decrypt: {e}");
            continue;
        }
        let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
        if size < 1024 {
            last = format!("{label} output suspiciously small ({size} bytes)");
            continue;
        }
        match decrypt::validate_media(out, VALIDATE_SECONDS) {
            Ok(()) => return Ok(key.clone()),
            Err(e) => last = format!("{label} did not decode after decryption: {e}"),
        }
    }
    Err(last)
}

/// How far a version's length may sit from the video's before its audio is
/// worth a warning.
///
/// Every dub is its own copy of the episode. Most are cut identically, but
/// some open with an extra logo or drop a scene, and their audio then drifts
/// against the video it is being put on. Lengths within a second of each
/// other are ordinary: in a sample of dual-audio files the typical gap was
/// two hundredths of a second, with trailing silence accounting for the rest.
const VERSION_LENGTH_TOLERANCE_SECS: f64 = 1.0;

/// How much longer (positive) or shorter (negative) the audio's version is
/// than the video, when that is more than the tolerance. `None` when they
/// agree, or when either length is unknown.
fn length_mismatch(video_secs: f64, audio_secs: f64) -> Option<f64> {
    let known = |s: f64| s.is_finite() && s > 0.0;
    if !known(video_secs) || !known(audio_secs) {
        return None;
    }
    let diff = audio_secs - video_secs;
    (diff.abs() > VERSION_LENGTH_TOLERANCE_SECS).then_some(diff)
}

/// The warning for an audio track whose version is a different length.
fn length_mismatch_warning(lang: &str, diff: f64) -> String {
    format!(
        "{lang} audio comes from a version {:.1}s {} than the video; it may be out of sync",
        diff.abs(),
        if diff > 0.0 { "longer" } else { "shorter" }
    )
}

/// Say so, now and in the closing summary, when an audio track was taken
/// from a version whose length differs from the video's.
fn report_length_mismatch(lang: &str, video_secs: f64, audio_secs: f64, episode: &str) {
    if let Some(diff) = length_mismatch(video_secs, audio_secs) {
        warn_step(&length_mismatch_warning(lang, diff));
        // without the figure, so every affected episode lands in one clause
        progress::note(&format!("{lang} audio may be out of sync (its version is a different length)"), episode);
    }
}

/// Download one dub's audio for an already-licensed episode. Returns the
/// file and the length of the version it came from, zero if unknown.
async fn download_dub(
    auth: &cr_auth::AuthClient,
    cfg: &Config,
    dir: &Path,
    dub_guid: &str,
    device: &Path,
    candidates: &[Vec<u8>],
    lang: &str,
) -> Result<(PathBuf, f64), String> {
    let playback = cr_api::get_episode(auth, dub_guid).await?;
    let bearer = format!("Bearer {}", auth.token().await?);
    let xml = auth
        .http()
        .get(&playback.url)
        .header(reqwest::header::AUTHORIZATION, bearer)
        .send()
        .await
        .map_err(|e| format!("dub manifest fetch: {e}"))?
        .text()
        .await
        .map_err(|e| e.to_string())?;

    let tracks = mpd::parse_audio_only(&xml, &[lang.to_string()], mpd::Addressing::crunchyroll())?;
    let (_, track) = tracks.into_iter().next().ok_or("dub manifest had no audio track")?;
    let label = format!("audio_{lang}");
    let out = dir.join(format!("{label}.mp4"));
    let result = match fetch_track_raw(auth, cfg, dir, &label, &track).await {
        Ok(raw) => {
            // The episode's own key usually covers its other versions; when it
            // does not, this version needs a license of its own.
            if decrypt_with_working_key(&raw, candidates, &out, &label).is_ok() {
                Ok(out.clone())
            } else {
                match mpd::get_pssh(&xml) {
                    Some(pssh) => match cr_drm::get_content_keys(
                        auth,
                        &pssh,
                        dub_guid,
                        &playback.token,
                        &playback.drm.drm_url,
                        device,
                    )
                    .await
                    {
                        Ok(own) => {
                            let own: Vec<Vec<u8>> =
                                own.into_iter().map(|(_, k)| k).collect();
                            decrypt_with_working_key(&raw, &own, &out, &label)
                                .map(|_| out.clone())
                        }
                        Err(e) => Err(format!("own license: {e}")),
                    },
                    None => Err("no Widevine PSSH in this version's manifest".to_string()),
                }
            }
        }
        Err(e) => Err(e),
    }
    .map_err(|e| format!("dub audio: {e}"));
    // release the dub's playback session too
    cr_api::delete_stream(auth, dub_guid, &playback.token).await;
    result.map(|path| (path, mpd::manifest_duration(&xml)))
}

/// Every subtitle track for the requested languages, as
/// (locale, url, came-from-captions).
///
/// Crunchyroll spreads one language over several entries: the ordinary track
/// in `subtitles`, the closed-caption one in `captions`, and sometimes a
/// signs-and-songs track. Taking only the first, as this used to, threw the
/// rest away. A locale matches when it is the requested one or a variant of
/// it, so "en-US" also picks up "en-US-cc" while leaving "en-GB" alone.
fn collect_subtitles(
    playback: &cr_api::PlaybackStream,
    wanted: &[String],
) -> Vec<(String, String, bool)> {
    let mut out: Vec<(String, String, bool)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for want in wanted {
        let w = want.to_lowercase();
        for (from_captions, map) in
            [(false, &playback.subtitles), (true, &playback.captions)]
        {
            for (locale, sub) in map {
                if sub.url.is_empty() {
                    continue;
                }
                let l = locale.to_lowercase();
                if l != w && !l.starts_with(&format!("{w}-")) {
                    continue;
                }
                if !seen.insert(sub.url.clone()) {
                    continue;
                }
                out.push((locale.clone(), sub.url.clone(), from_captions));
            }
        }
    }
    // a HashMap yields its entries in no particular order
    out.sort_by(|a, b| (a.2, &a.0).cmp(&(b.2, &b.0)));
    out
}

/// Whether an event belongs on a signs-and-songs track, judged by the names
/// Crunchyroll gives its styles and by the actor field it fills in for signs.
fn is_sign_event(style: &str, actor: &str) -> bool {
    // "Subtitle" would otherwise match on "title"
    let s = style.trim_start_matches('*').to_lowercase().replace("subtitle", "");
    const PARTS: [&str; 7] = ["sign", "title", "song", "lyric", "karaoke", "caption", "credit"];
    // short enough to hide inside other words ("Top", "Red"), so whole words only
    const WORDS: [&str; 5] = ["op", "ed", "opening", "ending", "insert"];
    if PARTS.iter().any(|p| s.contains(p)) {
        return true;
    }
    if s.split(|c: char| !c.is_ascii_alphanumeric()).any(|t| WORDS.contains(&t)) {
        return true;
    }
    matches!(
        actor.trim().to_lowercase().as_str(),
        "sign" | "signs" | "song" | "songs" | "title" | "caption"
    )
}

/// The same ASS script with its dialogue removed, leaving signs and songs.
/// `None` when that would be empty, or no different from the original.
fn signs_only_ass(script: &str) -> Option<String> {
    // the standard event layout, used until a Format line says otherwise
    let (mut style_idx, mut actor_idx, mut fields) = (3usize, 4usize, 10usize);
    let mut in_events = false;
    let (mut kept, mut dropped) = (0usize, 0usize);
    let mut out = String::with_capacity(script.len());

    for line in script.split_inclusive('\n') {
        let t = line.trim_start_matches('\u{feff}').trim();
        if t.starts_with('[') {
            in_events = t.eq_ignore_ascii_case("[events]");
        } else if in_events {
            if let Some(rest) = t.strip_prefix("Format:") {
                let names: Vec<String> =
                    rest.split(',').map(|f| f.trim().to_lowercase()).collect();
                if let Some(i) = names.iter().position(|n| n == "style") {
                    style_idx = i;
                }
                if let Some(i) = names.iter().position(|n| n == "name" || n == "actor") {
                    actor_idx = i;
                }
                fields = names.len();
            } else if let Some(rest) = t.strip_prefix("Dialogue:") {
                // the text is the last field and may itself contain commas
                let parts: Vec<&str> = rest.splitn(fields, ',').collect();
                let style = parts.get(style_idx).copied().unwrap_or("").trim();
                let actor = parts.get(actor_idx).copied().unwrap_or("");
                if is_sign_event(style, actor) {
                    kept += 1;
                } else {
                    dropped += 1;
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    (kept > 0 && dropped > 0).then_some(out)
}

/// Cut a signs-and-songs track out of a downloaded ASS file, writing it
/// beside the original. `None` when there is nothing worth splitting off.
fn write_signs_track(full: &Path) -> Option<PathBuf> {
    if !full.extension().is_some_and(|e| e.eq_ignore_ascii_case("ass")) {
        return None;
    }
    let script = std::fs::read_to_string(full).ok()?;
    let signs = signs_only_ass(&script)?;
    let out = full.with_extension("signs.ass");
    std::fs::write(&out, signs).ok()?;
    Some(out)
}

/// Requested languages that produced no track at all, in request order.
fn missing_subtitle_langs(found: &[(String, String, bool)], wanted: &[String]) -> Vec<String> {
    wanted
        .iter()
        .filter(|want| {
            let w = want.to_lowercase();
            !found.iter().any(|(locale, _, _)| {
                let l = locale.to_lowercase();
                l == w || l.starts_with(&format!("{w}-"))
            })
        })
        .cloned()
        .collect()
}

/// Language tag for a subtitle track, with any variant marker removed so a
/// player still groups it under the right language.
fn subtitle_lang_tag(locale: &str) -> String {
    let l = locale.to_lowercase();
    for suffix in ["-cc", "-signs", "-sign"] {
        if l.ends_with(suffix) {
            return locale[..locale.len() - suffix.len()].to_string();
        }
    }
    locale.to_string()
}

/// Display title, so several tracks of one language are told apart in the
/// player instead of all reading the same.
fn subtitle_title(locale: &str, from_captions: bool) -> String {
    let l = locale.to_lowercase();
    if from_captions || l.ends_with("-cc") {
        format!("{} [CC]", subtitle_lang_tag(locale))
    } else if l.contains("sign") {
        format!("{} [Signs]", subtitle_lang_tag(locale))
    } else {
        locale.to_string()
    }
}

async fn download_subtitle(
    auth: &cr_auth::AuthClient,
    dir: &Path,
    locale: &str,
    url: &str,
) -> Result<PathBuf, String> {
    let ext = url
        .split('?')
        .next()
        .and_then(|u| u.rsplit('.').next())
        .unwrap_or("vtt")
        .to_string();
    let dest = dir.join(format!("sub_{locale}.{ext}"));
    let bytes = auth
        .http()
        .get(url)
        .send()
        .await
        .map_err(|e| format!("subtitle fetch: {e}"))?
        .error_for_status()
        .map_err(|e| format!("subtitle fetch: {e}"))?
        .bytes()
        .await
        .map_err(|e| e.to_string())?;
    std::fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
    Ok(dest)
}

// ---------------------------------------------------------------------------
// minimal CLI parser (no external dependency)
// ---------------------------------------------------------------------------
pub struct Cli {
    pub targets: Vec<String>,
    pub cookie: Option<String>,
    pub output: Option<String>,
    pub quality: Option<String>,
    pub audio: Vec<String>,
    pub subs: Vec<String>,
    pub dubs: bool,
    pub season: Option<i64>,
    pub wvd: Option<String>,
    pub keep_raw: bool,
    pub check_token: bool,
    pub direct_ids: bool,
}

const HELP_TEXT: &str = concat!(
    "vendyr --cr - Crunchyroll to MKV downloader\n",
    "\n",
    "usage: vendyr --cr [options] <episode-url|season-url|series-url|GUID>...\n",
    "\n",
    "options:\n",
    "  --cookie <etp_rt>     set the auth refresh cookie (saved to vendyr.json)\n",
    "  --check-token         verify the saved cookie and exit\n",
    "  -o, --output <dir>    output directory (default: downloads)\n",
    "  --quality <q>         best | 2160p | 1440p | 1080p | 720p | 480p | 360p\n",
    "  --audio <locales>     comma-separated audio locales, e.g. ja-JP,en-US\n",
    "  --subs <locales>      comma-separated subtitle locales, or 'none'\n",
    "  --dubs                download every available dub audio track\n",
    "  --season <n>          for series URLs, restrict to season n\n",
    "  --wvd <path>          Widevine device file (default: auto-discover *.wvd)\n",
    "  --keep-raw            keep intermediate files in %%TEMP%%\n",
    "  --direct-ids          treat targets as bare episode GUIDs\n",
    "  --version             print version\n",
    "  -h, --help            show this help\n",
);

fn need<'a>(args: &'a [String], name: &str) -> Result<(&'a String, usize), String> {
    let i = args
        .iter()
        .position(|a| a == name)
        .ok_or_else(|| format!("{name} needs a value"))?;
    let v = args
        .get(i + 1)
        .filter(|v| !v.starts_with("--"))
        .ok_or_else(|| format!("{name} needs a value"))?;
    Ok((v, i))
}

impl Cli {
    /// What the window asks for: the settings are already in the config, so
    /// only the audio languages and the dubs switch travel this way.
    pub fn for_queue(audio: Vec<String>, dubs: bool) -> Cli {
        Cli {
            targets: Vec::new(),
            cookie: None,
            output: None,
            quality: None,
            audio,
            subs: Vec::new(),
            dubs,
            season: None,
            wvd: None,
            keep_raw: false,
            check_token: false,
            direct_ids: false,
        }
    }

    pub fn parse(args: Vec<String>) -> Result<Cli, String> {
        let mut cli = Cli {
            targets: Vec::new(),
            cookie: None,
            output: None,
            quality: None,
            audio: Vec::new(),
            subs: Vec::new(),
            dubs: false,
            season: None,
            wvd: None,
            keep_raw: false,
            check_token: false,
            direct_ids: false,
        };

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "-h" | "--help" => {
                    print!("{HELP_TEXT}");
                    std::process::exit(0);
                }
                "--version" => {
                    println!("vendyr {VERSION}");
                    std::process::exit(0);
                }
                "--check-token" => cli.check_token = true,
                "--dubs" => cli.dubs = true,
                "--keep-raw" => cli.keep_raw = true,
                "--direct-ids" => cli.direct_ids = true,
                "--cookie" => {
                    let (v, used) = need(&args, "--cookie")?;
                    cli.cookie = Some(v.clone());
                    i = used + 1;
                }
                "-o" | "--output" => {
                    let (v, used) = need(&args, "-o")?;
                    cli.output = Some(v.clone());
                    i = used + 1;
                }
                "--quality" | "-q" => {
                    let (v, used) = need(&args, "--quality")?;
                    cli.quality = Some(v.to_lowercase());
                    i = used + 1;
                }
                "--audio" | "--lang" => {
                    let (v, used) = need(&args, "--audio")?;
                    cli.audio.extend(v.split(',').map(|s| s.trim().to_string()));
                    i = used + 1;
                }
                "--subs" => {
                    let (v, used) = need(&args, "--subs")?;
                    cli.subs.extend(v.split(',').map(|s| s.trim().to_string()));
                    i = used + 1;
                }
                "--season" => {
                    let (v, used) = need(&args, "--season")?;
                    cli.season = Some(v.parse().map_err(|_| "--season expects a number".to_string())?);
                    i = used + 1;
                }
                "--wvd" => {
                    let (v, used) = need(&args, "--wvd")?;
                    cli.wvd = Some(v.clone());
                    i = used + 1;
                }
                a if a.starts_with("--") => return Err(format!("unknown option {a}")),
                _ => cli.targets.push(args[i].clone()),
            }
            i += 1;
        }

        if !cli.check_token && cli.targets.is_empty() {
            return Err("no target given".into());
        }
        Ok(cli)
    }
}

#[cfg(test)]
mod own_version_tests {
    use super::is_own_version;

    #[test]
    fn versions_of_the_same_length_raise_nothing() {
        use super::length_mismatch;
        assert_eq!(length_mismatch(1420.0, 1420.0), None);
        assert_eq!(length_mismatch(1420.0, 1420.02), None); // the usual gap
        assert_eq!(length_mismatch(1420.0, 1419.1), None); // trailing silence
        assert_eq!(length_mismatch(1420.0, 1421.0), None); // exactly the tolerance
    }

    #[test]
    fn a_version_that_is_longer_or_shorter_is_flagged_with_its_direction() {
        use super::{length_mismatch, length_mismatch_warning};
        let longer = length_mismatch(1420.0, 1425.5).unwrap();
        assert!((longer - 5.5).abs() < 1e-9);
        assert_eq!(
            length_mismatch_warning("en-US", longer),
            "en-US audio comes from a version 5.5s longer than the video; it may be out of sync"
        );
        let shorter = length_mismatch(1420.0, 1390.4).unwrap();
        assert!(length_mismatch_warning("en-US", shorter).contains("29.6s shorter"));
    }

    #[test]
    fn an_unknown_length_is_not_treated_as_a_mismatch() {
        use super::length_mismatch;
        assert_eq!(length_mismatch(0.0, 1420.0), None);
        assert_eq!(length_mismatch(1420.0, 0.0), None);
        assert_eq!(length_mismatch(f64::NAN, 1420.0), None);
    }

    #[test]
    fn the_episodes_own_language_needs_no_second_request() {
        assert!(is_own_version("G1", "G1", "ja-JP", "ja-JP"));
        assert!(is_own_version("G1", "G1", "ja-JP", "JA-jp"));
    }

    #[test]
    fn another_version_still_has_to_be_fetched() {
        assert!(!is_own_version("G2", "G1", "en-US", "ja-JP"));
    }

    #[test]
    fn a_listing_that_disagrees_with_the_manifest_is_not_trusted() {
        // same id, but the manifest in hand carries a different language
        assert!(!is_own_version("G1", "G1", "en-US", "ja-JP"));
        assert!(!is_own_version("G1", "G1", "ja-JP", ""));
        assert!(!is_own_version("", "", "ja-JP", "ja-JP"));
    }
}

#[cfg(test)]
mod stage_plan_tests {
    use super::StagePlan;

    #[test]
    fn the_stages_join_end_to_end_and_finish_at_the_end() {
        for encoding in [false, true] {
            let p = StagePlan::for_run(encoding);
            let order = [p.video, p.decrypt, p.audio, p.subs, p.mux];
            for pair in order.windows(2) {
                assert_eq!(pair[0].1, pair[1].0, "a gap or overlap between stages");
            }
            assert!(order.iter().all(|(a, b)| a < b));
            assert_eq!(p.mux.1, 1.0);
        }
    }

    #[test]
    fn audio_tracks_split_their_stretch_evenly() {
        let p = StagePlan::for_run(false);
        let (a0, a1) = p.audio_share(0, 2);
        let (b0, b1) = p.audio_share(1, 2);
        assert_eq!(a0, p.audio.0);
        assert!((a1 - b0).abs() < 1e-6);
        assert!((b1 - p.audio.1).abs() < 1e-6);
    }

    #[test]
    fn an_unexpected_extra_audio_track_stays_inside_the_audio_stretch() {
        let p = StagePlan::for_run(true);
        let (from, to) = p.audio_share(5, 2);
        assert!(from >= p.audio.0 && to <= p.audio.1 + 1e-6);
    }
}

#[cfg(test)]
mod subtitle_tests {
    use super::*;

    /// A playback response carrying the given (locale, url) pairs.
    fn playback(subs: &[(&str, &str)], caps: &[(&str, &str)]) -> cr_api::PlaybackStream {
        let map = |v: &[(&str, &str)]| -> serde_json::Map<String, serde_json::Value> {
            v.iter()
                .map(|(l, u)| (l.to_string(), serde_json::json!({ "url": u })))
                .collect()
        };
        serde_json::from_value(serde_json::json!({
            "subtitles": map(subs),
            "captions": map(caps),
        }))
        .expect("playback fixture")
    }

    fn langs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    const SCRIPT: &str = "[Script Info]\nTitle: Test\n\n[V4+ Styles]\nStyle: Main,Arial,24\nStyle: Sign_Basic,Arial,24\n\n[Events]\nFormat: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text\nDialogue: 0,0:00:01.00,0:00:02.00,Ep_Title,sign,0,0,0,,Episode One\nDialogue: 0,0:00:03.00,0:00:04.00,Main,Ann,0,0,0,,Hello, there, friend\nDialogue: 0,0:00:05.00,0:00:06.00,Sign_Basic,,0,0,0,,Shop, open late\nDialogue: 0,0:00:07.00,0:00:08.00,Flashback,Bob,0,0,0,,Back then\n";

    #[test]
    fn the_signs_track_keeps_signs_and_drops_dialogue() {
        let signs = signs_only_ass(SCRIPT).expect("a mixed script splits");
        assert!(signs.contains("Episode One"));
        assert!(signs.contains("Shop, open late"), "a comma in the text must survive");
        assert!(!signs.contains("Hello, there, friend"));
        assert!(!signs.contains("Back then"));
        // the header and styles travel with it, or the signs lose their look
        assert!(signs.contains("Style: Sign_Basic,Arial,24"));
        assert!(signs.contains("[Script Info]"));
    }

    #[test]
    fn a_script_that_is_already_only_signs_is_not_split_again() {
        let only_signs: String =
            SCRIPT.lines().filter(|l| !l.contains(",Main,") && !l.contains(",Flashback,")).map(|l| format!("{l}\n")).collect();
        assert!(signs_only_ass(&only_signs).is_none());
    }

    #[test]
    fn a_script_with_no_signs_yields_no_signs_track() {
        let only_talk: String =
            SCRIPT.lines().filter(|l| !l.contains("Sign_Basic,,") && !l.contains("Ep_Title")).map(|l| format!("{l}\n")).collect();
        assert!(signs_only_ass(&only_talk).is_none());
    }

    #[test]
    fn signs_are_told_from_dialogue_by_style_and_actor() {
        for style in ["Sign_Basic", "sign_147_12_Name", "Ep_Title", "Song_OP", "ED", "*Signs", "Lyrics"] {
            assert!(is_sign_event(style, ""), "{style} should be a sign");
        }
        for style in ["Main", "Main_Top", "Flashback", "Narration", "Italics", "Default", "Subtitle", "Red"] {
            assert!(!is_sign_event(style, "Ann"), "{style} should be dialogue");
        }
        assert!(is_sign_event("Default", "sign"), "the actor field marks a sign too");
    }

    #[test]
    fn the_event_layout_is_read_from_the_format_line() {
        // style and actor swapped relative to the standard order
        let odd = "[Events]\nFormat: Layer,Start,End,Name,Style,Text\nDialogue: 0,0:00:01.00,0:00:02.00,Ann,Main,Hi\nDialogue: 0,0:00:03.00,0:00:04.00,,Sign_Basic,Exit\n";
        let signs = signs_only_ass(odd).expect("splits");
        assert!(signs.contains("Exit") && !signs.contains(",Main,Hi"));
    }

    #[test]
    fn two_languages_take_every_variant_of_each() {
        let p = playback(
            &[("en-US", "a"), ("ja-JP", "b"), ("de-DE", "c")],
            &[("en-US", "d")],
        );
        let found = collect_subtitles(&p, &langs(&["en-US", "ja-JP"]));
        let titles: Vec<String> =
            found.iter().map(|(l, _, cc)| subtitle_title(l, *cc)).collect();
        assert_eq!(titles, ["en-US", "ja-JP", "en-US [CC]"]);
    }

    #[test]
    fn a_language_the_episode_lacks_is_named() {
        let p = playback(&[("en-US", "a"), ("de-DE", "c")], &[]);
        let wanted = langs(&["en-US", "ja-JP"]);
        let found = collect_subtitles(&p, &wanted);
        assert_eq!(found.len(), 1);
        assert_eq!(missing_subtitle_langs(&found, &wanted), ["ja-JP"]);
    }

    #[test]
    fn nothing_is_missing_when_both_are_present() {
        let p = playback(&[("en-US", "a"), ("ja-JP", "b")], &[]);
        let wanted = langs(&["en-US", "ja-JP"]);
        let found = collect_subtitles(&p, &wanted);
        assert!(missing_subtitle_langs(&found, &wanted).is_empty());
    }

    #[test]
    fn every_language_is_missing_from_an_episode_with_no_subtitles() {
        let p = playback(&[], &[]);
        let wanted = langs(&["en-US", "ja-JP"]);
        let found = collect_subtitles(&p, &wanted);
        assert_eq!(missing_subtitle_langs(&found, &wanted), ["en-US", "ja-JP"]);
    }

    #[test]
    fn a_placeholder_entry_with_no_url_does_not_count_as_present() {
        // Crunchyroll lists locales it has no file for; an empty url is not a track
        let p = playback(&[("en-US", "a"), ("ja-JP", "")], &[]);
        let wanted = langs(&["en-US", "ja-JP"]);
        let found = collect_subtitles(&p, &wanted);
        assert_eq!(missing_subtitle_langs(&found, &wanted), ["ja-JP"]);
    }

    #[test]
    fn a_caption_only_language_is_not_reported_missing() {
        let p = playback(&[("en-US", "a")], &[("ja-JP", "b")]);
        let wanted = langs(&["en-US", "ja-JP"]);
        let found = collect_subtitles(&p, &wanted);
        assert!(missing_subtitle_langs(&found, &wanted).is_empty());
    }
}
