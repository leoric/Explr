//! User configuration. Stored as JSON in the platform config directory and edited from the GUI.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Playlist types ListenBrainz generates for a user: (id, label).
pub const PLAYLIST_KINDS: [(&str, &str); 5] = [
    ("weekly-exploration", "Weekly Exploration"),
    ("weekly-jams", "Weekly Jams"),
    ("daily-jams", "Daily Jams"),
    ("on-repeat", "On Repeat (your most played tracks)"),
    ("fresh-releases", "Fresh Releases (new albums from artists you listen to)"),
];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub listenbrainz: ListenBrainzCfg,
    pub library: LibraryCfg,
    pub server: ServerCfg,
    pub download: DownloadCfg,
    pub playlists: PlaylistsCfg,
    pub schedule: ScheduleCfg,
    /// Show a desktop notification when a scheduled run finishes.
    pub notify: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ListenBrainzCfg {
    pub user: String,
    pub token: String,
    /// Merge featured artists into the title ("Song (feat. X)") instead of the artist field.
    pub single_artist: bool,
    /// Artist names or MusicBrainz artist IDs to leave out.
    pub artist_blacklist: Vec<String>,
    /// Look up MusicBrainz metadata (track/disc numbers, year, genres, MusicBrainz IDs, ...) for the
    /// tracks that get downloaded and write it into the files. About 1.5 s per track.
    pub enrich_track_metadata: bool,
    /// Fresh Releases: how far back to look for new releases.
    pub fresh_releases_days: u32,
    /// Fresh Releases: how many albums/EPs/singles to take tracks from.
    pub fresh_releases_limit: u32,
    /// Only download recordings of studio releases: albums and singles (soundtracks too), no live,
    /// remix, compilation, demo or other releases. Needs the MusicBrainz lookup for every track
    /// that would be downloaded; a track that can't be checked is skipped.
    pub studio_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LibraryBackend {
    /// A Subsonic-compatible server (Navidrome, ...): library check, scan and playlists through its API.
    #[default]
    Subsonic,
    /// A player's database that follows the Explr library schema (`docs/library-schema.md`): the
    /// library is read from it, and the "playlist" is the dated download folder the player shows.
    Database,
}

/// Where the library you want recommendations checked against lives.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LibraryCfg {
    pub backend: LibraryBackend,
    /// Database mode: the database file.
    pub database: String,
    /// Database mode: places to look for the database when `database` is empty (`~` allowed); the
    /// most recently used one that exists is taken. The player's documentation lists its location.
    pub database_search: Vec<String>,
}

