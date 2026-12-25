//! "Clean previous downloads": before a run, remove last run's audio files from the playlist's
//! folder so the library doesn't grow by a playlist's worth of tracks every week.
//!
//! * Files of the tracks in the *current* playlist stay (they're about to be matched, not downloaded).
//! * With a keepers folder, files of songs you starred or put in your own playlists are moved there.
//! * Everything else that is audio is deleted; empty folders are removed.
//!
//! Files are identified by their tags (MusicBrainz recording ID, or title + main artist), read with
//! ffprobe. A file whose tags can't be read is never touched. Ported from upstream Explo's
//! `downloader/cleanup.go`, including its tests.

use anyhow::{anyhow, bail, Context, Result};
use chrono::Local;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::config::Config;
use crate::events::Ctx;
use crate::model::{LibrarySong, Track};
use crate::subsonic::Subsonic;
use crate::tools;
use crate::util::{contains_fold, normalize_title, playlist_name};

/// Audio files that cleanup touches (the configured download format is added).
pub const AUDIO_EXTENSIONS: [&str; 7] = ["flac", "mp3", "m4a", "opus", "ogg", "wav", "aac"];

/// The tags used to recognise a downloaded file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileTags {
    pub recording_id: String,
    pub title: String,
    pub artist: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Delete,
    /// A keeper: move to the keepers folder.
    Move,
    /// Part of the current run.
    Leave,
}

/// Songs matched by MusicBrainz recording ID or, as a fallback, by title and main artist.
struct SongSet {
    ids: HashSet<String>,
    /// normalised title -> artists of the songs with that title
    artists: HashMap<String, Vec<String>>,
}

impl SongSet {
    fn new(songs: &[LibrarySong]) -> Self {
        let mut set = SongSet { ids: HashSet::new(), artists: HashMap::new() };
        for s in songs {
            let id = s.recording_id.trim().to_lowercase();
            if !id.is_empty() {
                set.ids.insert(id);
            }
            let title = normalize_title(&s.title);
            if !title.is_empty() && !s.artist.trim().is_empty() {
                set.artists.entry(title).or_default().push(s.artist.clone());
            }
        }
        set
    }

    fn matches(&self, tags: &FileTags) -> bool {
        let id = tags.recording_id.trim().to_lowercase();
        if !id.is_empty() && self.ids.contains(&id) {
            return true;
        }
        // Explr writes several artists as "A; B": match on the main artist
        let artist = tags.artist.split(';').next().unwrap_or("").trim();
        if artist.is_empty() {
            return false;
        }
        self.artists.get(&normalize_title(&tags.title)).is_some_and(|list| list.iter().any(|a| contains_fold(a, artist) || contains_fold(artist, a)))
    }
}

type TagReader = Box<dyn Fn(&Path) -> Result<FileTags> + Send + Sync>;

/// Decides what happens to each downloaded file.
pub struct Rules {
    current: SongSet,
    keepers: Option<SongSet>,
    read_tags: TagReader,
}

impl Rules {
    /// `current`: the tracks of this run's playlist, whose files stay where they are.
    pub fn new(current: &[Track], read_tags: impl Fn(&Path) -> Result<FileTags> + Send + Sync + 'static) -> Self {
        let songs: Vec<LibrarySong> = current.iter().map(|t| LibrarySong { recording_id: t.mb_track_id.clone(), title: t.clean_title.clone(), artist: t.main_artist.clone() }).collect();
        Rules { current: SongSet::new(&songs), keepers: None, read_tags: Box::new(read_tags) }
    }

    /// Files matching `songs` are moved to the keepers folder, even when they're in the current run.
    pub fn with_keepers(mut self, songs: &[LibrarySong]) -> Self {
        self.keepers = Some(SongSet::new(songs));
        self
    }

    pub fn has_keepers(&self) -> bool {
        self.keepers.is_some()
    }

    pub fn action(&self, path: &Path) -> Result<Action> {
        let tags = (self.read_tags)(path)?;
        Ok(if self.keepers.as_ref().is_some_and(|k| k.matches(&tags)) {
            Action::Move
        } else if self.current.matches(&tags) {
            Action::Leave
        } else {
            Action::Delete
        })
    }
}

