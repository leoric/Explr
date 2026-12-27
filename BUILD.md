# Building and testing Explr

## What you need

| | |
| --- | --- |
| Rust | 1.89 or newer (`rustup` or `brew install rust`) |
| macOS | to build and run the app bundle; the core crate and the tests also build on Linux |
| `ffmpeg` (with `ffprobe`) | needed at run time, and by the end-to-end tests |
| `yt-dlp` | needed at run time; the tests use a fake one |
| `sqlite3` | needed at run time by library-database mode and by its tests. macOS ships `/usr/bin/sqlite3`; on Debian/Ubuntu `apt install sqlite3` |

```sh
brew install rust yt-dlp ffmpeg      # macOS
```

The workspace has two crates:

- `crates/explr-core`: everything except the window: config, ListenBrainz and MusicBrainz, the library
  backends (Subsonic server, library database), matching, history, YouTube download, tagging, cleanup,
  the pipeline, scheduling. This is where the tests are.
- `crates/explr-app`: the egui window and the command-line entry point (`explr`).

The first build downloads the crates it needs, including `lofty`, and updates `Cargo.lock`. Commit the
updated lock file. Don't pass `--locked` until you have.

## Build

```sh
cargo build --workspace              # debug build of both crates
cargo build --release -p explr       # optimised binary: target/release/explr
cargo run -p explr                   # open the app straight from the checkout
cargo run -p explr -- --run          # run all enabled playlists now, no window
```

Command-line flags are listed in the README (`--scheduled`, `--run`, `--install`, `--uninstall`, `--status`).
Set `EXPLR_HOME=/some/folder` to keep config, state, history and logs away from
`~/Library/Application Support/Explr`.

### The macOS app bundle

```sh
scripts/bundle-macos.sh                  # target/Explr.app for this Mac's architecture, ad-hoc signed
UNIVERSAL=1 scripts/bundle-macos.sh      # Apple Silicon + Intel (adds both rustup targets, needs rustup)
mv target/Explr.app /Applications        # before installing the weekly schedule: it remembers the path
```

The app is not notarized: open it the first time with right-click, then Open. CI builds the bundle on
every push and uploads `Explr-macos.zip` as an artifact.

## Release

Commit your work on `main`, then on a Mac:

```sh
scripts/release.sh 1.1.0 --first-build=1   # the first release with updates
scripts/release.sh 1.2.0                    # every later one
```

It sets the version in `Cargo.toml`, picks the build number, runs the tests, builds the app and a DMG, signs the
Sparkle feed, and asks before it commits, tags, pushes, creates the GitHub release and publishes `appcast.xml` to
the `gh-pages` branch (checked out in `../explr-releases/`; set `EXPLR_APPCAST_DIR` to change this). It needs
`create-dmg` and `gh` (`brew install create-dmg gh`, then `gh auth login`), and the private half of
`SPARKLE_PUBLIC_KEY` (in `scripts/bundle-macos.sh`) in your login Keychain. The release is for Apple Silicon only.

The build number is the highest one in the feed plus the number of conventional commits since the last release
tag (at least 1).

## Test

```sh
cargo test --workspace                   # everything
cargo test -p explr-core                 # just the core crate
cargo test -p explr-core cleanup         # tests whose name or path contains "cleanup"
cargo test -p explr-core database_cleanup_keeps -- --nocapture    # one test, with its output
```

What the tests cover (all in `explr-core`, next to the code):

| area | module | needs |
| --- | --- | --- |
| config defaults and parsing, backend rules | `config` | |
| matching a recommendation to a library song | `matching`, `library_db` | |
| reading a library database, keepers, WAL while a writer holds a transaction | `library_db` | `sqlite3` |
| download history | `history` | |
| Picard tag names, writing the IDs into mp3 and m4a files | `tags` | `ffmpeg` |
| cover art detection and saving | `cover` | |
| studio-release rules, MusicBrainz enrichment | `listenbrainz::enrich` | |
| Fresh Releases and On Repeat against mock servers | `listenbrainz` | |
| cleaning old downloads, dated folders, keepers | `cleanup` | |
| full runs: server mode, database mode, studio-only, database cleanup | `pipeline` | `ffmpeg`, `sqlite3`, `ffprobe` |

The end-to-end tests use mock ListenBrainz, MusicBrainz and Subsonic servers on local ports and a fake
`yt-dlp`; nothing talks to the internet and nothing needs an account.

Two things to know:

- **Tests that need `ffmpeg`, `ffprobe` or `sqlite3` skip themselves when the tool is missing, and then
  show as passed.** Check that the tools are installed (`which ffmpeg ffprobe sqlite3`) or you are not
  running them. CI installs all three.
- **The tests set `EXPLR_HOME`, `EXPLR_LISTENBRAINZ_API` and `EXPLR_MUSICBRAINZ_API` themselves**
  (serialized by a lock, since environment variables are global). Don't export them in your shell when
  running the tests. You can use the last two to point a normal run at your own mock servers.

There is no automated test for the settings window; it is checked by hand.

## Check a library database by hand

In database mode Explr only reads the `explr_library` view (see `docs/library-schema.md`). To see what it
sees:

```sh
sqlite3 -readonly -header -column "/path/to/library.db" \
  "SELECT title, artist, recording_mbid, rating, is_favorite FROM explr_library LIMIT 10"
```

## CI

`.github/workflows/ci.yml` builds and tests on macOS and Ubuntu with `ffmpeg` and `sqlite3` installed,
then builds the app bundle on macOS.
