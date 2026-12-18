<p align="center">
  <img src="assets/logo-full.png" alt="Vendyr" width="360">
</p>

# Vendyr

Fuck Crunchyroll

A desktop episode downloader for **HIDIVE** and **Crunchyroll**, written in
Rust with a Slint GUI. Search for a series, tick the episodes you want, and it
pulls the DASH streams and muxes each one into a tagged MKV.

It is also a torrent client. **Torrents** is the third choice on the same
switch: it searches with plugins you add, opens magnet links and `.torrent`
files, and downloads with [rqbit](https://github.com/ikatson/rqbit), with every
connection held to the network adapter you choose, normally a VPN's.

Vendyr began as a fork of [Sylarys](https://gitlab.com/K0NL1/sylarys), the
Crunchyroll downloader, re-targeted at HIDIVE. It now carries both: one window,
one switch between the two services. The torrent engine and the search plugins
are the ones from VRV (REBORN MP), shared as they are.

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
- **Skip markers written as chapters.** Where the service marks an episode's
  intro and credits (and a recap or preview, when it does), they are written
  into the file as named chapters, so a player can list them and skip them
  the way the service's own player does. An episode with no markers gets no
  chapters.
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
- **Pacing.** The queue rests before the service's request allowance runs
  out, waits out a refusal instead of writing the episode off, and gives each
  plain failure one more try at the end.

### HIDIVE notes

- An episode's audio tracks all live in one manifest, so a second language or
  **All dubs** costs no extra requests.
- The sign-in is remembered. After the first one, Vendyr resumes the session
  silently on start, in the window and on the command line alike.

### Torrents

**Torrents** on the switch swaps the middle of the window for three tabs.

![The Torrents section, with a torrent's files listed](assets/screenshot-torrents.png)

- **Search** runs the words in the search box through a search plugin. Vendyr
  comes with none: a plugin is a file you put in the `plugins` folder
  (**Plugins folder** opens it), either a site description (`.toml`, no code)
  or a Lua script, which runs sandboxed. They are listed again as soon as the
  folder changes. Results come with size, seeders and date, most seeders
  first.
- **Films and shows by title.** A site description can also be for a site
  that finds torrents by IMDb id, such as a Stremio addon. With one of those
  chosen, type a film's name (`Dune`), an episode by name and number
  (`Breaking Bad S01E01`, `Frieren 05`) or the id itself
  (`tt0903747 S01E01`); Vendyr looks the title up in the catalog the plugin
  names, then asks the site.
- **Plugins written for VRV (REBORN MP) work unchanged.** Its
  [plugins folder](https://github.com/K0NL/VRV-REBORN-MP/tree/main/unofficial-search-plugins-for-rqbit)
  has descriptions for a few sites, and says how to write one.
- **Paste instead of searching.** A magnet link, a link to a `.torrent`, an
  info hash, or the path of a `.torrent` file on this PC in the same box opens
  that torrent directly, plugin or no plugin.
- **Files** lists what is in the torrent before anything is downloaded. Videos
  start ticked, in episode order; the subtitle files that belong to a ticked
  video come along. A torrent with several files gets a folder of its own.
- **Transfers** shows each torrent's progress, speed and peers, with
  **Pause**, **Folder** and **Remove**. Remove asks whether to keep the files;
  keeping them also clears away the empty placeholders of files you did not
  choose. Torrents carry on the next time Vendyr opens.
- **Held to one network.** Under **Torrent network** you choose the adapter
  torrents may use, by the name Windows shows for it. Every peer, tracker and
  DHT connection, and every search, is bound to that adapter:
  - With a VPN's adapter chosen, torrents only run while that VPN is
    connected. If it drops, the engine stops, and it starts again when the
    VPN is back. Nothing goes out another way in between.
  - With nothing chosen, a connected VPN is taken and becomes the choice.
    With no VPN connected, nothing starts until you choose.
  - **Any network (no VPN)** is there if that is what you want.
- **Port forwarding** on Proton VPN: Vendyr asks the VPN's gateway for a
  forwarded port and listens on it, so peers can connect in.
- **Speed limits** for download and upload, and whether finished torrents
  **keep sharing** while Vendyr is open.
- **Magnet links from your browser.** **Open magnet links with Vendyr**, under
  **Torrents** in the settings, tells Windows that Vendyr opens magnet links
  and `.torrent` files, for your account only. Clicking one then opens Vendyr
  on that torrent's files, in the window that is already open if there is
  one. If Windows is set to open them with another app, the settings say so
  and **Open Default apps** takes you to where that is changed. Switching it
  off puts back whatever opened magnet links before.

A finished torrent raises the same notification a finished queue does.

Only download what you have the right to.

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

With **Torrents** chosen, the account, source, output and encoding sections
make way for two of its own:

| Section | What is in it |
|---|---|
| **Torrent network** | The adapter torrents are held to, what is carrying them right now, port forwarding |
| **Torrents** | Save-to folder (default: `Torrents` in the output folder), download and upload limits, keep sharing, open magnet links with Vendyr |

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

### Torrents

```
vendyr --torrent <magnet|link|file|hash>       download a torrent
    --files 0,2,5       only these files, by the numbers --torrent-info shows
    --to <folder>       save here instead of the torrents folder
vendyr --torrent-info <magnet|link|file|hash>  list a torrent's files
vendyr --open <magnet|link|file|hash>          open the window on its files
vendyr <magnet link or .torrent file>          the same, as Windows starts it
vendyr --torrent-search <words>                search with a plugin
    --plugin <name>     which plugin (default: the first)
    --category <name>   one of the plugin's categories (default: all)
vendyr --plugins                               list the search plugins
vendyr --adapters                              list the network adapters

    --interface <name>  hold torrent traffic to this adapter, this run
    --any-network       use any network (no VPN), this run
```

With neither of the last two, the command line uses the adapter chosen in the
window, else a connected VPN, and refuses to start without one. Only one
Vendyr at a time can run torrents on a profile: close the window first, or the
command says so.

## Building

```
cargo build --release
```

The torrent engine (`crates/torrent`) and the search plugins
(`crates/search`) build as part of it, with two patched rqbit crates from
`third_party/` (see `third_party/README.md` for what was changed: binding to a
network adapter on Windows). The Lua interpreter for script plugins is compiled
from source, so a C compiler is needed.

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
| `torrents/` | The torrent list, resume data and DHT nodes |
| `plugins/` | The search plugins you add |
| `window.lock`, `open-links.txt` | Mark the open window, and pass it a link clicked while it is open |

Setting `VENDYR_HOME` puts them somewhere else.

## Credits

- The torrent engine is [rqbit](https://github.com/ikatson/rqbit) by Igor
  Katson, Apache-2.0. Two of its crates are carried in `third_party/` with
  changes, each under its own licence; `third_party/README.md` lists them.
- The torrent engine wrapper and the search plugins come from
  [VRV (REBORN MP)](https://github.com/K0NL/VRV-REBORN-MP).
- Script plugins run on [Lua](https://www.lua.org/) 5.4 through
  [mlua](https://github.com/mlua-rs/mlua).