/// Reads the tags with ffprobe. Vorbis comments of ogg/opus files are stream tags, the other
/// formats keep them on the container.
pub fn probe_tags(ffprobe: &Path, file: &Path) -> Result<FileTags> {
    let mut c = tools::command(ffprobe);
    c.args(["-v", "error", "-select_streams", "a", "-show_entries", "format_tags:stream_tags", "-of", "json"]).arg(file);
    let out = tools::run_capture(c, Duration::from_secs(30), None)?;
    if !out.success {
        bail!("ffprobe failed: {}", tools::last_line(&out.stderr));
    }
    let mut tags = parse_tags(&out.stdout)?;
    // an mp3's recording ID is an ID3 UFID frame, which ffprobe doesn't show
    if tags.recording_id.is_empty() {
        if let Some(id) = crate::id3::read_ufid(file, crate::id3::MUSICBRAINZ_OWNER) {
            tags.recording_id = id;
        }
    }
    Ok(tags)
}

fn parse_tags(json: &str) -> Result<FileTags> {
    let v: Value = serde_json::from_str(json).context("unexpected ffprobe output")?;
    let mut maps: Vec<&Value> = vec![&v["format"]["tags"]];
    if let Some(streams) = v["streams"].as_array() {
        maps.extend(streams.iter().map(|s| &s["tags"]));
    }
    let mut tags = FileTags::default();
    for m in maps {
        let Some(obj) = m.as_object() else { continue };
        for (key, val) in obj {
            // "MusicBrainz Track Id" (ID3) and "MUSICBRAINZ_TRACKID" (Vorbis) hold the recording ID
            let normalized: String = key.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
            let field = match normalized.as_str() {
                "musicbrainztrackid" => &mut tags.recording_id,
                "title" => &mut tags.title,
                "artist" => &mut tags.artist,
                _ => continue,
            };
            if field.is_empty() {
                *field = val.as_str().unwrap_or("").trim().to_string();
            }
        }
    }
    Ok(tags)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub deleted: usize,
    pub moved: usize,
    /// Files of the current run, left in place.
    pub left: usize,
    /// Files that were not touched (unreadable tags, no keepers folder, errors, non-audio, symlinks).
    pub kept: usize,
    pub removed_dirs: usize,
}

impl Outcome {
    fn add(&mut self, o: Outcome) {
        self.deleted += o.deleted;
        self.moved += o.moved;
        self.left += o.left;
        self.kept += o.kept;
        self.removed_dirs += o.removed_dirs;
    }

    /// Did the file system change in a way the music server should rescan for?
    pub fn changed(&self) -> bool {
        self.deleted + self.moved + self.removed_dirs > 0
    }
}

