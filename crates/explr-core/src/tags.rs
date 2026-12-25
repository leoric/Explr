//! Tags written into downloaded files (as `-metadata key=value` arguments for ffmpeg).
//!
//! Key names follow what Picard and the media servers read per container: ID3 (mp3), Vorbis
//! comments (flac/opus/ogg), and plain keys for everything else (m4a). Ported from upstream
//! Explo's `util/metadata.go`.
//!
//! The MusicBrainz IDs of mp3 and m4a files are not written through ffmpeg: it can't write ID3's
//! `UFID` frame (where Picard keeps the recording ID) nor MP4's freeform atoms. [`write_musicbrainz_ids`]
//! does that afterwards; Vorbis comments (flac/opus/ogg) are fine through ffmpeg.

use anyhow::{anyhow, Context, Result};
use lofty::config::WriteOptions;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag};
use std::path::Path;

use crate::model::Track;

#[derive(Default)]
struct Keys {
    title: &'static str,
    album: &'static str,
    artist: &'static str,
    album_artist: &'static str,
    artist_sort: &'static str,
    date: &'static str,
    media: &'static str,
    release_type: &'static str,
    release_status: &'static str,
    release_group_id: &'static str,
    album_artist_id: &'static str,
    track_id: &'static str,
    album_id: &'static str,
    release_track_id: &'static str,
    artist_id: &'static str,
    original_year: &'static str,
    track_number: &'static str,
    track_total: &'static str,
    disc_number: &'static str,
    disc_total: &'static str,
}

fn keys(ext: &str) -> Keys {
    match ext {
        "mp3" => Keys {
            title: "title",
            album: "album",
            artist: "artist",
            album_artist: "album_artist",
            artist_sort: "artist-sort",
            date: "date",
            media: "TMED",
            release_type: "MusicBrainz Album Type",
            release_status: "MusicBrainz Album Status",
            original_year: "originalyear",
            track_number: "track",
            track_total: "Tracktotal",
            disc_number: "disc",
            disc_total: "Disctotal",
            // the six MusicBrainz IDs are written by `write_musicbrainz_ids`
            ..Default::default()
        },
        "flac" | "opus" | "ogg" => Keys {
            title: "title",
            album: "album",
            artist: "artist",
            album_artist: "albumartist",
            artist_sort: "artistsort",
            date: "date",
            media: "Media",
            release_type: "ReleaseType",
            release_status: "ReleaseStatus",
            release_group_id: "MusicBrainz_ReleaseGroupId",
            album_artist_id: "MusicBrainz_AlbumArtistId",
            track_id: "MusicBrainz_TrackId",
            album_id: "MusicBrainz_AlbumId",
            release_track_id: "MusicBrainz_ReleaseTrackId",
            artist_id: "MusicBrainz_ArtistId",
            original_year: "originalyear",
            track_number: "track",
            track_total: "Tracktotal",
            disc_number: "discnumber",
            disc_total: "Disctotal",
        },
        // m4a & co: only the standard keys survive ffmpeg's mp4 muxer
        _ => Keys {
            title: "title",
            album: "album",
            artist: "artist",
            album_artist: "album_artist",
            artist_sort: "artist-sort",
            date: "date",
            track_number: "track",
            disc_number: "disc",
            ..Default::default()
        },
    }
}

pub fn metadata(t: &Track, ext: &str) -> Vec<String> {
    let k = keys(ext);
    let mut m = vec![];
    let mut text = |key: &str, v: &str| {
        if !key.is_empty() && !v.trim().is_empty() {
            m.push(format!("{key}={}", v.trim()));
        }
    };
    let artist = if t.artists.is_empty() { t.artist.clone() } else { t.artists.join("; ") };
    text(k.artist, &artist);
    text(k.title, &t.title);
    text(k.album, &t.album);
    text(k.album_artist, &t.album_artist);
    text(k.artist_sort, &t.artist_sort);
    text(k.date, &t.original_date);
    text("genre", &t.genres);
    text(k.media, &t.media);
    text(k.release_type, &t.release_type);
    text(k.release_status, &t.release_status);
    text(k.release_group_id, &t.mb_release_group_id);
    text(k.album_artist_id, &t.mb_album_artist_id);
    text(k.track_id, &t.mb_track_id);
    text(k.album_id, &t.mb_album_id);
    text(k.release_track_id, &t.mb_release_track_id);
    text(k.artist_id, &t.mb_artist_id);
    let mut num = |key: &str, v: u32| {
        if !key.is_empty() && v != 0 {
            m.push(format!("{key}={v}"));
        }
    };
    num(k.original_year, t.original_year);
    num(k.track_number, t.track_number);
    num(k.track_total, t.track_total);
    num(k.disc_number, t.disc_number);
    num(k.disc_total, t.disc_total);
    if let Some(isrc) = t.isrcs.first() {
        let key = if matches!(ext, "mp3" | "flac" | "opus" | "ogg") { "ISRC" } else { "" };
        if !key.is_empty() {
            m.push(format!("{key}={isrc}"));
        }
    }
    m
}

