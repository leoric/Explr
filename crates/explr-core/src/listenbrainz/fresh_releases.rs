//! "Fresh Releases": new albums/EPs/singles from artists the user listens to.
//!
//! ListenBrainz lists the releases; the track lists come from MusicBrainz. Ported from upstream
//! Explo's `discovery/fresh_releases.go`, including its test.

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use std::collections::HashSet;

use super::{mb_cache, pause, ListenBrainz, MB_MIN_INTERVAL};
use crate::events::Ctx;
use crate::http::{self, null_as_default, path_escape};
use crate::model::Track;

#[derive(Deserialize, Default)]
#[serde(default)]
struct FreshResp {
    payload: FreshPayload,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct FreshPayload {
    #[serde(deserialize_with = "null_as_default")]
    releases: Vec<FreshRelease>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub(super) struct FreshRelease {
    #[serde(deserialize_with = "null_as_default")]
    artist_credit_name: String,
    #[serde(deserialize_with = "null_as_default")]
    caa_release_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    release_date: String,
    #[serde(deserialize_with = "null_as_default")]
    release_group_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    release_group_primary_type: String,
    #[serde(deserialize_with = "null_as_default")]
    release_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    release_name: String,
    #[serde(deserialize_with = "null_as_default")]
    confidence: f64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MbRelease {
    #[serde(deserialize_with = "null_as_default")]
    status: String,
    #[serde(rename = "release-group", deserialize_with = "null_as_default")]
    release_group: MbReleaseGroup,
    #[serde(rename = "artist-credit", deserialize_with = "null_as_default")]
    artist_credit: Vec<MbCredit>,
    #[serde(deserialize_with = "null_as_default")]
    media: Vec<MbMedia>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbReleaseGroup {
    #[serde(rename = "secondary-types", deserialize_with = "null_as_default")]
    secondary_types: Vec<String>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbCredit {
    #[serde(deserialize_with = "null_as_default")]
    name: String,
    artist: MbArtist,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbArtist {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbMedia {
    #[serde(deserialize_with = "null_as_default")]
    position: u32,
    #[serde(deserialize_with = "null_as_default")]
    format: String,
    #[serde(deserialize_with = "null_as_default")]
    tracks: Vec<MbTrack>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbTrack {
    /// The track on this release (Picard's `musicbrainz_trackid`).
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    position: u32,
    #[serde(deserialize_with = "null_as_default")]
    title: String,
    #[serde(deserialize_with = "null_as_default")]
    length: u32,
    recording: MbRecording,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MbRecording {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    title: String,
    #[serde(deserialize_with = "null_as_default")]
    length: u32,
}

fn type_rank(t: &str) -> u8 {
    match t.to_lowercase().as_str() {
        "album" => 0,
        "ep" => 1,
        "single" => 2,
        _ => 3,
    }
}

/// Albums before EPs before singles, then by confidence, then newest; one release per release
/// group; at most `limit` (0 = unlimited).
fn pick_fresh_releases(input: &[FreshRelease], limit: usize) -> Vec<FreshRelease> {
    let mut ranked = input.to_vec();
    ranked.sort_by(|a, b| {
        type_rank(&a.release_group_primary_type)
            .cmp(&type_rank(&b.release_group_primary_type))
            .then(b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal))
            .then(b.release_date.cmp(&a.release_date))
    });
    let mut out = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    for rel in ranked {
        if rel.release_mbid.is_empty() {
            continue;
        }
        let key = if rel.release_group_mbid.is_empty() { rel.release_mbid.clone() } else { rel.release_group_mbid.clone() };
        if !seen.insert(key) {
            continue;
        }
        out.push(rel);
        if limit > 0 && out.len() >= limit {
            break;
        }
    }
    out
}

fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    values.iter().copied().find(|v| !v.is_empty()).unwrap_or("")
}

impl ListenBrainz {
    pub(super) fn fresh_release_tracks(&self, ctx: &Ctx) -> Result<Vec<Track>> {
        let user = path_escape(self.cfg.user.trim());
        let url = format!("{}/user/{user}/fresh_releases?days={}&past=true&future=false&sort=confidence", self.base(), self.cfg.fresh_releases_days.max(1));
        let hs = self.headers();
        let refs: Vec<(&str, &str)> = hs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp: Option<FreshResp> = http::get_json_or_none(&self.http, &url, &refs)?;
        let releases = pick_fresh_releases(&resp.map(|r| r.payload.releases).unwrap_or_default(), self.cfg.fresh_releases_limit as usize);
        if releases.is_empty() {
            bail!("ListenBrainz has no fresh releases for {} in the last {} days", self.cfg.user.trim(), self.cfg.fresh_releases_days.max(1));
        }
        ctx.info(format!("{} fresh release(s); looking up their tracks on MusicBrainz", releases.len()));
        let mut tracks = vec![];
        let mut requested = false;
        for rel in &releases {
            ctx.check()?;
            let cached = mb_cache::load::<MbRelease>(mb_cache::RELEASE, &rel.release_mbid);
            // only real requests are paced
            if cached.is_none() {
                if requested {
                    pause(MB_MIN_INTERVAL);
                }
                requested = true;
            }
            let release = cached.map_or_else(|| self.musicbrainz_release(&rel.release_mbid), Ok);
            match release.and_then(|mb| self.tracks_from_release(rel, mb)) {
                Ok(t) => tracks.extend(t),
                Err(e) => ctx.warn(format!("Fresh releases: skipping \"{}\": {e:#}", rel.release_name)),
            }
        }
        if tracks.is_empty() {
            bail!("couldn't get any tracks from the fresh releases");
        }
        Ok(tracks)
    }

    fn musicbrainz_release(&self, mbid: &str) -> Result<MbRelease> {
        let url = format!("{}/release/{}?inc=recordings+artists+release-groups&fmt=json", self.mb_base(), path_escape(mbid));
        let response: serde_json::Value = http::get_json(&self.http, &url, &[])?;
        let release = MbRelease::deserialize(&response)?;
        mb_cache::store(mb_cache::RELEASE, mbid, &response);
        Ok(release)
    }

    fn tracks_from_release(&self, rel: &FreshRelease, mb: MbRelease) -> Result<Vec<Track>> {
        if !mb.status.is_empty() && !mb.status.eq_ignore_ascii_case("official") {
            bail!("non-official release ({})", mb.status);
        }
        if self.cfg.studio_only && !super::enrich::is_studio_release(&rel.release_group_primary_type, &mb.release_group.secondary_types, &mb.status) {
            let kind = [rel.release_group_primary_type.as_str()].into_iter().chain(mb.release_group.secondary_types.iter().map(String::as_str)).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" + ");
            bail!("not a studio album or single ({})", if kind.is_empty() { "unknown type" } else { &kind });
        }
        let mut artist = rel.artist_credit_name.clone();
        let (mut main_artist, mut main_artist_id) = (artist.clone(), String::new());
        if let Some(ac) = mb.artist_credit.first() {
            main_artist_id = ac.artist.id.clone();
            let name = first_non_empty(&[&ac.artist.name, &ac.name]);
            if !name.is_empty() {
                main_artist = name.to_string();
            }
            if artist.is_empty() {
                artist = main_artist.clone();
            }
        }
        let cover_id = first_non_empty(&[&rel.caa_release_mbid, &rel.release_mbid]);
        let cover_url = format!("https://coverartarchive.org/release/{cover_id}/front-{}", self.cover_size);

        let mut tracks = vec![];
        for media in &mb.media {
            for t in &media.tracks {
                let title = first_non_empty(&[&t.recording.title, &t.title]);
                if title.is_empty() {
                    continue;
                }
                let length = if t.recording.length != 0 { t.recording.length } else { t.length };
                tracks.push(Track {
                    title: title.to_string(),
                    clean_title: title.to_string(),
                    artist: artist.clone(),
                    main_artist: main_artist.clone(),
                    album: rel.release_name.clone(),
                    album_artist: artist.clone(),
                    duration_ms: length,
                    cover_url: cover_url.clone(),
                    mb_track_id: t.recording.id.clone(),
                    mb_release_track_id: t.id.clone(),
                    mb_album_artist_id: main_artist_id.clone(),
                    mb_album_id: rel.release_mbid.clone(),
                    mb_artist_id: main_artist_id.clone(),
                    mb_release_group_id: rel.release_group_mbid.clone(),
                    release_type: rel.release_group_primary_type.clone(),
                    release_status: mb.status.clone(),
                    original_date: rel.release_date.clone(),
                    original_year: rel.release_date.get(..4).and_then(|y| y.parse().ok()).unwrap_or(0),
                    media: media.format.clone(),
                    track_number: t.position,
                    track_total: media.tracks.len() as u32,
                    disc_number: media.position,
                    disc_total: mb.media.len() as u32,
                    ..Default::default()
                });
            }
        }
        if tracks.is_empty() {
            return Err(anyhow!("no recordings on {}", rel.release_mbid));
        }
        Ok(tracks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(mbid: &str, group: &str, kind: &str, date: &str, confidence: f64) -> FreshRelease {
        FreshRelease { release_mbid: mbid.into(), release_group_mbid: group.into(), release_group_primary_type: kind.into(), release_date: date.into(), confidence, ..Default::default() }
    }

    #[test]
    fn picks_albums_first_one_per_group() {
        let input = vec![
            rel("single", "single-group", "Single", "2026-01-03", 0.0),
            rel("album-old", "album-group", "Album", "2026-01-01", 0.2),
            rel("album-new", "album-group", "Album", "2026-01-02", 0.8),
            rel("", "invalid-group", "Album", "", 0.0),
            rel("ep", "ep-group", "EP", "2026-01-02", 0.0),
        ];
        let got: Vec<String> = pick_fresh_releases(&input, 8).into_iter().map(|r| r.release_mbid).collect();
        assert_eq!(got, ["album-new", "ep", "single"]);
        assert_eq!(pick_fresh_releases(&input, 2).len(), 2);
        assert_eq!(pick_fresh_releases(&input, 0).len(), 3);
    }

    #[test]
    fn parses_nulls_in_listenbrainz_and_musicbrainz_json() {
        let r: FreshResp = serde_json::from_str(r#"{"payload":{"releases":[{"release_mbid":"r","release_name":null,"confidence":null,"caa_release_mbid":null}]}}"#).unwrap();
        assert_eq!(r.payload.releases[0].release_mbid, "r");
        let m: MbRelease = serde_json::from_str(r#"{"status":null,"artist-credit":null,"media":[{"tracks":[{"position":1,"title":"T","length":null,"recording":{"id":"x","title":null,"length":null}}]}]}"#).unwrap();
        assert_eq!(m.media[0].tracks[0].recording.id, "x");
    }
}
