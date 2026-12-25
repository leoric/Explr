//! A player's database as the music library ("database mode").
//!
//! Players that keep their library in a SQLite database can follow the Explr library schema
//! (`docs/library-schema.md`): a read-only view, `explr_library`, with one row per track. Explr
//! reads it to learn which recommended tracks you already have and which downloads you want to
//! keep, and the player finds the downloaded files by watching its folders. There is no server and
//! no API; Explr never touches anything but that view.
//!
//! The database is read through the `sqlite3` command line tool (it ships with macOS). That adds no
//! dependency, and a read-only connection is safe while the player has the database open as long as
//! it uses WAL mode: one writer, any number of readers.

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::matching::best_match;
use crate::model::{LibrarySong, SearchResult, Track};
use crate::tools;
use crate::util::normalize_title;

fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

/// Last time the database or its write-ahead log changed.
fn last_change(db: &Path) -> SystemTime {
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    [db, wal.as_path()].iter().filter_map(|p| std::fs::metadata(p).ok()?.modified().ok()).max().unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The database to read: the configured path, else the most recently used one of `search` (places
/// the database may be, `~` allowed).
pub fn find_db(configured: &str, search: &[String]) -> Result<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let path = PathBuf::from(expand_home(configured));
        return if path.is_file() { Ok(path) } else { Err(anyhow!("the library database was not found at {}", path.display())) };
    }
    let candidates: Vec<PathBuf> = search.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).map(|s| PathBuf::from(expand_home(s))).collect();
    if candidates.is_empty() {
        bail!("no library database is set: enter its path in Settings (the player's documentation says where it is)");
    }
    candidates
        .iter()
        .filter(|p| p.is_file())
        .max_by_key(|p| last_change(p))
        .cloned()
        .ok_or_else(|| anyhow!("the library database was not found (looked in {})", candidates.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")))
}

/// Is `name` the bundle id of a development build, such as `org.foo-debug` or `org.bar.dev`?
fn is_dev_build(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    let id = name.strip_suffix(".db").unwrap_or(&name);
    id.contains('.') && id.rsplit(['.', '-', '_']).next().is_some_and(|last| last == "dev" || last == "debug")
}

/// All `*.db` files below `root`, sorted by file name, then by path. Folders that can't be read
/// (macOS protects some without Full Disk Access) are skipped, and symlinks are not followed.
/// Folders and files of development builds (see [`is_dev_build`]) are left out.
fn db_files(root: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if is_dev_build(&entry.file_name()) {
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("db")) {
                found.push(path);
            }
        }
    }
    found.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b)));
    found
}

/// Does the database have the `explr_library` view?
fn is_explr_library(sqlite: &Path, db: &Path) -> bool {
    // not `run_capture`: it polls, which adds up over hundreds of files
    let mut c = tools::command(sqlite);
    c.args(["-readonly"]).arg(db).arg("SELECT 1 FROM explr_library LIMIT 0").stdin(std::process::Stdio::null());
    c.output().is_ok_and(|o| o.status.success())
}

/// The first Explr library among the `*.db` files below `root`, in [`db_files`] order.
fn discover_in(root: &Path) -> Option<PathBuf> {
    let sqlite = tools::find("sqlite3", "")?;
    db_files(root).into_iter().find(|db| is_explr_library(&sqlite, db))
}

/// The default when no database is set: the first Explr library in `~/Library`.
pub fn discover_db() -> Option<PathBuf> {
    discover_in(&dirs::home_dir()?.join("Library"))
}

/// Like [`find_db`], but with nothing configured (or nothing found in `search`) it also looks in
/// `~/Library`. A configured path that doesn't exist is still an error.
pub fn resolve_db(configured: &str, search: &[String]) -> Result<PathBuf> {
    find_db(configured, search).or_else(|e| match configured.trim() {
        "" => discover_db().ok_or(e),
        _ => Err(e),
    })
}

/// A track of the library, as `explr_library` shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct LibSong {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub path: String,
    /// Seconds.
    pub duration: u32,
    /// MusicBrainz recording ID (`musicbrainz_recordingid`), lower case; empty if the file has none.
    pub mbid: String,
    /// Star rating, 0 = unrated.
    pub rating: u8,
    pub favorite: bool,
    norm_title: String,
}