/// A Subsonic-compatible server (Navidrome, Airsonic, Gonic, ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerCfg {
    pub url: String,
    pub user: String,
    pub password: String,
    /// Optional: some servers only let an admin trigger a library scan.
    pub admin_user: String,
    pub admin_password: String,
    pub public_playlist: bool,
    /// Minimum score (0-100+) for a library song to count as a match for a track.
    pub match_score: i32,
    /// How long to wait for the server's library scan to finish.
    pub scan_timeout_minutes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadCfg {
    /// Folder inside (or shared with) your server's music library.
    pub dir: String,
    /// Put each playlist's tracks in its own sub-folder.
    pub use_subdirectory: bool,
    /// mp3, m4a, opus, ogg or flac.
    pub extension: String,
    /// Skip YouTube results whose title contains one of these words (unless the track itself does).
    pub filter_words: Vec<String>,
    /// 0 = no limit. Tracks over the limit wait for the next run.
    pub max_downloads_per_run: u32,
    pub embed_cover_art: bool,
    /// Database mode: save the cover as cover.jpg / .webp / .avif in each album's folder (a PNG
    /// is converted to AVIF). Needs a folder per album, see `path_template`.
    pub cover_file: bool,
    pub cover_size: u32,
    /// Empty = look in PATH and the usual Homebrew locations.
    pub ytdlp_path: String,
    pub ffmpeg_path: String,
    /// Optional Netscape cookies file for yt-dlp.
    pub cookies_path: String,
    /// The browser to save YouTube cookies from (see `cookies::BROWSERS`). Empty = none chosen.
    pub cookies_browser: String,
    /// Simultaneous downloads.
    pub parallel: usize,
    /// How many more times a failed download is tried (0 = never).
    pub retries: u32,
    /// Seconds to wait before failed downloads are tried again.
    pub retry_delay_secs: u64,
    /// Where files go below the download folder, e.g. `{{Artist}}/{{Album}}/{{TrackName}}.{{ext}}`.
    /// Empty = all files directly in the folder. See `pathtemplate`.
    pub path_template: String,
    /// Before each run, delete the audio files of the previous run from the playlist's folder
    /// (needs one folder per playlist and "replace last week's playlist").
    pub clean_downloads: bool,
    /// With `clean_downloads`: files of songs you starred or put in your own playlists are moved
    /// here instead of being deleted. Empty = no keeping.
    pub keepers_dir: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NameFormat {
    #[default]
    Week,
    Date,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaylistsCfg {
    /// Playlist ids from [`PLAYLIST_KINDS`] that scheduled runs (and "Run all") process.
    pub enabled: Vec<String>,
    /// Replace the existing playlist of the same name instead of keeping one per week.
    pub replace: bool,
    pub name_format: NameFormat,
    /// Optional display name per playlist id, e.g. "weekly-exploration" -> "Discover Weekly".
    pub custom_names: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleCfg {
    /// 1 = Monday ... 7 = Sunday.
    pub weekday: u8,
    pub hour: u8,
    pub minute: u8,
}

impl Default for ListenBrainzCfg {
    fn default() -> Self {
        Self { user: String::new(), token: String::new(), single_artist: true, artist_blacklist: vec![], enrich_track_metadata: false, fresh_releases_days: 30, fresh_releases_limit: 8, studio_only: false }
    }
}
impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:4533".into(),
            user: String::new(),
            password: String::new(),
            admin_user: String::new(),
            admin_password: String::new(),
            public_playlist: false,
            match_score: 60,
            scan_timeout_minutes: 15,
        }
    }
}
impl Default for DownloadCfg {
    fn default() -> Self {
        let dir = dirs::audio_dir().or_else(|| dirs::home_dir().map(|h| h.join("Music"))).unwrap_or_default().join("Explr");
        Self {
            dir: dir.to_string_lossy().into_owned(),
            use_subdirectory: true,
            extension: "mp3".into(),
            filter_words: ["live", "remix", "instrumental", "extended", "clean", "acapella"].iter().map(|s| s.to_string()).collect(),
            max_downloads_per_run: 0,
            embed_cover_art: false,
            cover_file: true,
            cover_size: 500,
            ytdlp_path: String::new(),
            ffmpeg_path: String::new(),
            cookies_path: String::new(),
            cookies_browser: String::new(),
            parallel: 3,
            retries: 2,
            retry_delay_secs: 30,
            path_template: String::new(),
            clean_downloads: false,
            keepers_dir: String::new(),
        }
    }
}
impl Default for PlaylistsCfg {
    fn default() -> Self {
        Self { enabled: vec!["weekly-exploration".into()], replace: true, name_format: NameFormat::Week, custom_names: BTreeMap::new() }
    }
}
impl Default for ScheduleCfg {
    fn default() -> Self {
        Self { weekday: 1, hour: 9, minute: 0 }
    }
}

/// Set `EXPLR_HOME` to keep config, state, logs and caches in one folder of your choosing
/// (used by the tests, handy for a portable setup).
const HOME_ENV: &str = "EXPLR_HOME";

