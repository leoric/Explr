//! Everything Explr ever downloaded, so a track you deleted from your library is never suggested or
//! downloaded again. Stored as `history.json` next to the other state files and kept forever.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::config::app_dir;
use crate::model::Track;
use crate::util::normalize_title;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Entry {
    /// MusicBrainz recording ID (`musicbrainz_recordingid`), when known.
    pub mbid: String,
    pub artist_key: String,
    pub title_key: String,
    pub artist: String,
    pub title: String,
    /// The playlist kind it came from.
    pub kind: String,
    pub at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    pub entries: Vec<Entry>,
}

/// Lower-cased letters and digits only.
fn key(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// The same artist, allowing "A feat. B" against "A".
fn artists_match(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    short.len() >= 3 && long.contains(short)
}

impl History {
    pub fn path() -> PathBuf {
        app_dir().join("history.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Was this song downloaded before? Entries with a MusicBrainz recording ID are compared by it
    /// (equal IDs match, different IDs don't); entries without one, and tracks without one, are
    /// compared by title and artist.
    pub fn knows(&self, t: &Track) -> bool {
        let wanted = t.mb_track_id.trim().to_lowercase();
        if !wanted.is_empty() && self.entries.iter().any(|e| e.mbid.eq_ignore_ascii_case(&wanted)) {
            return true;
        }
        let title_key = normalize_title(&t.clean_title);
        let artist_key = key(&t.main_artist);
        !title_key.is_empty() && self.entries.iter().any(|e| (wanted.is_empty() || e.mbid.is_empty()) && e.title_key == title_key && artists_match(&e.artist_key, &artist_key))
    }

    /// Remembers a downloaded song (once).
    pub fn record(&mut self, t: &Track, kind: &str) {
        if self.knows(t) {
            return;
        }
        self.entries.push(Entry {
            mbid: t.mb_track_id.trim().to_lowercase(),
            artist_key: key(&t.main_artist),
            title_key: normalize_title(&t.clean_title),
            artist: t.main_artist.clone(),
            title: t.clean_title.clone(),
            kind: kind.to_string(),
            at: Some(Utc::now()),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, artist: &str, mbid: &str) -> Track {
        Track { title: title.into(), clean_title: title.into(), artist: artist.into(), main_artist: artist.into(), mb_track_id: mbid.into(), ..Default::default() }
    }

    #[test]
    fn remembers_by_recording_id_and_by_name() {
        let mut h = History::default();
        h.record(&track("Song (feat. X)", "Artist", "M1"), "weekly-exploration");
        assert!(h.knows(&track("Anything", "Anyone", "m1")));
        // an entry that has an ID is only the same song when the IDs agree...
        assert!(!h.knows(&track("Song", "ARTIST feat. Y", "m2")));
        // ...and without an ID to compare the name decides
        assert!(h.knows(&track("Song", "ARTIST feat. Y", "")));
        assert!(h.knows(&track("Song - 2020 Remaster", "Artist", "")));
        assert!(!h.knows(&track("Other", "Artist", "")));
        assert!(!h.knows(&track("Song", "Someone Else", "")));
    }

    #[test]
    fn entries_without_ids_are_matched_by_name() {
        let mut h = History::default();
        h.record(&track("Song", "Artist", ""), "daily-jams");
        assert!(h.knows(&track("Song", "Artist", "any-id")));
    }

    #[test]
    fn recording_twice_keeps_one_entry_and_clear_forgets() {
        let mut h = History::default();
        h.record(&track("Song", "Artist", "m1"), "a");
        h.record(&track("Song", "Artist", "m1"), "b");
        assert_eq!(h.len(), 1);
        h.clear();
        assert!(h.is_empty() && !h.knows(&track("Song", "Artist", "m1")));
    }

    #[test]
    fn survives_a_round_trip_through_a_file() {
        let _env = crate::env_lock();
        let tmp = std::env::temp_dir().join(format!("explr-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("EXPLR_HOME", &tmp);
        let mut h = History::load();
        assert!(h.is_empty());
        h.record(&track("Song", "Artist", "m1"), "daily-jams");
        h.save().unwrap();
        assert!(History::load().knows(&track("Song", "Artist", "")));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
