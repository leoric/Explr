//! MusicBrainz responses kept on disk, so a failed download doesn't cost the same slow lookups
//! again on the next run. An entry is dropped once its track has been downloaded.
//!
//! One file per response. Everything here is best-effort: without the cache, Explr just asks
//! MusicBrainz again.

use serde::de::DeserializeOwned;
use std::path::PathBuf;

use crate::config::cache_dir;
use crate::model::Track;

pub(super) const RECORDING: &str = "recording";
pub(super) const RELEASE: &str = "release";

fn path(kind: &str, mbid: &str) -> Option<PathBuf> {
    // the ID becomes a file name: accept nothing that could leave the folder
    let valid = !mbid.is_empty() && mbid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    valid.then(|| cache_dir().join("musicbrainz").join(format!("{kind}-{}.json", mbid.to_ascii_lowercase())))
}

pub(super) fn load<T: DeserializeOwned>(kind: &str, mbid: &str) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path(kind, mbid)?).ok()?).ok()
}

pub(super) fn store(kind: &str, mbid: &str, response: &serde_json::Value) {
    let Some(path) = path(kind, mbid) else { return };
    let Some(dir) = path.parent() else { return };
    let tmp = path.with_extension("json.tmp");
    if std::fs::create_dir_all(dir).is_ok() && std::fs::write(&tmp, response.to_string()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

fn remove(kind: &str, mbid: &str) {
    if let Some(path) = path(kind, mbid) {
        let _ = std::fs::remove_file(path);
    }
}

/// Drops what was cached for the tracks in `downloaded` that now have a file. A release lookup
/// (Fresh Releases) covers a whole album, so it stays while any of its tracks is still wanted.
pub(crate) fn forget_downloaded(tracks: &[Track], downloaded: &[usize]) {
    for t in downloaded.iter().map(|&i| &tracks[i]).filter(|t| !t.file.is_empty()) {
        remove(RECORDING, &t.mb_track_id);
        let still_wanted = tracks.iter().any(|o| o.mb_album_id == t.mb_album_id && o.file.is_empty() && !o.present && !o.remembered);
        if !still_wanted {
            remove(RELEASE, &t.mb_album_id);
        }
    }
}