fn home_override() -> Option<PathBuf> {
    std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// State, logs and caches: `~/Library/Application Support/Explr` on macOS.
pub fn app_dir() -> PathBuf {
    home_override().unwrap_or_else(|| dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("Explr"))
}
/// `config.json`: next to the other files on macOS, in the XDG config dir on Linux.
pub fn config_path() -> PathBuf {
    match home_override() {
        Some(h) => h.join("config.json"),
        None => dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("Explr").join("config.json"),
    }
}
pub fn log_dir() -> PathBuf {
    app_dir().join("logs")
}
pub fn cache_dir() -> PathBuf {
    app_dir().join("cache")
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Writes the config readable only by the current user (it contains passwords and tokens).
    pub fn save(&self) -> Result<()> {
        let path = config_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        write_private(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Human-readable problems that would make a run fail. Empty = good to go.
    pub fn problems(&self) -> Vec<String> {
        let mut p = vec![];
        if self.listenbrainz.user.trim().is_empty() {
            p.push("ListenBrainz username is not set".to_string());
        }
        if self.library.backend == LibraryBackend::Subsonic {
            if self.server.url.trim().is_empty() {
                p.push("Server URL is not set".to_string());
            }
            if self.server.user.trim().is_empty() || self.server.password.is_empty() {
                p.push("Server username and password are required".to_string());
            }
        }
        if self.download.dir.trim().is_empty() {
            p.push("Download folder is not set".to_string());
        }
        if self.playlists.enabled.is_empty() {
            p.push("No playlists are enabled".to_string());
        }
        if let Err(e) = crate::pathtemplate::validate(&self.download.path_template) {
            p.push(format!("Path template: {e}"));
        }
        p
    }

    /// The settings cleaning needs, whether or not it is switched on. With a server, each playlist
    /// needs one stable folder; in database mode every run has a dated folder of its own and the
    /// earlier ones are cleaned.
    pub fn cleaning_active_prerequisites(&self) -> bool {
        match self.library.backend {
            LibraryBackend::Subsonic => self.download.use_subdirectory && self.playlists.replace,
            LibraryBackend::Database => true,
        }
    }

    /// Is "remove last run's files" switched on and possible?
    pub fn cleaning_active(&self) -> bool {
        self.download.clean_downloads && self.cleaning_active_prerequisites()
    }

    pub fn playlist_enabled(&self, id: &str) -> bool {
        self.playlists.enabled.iter().any(|e| e == id)
    }
    pub fn set_playlist_enabled(&mut self, id: &str, on: bool) {
        self.playlists.enabled.retain(|e| e != id);
        if on {
            self.playlists.enabled.push(id.to_string());
        }
        // keep a stable order
        let order: Vec<&str> = PLAYLIST_KINDS.iter().map(|(k, _)| *k).collect();
        self.playlists.enabled.sort_by_key(|e| order.iter().position(|k| k == e).unwrap_or(usize::MAX));
    }
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(data)
}
#[cfg(not(unix))]
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_json_fills_defaults() {
        let c: Config = serde_json::from_str(r#"{"listenbrainz":{"user":"bob"}}"#).unwrap();
        assert_eq!(c.listenbrainz.user, "bob");
        assert!(c.listenbrainz.single_artist);
        assert_eq!(c.server.match_score, 60);
        assert_eq!(c.playlists.enabled, vec!["weekly-exploration"]);
        assert_eq!((c.listenbrainz.fresh_releases_days, c.listenbrainz.fresh_releases_limit), (30, 8));
        assert!(!c.listenbrainz.enrich_track_metadata && !c.download.clean_downloads);
        assert!(c.download.path_template.is_empty() && c.download.keepers_dir.is_empty());
        assert_eq!((c.download.retries, c.download.retry_delay_secs), (2, 30));
    }

    #[test]
    fn validates_the_path_template_and_cleaning_prerequisites() {
        let mut c = Config::default();
        c.listenbrainz.user = "bob".into();
        c.server.user = "bob".into();
        c.server.password = "pw".into();
        assert!(c.problems().is_empty());

        c.download.path_template = "{{Artist}}/{{Nope}}.{{ext}}".into();
        assert!(c.problems().iter().any(|p| p.starts_with("Path template: unknown placeholder {{Nope}}")), "{:?}", c.problems());
        c.download.path_template = "{{Artist}}/{{Album}}/{{TrackName}}.{{ext}}".into();
        assert!(c.problems().is_empty());

        // cleaning needs a stable folder per playlist
        assert!(!c.cleaning_active(), "off by default");
        c.download.clean_downloads = true;
        assert!(c.cleaning_active());
        c.download.use_subdirectory = false;
        assert!(!c.cleaning_active());
        c.download.use_subdirectory = true;
        c.playlists.replace = false;
        assert!(!c.cleaning_active());
    }

    #[test]
    fn database_backend_needs_no_server_settings_and_cleans_without_a_replaced_playlist() {
        let mut c = Config::default();
        c.listenbrainz.user = "bob".into();
        assert!(!c.problems().is_empty(), "a server is required by default");
        c.library.backend = LibraryBackend::Database;
        assert!(c.problems().is_empty(), "{:?}", c.problems());
        c.download.clean_downloads = true;
        c.playlists.replace = false;
        assert!(c.cleaning_active(), "dated folders need no \"replace\"");
        c.library.backend = LibraryBackend::Subsonic;
        assert!(!c.cleaning_active(), "a server's playlist needs \"replace\"");
        let parsed: Config = serde_json::from_str(r#"{"library":{"backend":"database"}}"#).unwrap();
        assert_eq!(parsed.library.backend, LibraryBackend::Database);
        assert!(parsed.library.database.is_empty() && parsed.library.database_search.is_empty() && parsed.download.cover_file);
        assert!(!parsed.listenbrainz.studio_only);
    }

    #[test]
    fn enabled_playlists_keep_stable_order() {
        let mut c = Config::default();
        c.set_playlist_enabled("on-repeat", true);
        c.set_playlist_enabled("weekly-jams", true);
        assert_eq!(c.playlists.enabled, vec!["weekly-exploration", "weekly-jams", "on-repeat"]);
        c.set_playlist_enabled("weekly-exploration", false);
        assert_eq!(c.playlists.enabled, vec!["weekly-jams", "on-repeat"]);
    }
}
