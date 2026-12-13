<p align="center">
  <img src="assets/logo-full.png" alt="Vendyr" width="360">
</p>

# Vendyr

Fuck Crunchyroll

A desktop episode downloader for **HIDIVE** and **Crunchyroll**, written in
Rust with a Slint GUI. Search for a series, tick the episodes you want, and it
pulls the DASH streams and muxes each one into a tagged MKV.

Vendyr began as a fork of [Sylarys](https://gitlab.com/K0NL1/sylarys), the
Crunchyroll downloader, re-targeted at HIDIVE. It now carries both: one window,
one switch between the two services.

![Vendyr](assets/screenshot.png)

---

## What it does

A switch at the top of the window chooses the service. It changes how you sign
in and which pipeline a download runs through. Everything else is shared: the
search box, the season and episode list, the queue, the options and the
progress dock.

| | HIDIVE | Crunchyroll |
|---|---|---|
| **Sign in** | Email and password | The `etp_rt` cookie from your browser |
| **Search** | By series name | By series name, or paste a series, season or episode link |
| **Browsing signed out** | Yes, as a guest | Yes, anonymously |
| **Downloading** | Needs an account that can play the episode | Needs the cookie |

Either way the pipeline is the same shape:

```
sign-in  ->  playback API  ->  DASH manifest  ->  Widevine license
      ->  segment download  ->  CENC decrypt  ->  decode check  ->  FFmpeg mux
```

Each finished file carries the video track, one or more audio tracks tagged
with their language, the subtitles you asked for, and series, season and
episode metadata.

### Shared by both services

- **Name search with artwork.** Results show each series' picture, and the
  one you pick opens with its poster, a line of facts and its description.
- **Seasons and episodes in a list you tick from.** Everything starts ticked
  except episodes already in your output folder, badged **On disk**, and
  episodes listed ahead of their release, which are greyed out with the day
  they arrive and cannot be picked.
- **One queue for everything.** **Add to queue** puts the ticked episodes in
  a queue that takes episodes from any number of series and from both
  services, and can be added to while it runs. **Download** adds what is
  ticked and starts. The **Queue** tab lists what is waiting, running, done
  or failed, and lets you take entries out.
- **One naming pattern, and folders if you want them.** Every file from
  either service follows the same pattern, `Series - S01E01 - Title` by
  default, with two other ready-made ones and room to write your own. Files
  can be sorted into a folder per series, or series then season.
- **Two audio languages and two subtitle languages**, or **All dubs** to take
  every audio track an episode has.
- **MKV or MP4**, a **name tag** on the end of every filename, and optional
  re-encoding of video (only encoders this machine can actually run are
  listed) or audio.
- **A choice of decryption device**, with the other bundled devices tried
  after it.
- **Background picture and dynamic theme**: any PNG, JPEG or WebP behind the
  window, with the interface's colours drawn from it if you like.
- **A progress dock** showing the stage and percentage of the episode in
  progress, the download speed and roughly how long the queue has left, with
  its top edge filling as the whole queue advances and a closing line that
  repeats anything worth knowing.
- **A notification when the queue finishes**, if the window is not the one
  in front, and the window opens where and how you left it.
- **A run log**, `vendyr.log`, beside the program.
- **An update check, and one-click updating.** When the window opens it asks
  this project's GitLab page for the latest release: one request carrying
  the app's name and version and nothing else. If a newer one exists, a
  notice appears beside the name at the top. **Updates**, at the bottom of
  the settings, then offers **Update now**, which fetches that release from
  the same page, checks it against its published checksum, swaps it in and
  restarts. Nothing is fetched until you press it. The section also has a
  **Check now** button and a switch to turn the check at start off.

### Crunchyroll only

These come from how Crunchyroll serves its content, and are carried over from
Sylarys unchanged:

- **Dubs from their own releases.** Each dub is a separate release there, so a
  second audio language is fetched from the release that carries it.
- **Signs & Songs tracks** cut out of the full subtitle script, for watching
  with a dub.
- **Subtitle fonts embedded** in the MKV, taken from this computer's own font
  folders.
- **Skip markers written as chapters** (Intro, Credits, Recap, Preview).
- **Pacing.** The queue rests before the service's request allowance runs
  out, waits out a refusal instead of writing the episode off, and gives each
  plain failure one more try at the end.

### HIDIVE notes

- An episode's audio tracks all live in one manifest, so a second language or
  **All dubs** costs no extra requests.
- The sign-in is remembered. After the first one, Vendyr resumes the session
  silently on start, in the window and on the command line alike.

## Requirements

| | |
|---|---|
| **OS** | Windows |
| **FFmpeg** | `bin/ffmpeg.exe` next to the executable, anything on `PATH`, or a path you set under **Advanced** |
| **Device file** | A `.wvd` in `cdms/`. Eleven are compiled in and unpacked on first run |
| **Account** | An account on the service with access to whatever you are pulling |

## Quick start

1. Run `vendyr.exe`. With no arguments it opens the window.
2. Pick **HIDIVE** or **Crunchyroll** with the switch in the top bar.
3. Sign in under **Account**, at the top of the settings panel.
   - **HIDIVE:** your email and password. Only the session tokens are saved,
     never the password.
   - **Crunchyroll:** sign in at crunchyroll.com, open DevTools → Application
     → Cookies, copy the value of `etp_rt`, and paste it. It is saved, and
     replaced automatically whenever Crunchyroll issues a new one.
4. Type a series name into the search bar and press **Search**. On
   Crunchyroll you can paste a series, season or episode link instead.
5. Pick a series, and a season if it has several. Tick the episodes you want;
   **Select all** and **None** select in bulk.
6. Set your options and press **Download**. Each row carries a badge as the
   run goes: **Downloading**, **Done** or **Failed**.

## Options

Settings sit in a panel down the right-hand side, grouped into sections. Every
option carries an `i` bubble explaining it in place, and a change is saved as
you make it.

| Section | What is in it |
|---|---|
| **Source** | Resolution, audio and second audio, subtitles and second subtitles, All dubs |
| **Output** | Save-to folder, container format, name tag, file-name pattern, folders |
| **Encoding** | Video encoder (Copy by default) with quality, preset and bit depth; audio re-encode and bitrate |
| **Appearance** | Background image, how far it is dimmed, dynamic theme |
| **Advanced** | Decryption device, FFmpeg path, extra FFmpeg arguments, keep raw files, the finish notification |
| **Updates** | Whether a newer release exists, Update now, Check now, and the check-at-start switch |

A relative save-to folder such as `downloads` means beside the program.
A change made while a queue is running applies from the next episode on.

A file-name pattern is built from `{series}`, `{season}`, `{episode}` and
`{title}`, with season and episode written as two digits. A piece with nothing
to put in it is left out along with its dash, so an episode whose series is
not known is named `S01E01 - Title`.

## Command line

Any argument switches to command-line mode; the window never opens.

### HIDIVE

```
vendyr --search <query>                 search for series ids
vendyr --download <query|vodId>         download one episode to MKV
vendyr --probe <query|vodId>            run the DRM chain test and exit
vendyr --hidive-login <email:password>  sign in and save the session
vendyr --wvd <path>                     use a specific .wvd device
vendyr --update [--force]               install the latest release over this copy
```

`--update` does nothing when this copy is already the latest; `--force`
installs the latest release regardless, which puts back a clean copy.

### Crunchyroll

`--cr` hands everything after it to the Crunchyroll command line, which takes
the options Sylarys did:

```
vendyr --cr [options] <episode-url|season-url|series-url|GUID>...

  --cookie <etp_rt>     set the auth cookie (saved to vendyr.json)
  --check-token         verify the saved cookie and exit
  -o, --output <dir>    output directory
  --quality <q>         best | 2160p | 1440p | 1080p | 720p | 480p | 360p
  --audio <locales>     comma-separated audio locales, e.g. ja-JP,en-US
  --subs <locales>      comma-separated subtitle locales, or 'none'
  --dubs                download every available dub audio track
  --season <n>          for series URLs, restrict to season n
  --wvd <path>          Widevine device file
  --keep-raw            keep intermediate files
  --direct-ids          treat targets as bare episode GUIDs
```

Apart from `--cookie`, these apply to that run only and do not change what the
window is set to.

## Building

```
cargo build --release
```

The executable lands in `target/release/vendyr.exe`. The release build is a
windows-subsystem program, so opening the window shows no console; in
command-line mode it prints to the terminal that started it. A shell does not
wait for a program of that kind, so the prompt can come back before the
output does. When scripting, redirect or pipe the output, or start it with
`Start-Process -Wait`, and the shell waits as usual.

```
cargo test
```

## Files it keeps

All beside the executable:

| File | What it holds |
|---|---|
| `vendyr.json` | Settings, the HIDIVE session tokens and the Crunchyroll cookie. Treat it as a secret |
| `vendyr.log` | The run log |
| `vendyr.pace.json` | The count of recent Crunchyroll playback requests, for pacing |
| `cdms/` | The unpacked device files |

Setting `VENDYR_HOME` puts them somewhere else.