/// Lexical normalisation: absolute, no "." or ".." components.
fn clean(p: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// `dir` must be a strict sub-folder of `root`, also after resolving symlinks.
fn check_target(root: &Path, dir: &Path) -> Result<PathBuf> {
    if root.as_os_str().is_empty() || dir.as_os_str().is_empty() {
        bail!("download folder is not set");
    }
    let (root, dir) = (clean(root)?, clean(dir)?);
    let refuse = || anyhow!("refusing to clean {}: not a sub-folder of {}", dir.display(), root.display());
    if dir == root || dir.parent().is_none() || !dir.starts_with(&root) {
        return Err(refuse());
    }
    if let (Ok(r), Ok(d)) = (fs::canonicalize(&root), fs::canonicalize(&dir)) {
        if d == r || !d.starts_with(&r) {
            return Err(refuse());
        }
    }
    Ok(dir)
}

/// The keepers folder must lie outside the folder being cleaned.
fn check_keepers(dir: &Path, keepers: &Path) -> Result<PathBuf> {
    let k = clean(keepers)?;
    let inside = |k: &Path, d: &Path| k.starts_with(d);
    let resolved_inside = match (fs::canonicalize(&k), fs::canonicalize(dir)) {
        (Ok(k), Ok(d)) => inside(&k, &d),
        _ => false,
    };
    if inside(&k, dir) || resolved_inside {
        bail!("refusing to clean {}: the keepers folder {} is inside it", dir.display(), k.display());
    }
    Ok(k)
}

/// Deletes, moves or leaves the audio files below `dir` as `rules` decide, then removes folders that
/// became empty (never `dir` itself). Files are kept when `rules` can't decide on them.
pub fn clean_dir(root: &Path, dir: &Path, exts: &[String], keepers_dir: Option<&Path>, rules: &Rules, ctx: &Ctx) -> Result<Outcome> {
    let dir = check_target(root, dir)?;
    let keepers = keepers_dir.filter(|k| !k.as_os_str().is_empty()).map(|k| check_keepers(&dir, k)).transpose()?;
    let audio: HashSet<String> = exts.iter().map(|e| e.trim().trim_start_matches('.').to_lowercase()).filter(|e| !e.is_empty()).collect();

    let mut out = Outcome::default();
    if !dir.is_dir() {
        return Ok(out); // nothing downloaded yet
    }
    let mut dirs: Vec<PathBuf> = vec![];
    let mut stack = vec![dir.clone()];
    while let Some(current) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(e) => e,
            Err(e) if current == dir => return Err(e).with_context(|| format!("reading {}", dir.display())),
            Err(e) => {
                ctx.warn(format!("Can't read {} during cleanup: {e}", current.display()));
                continue;
            }
        };
        for entry in entries.flatten() {
            ctx.check()?;
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                dirs.push(path.clone());
                stack.push(path);
                continue;
            }
            let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            if kind.is_symlink() || !kind.is_file() || !audio.contains(&ext) {
                out.kept += 1;
                continue;
            }
            match rules.action(&path) {
                Err(e) => {
                    ctx.warn(format!("Couldn't read the tags of {}, leaving it: {e:#}", path.display()));
                    out.kept += 1;
                }
                Ok(Action::Leave) => out.left += 1,
                Ok(Action::Move) => match &keepers {
                    Some(k) if move_keeper(&dir, k, &path, ctx) => out.moved += 1,
                    _ => out.kept += 1,
                },
                Ok(Action::Delete) => match fs::remove_file(&path) {
                    Ok(()) => {
                        ctx.debug(format!("Removed {}", path.display()));
                        out.deleted += 1;
                    }
                    Err(e) => {
                        ctx.warn(format!("Couldn't remove {}: {e}", path.display()));
                        out.kept += 1;
                    }
                },
            }
        }
    }
    // longest paths first: children before their parents; non-empty folders just fail to go
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        if fs::remove_dir(&d).is_ok() {
            out.removed_dirs += 1;
        }
    }
    Ok(out)
}

/// Moves `file` to the same relative path below `keepers`. An existing file there is never
/// overwritten; the keeper then stays where it is.
fn move_keeper(dir: &Path, keepers: &Path, file: &Path, ctx: &Ctx) -> bool {
    let Ok(rel) = file.strip_prefix(dir) else { return false };
    let target = keepers.join(rel);
    if target.symlink_metadata().is_ok() {
        ctx.warn(format!("Keeper already exists in the keepers folder, leaving {} in place", file.display()));
        return false;
    }
    if let Some(parent) = target.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            ctx.warn(format!("Couldn't create {} for a keeper: {e}", parent.display()));
            return false;
        }
    }
    if fs::rename(file, &target).is_err() {
        // keepers folder on another volume: copy, then remove the original
        let copied = fs::copy(file, &target).and_then(|_| fs::remove_file(file));
        if let Err(e) = copied {
            if file.exists() {
                let _ = fs::remove_file(&target); // drop the copy, the original is still in place
            }
            ctx.warn(format!("Couldn't move keeper {}: {e}", file.display()));
            return false;
        }
    }
    ctx.info(format!("Kept {} (a song you keep) -> {}", file.display(), target.display()));
    true
}

/// Files an emptied download folder may still hold: cover art and the Finder's bookkeeping.
fn is_leftover(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower == ".ds_store" {
        return true;
    }
    let path = Path::new(&lower);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    matches!(stem.as_str(), "cover" | "folder") && matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "avif" | "tif" | "tiff" | "bmp")
}

