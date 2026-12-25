//! Data shared across the pipeline.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Track {
    pub title: String,
    /// Title as ListenBrainz returns it (without "(feat. ...)" additions).
    pub clean_title: String,
    pub artist: String,
    pub main_artist: String,
    pub album: String,
    pub album_artist: String,
    pub duration_ms: u32,
    pub cover_url: String,
    pub mb_track_id: String,
    pub mb_album_id: String,
    pub mb_artist_id: String,

    // --- extra metadata, filled in by "Enrich track metadata" (or by Fresh Releases) ---
    /// All credited artists; set (instead of folding them into the title) when "featured artists
    /// in the title" is off. Written as "A; B".
    pub artists: Vec<String>,
    pub artist_sort: String,
    pub release_country: String,
    pub release_status: String,
    pub release_type: String,
    pub original_date: String,
    pub original_year: u32,
    /// Up to three tags, "A; B; C".
    pub genres: String,
    pub isrcs: Vec<String>,
    /// CD, Digital Media, ...
    pub media: String,
    pub track_number: u32,
    pub track_total: u32,
    pub disc_number: u32,
    pub disc_total: u32,
    pub mb_release_group_id: String,
    pub mb_album_artist_id: String,
    pub mb_release_track_id: String,

    /// File name (no directory) once downloaded.
    pub file: String,
    /// Song id on the music server, once the track is in the library.
    pub library_id: String,
    pub present: bool,
    pub video_id: String,
    /// Database mode: where the matched library file is.
    pub library_path: String,
    /// Path of the downloaded file below the download folder, `/`-separated.
    pub rel_path: String,
    /// Database mode: downloaded in an earlier run, so it is skipped.
    pub remembered: bool,
    /// "Studio releases only": whether MusicBrainz lists the recording on a studio release.
    /// `None` = not checked, or the lookup failed.
    pub studio: Option<bool>,
}

/// A song as returned by the music server's search.
#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub id: String,
    pub title: String,
    pub album: String,
    pub artist: String,
    pub path: String,
    /// Seconds.
    pub duration: u32,
    pub mbid: String,
}

/// A song of the user's library, as far as keeping/cleaning downloads needs to know it.
#[derive(Debug, Clone, Default)]
pub struct LibrarySong {
    pub recording_id: String,
    pub title: String,
    pub artist: String,
}
