//! ListenBrainz: finds the playlists ListenBrainz generated for the user and turns them into tracks.

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::time::Duration;

use crate::config::{Config, ListenBrainzCfg};
use crate::events::Ctx;
use crate::http::{self, null_as_default, path_escape};
use crate::model::Track;

mod enrich;
mod fresh_releases;
mod mb_cache;
mod on_repeat;

pub(crate) use mb_cache::forget_downloaded;

const API: &str = "https://api.listenbrainz.org/1";
const MB_API: &str = "https://musicbrainz.org/ws/2";
/// MusicBrainz asks for at most about one request per second.
const MB_MIN_INTERVAL: Duration = Duration::from_millis(1500);

/// Sleeps `d` (a millisecond in tests, so they stay fast).
fn pause(d: Duration) {
    std::thread::sleep(if cfg!(test) { Duration::from_millis(1).min(d) } else { d });
}
const JSPF_PLAYLIST: &str = "https://musicbrainz.org/doc/jspf#playlist";
const JSPF_TRACK: &str = "https://musicbrainz.org/doc/jspf#track";

pub struct ListenBrainz {
    http: Client,
    cfg: ListenBrainzCfg,
    cover_size: u32,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CreatedFor {
    count: usize,
    offset: usize,
    playlist_count: usize,
    playlists: Vec<PlaylistWrap>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistWrap {
    playlist: PlaylistHead,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistHead {
    date: String,
    identifier: String,
    extension: std::collections::HashMap<String, PlaylistExt>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistExt {
    additional_metadata: AddMeta,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct AddMeta {
    algorithm_metadata: AlgoMeta,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct AlgoMeta {
    source_patch: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistResp {
    playlist: PlaylistBody,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistBody {
    title: String,
    track: Vec<JspfTrack>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct JspfTrack {
    #[serde(deserialize_with = "null_as_default")]
    album: String,
    #[serde(deserialize_with = "null_as_default")]
    creator: String,
    #[serde(deserialize_with = "null_as_default")]
    duration: u32,
    #[serde(deserialize_with = "null_as_default")]
    title: String,
    #[serde(deserialize_with = "null_as_default")]
    identifier: Vec<String>,
    #[serde(deserialize_with = "null_as_default")]
    extension: std::collections::HashMap<String, TrackExt>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct TrackExt {
    additional_metadata: TrackMeta,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct TrackMeta {
    #[serde(deserialize_with = "null_as_default")]
    artists: Vec<CreditedArtist>,
    #[serde(deserialize_with = "null_as_default")]
    caa_id: i64,
    #[serde(deserialize_with = "null_as_default")]
    caa_release_mbid: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct CreditedArtist {
    #[serde(deserialize_with = "null_as_default")]
    artist_credit_name: String,
    #[serde(deserialize_with = "null_as_default")]
    artist_mbid: String,
}

impl ListenBrainz {
    pub fn new(cfg: &Config) -> Self {
        Self { http: http::client(30), cfg: cfg.listenbrainz.clone(), cover_size: normalize_cover_size(cfg.download.cover_size) }
    }

    fn headers(&self) -> Vec<(&str, String)> {
        if self.cfg.token.trim().is_empty() {
            vec![]
        } else {
            vec![("Authorization", format!("Token {}", self.cfg.token.trim()))]
        }
    }

    /// `EXPLR_LISTENBRAINZ_API` / `EXPLR_MUSICBRAINZ_API` let tests point at local mock servers.
    fn base(&self) -> String {
        std::env::var("EXPLR_LISTENBRAINZ_API").unwrap_or_else(|_| API.to_string())
    }
    fn mb_base(&self) -> String {
        std::env::var("EXPLR_MUSICBRAINZ_API").unwrap_or_else(|_| MB_API.to_string())
    }

    fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}/{path}", self.base());
        let hs = self.headers();
        let refs: Vec<(&str, &str)> = hs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        http::get_json(&self.http, &url, &refs)
    }

    /// Verifies the username exists (and that ListenBrainz is reachable).
    pub fn check_user(&self) -> Result<String> {
        let user = self.cfg.user.trim();
        if user.is_empty() {
            bail!("ListenBrainz username is empty");
        }
        let v: serde_json::Value = self.get(&format!("user/{}/playlists/createdfor?count=1", path_escape(user)))?;
        let n = v.get("playlist_count").and_then(|n| n.as_u64()).unwrap_or(0);
        Ok(format!("{n} generated playlists found for {user}"))
    }

    /// Fetches the tracks for one playlist kind, with blacklisted artists removed.
    pub fn tracks_for(&self, kind: &str, ctx: &Ctx) -> Result<(String, Vec<Track>)> {
        let (title, mut tracks) = if kind == "on-repeat" {
            ("On Repeat".to_string(), self.top_recordings()?)
        } else if kind == "fresh-releases" {
            ("Fresh Releases".to_string(), self.fresh_release_tracks(ctx)?)
        } else {
            let id = self.latest_playlist_id(kind, ctx)?;
            self.playlist(&id)?
        };
        let before = tracks.len();
        tracks.retain(|t| !self.blacklisted(t));
        if tracks.len() != before {
            ctx.info(format!("Skipped {} track(s) by blacklisted artists", before - tracks.len()));
        }
        Ok((title, tracks))
    }

    fn blacklisted(&self, t: &Track) -> bool {
        self.cfg.artist_blacklist.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).any(|b| {
            b.eq_ignore_ascii_case(&t.main_artist) || (!t.mb_artist_id.is_empty() && b.eq_ignore_ascii_case(&t.mb_artist_id))
        })
    }

    /// ListenBrainz keeps older generated playlists around: pick the newest of this kind.
    fn latest_playlist_id(&self, kind: &str, ctx: &Ctx) -> Result<String> {
        let user = self.cfg.user.trim();
        let mut offset = 0usize;
        let mut best: Option<(DateTime<Utc>, String)> = None;
        loop {
            let page = self.get_createdfor_with_wait(user, offset, ctx)?;
            for p in &page.playlists {
                let head = &p.playlist;
                let patch = head.extension.get(JSPF_PLAYLIST).map(|e| e.additional_metadata.algorithm_metadata.source_patch.as_str()).unwrap_or("");
                if patch != kind {
                    continue;
                }
                let when = DateTime::parse_from_rfc3339(&head.date).map(|d| d.with_timezone(&Utc)).unwrap_or(DateTime::<Utc>::MIN_UTC);
                let id = head.identifier.rsplit('/').next().unwrap_or("").to_string();
                if id.is_empty() {
                    continue;
                }
                if best.as_ref().is_none_or(|(d, _)| when > *d) {
                    best = Some((when, id));
                }
            }
            if page.count + page.offset >= page.playlist_count || page.count == 0 {
                break;
            }
            offset += page.count;
        }
        best.map(|(_, id)| id).ok_or_else(|| anyhow!("ListenBrainz hasn't generated a '{kind}' playlist for {user} yet"))
    }

    fn get_createdfor_with_wait(&self, user: &str, offset: usize, ctx: &Ctx) -> Result<CreatedFor> {
        let mut last = None;
        for attempt in 1..=3 {
            ctx.check()?;
            match self.get::<CreatedFor>(&format!("user/{}/playlists/createdfor?offset={offset}", path_escape(user))) {
                Ok(p) => return Ok(p),
                Err(e) => {
                    ctx.warn(format!("ListenBrainz request failed (attempt {attempt}/3): {e:#}"));
                    last = Some(e);
                    if attempt < 3 {
                        std::thread::sleep(Duration::from_secs(20));
                    }
                }
            }
        }
        Err(last.unwrap())
    }

    fn playlist(&self, id: &str) -> Result<(String, Vec<Track>)> {
        let resp: PlaylistResp = self.get(&format!("playlist/{id}"))?;
        if resp.playlist.track.is_empty() {
            bail!("ListenBrainz playlist {id} has no tracks");
        }
        let tracks = resp.playlist.track.iter().map(|t| self.convert(t)).collect();
        Ok((resp.playlist.title, tracks))
    }

    fn convert(&self, t: &JspfTrack) -> Track {
        let meta = t.extension.get(JSPF_TRACK).map(|e| &e.additional_metadata);
        let artists: &[CreditedArtist] = meta.map(|m| m.artists.as_slice()).unwrap_or(&[]);
        let mut title = t.title.clone();
        let mut artist = t.creator.clone();
        let mut main_artist = t.creator.clone();
        if artists.len() > 1 {
            main_artist = artists[0].artist_credit_name.clone();
            if self.cfg.single_artist {
                let feats: Vec<&str> = artists[1..].iter().map(|a| a.artist_credit_name.as_str()).collect();
                title = build_title(&t.title, &feats);
                artist = main_artist.clone();
            }
        }
        let release = meta.map(|m| m.caa_release_mbid.clone()).unwrap_or_default();
        let cover_url = match meta {
            Some(m) if !m.caa_release_mbid.is_empty() && m.caa_id != 0 => {
                format!("https://coverartarchive.org/release/{}/{}-{}.jpg", m.caa_release_mbid, m.caa_id, self.cover_size)
            }
            _ => String::new(),
        };
        Track {
            title,
            clean_title: t.title.clone(),
            artist,
            main_artist,
            album: t.album.clone(),
            duration_ms: t.duration,
            cover_url,
            mb_track_id: t.identifier.first().map(|i| i.rsplit('/').next().unwrap_or("").to_string()).unwrap_or_default(),
            mb_album_id: release,
            mb_artist_id: artists.first().map(|a| a.artist_mbid.clone()).unwrap_or_default(),
            ..Default::default()
        }
    }
}

/// Cover Art Archive only serves a few thumbnail sizes.
pub fn normalize_cover_size(size: u32) -> u32 {
    [250u32, 500, 1200].into_iter().min_by_key(|s| s.abs_diff(size)).unwrap_or(500)
}

/// "Title (feat. A, B & C)"
pub fn build_title(title: &str, feats: &[&str]) -> String {
    match feats {
        [] => title.to_string(),
        [one] => format!("{title} (feat. {one})"),
        many => format!("{title} (feat. {} & {})", many[..many.len() - 1].join(", "), many[many.len() - 1]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_feat_titles() {
        assert_eq!(build_title("Song", &[]), "Song");
        assert_eq!(build_title("Song", &["A"]), "Song (feat. A)");
        assert_eq!(build_title("Song", &["A", "B", "C"]), "Song (feat. A, B & C)");
    }

    #[test]
    fn snaps_cover_sizes() {
        assert_eq!(normalize_cover_size(0), 250);
        assert_eq!(normalize_cover_size(300), 250);
        assert_eq!(normalize_cover_size(400), 500);
        assert_eq!(normalize_cover_size(5000), 1200);
    }

    #[test]
    fn parses_a_generated_playlist() {
        let json = r#"{"playlist":{"title":"Weekly Exploration for bob","track":[
          {"album":"Alb","creator":"A feat. B","duration":200000,"title":"Song",
           "identifier":["https://musicbrainz.org/recording/11111111-1111-1111-1111-111111111111"],
           "extension":{"https://musicbrainz.org/doc/jspf#track":{"additional_metadata":{
             "artists":[{"artist_credit_name":"A","artist_mbid":"aaa","join_phrase":" feat. "},{"artist_credit_name":"B","artist_mbid":"bbb"}],
             "caa_id":1234567890123,"caa_release_mbid":"rel-1"}}}}]}}"#;
        let resp: PlaylistResp = serde_json::from_str(json).unwrap();
        let mut cfg = Config::default();
        cfg.listenbrainz.single_artist = true;
        let lb = ListenBrainz::new(&cfg);
        let t = lb.convert(&resp.playlist.track[0]);
        assert_eq!(t.title, "Song (feat. B)");
        assert_eq!(t.artist, "A");
        assert_eq!(t.main_artist, "A");
        assert_eq!(t.mb_track_id, "11111111-1111-1111-1111-111111111111");
        assert_eq!(t.mb_artist_id, "aaa");
        assert_eq!(t.cover_url, "https://coverartarchive.org/release/rel-1/1234567890123-500.jpg");
        assert_eq!(t.duration_ms, 200000);
    }

    #[test]
    fn picks_playlist_kind_from_createdfor() {
        let json = r#"{"count":2,"offset":0,"playlist_count":2,"playlists":[
          {"playlist":{"date":"2026-11-16T00:00:00+00:00","identifier":"https://listenbrainz.org/playlist/old",
           "extension":{"https://musicbrainz.org/doc/jspf#playlist":{"additional_metadata":{"algorithm_metadata":{"source_patch":"weekly-jams"}}}}}},
          {"playlist":{"date":"2026-11-23T00:00:00+00:00","identifier":"https://listenbrainz.org/playlist/new",
           "extension":{"https://musicbrainz.org/doc/jspf#playlist":{"additional_metadata":{"algorithm_metadata":{"source_patch":"weekly-jams"}}}}}}]}"#;
        let page: CreatedFor = serde_json::from_str(json).unwrap();
        assert_eq!(page.playlists.len(), 2);
        let patch = &page.playlists[1].playlist.extension.get(JSPF_PLAYLIST).unwrap().additional_metadata.algorithm_metadata.source_patch;
        assert_eq!(patch, "weekly-jams");
    }

    #[test]
    fn on_repeat_and_fresh_releases_against_mock_servers() {
        use crate::subsonic::mock;
        use serde_json::json;
        let _env = crate::env_lock();

        let lb = mock::serve(|path, query| match path {
            // last month and this month have stats; last week is "204 No Content" (empty body)
            "/stats/user/bob/recordings" if query.contains("range=month") => json!({"payload": {"recordings": [
                {"artist_name": "A", "artist_mbids": ["a-id"], "listen_count": 30, "recording_mbid": "r1", "release_mbid": "rel1", "release_name": "Alb", "track_name": "One"},
                {"artist_name": "A", "artist_mbids": ["a-id"], "listen_count": 20, "recording_mbid": "r2", "release_mbid": null, "release_name": null, "track_name": "Two"},
                {"artist_name": "B", "artist_mbids": ["b-id"], "listen_count": 2, "recording_mbid": "r3", "release_mbid": "", "release_name": "", "track_name": "Too few plays"}]}})
            .to_string(),
            "/stats/user/bob/recordings" if query.contains("range=this_month") => json!({"payload": {"recordings": [
                {"artist_name": "C", "artist_mbids": [], "listen_count": 9, "recording_mbid": "r4", "track_name": "Four"}]}}).to_string(),
            "/stats/user/bob/recordings" => String::new(),
            "/user/bob/fresh_releases" => {
                assert!(query.contains("days=14") && query.contains("past=true"), "{query}");
                json!({"payload": {"releases": [
                    {"release_mbid": "rel-a", "release_group_mbid": "g1", "release_group_primary_type": "Album", "release_name": "New Album", "artist_credit_name": "Band", "caa_release_mbid": "rel-a", "confidence": 0.9, "release_date": "2026-11-20"},
                    {"release_mbid": "rel-bootleg", "release_group_mbid": "g2", "release_group_primary_type": "Single", "release_name": "Bootleg", "artist_credit_name": "Band"}]}})
                .to_string()
            }
            _ => "{}".into(),
        });
        let mb = mock::serve(|path, _| match path {
            "/release/rel-a" => json!({"status": "Official", "artist-credit": [{"name": "Band", "artist": {"id": "band-id", "name": "Band"}}],
                "media": [{"position": 1, "format": "CD", "tracks": [
                    {"position": 1, "title": "Opener", "length": 1000, "recording": {"id": "rec-1", "title": "Opener", "length": 2000}},
                    {"position": 2, "title": "Closer", "length": 3000, "recording": {"id": "rec-2", "title": null, "length": null}}]}]})
            .to_string(),
            "/release/rel-bootleg" => json!({"status": "Bootleg", "media": []}).to_string(),
            _ => "{}".into(),
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);
        std::env::set_var("EXPLR_MUSICBRAINZ_API", &mb.url);
        let home = std::env::temp_dir().join(format!("explr-fresh1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("EXPLR_HOME", &home);

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.listenbrainz.fresh_releases_days = 14;
        cfg.listenbrainz.artist_blacklist = vec!["Nobody".into()];
        let lbz = ListenBrainz::new(&cfg);

        let (title, tracks) = lbz.tracks_for("on-repeat", &Ctx::silent()).expect("on repeat");
        assert_eq!(title, "On Repeat");
        // r3 has too few plays. Four (this month's top: 0.85) outranks One (0.7) and Two (0.47).
        let titles: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Four", "One", "Two"]);
        assert_eq!(tracks[1].cover_url, "https://coverartarchive.org/release/rel1/front-500");
        assert_eq!(tracks[1].mb_artist_id, "a-id");
        assert!(tracks[2].cover_url.is_empty());

        // the blacklist applies to every playlist kind
        cfg.listenbrainz.artist_blacklist = vec!["a-id".into()];
        let (_, tracks) = ListenBrainz::new(&cfg).tracks_for("on-repeat", &Ctx::silent()).unwrap();
        assert_eq!(tracks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["Four"]);

        let (title, tracks) = lbz.tracks_for("fresh-releases", &Ctx::silent()).expect("fresh releases");
        assert_eq!(title, "Fresh Releases");
        assert_eq!(tracks.len(), 2, "the bootleg is skipped: {tracks:?}");
        assert_eq!((tracks[0].title.as_str(), tracks[0].album.as_str(), tracks[0].main_artist.as_str()), ("Opener", "New Album", "Band"));
        assert_eq!((tracks[0].mb_track_id.as_str(), tracks[0].mb_artist_id.as_str(), tracks[0].duration_ms), ("rec-1", "band-id", 2000));
        assert_eq!((tracks[1].title.as_str(), tracks[1].duration_ms), ("Closer", 3000));
        // album-level details for tags and path templates
        let t = &tracks[1];
        assert_eq!((t.track_number, t.track_total, t.disc_number, t.disc_total), (2, 2, 1, 1));
        assert_eq!((t.original_date.as_str(), t.original_year, t.release_type.as_str(), t.media.as_str(), t.mb_release_group_id.as_str()), ("2026-11-20", 2026, "Album", "CD", "g1"));
        std::env::remove_var("EXPLR_LISTENBRAINZ_API");
        std::env::remove_var("EXPLR_MUSICBRAINZ_API");
    }

    #[test]
    fn studio_only_keeps_fresh_albums_and_singles_but_not_live_or_ep_releases() {
        use crate::subsonic::mock;
        use serde_json::json;
        let _env = crate::env_lock();

        let lb = mock::serve(|path, _| match path {
            "/user/bob/fresh_releases" => json!({"payload": {"releases": [
                {"release_mbid": "rel-studio", "release_group_mbid": "g1", "release_group_primary_type": "Album", "release_name": "Studio", "artist_credit_name": "Band", "confidence": 0.9},
                {"release_mbid": "rel-live", "release_group_mbid": "g2", "release_group_primary_type": "Album", "release_name": "Live", "artist_credit_name": "Band", "confidence": 0.8},
                {"release_mbid": "rel-ep", "release_group_mbid": "g3", "release_group_primary_type": "EP", "release_name": "An EP", "artist_credit_name": "Band", "confidence": 0.7},
                {"release_mbid": "rel-ost", "release_group_mbid": "g4", "release_group_primary_type": "Album", "release_name": "Film", "artist_credit_name": "Band", "confidence": 0.6}]}})
            .to_string(),
            _ => "{}".into(),
        });
        let release = |secondary: serde_json::Value| {
            json!({"status": "Official", "release-group": {"secondary-types": secondary},
                "artist-credit": [{"name": "Band", "artist": {"id": "band-id", "name": "Band"}}],
                "media": [{"position": 1, "format": "CD", "tracks": [
                    {"id": "tr-1", "position": 1, "title": "Opener", "length": 1000, "recording": {"id": "rec-1", "title": "Opener", "length": 2000}}]}]})
            .to_string()
        };
        let mb = mock::serve(move |path, _| match path {
            "/release/rel-studio" => release(json!([])),
            "/release/rel-live" => release(json!(["Live"])),
            "/release/rel-ost" => release(json!(["Soundtrack"])),
            _ => "{}".into(),
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);
        std::env::set_var("EXPLR_MUSICBRAINZ_API", &mb.url);
        let home = std::env::temp_dir().join(format!("explr-fresh2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("EXPLR_HOME", &home);

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.listenbrainz.fresh_releases_limit = 0;

        // by default every official release counts
        let (_, all) = ListenBrainz::new(&cfg).tracks_for("fresh-releases", &Ctx::silent()).unwrap();
        assert_eq!(all.iter().map(|t| t.album.as_str()).collect::<Vec<_>>(), ["Studio", "Live", "Film"]);

        // studio only: the live album and the EP go; the soundtrack stays
        cfg.listenbrainz.studio_only = true;
        let (_, tracks) = ListenBrainz::new(&cfg).tracks_for("fresh-releases", &Ctx::silent()).unwrap();
        assert_eq!(tracks.iter().map(|t| t.album.as_str()).collect::<Vec<_>>(), ["Studio", "Film"]);
        assert_eq!((tracks[0].mb_release_track_id.as_str(), tracks[0].mb_album_artist_id.as_str()), ("tr-1", "band-id"));
        std::env::remove_var("EXPLR_LISTENBRAINZ_API");
        std::env::remove_var("EXPLR_MUSICBRAINZ_API");
    }
}