/// Removes folders below `dir` (and `dir` itself) that hold nothing but leftovers, deepest first.
fn remove_leftover_folders(dir: &Path) -> usize {
    let mut dirs = vec![dir.to_path_buf()];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&d) {
            for e in entries.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    dirs.push(e.path());
                    stack.push(e.path());
                }
            }
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    let mut removed = 0;
    for d in dirs {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        let entries: Vec<_> = entries.flatten().collect();
        let only_leftovers = entries.iter().all(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false) && is_leftover(&e.file_name().to_string_lossy()));
        if only_leftovers {
            for e in &entries {
                let _ = fs::remove_file(e.path());
            }
            if fs::remove_dir(&d).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Database mode: every run has a dated folder of its own (`Weekly-Exploration-2026-Week47`).
/// Cleans the folders of earlier runs, those directly in `root` whose names start with `prefix`,
/// except `current`; see [`clean_dir`] for what happens to the files. A folder left with nothing
/// but cover art is removed.
pub fn clean_dated_folders(root: &Path, prefix: &str, current: &Path, exts: &[String], keepers_dir: Option<&Path>, rules: &Rules, ctx: &Ctx) -> Result<Outcome> {
    let current = clean(current)?;
    let mut out = Outcome::default();
    let mut folders: Vec<PathBuf> = fs::read_dir(root)
        .with_context(|| format!("reading {}", root.display()))?
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false) && e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| e.path())
        .collect();
    folders.sort();
    for folder in folders {
        if clean(&folder)? == current {
            continue;
        }
        ctx.check()?;
        out.add(clean_dir(root, &folder, exts, keepers_dir, rules, ctx)?);
        out.removed_dirs += remove_leftover_folders(&folder);
    }
    Ok(out)
}

/// The pipeline step of database mode: deletes the tracks of earlier runs of this playlist kind,
/// except songs the user keeps (`keepers`: rated or favorited), which stay where they are or, with
/// a keepers folder set, are moved there.
pub fn clean_previous_database(cfg: &Config, kind: &str, tracks: &[Track], current_dir: &Path, keepers: &[LibrarySong], ctx: &Ctx) -> Result<Outcome> {
    let ffmpeg = tools::find("ffmpeg", &cfg.download.ffmpeg_path).ok_or_else(|| anyhow!("ffmpeg not found"))?;
    let ffprobe = tools::find_ffprobe(&ffmpeg).ok_or_else(|| anyhow!("ffprobe not found (it comes with ffmpeg)"))?;
    let rules = Rules::new(tracks, move |p| probe_tags(&ffprobe, p)).with_keepers(keepers);
    let keepers_dir = cfg.download.keepers_dir.trim();
    let mut exts: Vec<String> = AUDIO_EXTENSIONS.iter().map(|e| e.to_string()).collect();
    exts.push(cfg.download.extension.clone());
    let prefix = format!("{}-", crate::util::title_case_kind(kind));
    clean_dated_folders(Path::new(cfg.download.dir.trim()), &prefix, current_dir, &exts, (!keepers_dir.is_empty()).then(|| Path::new(keepers_dir)), &rules, ctx)
}

/// Names of the playlists Explr manages (never counted as "your own playlists"): the current one
/// and every enabled playlist's default-or-custom name without a date.
pub fn explr_playlist_names(cfg: &Config, current: &str) -> Vec<String> {
    let today = Local::now().date_naive();
    let mut names = vec![current.to_string()];
    for kind in &cfg.playlists.enabled {
        let custom = cfg.playlists.custom_names.get(kind).map(String::as_str).unwrap_or("");
        names.push(playlist_name(kind, custom, cfg.playlists.name_format, true, today));
    }
    names
}

