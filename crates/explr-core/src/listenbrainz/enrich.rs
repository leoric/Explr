//! "Enrich track metadata": album, genres, track/disc numbers, release year and MusicBrainz IDs
//! for the tracks that are about to be downloaded.
//!
//! Two sources, both best-effort (a failed lookup never stops a download): one batched
//! ListenBrainz metadata request for all tracks, then one rate-limited MusicBrainz request per
//! track for what only MusicBrainz knows (track and disc position, release country, ...).
//! Ported from upstream Explo's `enrichTracks`.

use anyhow::Result;
use serde::Deserialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::{build_title, mb_cache, pause, ListenBrainz, MB_MIN_INTERVAL};
use crate::events::Ctx;
use crate::http::{self, null_as_default, path_escape};
use crate::model::Track;

/// ListenBrainz accepts up to 50 recording IDs per metadata request.
const LB_BATCH: usize = 40;
const MB_ATTEMPTS: usize = 3;

#[derive(Deserialize, Default)]
#[serde(default)]
struct LbMeta {
    #[serde(deserialize_with = "null_as_default")]
    tag: LbTags,
    #[serde(deserialize_with = "null_as_default")]
    artist: LbArtist,
    #[serde(deserialize_with = "null_as_default")]
    recording: LbRecording,
    #[serde(deserialize_with = "null_as_default")]
    release: LbRelease,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct LbTags {
    #[serde(deserialize_with = "null_as_default")]
    artist: Vec<LbTag>,
    #[serde(deserialize_with = "null_as_default")]
    recording: Vec<LbTag>,
    #[serde(deserialize_with = "null_as_default")]
    release_group: Vec<LbTag>,
}
#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct LbTag {
    #[serde(deserialize_with = "null_as_default")]
    count: i64,
    #[serde(deserialize_with = "null_as_default")]
    tag: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct LbArtist {
    #[serde(deserialize_with = "null_as_default")]
    artists: Vec<LbCredit>,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct LbCredit {
    #[serde(deserialize_with = "null_as_default")]
    artist_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct LbRecording {
    #[serde(deserialize_with = "null_as_default")]
    first_release_date: String,
    #[serde(deserialize_with = "null_as_default")]
    isrcs: Vec<String>,
    #[serde(deserialize_with = "null_as_default")]
    length: u32,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct LbRelease {
    #[serde(deserialize_with = "null_as_default")]
    album_artist_name: String,
    #[serde(deserialize_with = "null_as_default")]
    caa_release_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    release_group: LbReleaseGroup,
    #[serde(deserialize_with = "null_as_default")]
    status: String,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
    #[serde(deserialize_with = "null_as_default")]
    release_group_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    year: u32,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct LbReleaseGroup {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    primary_type: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MbRecording {
    #[serde(deserialize_with = "null_as_default")]
    releases: Vec<MbRelease>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbRelease {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    title: String,
    #[serde(deserialize_with = "null_as_default")]
    status: String,
    #[serde(deserialize_with = "null_as_default")]
    country: String,
    #[serde(rename = "release-group", deserialize_with = "null_as_default")]
    release_group: MbReleaseGroup,
    #[serde(rename = "artist-credit", deserialize_with = "null_as_default")]
    artist_credit: Vec<MbCredit>,
    #[serde(deserialize_with = "null_as_default")]
    media: Vec<MbMedium>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbReleaseGroup {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(rename = "primary-type", deserialize_with = "null_as_default")]
    primary_type: String,
    #[serde(rename = "secondary-types", deserialize_with = "null_as_default")]
    secondary_types: Vec<String>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbCredit {
    #[serde(deserialize_with = "null_as_default")]
    artist: MbArtist,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbArtist {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(rename = "sort-name", deserialize_with = "null_as_default")]
    sort_name: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbMedium {
    #[serde(deserialize_with = "null_as_default")]
    position: u32,
    #[serde(deserialize_with = "null_as_default")]
    format: String,
    #[serde(rename = "track-count", deserialize_with = "null_as_default")]
    track_count: u32,
    #[serde(deserialize_with = "null_as_default")]
    tracks: Vec<MbTrack>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbTrack {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    position: u32,
}

/// The most used tags first (ties alphabetical), at most `limit`.
fn top_tags(tags: &[LbTag], limit: usize) -> Vec<String> {
    let mut sorted: Vec<&LbTag> = tags.iter().filter(|t| !t.tag.trim().is_empty()).collect();
    sorted.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
    sorted.into_iter().take(limit).map(|t| t.tag.trim().to_string()).collect()
}

/// One log line saying what is now known about a track.
fn describe(t: &Track, touched: bool) -> String {
    if !touched {
        return format!("No details found for \"{}\" by {}", t.title, t.artist);
    }
    let number = |n: u32| if n == 0 { String::new() } else { n.to_string() };
    let fields = [
        ("album", t.album.clone()),
        ("track", number(t.track_number)),
        ("year", number(t.original_year)),
        ("genres", t.genres.clone()),
        ("country", t.release_country.clone()),
        ("ISRC", t.isrcs.join(", ")),
    ];
    let known: Vec<String> = fields.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k} {v}")).collect();
    format!("Details for \"{}\" by {}: {}", t.title, t.artist, known.join("; "))
}

fn set_if(dst: &mut String, v: &str) {
    if !v.trim().is_empty() {
        *dst = v.trim().to_string();
    }
}

impl ListenBrainz {
    /// Enriches `tracks[i]` for every `i` in `which` that has a recording MBID. Returns how many
    /// tracks got new data.
    pub fn enrich_tracks(&self, tracks: &mut [Track], which: &[usize], ctx: &Ctx) -> Result<usize> {
        let todo: Vec<usize> = which.iter().copied().filter(|&i| !tracks[i].mb_track_id.is_empty()).collect();
        if todo.is_empty() {
            return Ok(0);
        }
        let mut cached: HashMap<usize, MbRecording> = todo.iter().filter_map(|&i| Some((i, mb_cache::load(mb_cache::RECORDING, &tracks[i].mb_track_id)?))).collect();
        let requests = todo.len() - cached.len();
        ctx.info(format!("Looking up MusicBrainz metadata for {} track(s), {} already cached (about {} s)", todo.len(), cached.len(), (requests as f64 * MB_MIN_INTERVAL.as_secs_f64()).ceil()));

        // 1. ListenBrainz: one request per batch
        let mut unique: Vec<String> = todo.iter().map(|&i| tracks[i].mb_track_id.to_lowercase()).collect();
        unique.sort();
        unique.dedup();
        let mut lb: HashMap<String, LbMeta> = HashMap::new();
        for chunk in unique.chunks(LB_BATCH) {
            ctx.check()?;
            let path = format!("metadata/recording/?recording_mbids={}&inc=release+artist+tag+release_group+recording", chunk.join(","));
            // unknown recordings may come back as null
            match self.get::<HashMap<String, Option<LbMeta>>>(&path) {
                Ok(m) => lb.extend(m.into_iter().filter_map(|(k, v)| v.map(|v| (k.to_lowercase(), v)))),
                Err(e) => ctx.warn(format!("ListenBrainz metadata lookup failed: {e:#}")),
            }
        }

        // 2. MusicBrainz: one request per track, paced
        let mut enriched = 0;
        let mut last_request: Option<Instant> = None;
        for (n, &i) in todo.iter().enumerate() {
            ctx.check()?;
            ctx.progress(n, todo.len());
            let mbid = tracks[i].mb_track_id.to_lowercase();
            let original_album = tracks[i].mb_album_id.clone();
            let mut touched = false;
            if let Some(m) = lb.get(&mbid) {
                self.apply_listenbrainz(&mut tracks[i], m);
                touched = true;
            }
            let response = match cached.remove(&i) {
                Some(mb) => Ok(mb),
                None => {
                    // only real requests are paced
                    if let Some(prev) = last_request {
                        pause(MB_MIN_INTERVAL.saturating_sub(prev.elapsed()));
                    }
                    last_request = Some(Instant::now());
                    self.musicbrainz_recording(&mbid, ctx)
                }
            };
            match response {
                Ok(mb) => touched |= apply_musicbrainz(&mut tracks[i], &mb, &original_album, self.cfg.studio_only),
                Err(e) if e.downcast_ref::<crate::events::Cancelled>().is_some() => return Err(e),
                Err(e) => ctx.debug(format!("No MusicBrainz details for \"{}\": {e:#}", tracks[i].title)),
            }
            enriched += usize::from(touched);
            ctx.debug(describe(&tracks[i], touched));
        }
        ctx.progress(todo.len(), todo.len());
        Ok(enriched)
    }

    fn musicbrainz_recording(&self, mbid: &str, ctx: &Ctx) -> Result<MbRecording> {
        let url = format!("{}/recording/{}?inc=media+releases+artist-credits+release-groups&fmt=json", self.mb_base(), path_escape(mbid));
        let mut last = None;
        for attempt in 1..=MB_ATTEMPTS {
            ctx.check()?;
            let response = http::get_json::<serde_json::Value>(&self.http, &url, &[]).and_then(|v| {
                let parsed = MbRecording::deserialize(&v)?;
                Ok((v, parsed))
            });
            match response {
                Ok((v, r)) => {
                    mb_cache::store(mb_cache::RECORDING, mbid, &v);
                    return Ok(r);
                }
                Err(e) => {
                    last = Some(e);
                    if attempt < MB_ATTEMPTS {
                        pause(Duration::from_secs(2));
                    }
                }
            }
        }
        Err(last.expect("at least one attempt"))
    }

    fn apply_listenbrainz(&self, t: &mut Track, m: &LbMeta) {
        let rec = &m.recording;
        if !rec.name.trim().is_empty() {
            t.clean_title = rec.name.trim().to_string();
            t.title = t.clean_title.clone();
        }
        set_if(&mut t.artist, &m.artist.name);
        set_if(&mut t.main_artist, &m.artist.name);
        t.artists.clear();
        let credits = &m.artist.artists;
        if let Some(first) = credits.first() {
            set_if(&mut t.mb_artist_id, &first.artist_mbid);
        }
        if credits.len() > 1 {
            t.main_artist = credits[0].name.clone();
            if self.cfg.single_artist {
                let feats: Vec<&str> = credits[1..].iter().map(|c| c.name.as_str()).collect();
                t.title = build_title(&t.clean_title, &feats);
                t.artist = t.main_artist.clone();
            } else {
                t.artists = credits.iter().map(|c| c.name.clone()).collect();
            }
        }

        let mut genres = top_tags(&m.tag.recording, 3);
        if genres.is_empty() {
            genres = top_tags(&m.tag.release_group, 3);
        }
        if genres.is_empty() {
            genres = top_tags(&m.tag.artist, 3);
        }
        if !genres.is_empty() {
            t.genres = genres.join("; ");
        }

        set_if(&mut t.original_date, &rec.first_release_date);
        let r = &m.release;
        t.original_year = if r.year != 0 { r.year } else { rec.first_release_date.get(..4).and_then(|y| y.parse().ok()).unwrap_or(t.original_year) };
        set_if(&mut t.album, &r.name);
        set_if(&mut t.album_artist, &r.album_artist_name);
        set_if(&mut t.mb_album_id, &r.caa_release_mbid);
        set_if(&mut t.release_status, &r.status);
        set_if(&mut t.mb_release_group_id, if r.release_group_mbid.is_empty() { &r.release_group.id } else { &r.release_group_mbid });
        set_if(&mut t.release_type, &r.release_group.primary_type);
        if rec.length > 0 {
            t.duration_ms = rec.length;
        }
        if !rec.isrcs.is_empty() {
            t.isrcs = rec.isrcs.clone();
        }
    }
}

/// Secondary types a studio release may carry: a film's songs are studio recordings too.
const STUDIO_SECONDARY_TYPES: [&str; 1] = ["soundtrack"];

/// Is this release an album or a single made in the studio? Live, compilation, remix, DJ-mix,
/// mixtape, demo, interview, spoken word, audiobook and similar releases are not, nor are EPs and
/// bootlegs.
fn is_studio(r: &MbRelease) -> bool {
    is_studio_release(&r.release_group.primary_type, &r.release_group.secondary_types, &r.status)
}

/// [`is_studio`] for the release's primary type, secondary types and status.
pub(super) fn is_studio_release(primary: &str, secondary: &[String], status: &str) -> bool {
    let primary = primary.trim().to_lowercase();
    if primary != "album" && primary != "single" {
        return false;
    }
    if secondary.iter().any(|s| !STUDIO_SECONDARY_TYPES.contains(&s.trim().to_lowercase().as_str())) {
        return false;
    }
    !matches!(status.trim().to_lowercase().as_str(), "bootleg" | "pseudo-release")
}

/// Position on the release and release details from MusicBrainz. Returns whether anything was found.
///
/// A recording lookup only lists the medium (disc) that holds the recording, so the disc *count*
/// isn't known here and `disc_total` is left alone.
fn apply_musicbrainz(t: &mut Track, mb: &MbRecording, original_album_id: &str, studio_only: bool) -> bool {
    // "Studio releases only" looks at studio releases alone, and a recording on none is no match
    let candidates: Vec<&MbRelease> = mb.releases.iter().filter(|r| !studio_only || is_studio(r)).collect();
    if studio_only {
        t.studio = Some(!candidates.is_empty());
    }
    let Some(&first) = candidates.first() else { return false };
    let wanted = [original_album_id, t.mb_album_id.as_str()];
    let best = candidates.iter().copied().find(|r| wanted.iter().any(|w| !w.is_empty() && r.id.eq_ignore_ascii_case(w))).unwrap_or(first);
    if studio_only {
        // the album named in the playlist may be a compilation; the studio release is the true one
        set_if(&mut t.album, &best.title);
    }

    // the release the track position and track ID below belong to (Picard's musicbrainz_albumid)
    set_if(&mut t.mb_album_id, &best.id);
    set_if(&mut t.release_country, &best.country);
    set_if(&mut t.release_status, &best.status);
    set_if(&mut t.mb_release_group_id, &best.release_group.id);
    set_if(&mut t.release_type, &best.release_group.primary_type);
    if let Some(c) = best.artist_credit.first() {
        set_if(&mut t.mb_album_artist_id, &c.artist.id);
        set_if(&mut t.artist_sort, &c.artist.sort_name);
    }
    if let Some(medium) = best.media.first() {
        set_if(&mut t.media, &medium.format);
        if medium.position != 0 {
            t.disc_number = medium.position;
        }
        if medium.track_count != 0 {
            t.track_total = medium.track_count;
        }
        if let Some(track) = medium.tracks.first() {
            if track.position != 0 {
                t.track_number = track.position;
            }
            set_if(&mut t.mb_release_track_id, &track.id);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::subsonic::mock;
    use serde_json::json;

    fn tag(count: i64, name: &str) -> LbTag {
        LbTag { count, tag: name.into() }
    }

    #[test]
    fn top_tags_by_count_then_name() {
        let tags = vec![tag(1, "z"), tag(5, "rock"), tag(5, "indie"), tag(3, "pop"), tag(2, "  "), tag(1, "a")];
        assert_eq!(top_tags(&tags, 3), ["indie", "rock", "pop"]);
        assert!(top_tags(&[], 3).is_empty());
    }

    #[test]
    fn enriches_from_listenbrainz_and_musicbrainz() {
        let _env = crate::env_lock();
        let lb = mock::serve(|path, query| {
            assert_eq!(path, "/metadata/recording/");
            assert!(query.contains("recording_mbids=rec-1,rec-2") && query.contains("inc=release+artist+tag+release_group+recording"), "{query}");
            json!({
                "rec-1": {
                    "tag": {"artist": [{"count": 1, "tag": "fallback"}], "recording": [{"count": 4, "tag": "rock"}, {"count": 9, "tag": "indie"}], "release_group": []},
                    "artist": {"name": "Main feat. Guest", "artists": [{"artist_mbid": "art-1", "name": "Main"}, {"artist_mbid": "art-2", "name": "Guest"}]},
                    "recording": {"first_release_date": "2021-05-14", "isrcs": ["USX001"], "length": 201000, "name": "The Song"},
                    "release": {"album_artist_name": "Main", "caa_release_mbid": "rel-1", "release_group": {"id": "rg-1", "primary_type": "Album"}, "status": "Official", "name": "The Album", "year": null}
                },
                "rec-2": null
            })
            .to_string()
        });
        let mb = mock::serve(|path, query| {
            assert!(query.contains("inc=media+releases+artist-credits+release-groups") && query.contains("fmt=json"), "{query}");
            match path {
                "/recording/rec-1" => json!({"releases": [
                    {"id": "other", "country": "DE", "media": [{"position": 9, "tracks": [{"position": 9}]}]},
                    {"id": "rel-1", "status": "Official", "country": "US", "release-group": {"id": "rg-1", "primary-type": "Album"},
                     "artist-credit": [{"artist": {"id": "art-1", "sort-name": "Main, The"}}],
                     "media": [{"position": 2, "format": "Digital Media", "track-count": 12, "tracks": [{"id": "rt-1", "position": 5}]}]}]})
                .to_string(),
                _ => "not found".into(),
            }
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);
        std::env::set_var("EXPLR_MUSICBRAINZ_API", &mb.url);
        let home = std::env::temp_dir().join(format!("explr-enrich1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("EXPLR_HOME", &home);

        let cfg = Config::default(); // single_artist is on by default
        let lbz = ListenBrainz::new(&cfg);
        let mk = |mbid: &str| Track { title: "old".into(), clean_title: "old".into(), artist: "Main".into(), main_artist: "Main".into(), album: "Playlist Album".into(), mb_track_id: mbid.into(), mb_album_id: "rel-1".into(), file: "keep.mp3".into(), library_id: "L".into(), ..Default::default() };
        let mut tracks = vec![mk("REC-1"), mk("rec-2"), mk("")];
        let n = lbz.enrich_tracks(&mut tracks, &[0, 1, 2], &Ctx::silent()).unwrap();
        assert_eq!(n, 1, "only rec-1 has data; the one without an MBID is skipped");

        let t = &tracks[0];
        assert_eq!((t.title.as_str(), t.clean_title.as_str()), ("The Song (feat. Guest)", "The Song"));
        assert_eq!((t.artist.as_str(), t.main_artist.as_str(), t.mb_artist_id.as_str()), ("Main", "Main", "art-1"));
        assert_eq!((t.album.as_str(), t.album_artist.as_str(), t.genres.as_str()), ("The Album", "Main", "indie; rock"));
        assert_eq!((t.original_date.as_str(), t.original_year, t.duration_ms), ("2021-05-14", 2021, 201000));
        assert_eq!((t.release_country.as_str(), t.release_status.as_str(), t.release_type.as_str()), ("US", "Official", "Album"));
        assert_eq!((t.media.as_str(), t.disc_number, t.track_number, t.track_total), ("Digital Media", 2, 5, 12), "picked the release that matches the playlist's album id");
        assert_eq!((t.mb_release_group_id.as_str(), t.mb_album_artist_id.as_str(), t.artist_sort.as_str(), t.mb_release_track_id.as_str()), ("rg-1", "art-1", "Main, The", "rt-1"));
        assert_eq!(t.isrcs, ["USX001"]);
        // untouched
        assert_eq!((t.file.as_str(), t.library_id.as_str(), t.mb_track_id.as_str()), ("keep.mp3", "L", "REC-1"));
        // rec-2: ListenBrainz said null, MusicBrainz errored: the track is unchanged
        assert_eq!((tracks[1].title.as_str(), tracks[1].album.as_str(), tracks[1].track_number), ("old", "Playlist Album", 0));
        std::env::remove_var("EXPLR_LISTENBRAINZ_API");
        std::env::remove_var("EXPLR_MUSICBRAINZ_API");
    }

    #[test]
    fn multiple_artists_without_single_artist_mode() {
        let mut cfg = Config::default();
        cfg.listenbrainz.single_artist = false;
        let lbz = ListenBrainz::new(&cfg);
        let meta: LbMeta = serde_json::from_value(json!({"artist": {"name": "A & B", "artists": [{"artist_mbid": "a", "name": "A"}, {"artist_mbid": "b", "name": "B"}]}, "recording": {"name": "S"}})).unwrap();
        let mut t = Track { title: "S".into(), ..Default::default() };
        lbz.apply_listenbrainz(&mut t, &meta);
        assert_eq!((t.title.as_str(), t.artist.as_str(), t.main_artist.as_str()), ("S", "A & B", "A"));
        assert_eq!(t.artists, ["A", "B"]);
    }

    #[test]
    fn keeps_existing_values_when_the_sources_have_nothing() {
        let lbz = ListenBrainz::new(&Config::default());
        let mut t = Track { title: "S".into(), clean_title: "S".into(), artist: "A".into(), album: "Al".into(), ..Default::default() };
        lbz.apply_listenbrainz(&mut t, &LbMeta::default());
        assert_eq!((t.title.as_str(), t.artist.as_str(), t.album.as_str()), ("S", "A", "Al"));
        assert!(!apply_musicbrainz(&mut t, &MbRecording::default(), "", false));
    }

    fn release(id: &str, title: &str, primary: &str, secondary: &[&str], status: &str) -> MbRelease {
        MbRelease {
            id: id.into(),
            title: title.into(),
            status: status.into(),
            release_group: MbReleaseGroup { primary_type: primary.into(), secondary_types: secondary.iter().map(|s| s.to_string()).collect(), ..Default::default() },
            ..Default::default()
        }
    }

    #[test]
    fn studio_releases_are_albums_and_singles_without_live_or_compilation_types() {
        assert!(is_studio(&release("a", "A", "Album", &[], "Official")));
        assert!(is_studio(&release("a", "A", "Single", &[], "")));
        assert!(is_studio(&release("a", "Jailer", "Album", &["Soundtrack"], "Official")), "a film's songs are studio recordings");
        assert!(!is_studio(&release("a", "A", "Album", &["Live"], "Official")));
        assert!(!is_studio(&release("a", "A", "Album", &["Compilation"], "Official")));
        assert!(!is_studio(&release("a", "A", "Single", &["Remix"], "Official")));
        assert!(!is_studio(&release("a", "A", "Album", &["Soundtrack", "Live"], "Official")));
        assert!(!is_studio(&release("a", "A", "EP", &[], "Official")));
        assert!(!is_studio(&release("a", "A", "Broadcast", &[], "Official")));
        assert!(!is_studio(&release("a", "A", "Album", &[], "Bootleg")));
        assert!(!is_studio(&MbRelease::default()));
    }

    #[test]
    fn studio_only_takes_the_studio_release_even_when_the_playlist_names_another() {
        let mb = MbRecording {
            releases: vec![
                release("live", "Live in Paris", "Album", &["Live"], "Official"),
                release("hits", "Greatest Hits", "Album", &["Compilation"], "Official"),
                release("studio", "The Album", "Album", &[], "Official"),
            ],
        };
        let mut t = Track { album: "Greatest Hits".into(), mb_album_id: "hits".into(), ..Default::default() };
        assert!(apply_musicbrainz(&mut t, &mb, "hits", true));
        assert_eq!((t.studio, t.mb_album_id.as_str(), t.album.as_str()), (Some(true), "studio", "The Album"));

        // without the option nothing is filtered or replaced
        let mut t = Track { album: "Greatest Hits".into(), mb_album_id: "hits".into(), ..Default::default() };
        assert!(apply_musicbrainz(&mut t, &mb, "hits", false));
        assert_eq!((t.studio, t.mb_album_id.as_str(), t.album.as_str()), (None, "hits", "Greatest Hits"));
    }

    #[test]
    fn studio_only_rejects_a_recording_that_is_on_no_studio_release() {
        let mb = MbRecording { releases: vec![release("live", "Live in Paris", "Album", &["Live"], "Official")] };
        let mut t = Track { album: "Live in Paris".into(), ..Default::default() };
        assert!(!apply_musicbrainz(&mut t, &mb, "live", true));
        assert_eq!(t.studio, Some(false));
        assert_eq!(t.album, "Live in Paris");
    }

    #[test]
    fn lookups_are_cached_until_the_track_is_downloaded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let _env = crate::env_lock();
        let home = std::env::temp_dir().join(format!("explr-mbcache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let lb = mock::serve(|_, _| "{}".to_string());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let mb = mock::serve(move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            json!({"releases": [{"id": "rel-1", "country": "US"}]}).to_string()
        });
        std::env::set_var("EXPLR_HOME", &home);
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);
        std::env::set_var("EXPLR_MUSICBRAINZ_API", &mb.url);

        let lbz = ListenBrainz::new(&Config::default());
        let look_up = || {
            let mut tracks = vec![Track { mb_track_id: "rec-1".into(), ..Default::default() }];
            lbz.enrich_tracks(&mut tracks, &[0], &Ctx::silent()).unwrap();
            assert_eq!(tracks[0].release_country, "US");
            tracks
        };
        let mut tracks = look_up();
        // the download failed (no file): kept
        mb_cache::forget_downloaded(&tracks, &[0]);
        tracks = look_up();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // downloaded: forgotten
        tracks[0].file = "song.mp3".into();
        mb_cache::forget_downloaded(&tracks, &[0]);
        look_up();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&home);
    }
}