/// Whether the file's MusicBrainz IDs have to be written by [`write_musicbrainz_ids`] because
/// ffmpeg can't write them the way Picard does (mp3, m4a). Vorbis formats take them as comments.
pub fn needs_tag_writer(ext: &str) -> bool {
    !matches!(ext.to_ascii_lowercase().as_str(), "flac" | "opus" | "ogg" | "oga")
}

/// The MusicBrainz IDs of a track under Picard's names, empty ones left out.
///
/// - `musicbrainz_recordingid`: the recording (ID3: `UFID:http://musicbrainz.org`, MP4: `MusicBrainz
///   Track Id`; Vorbis calls it `MUSICBRAINZ_TRACKID`)
/// - `musicbrainz_trackid`: the track on the release (`MusicBrainz Release Track Id`)
/// - `musicbrainz_albumid` (the release), `musicbrainz_releasegroupid`, `musicbrainz_artistid`,
///   `musicbrainz_albumartistid`
pub fn musicbrainz_ids(t: &Track) -> Vec<(ItemKey, String)> {
    [
        (ItemKey::MusicBrainzRecordingId, &t.mb_track_id),
        (ItemKey::MusicBrainzTrackId, &t.mb_release_track_id),
        (ItemKey::MusicBrainzReleaseId, &t.mb_album_id),
        (ItemKey::MusicBrainzReleaseGroupId, &t.mb_release_group_id),
        (ItemKey::MusicBrainzArtistId, &t.mb_artist_id),
        (ItemKey::MusicBrainzReleaseArtistId, &t.mb_album_artist_id),
    ]
    .into_iter()
    .filter(|(_, id)| !id.trim().is_empty())
    .map(|(key, id)| (key, id.trim().to_string()))
    .collect()
}