/// The pipeline step: reads what to keep from the server (when a keepers folder is set) and cleans
/// `dir`. Fails without touching anything when ffprobe or the server's answers are missing.
pub fn clean_previous_downloads(cfg: &Config, server: &Subsonic, tracks: &[Track], dir: &Path, current_playlist: &str, ctx: &Ctx) -> Result<Outcome> {
    let ffmpeg = tools::find("ffmpeg", &cfg.download.ffmpeg_path).ok_or_else(|| anyhow!("ffmpeg not found"))?;
    let ffprobe = tools::find_ffprobe(&ffmpeg).ok_or_else(|| anyhow!("ffprobe not found (it comes with ffmpeg)"))?;
    let mut rules = Rules::new(tracks, move |p| probe_tags(&ffprobe, p));
    let keepers = cfg.download.keepers_dir.trim();
    if !keepers.is_empty() {
        let songs = server.keeper_songs(&explr_playlist_names(cfg, current_playlist)).context("couldn't get your starred and playlisted songs")?;
        ctx.info(format!("Checking downloaded tracks against {} starred or playlisted songs", songs.len()));
        rules = rules.with_keepers(&songs);
    }
    let mut exts: Vec<String> = AUDIO_EXTENSIONS.iter().map(|e| e.to_string()).collect();
    exts.push(cfg.download.extension.clone());
    clean_dir(Path::new(cfg.download.dir.trim()), dir, &exts, (!keepers.is_empty()).then(|| Path::new(keepers)), &rules, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const KEEPER: &str = "11111111-2222-3333-4444-555555555555";
    const CURRENT: &str = "22222222-3333-4444-5555-666666666666";
    const OTHER: &str = "66666666-7777-8888-9999-000000000000";

    fn tags(rec: &str, title: &str, artist: &str) -> FileTags {
        FileTags { recording_id: rec.into(), title: title.into(), artist: artist.into() }
    }

    /// Tags by file name instead of probing real files.
    fn test_tags() -> HashMap<&'static str, FileTags> {
        HashMap::from([
            ("keeper.flac", tags(KEEPER, "Renamed", "Someone")),
            ("keeper-title.flac", tags("", "Quiet Tune", "Test Band; Guest Singer")),
            ("current-keeper.flac", tags(CURRENT, "Starred Again", "Test Band")),
            ("current.flac", tags(OTHER, "Common Song", "Test Band")),
            ("current-title.mp3", tags("", "Fresh Song (feat. Guest Singer)", "Test Band; Guest Singer")),
            ("other.flac", tags("33333333-0000-0000-0000-000000000000", "Other Song", "Test Band")),
            ("other-artist.mp3", tags("", "Quiet Tune", "Another Band")),
            ("no-artist.mp3", tags("", "Quiet Tune", "")),
        ])
    }

    fn reader() -> impl Fn(&Path) -> Result<FileTags> + Send + Sync + 'static {
        let map = test_tags();
        move |p: &Path| map.get(p.file_name().unwrap().to_str().unwrap()).cloned().ok_or_else(|| anyhow!("unreadable"))
    }

    fn current_tracks() -> Vec<Track> {
        let t = |mbid: &str, title: &str, artist: &str| Track { mb_track_id: mbid.into(), clean_title: title.into(), main_artist: artist.into(), ..Default::default() };
        vec![t(&OTHER.to_uppercase(), "Common Song", "Test Band"), t("", "Fresh Song", "Test Band"), t(CURRENT, "Starred Again", "Test Band")]
    }

    fn keeper_songs() -> Vec<LibrarySong> {
        let s = |mbid: &str, title: &str, artist: &str| LibrarySong { recording_id: mbid.into(), title: title.into(), artist: artist.into() };
        vec![s(&KEEPER.to_uppercase(), "Common Name", "Test Band"), s("", "Quiet Tune (feat. Guest Singer)", "Test Band"), s(CURRENT, "Starred Again", "Test Band")]
    }

    fn exts() -> Vec<String> {
        AUDIO_EXTENSIONS.iter().map(|e| e.to_string()).collect()
    }

    fn temp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("explr-clean-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"audio").unwrap();
    }

    #[test]
    fn rules_decide_per_file() {
        use Action::*;
        let cases = [
            ("keeper.flac", Move, Delete),         // recording ID, case-insensitive
            ("keeper-title.flac", Move, Delete),   // title + main artist fallback
            ("current-keeper.flac", Move, Leave),  // keepers move even when in the current run
            ("current.flac", Leave, Leave),        // recording ID
            ("current-title.mp3", Leave, Leave),   // title + main artist fallback
            ("other.flac", Delete, Delete),
            ("other-artist.mp3", Delete, Delete),  // same title, different artist
            ("no-artist.mp3", Delete, Delete),
        ];
        let keeping = Rules::new(&current_tracks(), reader()).with_keepers(&keeper_songs());
        let plain = Rules::new(&current_tracks(), reader());
        assert!(keeping.has_keepers() && !plain.has_keepers());
        for (file, with, without) in cases {
            assert_eq!(keeping.action(Path::new(file)).unwrap(), with, "{file} (with keepers)");
            assert_eq!(plain.action(Path::new(file)).unwrap(), without, "{file} (without keepers)");
        }
        assert!(keeping.action(Path::new("unreadable.flac")).is_err());
    }

    #[test]
    fn cleans_nested_dirs_and_moves_keepers() {
        let root = temp("nested");
        let dir = root.join("Weekly-Exploration");
        let keepers = root.join("Keepers");
        let rel = |parts: &[&str]| parts.iter().collect::<PathBuf>();
        let keeper = rel(&["Test Band", "Test Album", "keeper.flac"]);
        let taken = rel(&["Test Band", "Test Album", "keeper-title.flac"]);
        let current = rel(&["Test Band", "Current Album", "current.flac"]);
        let other = rel(&["Test Band", "Other Album", "other.flac"]);
        let unreadable = rel(&["Mystery", "unreadable.mp3"]);
        for f in [&keeper, &taken, &current, &other, &unreadable] {
            write(&dir.join(f));
        }
        write(&dir.join("notes.txt")); // not audio
        write(&keepers.join(&taken)); // moved by an earlier run

        let rules = Rules::new(&current_tracks(), reader()).with_keepers(&keeper_songs());
        let res = clean_dir(&root, &dir, &exts(), Some(&keepers), &rules, &Ctx::silent()).unwrap();
        assert_eq!(res, Outcome { deleted: 1, moved: 1, left: 1, kept: 3, removed_dirs: 1 }, "{res:?}");
        assert!(res.changed());

        for p in [keepers.join(&keeper), keepers.join(&taken), dir.join(&taken) /* target exists: never overwritten */, dir.join(&current), dir.join(&unreadable), dir.join("notes.txt")] {
            assert!(p.exists(), "{} should exist", p.display());
        }
        for p in [dir.join(&keeper), dir.join("Test Band").join("Other Album")] {
            assert!(!p.exists(), "{} should be gone", p.display());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn without_a_keepers_folder_keepers_stay_put() {
        let root = temp("nokeepers");
        let dir = root.join("Weekly");
        write(&dir.join("a.flac"));
        let rules = Rules::new(&[], |_: &Path| Ok(tags(KEEPER, "t", "a"))).with_keepers(&[LibrarySong { recording_id: KEEPER.into(), ..Default::default() }]);
        let res = clean_dir(&root, &dir, &exts(), None, &rules, &Ctx::silent()).unwrap();
        assert_eq!(res, Outcome { kept: 1, ..Default::default() });
        assert!(dir.join("a.flac").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deletes_everything_audio_when_nothing_is_current() {
        let root = temp("flat");
        let dir = root.join("Weekly");
        write(&dir.join("other.flac"));
        write(&dir.join("sub").join("other-artist.mp3"));
        write(&dir.join("cover.jpg"));
        let link_target = root.join("outside.flac");
        write(&link_target);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&link_target, dir.join("link.flac")).unwrap();
        let rules = Rules::new(&[], reader());
        let res = clean_dir(&root, &dir, &exts(), None, &rules, &Ctx::silent()).unwrap();
        assert_eq!((res.deleted, res.removed_dirs), (2, 1), "{res:?}");
        assert!(dir.join("cover.jpg").exists(), "non-audio is kept");
        assert!(link_target.exists(), "symlinks are never followed or removed");
        #[cfg(unix)]
        assert!(dir.join("link.flac").symlink_metadata().is_ok());
        assert!(dir.is_dir(), "the playlist folder itself stays");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_folder_is_not_an_error() {
        let root = temp("missing");
        let res = clean_dir(&root, &root.join("never-created"), &exts(), None, &Rules::new(&[], reader()), &Ctx::silent()).unwrap();
        assert_eq!(res, Outcome::default());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_unsafe_targets() {
        let root = temp("guard");
        let sub = root.join("Weekly");
        write(&sub.join("keep-me.flac"));
        let rules = Rules::new(&[], reader());
        let go = |dir: &Path, keepers: Option<&Path>| clean_dir(&root, dir, &exts(), keepers, &rules, &Ctx::silent());
        assert!(go(&root, None).is_err(), "the download folder itself");
        assert!(go(&root.join(".."), None).is_err(), "its parent");
        assert!(go(Path::new("/"), None).is_err(), "the file system root");
        assert!(go(&root.join("Weekly/../.."), None).is_err(), "lexical escape");
        assert!(go(Path::new(""), None).is_err(), "unset");
        let outside = temp("guard-outside");
        assert!(go(&outside, None).is_err(), "a folder elsewhere");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("sneaky")).unwrap();
            assert!(go(&root.join("sneaky"), None).is_err(), "a symlink that leads out of the download folder");
        }
        assert!(go(&sub, Some(&sub.join("Keepers"))).is_err(), "keepers folder inside the cleaned folder");
        assert!(sub.join("keep-me.flac").exists());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn parses_ffprobe_tags_for_id3_and_vorbis() {
        let id3 = r#"{"streams":[{"tags":{}}],"format":{"tags":{"title":"Song","artist":"A; B","MusicBrainz Track Id":"abc"}}}"#;
        assert_eq!(parse_tags(id3).unwrap(), tags("abc", "Song", "A; B"));
        let vorbis = r#"{"streams":[{"tags":{"TITLE":"Song","ARTIST":"A","MUSICBRAINZ_TRACKID":"abc"}}],"format":{"tags":{}}}"#;
        assert_eq!(parse_tags(vorbis).unwrap(), tags("abc", "Song", "A"));
        assert_eq!(parse_tags(r#"{"streams":[{}],"format":{}}"#).unwrap(), FileTags::default());
        assert!(parse_tags("nope").is_err());
    }

    #[test]
    fn names_of_playlists_explr_manages() {
        let mut cfg = Config::default();
        cfg.playlists.enabled = vec!["weekly-exploration".into(), "on-repeat".into()];
        cfg.playlists.custom_names.insert("on-repeat".into(), "My Repeat".into());
        cfg.playlists.name_format = crate::config::NameFormat::Date;
        let names = explr_playlist_names(&cfg, "Weekly-Exploration-2026-11-30");
        assert_eq!(names, ["Weekly-Exploration-2026-11-30", "Weekly-Exploration", "My Repeat"]);
    }

    /// Two earlier runs, the current one, another kind and a folder that isn't Explr's.
    fn dated_setup(name: &str) -> PathBuf {
        let root = temp(name);
        for f in [
            "Weekly-Exploration-2026-Week45/keeper.flac",   // kept: rated or favorited
            "Weekly-Exploration-2026-Week45/other.flac",    // deleted
            "Weekly-Exploration-2026-Week46/Band/Album/other-artist.mp3", // deleted
            "Weekly-Exploration-2026-Week46/Band/Album/cover.jpg",        // leftover
            "Weekly-Exploration-2026-Week47/current.flac",  // this run
            "Daily-Jams-2026-Day1/other.flac",              // another kind
            "Misc/other.flac",                              // not Explr's
        ] {
            write(&root.join(f));
        }
        root
    }

    #[test]
    fn dated_folders_of_earlier_runs_are_cleaned_and_keepers_stay_in_place() {
        let root = dated_setup("dated-stay");
        let rules = Rules::new(&current_tracks(), reader()).with_keepers(&keeper_songs());
        let out = clean_dated_folders(&root, "Weekly-Exploration-", &root.join("Weekly-Exploration-2026-Week47"), &exts(), None, &rules, &Ctx::silent()).unwrap();
        assert_eq!((out.deleted, out.moved), (2, 0), "{out:?}");
        // the keeper has no keepers folder to go to: it is not touched
        assert!(root.join("Weekly-Exploration-2026-Week45/keeper.flac").is_file());
        assert!(!root.join("Weekly-Exploration-2026-Week45/other.flac").exists());
        // the folder that held only deleted tracks and a cover is gone
        assert!(!root.join("Weekly-Exploration-2026-Week46").exists());
        // the current run, other kinds and other folders are untouched
        assert!(root.join("Weekly-Exploration-2026-Week47/current.flac").is_file());
        assert!(root.join("Daily-Jams-2026-Day1/other.flac").is_file());
        assert!(root.join("Misc/other.flac").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dated_folders_move_keepers_to_the_keepers_folder() {
        let root = dated_setup("dated-move");
        let keepers = root.join("Keepers");
        let rules = Rules::new(&current_tracks(), reader()).with_keepers(&keeper_songs());
        let out = clean_dated_folders(&root, "Weekly-Exploration-", &root.join("Weekly-Exploration-2026-Week47"), &exts(), Some(&keepers), &rules, &Ctx::silent()).unwrap();
        assert_eq!((out.deleted, out.moved), (2, 1), "{out:?}");
        assert!(keepers.join("keeper.flac").is_file());
        assert!(!root.join("Weekly-Exploration-2026-Week45").exists(), "the emptied folder goes too");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftovers_are_only_cover_art_and_finder_files() {
        for name in ["cover.jpg", "Cover.PNG", "folder.webp", "cover.avif", ".DS_Store"] {
            assert!(is_leftover(name), "{name}");
        }
        for name in ["song.mp3", "cover.txt", "front.jpg", "cover"] {
            assert!(!is_leftover(name), "{name}");
        }
    }
}
