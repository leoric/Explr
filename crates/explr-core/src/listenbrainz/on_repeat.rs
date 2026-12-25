//! "On Repeat": the user's most played recordings.
//!
//! Mixes the top recordings of three ListenBrainz stats ranges: last month's evergreens, this
//! month's rotation and last week's current favourites. Ported from upstream Explo's
//! `discovery/on_repeat.go`, including its tests.

use anyhow::{bail, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

use super::ListenBrainz;
use crate::http::{self, null_as_default};
use crate::model::Track;

/// Playlist length, filled up from last month's ranking.
const SIZE: usize = 30;
/// Only the top of each range is considered; skipped duplicates aren't replaced.
const TIER_DEPTH: usize = 10;
/// Below this many plays a recording's rank is mostly chance.
const MIN_PLAYS: u32 = 3;
/// Recordings fetched per range; merging and backfill need more than the top 10.
const FETCH: u32 = 50;
/// Stats ranges in tier order with their recency weights. `this_week` is left out: it's thin, and
/// ListenBrainz' stats lag behind recent listens.
const RANGES: [(&str, f64); 3] = [("month", 0.7), ("this_month", 0.85), ("week", 1.0)];

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub(super) struct TopRecording {
    #[serde(deserialize_with = "null_as_default")]
    artist_name: String,
    #[serde(deserialize_with = "null_as_default")]
    artist_mbids: Vec<String>,
    #[serde(deserialize_with = "null_as_default")]
    listen_count: u32,
    #[serde(deserialize_with = "null_as_default")]
    recording_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    release_mbid: String,
    #[serde(deserialize_with = "null_as_default")]
    release_name: String,
    #[serde(deserialize_with = "null_as_default")]
    track_name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TopResp {
    payload: TopPayload,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct TopPayload {
    #[serde(deserialize_with = "null_as_default")]
    recordings: Vec<TopRecording>,
}

impl TopRecording {
    /// Identifies a recording across rows and ranges. ListenBrainz splits a recording into several
    /// rows when its listens were submitted with different release names.
    fn key(&self) -> String {
        if !self.recording_mbid.is_empty() {
            return self.recording_mbid.clone();
        }
        format!("{}|{}", self.artist_name.to_lowercase(), self.track_name.to_lowercase())
    }

    fn artist_key(&self) -> String {
        match self.artist_mbids.first() {
            Some(m) if !m.is_empty() => m.clone(),
            _ => self.artist_name.to_lowercase(),
        }
    }
}

/// Sums the listen counts of rows with the same key and sorts by count, keeping ListenBrainz'
/// order for ties.
fn merge_recordings(recs: Vec<TopRecording>) -> Vec<TopRecording> {
    let mut idx: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<TopRecording> = Vec::with_capacity(recs.len());
    for r in recs {
        let key = r.key();
        if let Some(&i) = idx.get(&key) {
            merged[i].listen_count += r.listen_count;
            continue;
        }
        idx.insert(key, merged.len());
        merged.push(r);
    }
    merged.sort_by_key(|r| std::cmp::Reverse(r.listen_count)); // stable
    merged
}

/// Selects the playlist from the ranges' recordings (tier order; the first tier is the one to fill
/// up from; `weights[i]` is tier i's ordering weight). Strongest first.
fn pick_on_repeat(tiers: Vec<Vec<TopRecording>>, weights: &[f64]) -> Vec<TopRecording> {
    let tiers: Vec<Vec<TopRecording>> = tiers.into_iter().map(merge_recordings).collect();

    // A recording's strength is its count relative to its range's top count, weighted by the
    // range's recency, at its best range.
    let mut score: HashMap<String, f64> = HashMap::new();
    for (i, tier) in tiers.iter().enumerate() {
        let Some(top) = tier.first().map(|r| r.listen_count).filter(|&c| c > 0) else { continue };
        for r in tier {
            let s = weights[i] * r.listen_count as f64 / top as f64;
            let e = score.entry(r.key()).or_insert(0.0);
            if s > *e {
                *e = s;
            }
        }
    }

    let mut picked: Vec<TopRecording> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |r: &TopRecording| {
        if picked.len() < SIZE && r.listen_count >= MIN_PLAYS && seen.insert(r.key()) {
            picked.push(r.clone());
        }
    };
    for tier in &tiers {
        for r in tier.iter().take(TIER_DEPTH) {
            add(r);
        }
    }
    if let Some(first) = tiers.first() {
        for r in first {
            add(r);
        }
    }

    picked.sort_by(|a, b| score[&b.key()].partial_cmp(&score[&a.key()]).unwrap_or(std::cmp::Ordering::Equal));
    spread_artists(picked)
}

/// Moves recordings so the same artist isn't played twice in a row, pulling the next recording by
/// another artist forward. Order is otherwise kept.
fn spread_artists(mut recs: Vec<TopRecording>) -> Vec<TopRecording> {
    for i in 1..recs.len() {
        let prev = recs[i - 1].artist_key();
        if recs[i].artist_key() != prev {
            continue;
        }
        if let Some(j) = (i + 1..recs.len()).find(|&j| recs[j].artist_key() != prev) {
            let r = recs.remove(j);
            recs.insert(i, r);
        }
    }
    recs
}

impl ListenBrainz {
    /// A range ListenBrainz hasn't calculated stats for yet (204 No Content) yields no recordings.
    fn fetch_top_recordings(&self, range: &str) -> Result<Vec<TopRecording>> {
        let user = http::path_escape(self.cfg.user.trim());
        let url = format!("{}/stats/user/{user}/recordings?count={FETCH}&range={range}", self.base());
        let hs = self.headers();
        let refs: Vec<(&str, &str)> = hs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp: Option<TopResp> = http::get_json_or_none(&self.http, &url, &refs)?;
        Ok(resp.map(|r| r.payload.recordings).unwrap_or_default())
    }

    pub(super) fn top_recordings(&self) -> Result<Vec<Track>> {
        let mut tiers = vec![];
        let mut weights = vec![];
        for (range, weight) in RANGES {
            tiers.push(self.fetch_top_recordings(range).map_err(|e| e.context(format!("getting {range} top recordings")))?);
            weights.push(weight);
        }
        let recs = pick_on_repeat(tiers, &weights);
        if recs.is_empty() {
            bail!("no top recordings found for {}", self.cfg.user.trim());
        }
        Ok(recs
            .into_iter()
            .map(|r| Track {
                cover_url: if r.release_mbid.is_empty() { String::new() } else { format!("https://coverartarchive.org/release/{}/front-{}", r.release_mbid, self.cover_size) },
                mb_artist_id: r.artist_mbids.first().cloned().unwrap_or_default(),
                title: r.track_name.clone(),
                clean_title: r.track_name,
                artist: r.artist_name.clone(),
                main_artist: r.artist_name,
                album: r.release_name,
                mb_track_id: r.recording_mbid,
                mb_album_id: r.release_mbid,
                ..Default::default()
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(mbid: &str, artist: &str, count: u32) -> TopRecording {
        TopRecording { recording_mbid: mbid.into(), artist_name: artist.into(), track_name: format!("Song {mbid}"), listen_count: count, ..Default::default() }
    }
    /// n recordings by distinct artists with counts from `top` down to `top - n + 1`.
    fn ranked(prefix: &str, n: u32, top: u32) -> Vec<TopRecording> {
        (0..n).map(|i| rec(&format!("{prefix}{i:02}"), &format!("Test Band {prefix}{i:02}"), top.saturating_sub(i))).collect()
    }
    fn keys(recs: &[TopRecording]) -> Vec<String> {
        recs.iter().map(|r| r.recording_mbid.clone()).collect()
    }

    #[test]
    fn merge_sums_split_rows() {
        let got = merge_recordings(vec![
            rec("a", "Test Band", 11),
            rec("b", "Other Band", 15),
            TopRecording { recording_mbid: "a".into(), artist_name: "Test Band".into(), release_name: "Test Album (Deluxe)".into(), listen_count: 9, ..Default::default() },
            TopRecording { artist_name: "No Mbid Band".into(), track_name: "Common Song".into(), listen_count: 2, ..Default::default() },
            TopRecording { artist_name: "no mbid band".into(), track_name: "COMMON SONG".into(), listen_count: 2, ..Default::default() },
        ]);
        assert_eq!(got.len(), 3);
        assert_eq!((got[0].recording_mbid.as_str(), got[0].listen_count), ("a", 20));
        assert_eq!(got[2].listen_count, 4);
    }

    #[test]
    fn pick_fills_from_first_tier() {
        let month = ranked("m", 40, 50);
        let this_month = ranked("t", 20, 20);
        // last week's top 10 repeats two monthly recordings and drops below the minimum after 5
        let mut week = vec![month[0].clone(), this_month[0].clone()];
        week.extend(ranked("w", 3, 5));
        week.extend(ranked("x", 10, 2));
        for r in &mut week[..2] {
            r.listen_count = 6;
        }
        let got = keys(&pick_on_repeat(vec![month, this_month, week], &[1.0, 1.0, 1.0]));
        assert_eq!(got.len(), SIZE);
        let set: HashSet<&String> = got.iter().collect();
        assert_eq!(set.len(), got.len(), "duplicates in {got:?}");
        for want in ["m09", "t09", "w00", "w02", "m10", "m16"] {
            assert!(got.iter().any(|k| k == want), "missing {want} in {got:?}");
        }
        for not_want in ["t10", "x00", "m17"] {
            assert!(!got.iter().any(|k| k == not_want), "unexpected {not_want} in {got:?}");
        }
    }

    #[test]
    fn pick_orders_by_best_weighted_relative_count() {
        let month = vec![rec("ever", "Test Band", 40), rec("both", "Other Band", 20), rec("low", "Third Band", 10)];
        let week = vec![rec("both", "Other Band", 4), rec("new", "New Band", 3)];
        let got = keys(&pick_on_repeat(vec![month, vec![], week], &[0.7, 0.85, 1.0]));
        // both: max(0.7*20/40, 4/4) = 1; new: 3/4; ever: 0.7*40/40; low: 0.7*10/40
        assert_eq!(got, ["both", "new", "ever", "low"]);
    }

    #[test]
    fn spreads_artists() {
        let recs = vec![rec("a1", "Test Band", 9), rec("a2", "Test Band", 8), rec("a3", "Test Band", 7), rec("b1", "Other Band", 6), rec("c1", "Third Band", 5)];
        assert_eq!(keys(&spread_artists(recs)), ["a1", "b1", "a2", "c1", "a3"]);

        // artist MBIDs take precedence over differently credited names
        let mk = |id: &str, name: &str, mbid: &str| TopRecording { recording_mbid: id.into(), artist_name: name.into(), artist_mbids: vec![mbid.into()], ..Default::default() };
        let feat = vec![mk("f1", "Test Band", "x"), mk("f2", "Test Band feat. Guest", "x"), mk("f3", "Other Band", "y")];
        assert_eq!(keys(&spread_artists(feat)), ["f1", "f3", "f2"]);
    }

    #[test]
    fn tolerates_nulls_and_missing_fields() {
        let r: TopResp = serde_json::from_str(r#"{"payload":{"recordings":[{"artist_name":"A","artist_mbids":null,"listen_count":4,"recording_mbid":"r1","release_mbid":null,"release_name":null,"track_name":"T"}]}}"#).unwrap();
        assert_eq!(r.payload.recordings[0].listen_count, 4);
        assert!(r.payload.recordings[0].release_mbid.is_empty());
        let r: TopResp = serde_json::from_str(r#"{"payload":{"recordings":null}}"#).unwrap();
        assert!(r.payload.recordings.is_empty());
    }
}