impl LibSong {
    /// A song the user has shown they want to keep: rated or favorited.
    pub fn is_keeper(&self) -> bool {
        self.rating > 0 || self.favorite
    }

    fn as_result(&self) -> SearchResult {
        SearchResult { id: self.id.clone(), title: self.title.clone(), album: self.album.clone(), artist: self.artist.clone(), path: self.path.clone(), duration: self.duration, mbid: self.mbid.clone() }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct Row {
    track_id: Option<i64>,
    title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    album: Option<String>,
    path: Option<String>,
    duration: Option<f64>,
    recording_mbid: Option<String>,
    rating: Option<f64>,
    is_favorite: Option<f64>,
}

pub struct DbLibrary {
    songs: Vec<LibSong>,
    by_mbid: HashMap<String, usize>,
    by_title: HashMap<String, Vec<usize>>,
}

impl DbLibrary {
    /// Reads the whole library from the database at `db`.
    pub fn open(db: &Path) -> Result<Self> {
        Self::from_json(&query_json(db)?)
    }

    /// Builds the library from `sqlite3 -json` output (empty output = empty library).
    pub fn from_json(json: &str) -> Result<Self> {
        let rows: Vec<Row> = if json.trim().is_empty() { vec![] } else { serde_json::from_str(json).map_err(|e| anyhow!("unexpected output from the library database: {e}"))? };
        let mut lib = Self { songs: Vec::with_capacity(rows.len()), by_mbid: HashMap::new(), by_title: HashMap::new() };
        for r in rows {
            let title = r.title.unwrap_or_default();
            let artist = r.artist.filter(|a| !a.trim().is_empty()).or(r.album_artist).unwrap_or_default();
            let norm_title = normalize_title(&title);
            let idx = lib.songs.len();
            let mbid = r.recording_mbid.unwrap_or_default().trim().to_lowercase();
            if !mbid.is_empty() {
                lib.by_mbid.entry(mbid.clone()).or_insert(idx);
            }
            if !norm_title.is_empty() {
                lib.by_title.entry(norm_title.clone()).or_default().push(idx);
            }
            lib.songs.push(LibSong {
                id: r.track_id.map(|i| i.to_string()).unwrap_or_default(),
                title,
                artist,
                album: r.album.unwrap_or_default(),
                path: r.path.unwrap_or_default(),
                duration: r.duration.unwrap_or(0.0).max(0.0).round() as u32,
                mbid,
                rating: r.rating.unwrap_or(0.0).clamp(0.0, 5.0).round() as u8,
                favorite: r.is_favorite.unwrap_or(0.0) != 0.0,
                norm_title,
            });
        }
        Ok(lib)
    }

    pub fn len(&self) -> usize {
        self.songs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    /// The songs to keep when cleaning up old downloads: rated or favorited ones.
    pub fn keeper_songs(&self) -> Vec<LibrarySong> {
        self.songs.iter().filter(|s| s.is_keeper()).map(|s| LibrarySong { recording_id: s.mbid.clone(), title: s.title.clone(), artist: s.artist.clone() }).collect()
    }

    /// The library song that is `track`, if there is one.
    ///
    /// The MusicBrainz recording ID decides when the library song has one: equal IDs match and
    /// different IDs don't (another recording of the same title, a live version, say). A song
    /// without an ID (untagged files) is matched by title and artist, with the same scoring the
    /// server search gets (`min_score`).
    pub fn find(&self, track: &Track, min_score: i32) -> Option<&LibSong> {
        let wanted = track.mb_track_id.trim().to_lowercase();
        if let Some(&i) = self.by_mbid.get(&wanted) {
            return Some(&self.songs[i]);
        }

        let norm = normalize_title(&track.clean_title);
        let mut candidates: Vec<usize> = vec![];
        if !norm.is_empty() {
            candidates.extend(self.by_title.get(&norm).into_iter().flatten());
        }
        if candidates.is_empty() && norm.len() > 3 {
            // "Song" vs "Song - Remastered": the scorer accepts titles that contain each other
            candidates.extend(self.songs.iter().enumerate().filter(|(_, s)| s.norm_title.len() > 3 && (s.norm_title.contains(&norm) || norm.contains(&s.norm_title))).map(|(i, _)| i));
        }
        // a song with an ID of its own that differs is another recording: not a match
        candidates.retain(|&i| wanted.is_empty() || self.songs[i].mbid.is_empty());
        candidates.sort_unstable();
        candidates.dedup();
        let results: Vec<SearchResult> = candidates.iter().map(|&i| self.songs[i].as_result()).collect();
        let (hit, _) = best_match(track, &results, min_score)?;
        let pos = results.iter().position(|r| std::ptr::eq(r, hit))?;
        Some(&self.songs[candidates[pos]])
    }
}

const QUERY: &str = "SELECT track_id, title, artist, album_artist, album, path, duration, recording_mbid, rating, is_favorite FROM explr_library";

/// Runs the library query read-only and returns the JSON rows.
fn query_json(db: &Path) -> Result<String> {
    let sqlite = tools::find("sqlite3", "").ok_or_else(|| anyhow!("the sqlite3 tool was not found (it ships with macOS in /usr/bin)"))?;
    let mut c = tools::command(&sqlite);
    c.args(["-readonly", "-json", "-cmd", ".timeout 10000"]).arg(db).arg(QUERY);
    let out = tools::run_capture(c, Duration::from_secs(180), None)?;
    if out.success {
        return Ok(out.stdout);
    }
    let msg = tools::last_line(&out.stderr);
    if msg.contains("no such table") {
        bail!("the database has no \"explr_library\" view: is this the right file, and is the player up to date? (docs/library-schema.md)");
    }
    if msg.contains("not permitted") || msg.contains("unable to open") || msg.contains("authorization denied") {
        bail!("couldn't read the library database ({msg}). macOS may be blocking access to another app's data: allow Explr under System Settings > Privacy & Security > Full Disk Access");
    }
    bail!("couldn't read the library database: {msg}")
}

/// Settings screen check: how many tracks Explr can see.
pub fn check(configured: &str, search: &[String]) -> Result<String> {
    let db = resolve_db(configured, search)?;
    let lib = DbLibrary::open(&db)?;
    Ok(format!("{} tracks in {}", lib.len(), db.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, artist: &str, mbid: &str) -> Track {
        Track { title: title.into(), clean_title: title.into(), artist: artist.into(), main_artist: artist.into(), mb_track_id: mbid.into(), duration_ms: 200_000, ..Default::default() }
    }

    const JSON: &str = r#"[
      {"track_id":1,"title":"Hukum","artist":"Anirudh Ravichander","album_artist":null,"album":"Jailer","path":"/m/Hukum.mp3","duration":198.4,"recording_mbid":"MB-1"},
      {"track_id":2,"title":"Other Song","artist":"","album_artist":"Band","album":"X","path":"/m/Other.flac","duration":200.0,"recording_mbid":null},
      {"track_id":3,"title":"Song - 2011 Remaster","artist":"Band","album":null,"path":"/m/Song.mp3","duration":201,"recording_mbid":""},
      {"track_id":4,"title":"Live Song","artist":"Band","album":"Live","path":"/m/Live.mp3","duration":200,"recording_mbid":"rec-live"}
    ]"#;

    #[test]
    fn reads_rows_and_falls_back_to_album_artist() {
        let lib = DbLibrary::from_json(JSON).unwrap();
        assert_eq!(lib.len(), 4);
        assert_eq!(lib.songs[1].artist, "Band");
        assert_eq!(lib.songs[0].duration, 198);
        assert_eq!(lib.songs[0].mbid, "mb-1", "ids are compared in lower case");
        assert_eq!(lib.songs[2].album, "");
        assert!(DbLibrary::from_json("").unwrap().is_empty());
    }

    #[test]
    fn recording_id_match_wins_over_a_different_title() {
        let lib = DbLibrary::from_json(JSON).unwrap();
        let hit = lib.find(&track("Completely Different", "Nobody", "mb-1"), 60).unwrap();
        assert_eq!(hit.id, "1");
        assert_eq!(lib.find(&track("Completely Different", "Nobody", "MB-1"), 60).unwrap().id, "1");
    }

    #[test]
    fn untagged_songs_are_matched_by_title_and_artist() {
        let lib = DbLibrary::from_json(JSON).unwrap();
        assert_eq!(lib.find(&track("Other Song", "Band", "rec-new"), 60).unwrap().path, "/m/Other.flac");
        // the library title carries a remaster suffix the recommendation lacks
        assert_eq!(lib.find(&track("Song", "Band", "rec-new"), 60).unwrap().id, "3");
        assert_eq!(lib.find(&track("Other Song", "Band", ""), 60).unwrap().id, "2");
    }

    #[test]
    fn a_tagged_song_with_another_id_is_another_recording() {
        let lib = DbLibrary::from_json(JSON).unwrap();
        // same title and artist, but the library file is the live recording
        assert!(lib.find(&track("Live Song", "Band", "rec-studio"), 60).is_none());
        // without an ID to compare, the name decides
        assert_eq!(lib.find(&track("Live Song", "Band", ""), 60).unwrap().id, "4");
    }

    #[test]
    fn same_title_by_someone_else_is_not_a_match() {
        let lib = DbLibrary::from_json(JSON).unwrap();
        assert!(lib.find(&track("Other Song", "Someone Else", ""), 60).is_none());
        assert!(lib.find(&track("Unknown", "Band", ""), 60).is_none());
    }

    #[test]
    fn finds_the_database_by_path_or_by_search() {
        let tmp = std::env::temp_dir().join(format!("explr-library-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let (old, new) = (tmp.join("old.db"), tmp.join("new.db"));
        std::fs::write(&old, b"x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&new, b"y").unwrap();
        let s = |p: &Path| p.to_string_lossy().into_owned();

        assert_eq!(find_db(&s(&old), &[]).unwrap(), old);
        assert!(find_db(&s(&tmp.join("missing.db")), &[]).is_err());
        // without a path, the most recently used of the places to look in
        assert_eq!(find_db("", &[s(&tmp.join("missing.db")), s(&old), s(&new)]).unwrap(), new);
        assert!(find_db("", &[s(&tmp.join("missing.db"))]).is_err());
        assert!(find_db("", &[]).is_err(), "nothing to look in");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn keepers_are_rated_or_favorited() {
        let json = r#"[
          {"track_id":1,"title":"Rated","artist":"A","album":"x","path":"/m/1.mp3","duration":1,"recording_mbid":"r1","rating":4,"is_favorite":0},
          {"track_id":2,"title":"Loved","artist":"B","album":"x","path":"/m/2.mp3","duration":1,"recording_mbid":null,"rating":null,"is_favorite":1},
          {"track_id":3,"title":"Plain","artist":"C","album":"x","path":"/m/3.mp3","duration":1,"recording_mbid":null,"rating":0,"is_favorite":0},
          {"track_id":4,"title":"Unknown columns","artist":"D","album":"x","path":"/m/4.mp3","duration":1,"recording_mbid":null}
        ]"#;
        let lib = DbLibrary::from_json(json).unwrap();
        let keepers = lib.keeper_songs();
        assert_eq!(keepers.iter().map(|k| k.title.as_str()).collect::<Vec<_>>(), ["Rated", "Loved"]);
        assert_eq!(keepers[0].recording_id, "r1");
    }

    #[test]
    fn lists_databases_by_file_name_then_path() {
        let tmp = std::env::temp_dir().join(format!("explr-library-db-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        for file in ["a/z.db", "b/a.db", "a/deeper/a.db", "a/notes.txt", "a/x.db-wal"] {
            let path = tmp.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        assert_eq!(db_files(&tmp), [tmp.join("a/deeper/a.db"), tmp.join("b/a.db"), tmp.join("a/z.db")]);
        assert_eq!(discover_in(&tmp), None, "none of them is a library");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn leaves_out_development_builds() {
        for name in ["org.foo-debug", "org.bar.dev", "org.bar_Dev", "org.bar.debug.db"] {
            assert!(is_dev_build(name.as_ref()), "{name}");
        }
        for name in ["org.foo", "org.dev.player", "org.webdev", "dev", "debug.db"] {
            assert!(!is_dev_build(name.as_ref()), "{name}");
        }
    }

    #[test]
    fn discovers_the_first_database_that_is_a_library() {
        let Some(sqlite) = tools::find("sqlite3", "") else { return };
        let tmp = std::env::temp_dir().join(format!("explr-library-db-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        for (file, sql) in [("a.db", "CREATE TABLE other (x)"), ("b.db", "CREATE VIEW explr_library AS SELECT 1"), ("c.db", "CREATE VIEW explr_library AS SELECT 1")] {
            assert!(std::process::Command::new(&sqlite).arg(tmp.join(file)).arg(sql).status().unwrap().success());
        }
        assert_eq!(discover_in(&tmp), Some(tmp.join("b.db")));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Against a real database through the real `sqlite3` tool (skipped where it isn't installed).
    #[test]
    fn reads_a_real_database_while_it_is_open_in_wal_mode() {
        let Some(sqlite) = tools::find("sqlite3", "") else { return };
        let tmp = std::env::temp_dir().join(format!("explr-library-db-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db = tmp.join("library.db");
        let setup = "PRAGMA journal_mode=WAL; \
            CREATE TABLE tracks (id INTEGER PRIMARY KEY, title TEXT, artist TEXT, album_artist TEXT, album TEXT, path TEXT, duration REAL, is_duplicate INTEGER DEFAULT 0, extended_metadata TEXT, rating INTEGER, is_favorite INTEGER NOT NULL DEFAULT 0); \
            INSERT INTO tracks (title, artist, album, path, duration, extended_metadata) VALUES ('Hukum','Anirudh','Jailer','/m/h.mp3',198.0,'{\"musicBrainzTrackId\":\"mb-1\"}'); \
            INSERT INTO tracks (title, artist, album, path, duration, is_duplicate) VALUES ('Dup','Anirudh','Jailer','/m/d.mp3',10.0,1); \
            CREATE VIEW explr_library AS SELECT id AS track_id, title, artist, album_artist, album, path, duration, json_extract(extended_metadata, '$.musicBrainzTrackId') AS recording_mbid, rating, is_favorite FROM tracks WHERE is_duplicate = 0;";
        let mut c = std::process::Command::new(sqlite);
        c.arg(&db).arg(setup);
        if !c.output().map(|o| o.status.success()).unwrap_or(false) {
            return;
        }
        let lib = DbLibrary::open(&db).unwrap();
        assert_eq!(lib.len(), 1);
        assert_eq!(lib.find(&track("Hukum", "Anirudh", "mb-1"), 60).unwrap().path, "/m/h.mp3");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A player keeps writing to its database while Explr reads it: a reader must neither fail nor
    /// see the writer's uncommitted changes (WAL mode: one writer, any number of readers).
    #[test]
    fn reads_while_another_connection_holds_a_write_transaction_open() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let Some(sqlite) = tools::find("sqlite3", "") else { return };
        let tmp = std::env::temp_dir().join(format!("explr-library-db-wal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db = tmp.join("library.db");
        let setup = "PRAGMA journal_mode=WAL; \
            CREATE TABLE tracks (id INTEGER PRIMARY KEY, title TEXT, artist TEXT, album_artist TEXT, album TEXT, path TEXT, duration REAL, is_duplicate INTEGER DEFAULT 0, extended_metadata TEXT, rating INTEGER, is_favorite INTEGER NOT NULL DEFAULT 0); \
            INSERT INTO tracks (title, artist, album, path, duration) VALUES ('Committed','A','X','/m/c.mp3',1.0); \
            CREATE VIEW explr_library AS SELECT id AS track_id, title, artist, album_artist, album, path, duration, json_extract(extended_metadata, '$.musicBrainzTrackId') AS recording_mbid, rating, is_favorite FROM tracks WHERE is_duplicate = 0;";
        if !Command::new(&sqlite).arg(&db).arg(setup).output().map(|o| o.status.success()).unwrap_or(false) {
            return;
        }

        // the "player": a second process that opens a write transaction and leaves it open
        let mut writer = Command::new(&sqlite).arg(&db).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        {
            let stdin = writer.stdin.as_mut().unwrap();
            stdin.write_all(b"BEGIN IMMEDIATE;\nINSERT INTO tracks (title, artist, album, path, duration) VALUES ('Uncommitted','B','Y','/m/u.mp3',1.0);\n").unwrap();
            stdin.flush().unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(700));

        let lib = DbLibrary::open(&db).expect("a reader is not blocked by an open write transaction");
        assert_eq!(lib.len(), 1, "only committed rows are visible");
        assert!(lib.find(&track("Uncommitted", "B", ""), 60).is_none());

        drop(writer.stdin.take()); // ends the session: the open transaction is rolled back
        let _ = writer.wait();
        assert_eq!(DbLibrary::open(&db).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
