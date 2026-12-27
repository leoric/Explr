# Explr

Weekly music discovery for your self-hosted library, as a native desktop app.

Explr takes your [ListenBrainz](https://listenbrainz.org/) recommendations, downloads the tracks your
library is missing from YouTube, and builds playlists on your Navidrome (or any Subsonic-compatible)
server: a self-hosted *Discover Weekly*. No Docker, no web server, no browser: one app with a GUI, and an
optional weekly background job that is installed and removed from the app itself.

Explr began as a Rust rewrite of [LumePart/Explo](https://github.com/LumePart/Explo) and is now an
independent project with its own development and releases, not affiliated with Explo.

```
ListenBrainz ──► tracks ──► already in your library? ──► yt-dlp + ffmpeg (tagged files)
                                                   └────► library scan ──► playlist on the server
```

## Install (macOS)

You need [Homebrew](https://brew.sh) and a Rust toolchain (1.89 or newer):

```sh
brew install rust yt-dlp ffmpeg
scripts/bundle-macos.sh              # builds target/Explr.app (ad-hoc signed)
mv target/Explr.app /Applications
```

An app you build yourself this way normally opens with a double-click. A downloaded copy (such as the CI
build) is blocked because it isn't notarized: try to open it once, then go to *System Settings > Privacy &
Security* and click **Open Anyway**. Then:

1. **Settings**: ListenBrainz username, server address and login, download folder (inside your music
   library). *Test connections* checks both.
2. **Dashboard**: tick the playlists you want and press **Run all** (or *Run now* on a single one).
3. **Schedule**: pick a weekday and time and press **Install weekly schedule**.

The app updates itself with [Sparkle](https://sparkle-project.org): it checks for new releases, and
*Settings > Updates* has a button to check now.

Settings save automatically to `~/Library/Application Support/Explr/config.json` (readable only by you).
`UNIVERSAL=1 scripts/bundle-macos.sh` builds for Apple Silicon and Intel together.

## How the weekly job copes with a sleeping Mac

The schedule is a per-user **LaunchAgent** (`~/Library/LaunchAgents/com.explr.weekly.plist`) that starts
`Explr.app/Contents/MacOS/explr --scheduled`:

* **Asleep at the scheduled time**: launchd runs a missed calendar job when the Mac wakes (cron would skip it).
* **Powered off / logged out**: `RunAtLoad` and an hourly trigger catch up afterwards.
* Every start asks *"is a run due?"*: a slot (e.g. Monday 09:00) is run **at most once** after it passes;
  slots from before you installed are not backfilled; failures retry hourly, at most 6 times per slot.
* It waits up to 5 minutes for the network after wake, and keeps the Mac awake (`caffeinate`) while running.
* A lock file prevents the GUI and the background job from running at the same time.

Install the schedule **after** moving the app to `/Applications`: the job remembers the executable's path
(the app warns about macOS "translocated" paths and moved binaries). If your music folder is on an
external or network volume, macOS may ask for permission the first time.

## Using a player's database instead of a music server

Players that keep their library in SQLite can follow the [Explr library schema](docs/library-schema.md): a read-only view with title, artist, album, path, duration, MusicBrainz recording ID, star rating and favorite flag. Pick **Library database** under *Settings > Music library* and Explr works like this:

- **Library check:** Explr reads the view (read-only, through the `sqlite3` tool that ships with macOS) to see which recommended tracks you already have. Enter the database's path, or list places to look in `library.database_search` in the config file (`~` allowed; the most recently used existing file wins). If neither is set or finds a file, Explr picks the first `*.db` in `~/Library` (by file name, then path) that has the `explr_library` view.
- **Where files go:** set *Downloads > Folder* to a folder the player watches. Every run writes into its own dated folder, `Weekly-Exploration-2026-Week48`, `Daily-Jams-2026-Day337`, ..., as `Artist/Album/Title-Artist.ext` unless you set a file layout. The player finds them with its next scan.
- **What counts as already owned:** a song whose MusicBrainz recording ID (`musicbrainz_recordingid`) is in your library, whichever release the file came from. A library song with a different recording ID is a different recording (a live version, say). Library songs that carry no ID are matched by title and artist.
- **Cleaning up:** with *Remove earlier runs' tracks before each run* on, Explr deletes the tracks of earlier runs of the same playlist (the folders `Weekly-Exploration-…` and so on, other than this run's), except songs you **rated or favorited** in the player. Those stay where they are, or are moved to the keepers folder if you set one. Songs that are in this run's playlist are left in place. A folder left with nothing but cover art is removed. Files are recognised by their tags, and a file whose tags can't be read is never touched. Deletion is permanent, so use folders only Explr fills.
- **Tags:** the MusicBrainz IDs are tagged the way Picard does: in mp3 the recording ID is the ID3 `UFID` frame and the others are `MusicBrainz ... Id` text frames, in m4a they are the iTunes freeform atoms, in opus and flac they are `MUSICBRAINZ_*` Vorbis comments (where `MUSICBRAINZ_TRACKID` is the recording and `MUSICBRAINZ_RELEASETRACKID` the track on the release). The ListenBrainz playlist provides the recording, artist and release IDs (`musicbrainz_recordingid`, `_artistid`, `_albumid`), and those are always written. The track, release group and album artist IDs come from the MusicBrainz lookup (*Add MusicBrainz details*, studio-only mode, or Fresh Releases); nothing is looked up just for tags. The mp3 and m4a IDs are written by a tag library after ffmpeg, because ffmpeg can't write them.
- **History:** every downloaded song is remembered in `history.json` (in Explr's data folder), and a remembered song that is no longer in your library is skipped. Delete a track you dislike and it never comes back, even after cleaning. *Settings > Music library > Forget all* clears it.
- **Cover art:** with *Save as cover.jpg / .webp / .avif* on, each album folder gets its cover file (nothing is embedded in the audio). JPEG, WebP and AVIF are saved unchanged; a PNG is converted to a small AVIF with ffmpeg's libaom encoder, or kept as a PNG if ffmpeg can't. Cover Art Archive thumbnails are always JPEG.
- **Permissions:** macOS treats another app's container as protected data, so the first read may prompt you, or you may need to add Explr under *System Settings > Privacy & Security > Full Disk Access* (the scheduled job runs as Explr).

## Retrying failed downloads

*Settings > Downloads > Retry failed downloads* (`download.retries`, default 2, 0 turns it off) tries a failed
download again. The other tracks are downloaded first; then Explr waits for *Delay between tries*
(`download.retry_delay_secs`, default 30 s) and retries the failed ones. A track that fails every time is
skipped and counted as failed. Cancelling a run also ends the wait.

## Studio releases only

*Settings > ListenBrainz > Releases > Studio albums and singles only* (`listenbrainz.studio_only`) keeps live recordings and the like out of what Explr downloads. A recommended recording is downloaded only if MusicBrainz lists it on a release whose release group is an **album** or a **single** and has no secondary type other than *soundtrack* (so no live, compilation, remix, DJ-mix, mixtape, demo, interview, spoken-word ... releases), whose status isn't bootleg or pseudo-release. EPs are left out. When a recording is on several releases, the studio one is used for the album tag (a playlist that names a compilation or a live album gets the studio album). Fresh Releases apply the same rule to the release itself. It needs the MusicBrainz lookup for every track that would be downloaded (about 1.5 s each); a track that can't be checked is skipped and looked at again next run, and nothing skipped this way goes into the history.

## Command line

```
explr                 open the app
explr --scheduled     run only if this week's run is due (what launchd calls)
explr --run           run all enabled playlists now
explr --install / --uninstall / --status
```

Logs: `~/Library/Application Support/Explr/logs/explr.log` (also shown in the Log tab).
Set `EXPLR_HOME=/some/folder` to keep config, state, logs and cache elsewhere.

## What is (and isn't) ported from Explo (the Go version)

| | |
|---|---|
| ✅ | ListenBrainz playlists: Weekly Exploration, Weekly Jams, Daily Jams; **On Repeat** (upstream's three-range mix: last month, this month, last week) and **Fresh Releases** (via MusicBrainz track lists); artist blacklist; `(feat. …)` handling |
| ✅ | Navidrome/Subsonic: library matching (same scoring as the Go code), library scan, create/replace playlist in place |
| ✅ | YouTube Music song search (falls back to yt-dlp search), yt-dlp download, codec copy when possible, ffmpeg tagging, optional cover art, filter words, parallel downloads, per-run cap |
| ✅ | Playlist naming (week/date/custom), per-playlist download folders |
| ✅ | **File layout templates**, **MusicBrainz metadata enrichment** and **cleaning of previous downloads** with a keepers folder (see below) |
| ❌ | Custom playlist import (Spotify, Apple Music, ListenBrainz URL) |
| ❌ | Plex, Jellyfin, Emby, MPD, slskd, Lidarr, YouTube API key, Matrix/Discord/HTTP notifications (the macOS notification is built in) |
| ❌ | Scheduling on Linux/Windows (the `scheduler` module is the place to add systemd timers / Task Scheduler) |

## File layout, track details and cleanup

All three are in **Settings** and off by default.

**File layout** (Downloads) puts files into folders by a template relative to the download folder, e.g.
`{{Artist}}/{{Album}}/{{TrackNumber}} - {{TrackName}}.{{ext}}`. Placeholders: `{{Artist}}`, `{{Album}}`
(`{{AlbumName}}`), `{{TrackName}}`, `{{TrackNumber}}`, `{{DiscNumber}}`, `{{Year}}`, `{{File}}` (the default
`Title-Artist.ext` name), `{{ext}}`. The settings page shows a live example and rejects templates that
would leave the download folder, use unknown placeholders, or make tracks overwrite each other (the file
name needs `{{TrackName}}` or `{{File}}`). Values are made file-system safe and never start with a dot.

**YouTube cookies** (*Settings > YouTube cookies*): pick a browser and press *Save YouTube cookies*. Explr reads that
browser's cookies with `yt-dlp --cookies-from-browser`, keeps only the youtube.com ones in `cache/cookies.txt` and uses
that file for downloads.

MusicBrainz responses are cached on disk (in `cache/musicbrainz`) until the track has been downloaded, so a later run
after a failed download doesn't look them up again. Deleting that folder forces fresh lookups.

**Track details** (ListenBrainz) looks up each *new* download on ListenBrainz and MusicBrainz and writes
album, album artist, genres, track/disc number, release year and country, ISRC and the MusicBrainz IDs into
the file (full set for mp3/flac/opus/ogg; the standard fields for m4a). It costs about 1.5 s per track and
never blocks a download if a lookup fails. `{{TrackNumber}}`, `{{DiscNumber}}` and `{{Year}}` need it
(Fresh Releases already carry this data).

**Remove last week's files** (Downloads) deletes the previous run's audio files from the playlist's folder
before the next run. It needs *One folder per playlist* and *Replace last week's playlist*, and:

* tracks that are in the **new** playlist stay where they are,
* with a **keepers folder**, songs you starred or put in your own playlists (playlists Explr creates don't
  count) are moved there, keeping their sub-folder structure, instead of being deleted,
* **without** a keepers folder those songs are deleted too, so use one if you star things,
* only audio files below that one playlist folder are touched: never the download folder itself, never
  symlinks, never non-audio files, never a file whose tags can't be read, and an existing keepers file is
  never overwritten. Use a folder that only Explr fills.

The server is rescanned afterwards so it forgets the removed files. Needs `ffprobe` (part of ffmpeg).

## Layout

* `crates/explr-core`: everything except the UI: config, ListenBrainz, Subsonic, matching, YouTube, pipeline,
  schedule logic, launchd integration. Cross-platform.
* `crates/explr-app`: the egui window and the command-line entry point.

`cargo test --workspace` runs the unit tests plus end-to-end tests (mock ListenBrainz, MusicBrainz and Navidrome,
fake yt-dlp, real ffmpeg and sqlite3). See [BUILD.md](BUILD.md) for building, testing and bundling.

## License

MIT, see [LICENSE](LICENSE) and [NOTICE](NOTICE). Based on Explo by Markus Kuuse and contributors.