/// Writes the MusicBrainz IDs into an mp3 or m4a file, in the frames and atoms Picard uses. Other
/// tags in the file are left alone.
pub fn write_musicbrainz_ids(path: &Path, t: &Track) -> Result<()> {
    let ids = musicbrainz_ids(t);
    if ids.is_empty() {
        return Ok(());
    }
    let mut file = Probe::open(path).with_context(|| format!("opening {}", path.display()))?.guess_file_type()?.read().with_context(|| format!("reading the tags of {}", path.display()))?;
    if file.primary_tag().is_none() {
        let tag_type = file.primary_tag_type();
        file.insert_tag(Tag::new(tag_type));
    }
    let tag = file.primary_tag_mut().ok_or_else(|| anyhow!("{} can't hold tags", path.display()))?;
    for (key, id) in ids {
        tag.insert_text(key, id);
    }
    tag.save_to_path(path, WriteOptions::default()).with_context(|| format!("writing the MusicBrainz IDs to {}", path.display()))?;
    // Picard's recording ID frame in an mp3 is written by hand, whatever the tag library did with it
    let is_mp3 = path.extension().map(|e| e.eq_ignore_ascii_case("mp3")).unwrap_or(false);
    if is_mp3 && !t.mb_track_id.trim().is_empty() {
        crate::id3::set_ufid(path, crate::id3::MUSICBRAINZ_OWNER, t.mb_track_id.trim())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Track {
        Track {
            title: "T (feat. G)".into(),
            artist: "A".into(),
            album: "Al".into(),
            album_artist: "AA".into(),
            artist_sort: "A, The".into(),
            original_date: "2021-05-14".into(),
            original_year: 2021,
            genres: "rock; indie".into(),
            media: "Digital Media".into(),
            release_type: "Album".into(),
            release_status: "Official".into(),
            track_number: 3,
            track_total: 12,
            disc_number: 1,
            disc_total: 2,
            mb_track_id: "m1".into(),
            mb_album_id: "m2".into(),
            mb_artist_id: "m3".into(),
            mb_release_group_id: "m4".into(),
            mb_album_artist_id: "m5".into(),
            mb_release_track_id: "m6".into(),
            isrcs: vec!["USX001".into(), "USX002".into()],
            ..Default::default()
        }
    }

    #[test]
    fn id3_tags() {
        let m = metadata(&full(), "mp3");
        for want in [
            "artist=A", "title=T (feat. G)", "album_artist=AA", "artist-sort=A, The", "date=2021-05-14", "genre=rock; indie", "TMED=Digital Media",
            "MusicBrainz Album Type=Album", "MusicBrainz Album Status=Official", "originalyear=2021",
            "track=3", "Tracktotal=12", "disc=1", "Disctotal=2", "ISRC=USX001",
        ] {
            assert!(m.contains(&want.to_string()), "missing {want} in {m:?}");
        }
    }

    #[test]
    fn vorbis_tags_for_flac_opus_and_ogg() {
        for ext in ["flac", "opus", "ogg"] {
            let m = metadata(&full(), ext);
            for want in ["albumartist=AA", "artistsort=A, The", "MusicBrainz_TrackId=m1", "MusicBrainz_ReleaseGroupId=m4", "discnumber=1", "ReleaseType=Album"] {
                assert!(m.contains(&want.to_string()), "{ext}: missing {want} in {m:?}");
            }
        }
    }

    #[test]
    fn m4a_gets_only_standard_keys() {
        let m = metadata(&full(), "m4a");
        assert!(m.contains(&"track=3".to_string()) && m.contains(&"album_artist=AA".to_string()) && m.contains(&"genre=rock; indie".to_string()));
        assert!(!m.iter().any(|x| x.contains("MusicBrainz") || x.starts_with("ISRC") || x.starts_with("Tracktotal")), "{m:?}");
    }

    #[test]
    fn empty_values_are_left_out_and_artists_are_joined() {
        let t = Track { title: "T".into(), artist: "A".into(), artists: vec!["A".into(), "B".into()], ..Default::default() };
        let m = metadata(&t, "mp3");
        assert_eq!(m, ["artist=A; B", "title=T"]);
        let bare = Track { title: "T".into(), artist: "A".into(), album: "Al".into(), mb_track_id: "m1".into(), ..Default::default() };
        let mp3 = metadata(&bare, "mp3");
        assert!(mp3.contains(&"title=T".to_string()));
        assert!(!mp3.iter().any(|x| x.starts_with("track=") || x.starts_with("genre")));
    }

    #[test]
    fn mp3_and_m4a_ids_are_left_to_the_tag_writer() {
        for ext in ["mp3", "m4a"] {
            assert!(needs_tag_writer(ext));
            let m = metadata(&full(), ext);
            assert!(!m.iter().any(|x| x.contains("MusicBrainz") && !x.contains("Album Type") && !x.contains("Album Status")), "{ext}: {m:?}");
        }
        for ext in ["flac", "opus", "ogg"] {
            assert!(!needs_tag_writer(ext));
            assert!(metadata(&full(), ext).contains(&"MusicBrainz_TrackId=m1".to_string()), "{ext}");
        }
        assert!(!needs_tag_writer("OPUS"), "the extension's case doesn't matter");
    }

    #[test]
    fn picard_names_for_the_six_ids() {
        let ids = musicbrainz_ids(&full());
        assert_eq!(ids.len(), 6);
        let get = |k: ItemKey| ids.iter().find(|(key, _)| *key == k).map(|(_, v)| v.as_str());
        assert_eq!(get(ItemKey::MusicBrainzRecordingId), Some("m1"));
        assert_eq!(get(ItemKey::MusicBrainzReleaseId), Some("m2"));
        assert_eq!(get(ItemKey::MusicBrainzArtistId), Some("m3"));
        assert_eq!(get(ItemKey::MusicBrainzReleaseGroupId), Some("m4"));
        assert_eq!(get(ItemKey::MusicBrainzReleaseArtistId), Some("m5"));
        assert_eq!(get(ItemKey::MusicBrainzTrackId), Some("m6"));
        assert!(musicbrainz_ids(&Track::default()).is_empty());
    }

    /// Real files: ffmpeg makes them, the tag writer adds the IDs, and the bytes carry Picard's frames.
    #[test]
    fn writes_picard_frames_into_real_files() {
        let Some(ffmpeg) = crate::tools::find("ffmpeg", "") else { return };
        let tmp = std::env::temp_dir().join(format!("explr-tags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        for (ext, codec) in [("mp3", "libmp3lame"), ("m4a", "aac")] {
            let file = tmp.join(format!("t.{ext}"));
            let ok = std::process::Command::new(&ffmpeg)
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo", "-t", "1", "-c:a", codec, "-metadata", "title=T"])
                .arg(&file)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                continue; // this ffmpeg lacks the encoder
            }
            write_musicbrainz_ids(&file, &full()).unwrap_or_else(|e| panic!("{ext}: {e:#}"));

            let read = Probe::open(&file).unwrap().guess_file_type().unwrap().read().unwrap();
            let tag = read.primary_tag().unwrap();
            if ext == "mp3" {
                // the recording ID is the UFID frame, which ffprobe can't show: read it directly
                assert_eq!(crate::id3::read_ufid(&file, crate::id3::MUSICBRAINZ_OWNER).as_deref(), Some("m1"));
            } else {
                assert_eq!(tag.get_string(&ItemKey::MusicBrainzRecordingId), Some("m1"), "{ext}");
            }
            assert_eq!(tag.get_string(&ItemKey::MusicBrainzTrackId), Some("m6"), "{ext}");
            assert_eq!(tag.get_string(&ItemKey::MusicBrainzReleaseId), Some("m2"), "{ext}");
            assert_eq!(tag.get_string(&ItemKey::MusicBrainzReleaseArtistId), Some("m5"), "{ext}");
            assert_eq!(tag.get_string(&ItemKey::TrackTitle), Some("T"), "{ext}: ffmpeg's tags must survive");

            let bytes = std::fs::read(&file).unwrap();
            let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
            if ext == "mp3" {
                assert!(contains(b"UFID") && contains(b"http://musicbrainz.org"), "mp3 needs the UFID frame");
            } else {
                assert!(contains(b"MusicBrainz Track Id") && contains(b"MusicBrainz Release Track Id"), "m4a needs the iTunes freeform atoms");
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
