//! The weekly job: ListenBrainz recommendations -> library check -> YouTube downloads ->
//! library scan -> playlist on the server.

use anyhow::{anyhow, bail, Result};
use chrono::{Local, Utc};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::library_db::{self, DbLibrary};
use crate::cleanup;
use crate::config::{cache_dir, Config, LibraryBackend, PLAYLIST_KINDS};
use crate::history::History;
use crate::cover;
use crate::events::{Cancelled, Ctx};
use crate::listenbrainz::{forget_downloaded, ListenBrainz};
use crate::matching::check_tracks;
use crate::model::Track;
use crate::platform::{notify, KeepAwake};
use crate::schedule::{self, Due};
use crate::state::{PlaylistResult, RunLock, RunRecord, State};
use crate::subsonic::Subsonic;
use crate::util::{dir_safe, playlist_name};
use crate::youtube::Youtube;

pub fn kind_label(kind: &str) -> &str {
    PLAYLIST_KINDS.iter().find(|(k, _)| *k == kind).map(|(_, l)| *l).unwrap_or(kind)
}

/// Runs one playlist end to end.
pub fn run_playlist(cfg: &Config, kind: &str, ctx: &Ctx) -> Result<PlaylistResult> {
    if cfg.library.backend == LibraryBackend::Database {
        return run_playlist_database(cfg, kind, ctx);
    }
    let label = kind_label(kind).to_string();
    let today = Local::now().date_naive();
    let custom = cfg.playlists.custom_names.get(kind).map(String::as_str).unwrap_or("");
    let name = playlist_name(kind, custom, cfg.playlists.name_format, cfg.playlists.replace, today);
    // the download folder keeps the default name, so renaming a playlist doesn't move files
    let folder_name = playlist_name(kind, "", cfg.playlists.name_format, cfg.playlists.replace, today);
    let root = PathBuf::from(cfg.download.dir.trim());
    let dir = if cfg.download.use_subdirectory { root.join(dir_safe(&folder_name)) } else { root };
    let mut res = PlaylistResult { kind: kind.to_string(), name: name.clone(), ..Default::default() };

    ctx.stage(format!("{label}: fetching recommendations"));
    ctx.progress(0, 0);
    let (lb_title, mut tracks) = ListenBrainz::new(cfg).tracks_for(kind, ctx)?;
    res.total = tracks.len();
    ctx.info(format!("{label}: {} tracks in \"{lb_title}\"", tracks.len()));
    ctx.check()?;

    ctx.stage(format!("{label}: connecting to your server"));
    let server = Subsonic::new(&cfg.server);
    let version = server.ping()?;
    ctx.debug(format!("connected to {version}"));

    // remove last run's files first (the current tracks' files stay): a failure here is not fatal
    let mut library_changed = false;
    if cfg.download.clean_downloads {
        if !cfg.cleaning_active() {
            ctx.warn("Cleaning previous downloads needs one folder per playlist and \"replace last week's playlist\"; skipping it");
        } else {
            ctx.stage(format!("{label}: cleaning previous downloads"));
            match cleanup::clean_previous_downloads(cfg, &server, &tracks, &dir, &name, ctx) {
                Ok(o) => {
                    ctx.info(format!("Cleaned {}: {} removed, {} moved to the keepers folder, {} of this run left in place, {} not touched", dir.display(), o.deleted, o.moved, o.left, o.kept));
                    (res.cleaned, res.keepers_moved, library_changed) = (o.deleted, o.moved, o.changed());
                }
                Err(e) if e.downcast_ref::<Cancelled>().is_some() => return Err(e),
                Err(e) => ctx.warn(format!("Skipped cleaning previous downloads: {e:#}")),
            }
        }
        ctx.check()?;
    }

    ctx.stage(format!("{label}: checking your library"));
    check_tracks(&server, &mut tracks, cfg.server.match_score, ctx)?;
    res.already_in_library = tracks.iter().filter(|t| t.present).count();
    ctx.info(format!("{label}: {} of {} already in your library", res.already_in_library, tracks.len()));

    // download what's missing
    let mut missing: Vec<usize> = tracks.iter().enumerate().filter(|(_, t)| !t.present).map(|(i, _)| i).collect();
    // Fresh Releases come with MusicBrainz data already. The studio check comes before the download
    // limit, so that skipped tracks don't use it up.
    if kind != "fresh-releases" && cfg.listenbrainz.studio_only && !missing.is_empty() {
        enrich_missing(cfg, &label, &mut tracks, &missing, ctx)?;
        res.not_studio = drop_non_studio(&tracks, &mut missing, ctx);
    }
    let limit = cfg.download.max_downloads_per_run as usize;
    if limit > 0 && missing.len() > limit {
        res.deferred = missing.len() - limit;
        missing.truncate(limit);
        ctx.info(format!("Download limit of {limit} reached; {} track(s) wait for the next run", res.deferred));
    }
    if kind != "fresh-releases" && !cfg.listenbrainz.studio_only && cfg.listenbrainz.enrich_track_metadata && !missing.is_empty() {
        enrich_missing(cfg, &label, &mut tracks, &missing, ctx)?;
    }
    if !missing.is_empty() {
        ctx.stage(format!("{label}: downloading {} tracks", missing.len()));
        let (ok, failed) = download_tracks(cfg, &mut tracks, &missing, &dir, ctx)?;
        res.downloaded = ok;
        res.download_failed = failed;
        if ok == 0 && res.already_in_library == 0 {
            bail!("couldn't download any of the {} tracks (see the log for the reasons)", missing.len());
        }
    }
    ctx.check()?;

    // let the server see the new files
    if library_changed {
        // cleanup removed files: matches made before the rescan may point at songs that are gone now
        for t in tracks.iter_mut().filter(|t| t.file.is_empty()) {
            t.present = false;
            t.library_id.clear();
        }
    }
    if res.downloaded > 0 || library_changed {
        refresh_and_recheck(cfg, &server, &mut tracks, ctx, res.downloaded > 0)?;
    }

    // the playlist
    ctx.stage(format!("{label}: saving playlist"));
    let mut ids: Vec<String> = vec![];
    for t in tracks.iter().filter(|t| t.present) {
        if !ids.contains(&t.library_id) {
            ids.push(t.library_id.clone());
        }
    }
    for t in tracks.iter().filter(|t| !t.present && !t.file.is_empty()) {
        ctx.warn(format!("\"{}\" was downloaded but the server hasn't indexed it yet; leaving it out of the playlist", t.title));
    }
    if ids.is_empty() {
        bail!("none of the tracks are in your library, so there is nothing to put in a playlist");
    }
    let existing = server.find_playlist(&name)?;
    let id = server.save_playlist(existing.as_deref(), &name, &ids)?;
    let comment = format!("Created for {} by Explr, using ListenBrainz recommendations.", cfg.listenbrainz.user.trim());
    if let Err(e) = server.update_playlist(&id, &comment, cfg.server.public_playlist) {
        ctx.warn(format!("Playlist saved, but updating its description failed: {e:#}"));
    }
    res.in_playlist = ids.len();
    ctx.info(format!("{label}: playlist \"{name}\" now has {} tracks", ids.len()));
    Ok(res)
}

/// Files go to `Artist/Album/Title-Artist.ext` unless a template is set: one folder per album, so
/// each album can have its own cover file.
pub const DB_DEFAULT_TEMPLATE: &str = "{{Artist}}/{{Album}}/{{File}}";

/// The database flavour of [`run_playlist`]. There is no server to ask or to tell: the library is
/// read from a player's database (the Explr library schema), and the "playlist" is the dated folder
/// of new downloads at the root of a folder the player watches. Earlier runs' tracks are removed
/// when cleaning is on, except the ones you rated or favorited; everything ever downloaded is
/// remembered and never fetched again.
fn run_playlist_database(cfg: &Config, kind: &str, ctx: &Ctx) -> Result<PlaylistResult> {
    let label = kind_label(kind).to_string();
    let today = Local::now().date_naive();
    let custom = cfg.playlists.custom_names.get(kind).map(String::as_str).unwrap_or("");
    // one dated folder per run, named like the playlist so the player can recognise it
    let name = playlist_name(kind, custom, cfg.playlists.name_format, false, today);
    let folder_name = playlist_name(kind, "", cfg.playlists.name_format, false, today);
    let dir = PathBuf::from(cfg.download.dir.trim()).join(dir_safe(&folder_name));
    let mut res = PlaylistResult { kind: kind.to_string(), name: name.clone(), ..Default::default() };

    let mut dl_cfg = cfg.clone();
    if dl_cfg.download.path_template.trim().is_empty() {
        dl_cfg.download.path_template = DB_DEFAULT_TEMPLATE.to_string();
    }

    ctx.stage(format!("{label}: fetching recommendations"));
    ctx.progress(0, 0);
    let (lb_title, mut tracks) = ListenBrainz::new(cfg).tracks_for(kind, ctx)?;
    res.total = tracks.len();
    ctx.info(format!("{label}: {} tracks in \"{lb_title}\"", tracks.len()));
    ctx.check()?;

    ctx.stage(format!("{label}: checking your library"));
    let db = library_db::resolve_db(&cfg.library.database, &cfg.library.database_search)?;
    let library = DbLibrary::open(&db)?;

    // remove earlier runs' tracks (this run's files stay), except songs you rated or favorited:
    // a failure here is not fatal
    if cfg.download.clean_downloads {
        ctx.stage(format!("{label}: cleaning earlier downloads"));
        match cleanup::clean_previous_database(cfg, kind, &tracks, &dir, &library.keeper_songs(), ctx) {
            Ok(o) => {
                ctx.info(format!("Cleaned earlier {label} folders: {} removed, {} moved to the keepers folder, {} of this run left in place, {} not touched", o.deleted, o.moved, o.left, o.kept));
                (res.cleaned, res.keepers_moved) = (o.deleted, o.moved);
            }
            Err(e) if e.downcast_ref::<Cancelled>().is_some() => return Err(e),
            Err(e) => ctx.warn(format!("Skipped cleaning earlier downloads: {e:#}")),
        }
        ctx.check()?;
    }

    ctx.info(format!("{label}: the library has {} tracks ({})", library.len(), db.display()));
    let mut history = History::load();
    for t in tracks.iter_mut() {
        if let Some(song) = library.find(t, cfg.server.match_score) {
            ctx.debug(format!("\"{}\" is in the library as \"{}\" by {}", t.title, song.title, song.artist));
            t.present = true;
            t.library_id = song.id.clone();
            t.library_path = song.path.clone();
        } else if history.knows(t) {
            // downloaded in an earlier run and since gone from the library: the user doesn't want it
            ctx.debug(format!("\"{}\" was downloaded before and is no longer in the library, skipping it", t.title));
            t.remembered = true;
        }
    }
    res.already_in_library = tracks.iter().filter(|t| t.present).count();
    res.remembered = tracks.iter().filter(|t| t.remembered).count();
    ctx.info(format!("{label}: {} already in your library, {} seen in earlier runs", res.already_in_library, res.remembered));

    let mut missing: Vec<usize> = tracks.iter().enumerate().filter(|(_, t)| !t.present && !t.remembered).map(|(i, _)| i).collect();
    // The playlist already carries the recording, artist and release IDs, and those are tagged. The
    // MusicBrainz lookup (the other IDs, track numbers, genres...) is optional, except for the
    // studio check, which needs it before the download limit so that skipped tracks don't use it up.
    // Fresh releases come from MusicBrainz with everything already.
    let lookup = kind != "fresh-releases";
    if lookup && cfg.listenbrainz.studio_only && !missing.is_empty() {
        enrich_missing(cfg, &label, &mut tracks, &missing, ctx)?;
        res.not_studio = drop_non_studio(&tracks, &mut missing, ctx);
    }
    let limit = cfg.download.max_downloads_per_run as usize;
    if limit > 0 && missing.len() > limit {
        res.deferred = missing.len() - limit;
        missing.truncate(limit);
        ctx.info(format!("Download limit of {limit} reached; {} track(s) wait for the next run", res.deferred));
    }
    if lookup && !cfg.listenbrainz.studio_only && cfg.listenbrainz.enrich_track_metadata && !missing.is_empty() {
        enrich_missing(cfg, &label, &mut tracks, &missing, ctx)?;
    }
    if !missing.is_empty() {
        ctx.stage(format!("{label}: downloading {} tracks", missing.len()));
        let (ok, failed) = download_tracks(&dl_cfg, &mut tracks, &missing, &dir, ctx)?;
        res.downloaded = ok;
        res.download_failed = failed;
        // remember them right away, whatever happens next
        for &i in &missing {
            if !tracks[i].file.is_empty() {
                history.record(&tracks[i], kind);
            }
        }
        if let Err(e) = history.save() {
            ctx.warn(format!("Couldn't save the download history: {e:#}"));
        }
        if ok == 0 && res.already_in_library == 0 {
            bail!("couldn't download any of the {} tracks (see the log for the reasons)", missing.len());
        }
    } else if res.already_in_library == 0 {
        ctx.info(format!("{label}: nothing new to download"));
    }
    ctx.check()?;

    if cfg.download.cover_file && dl_cfg.download.path_template.contains("{{Album") {
        save_covers(cfg, &tracks, &missing, &dir, ctx);
    }

    // the folder holds only what is new; the rest is in the library already
    res.in_playlist = tracks.iter().filter(|t| !t.file.is_empty()).count();
    Ok(res)
}

/// Looks up MusicBrainz details (tags, release, IDs, release type) for `todo`. A failed lookup is
/// not fatal; the tracks just keep what they have.
fn enrich_missing(cfg: &Config, label: &str, tracks: &mut [Track], todo: &[usize], ctx: &Ctx) -> Result<()> {
    ctx.stage(format!("{label}: looking up MusicBrainz details"));
    match ListenBrainz::new(cfg).enrich_tracks(tracks, todo, ctx) {
        Ok(n) => ctx.info(format!("{label}: added details to {n} of {} tracks", todo.len())),
        Err(e) if e.downcast_ref::<Cancelled>().is_some() => return Err(e),
        Err(e) => ctx.warn(format!("Couldn't add track metadata, continuing without it: {e:#}")),
    }
    Ok(())
}

/// "Studio releases only": removes from `missing` the tracks MusicBrainz doesn't list on a studio
/// album or single, and those it couldn't check (they are looked at again next run). Returns how
/// many were removed.
fn drop_non_studio(tracks: &[Track], missing: &mut Vec<usize>, ctx: &Ctx) -> usize {
    let before = missing.len();
    missing.retain(|&i| match tracks[i].studio {
        Some(true) => true,
        Some(false) => {
            ctx.info(format!("Skipping \"{}\" by {}: not on a studio album or single", tracks[i].title, tracks[i].artist));
            false
        }
        None => {
            ctx.info(format!("Skipping \"{}\" by {}: couldn't check its releases on MusicBrainz", tracks[i].title, tracks[i].artist));
            false
        }
    });
    before - missing.len()
}

/// Saves each downloaded album's cover next to its tracks (once per album folder).
fn save_covers(cfg: &Config, tracks: &[Track], todo: &[usize], dir: &Path, ctx: &Ctx) {
    let ffmpeg = crate::tools::find("ffmpeg", &cfg.download.ffmpeg_path);
    let client = crate::http::client(30);
    let mut fetched: std::collections::HashMap<String, Option<Vec<u8>>> = std::collections::HashMap::new();
    for &i in todo {
        let t = &tracks[i];
        if t.file.is_empty() || t.album.is_empty() || t.cover_url.is_empty() || t.rel_path.is_empty() {
            continue;
        }
        let Some(album_dir) = dir.join(&t.rel_path).parent().map(Path::to_path_buf) else { continue };
        if cover::has_cover(&album_dir) {
            continue;
        }
        let data = fetched
            .entry(t.cover_url.clone())
            .or_insert_with(|| crate::http::send_with_retry(|| client.get(&t.cover_url)).and_then(|r| Ok(r.bytes()?.to_vec())).ok())
            .clone();
        match data {
            Some(bytes) => {
                if let Err(e) = cover::save(&album_dir, &bytes, ffmpeg.as_deref()) {
                    ctx.warn(format!("Couldn't save the cover of \"{}\": {e:#}", t.album));
                }
            }
            None => ctx.warn(format!("No cover art for \"{}\"", t.album)),
        }
    }
}

/// Sleeps for `delay`. Returns false, early, if the run is cancelled.
fn pause(delay: Duration, ctx: &Ctx) -> bool {
    let start = Instant::now();
    while !ctx.cancelled() {
        let left = delay.saturating_sub(start.elapsed());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
    false
}

/// Downloads the tracks in `todo`. The ones that fail are tried again, up to `download.retries`
/// times, after all the others have had their turn and `download.retry_delay_secs` have passed.
/// Returns how many succeeded and how many failed.
fn download_tracks(cfg: &Config, tracks: &mut [Track], todo: &[usize], dir: &Path, ctx: &Ctx) -> Result<(usize, usize)> {
    let yt = Youtube::new(&cfg.download)?;
    let work = cache_dir().join("downloads");
    std::fs::create_dir_all(&work)?;
    let slots: Vec<Mutex<Track>> = todo.iter().map(|&i| Mutex::new(tracks[i].clone())).collect();
    let (done, ok) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let gate = Mutex::new(Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or_else(Instant::now));
    let tries = cfg.download.retries.min(10) + 1;
    let delay = Duration::from_secs(cfg.download.retry_delay_secs.min(3600));
    let mut pending: Vec<usize> = (0..slots.len()).collect();
    ctx.progress(0, slots.len());

    for attempt in 1..=tries {
        if attempt > 1 {
            ctx.info(format!("Waiting {}s before retrying {} failed download(s)", delay.as_secs(), pending.len()));
            ctx.stage(format!("Waiting {}s before retrying {} failed download(s)", delay.as_secs(), pending.len()));
            if !pause(delay, ctx) {
                break;
            }
            ctx.stage(format!("Retrying {} failed download(s), try {attempt} of {tries}", pending.len()));
        }
        let next = AtomicUsize::new(0);
        let failed = Mutex::new(vec![]);
        let workers = cfg.download.parallel.clamp(1, 8).min(pending.len());

        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    if ctx.cancelled() {
                        break;
                    }
                    let Some(&i) = pending.get(next.fetch_add(1, Ordering::SeqCst)) else { break };
                    {
                        // be polite to YouTube: start at most one track per second across all workers
                        let mut last = gate.lock().unwrap();
                        let wait = Duration::from_secs(1).saturating_sub(last.elapsed());
                        if !wait.is_zero() {
                            std::thread::sleep(wait);
                        }
                        *last = Instant::now();
                    }
                    let mut t = slots[i].lock().unwrap().clone();
                    let result = yt.find_video(&t, ctx).and_then(|id| {
                        t.video_id = id;
                        yt.download(&mut t, dir, &work, ctx)
                    });
                    let mut finished = true;
                    match result {
                        Ok(()) => {
                            ok.fetch_add(1, Ordering::SeqCst);
                            ctx.info(format!("Downloaded: {} — {}", t.title, t.artist));
                        }
                        Err(e) if e.downcast_ref::<Cancelled>().is_some() => break,
                        Err(e) => {
                            t.file.clear();
                            if attempt < tries {
                                finished = false;
                                failed.lock().unwrap().push(i);
                                ctx.warn(format!("Failed {} — {} (try {attempt} of {tries}): {e:#}", t.title, t.artist));
                            } else {
                                ctx.warn(format!("Skipped {} — {}: {e:#}", t.title, t.artist));
                            }
                        }
                    }
                    *slots[i].lock().unwrap() = t;
                    if finished {
                        ctx.progress(done.fetch_add(1, Ordering::SeqCst) + 1, slots.len());
                    }
                });
            }
        });

        pending = failed.into_inner().unwrap();
        pending.sort_unstable(); // retry in the original order
        if pending.is_empty() || ctx.cancelled() {
            break;
        }
    }
    // all workers are done: now it is safe to drop the folders failed downloads left empty
    yt.prune_failed_dirs(dir);
    for (k, &i) in todo.iter().enumerate() {
        tracks[i] = slots[k].lock().unwrap().clone();
    }
    // before the cancel check: what did get downloaded counts
    forget_downloaded(tracks, todo);
    ctx.check()?;
    let ok = ok.load(Ordering::SeqCst);
    Ok((ok, todo.len() - ok))
}

/// Triggers a library scan, waits for it, then looks the new files up (retrying a few times:
/// some servers need a moment after the scan to make new songs searchable).
fn refresh_and_recheck(cfg: &Config, server: &Subsonic, tracks: &mut [Track], ctx: &Ctx, downloaded: bool) -> Result<()> {
    ctx.stage("Updating your library");
    ctx.progress(0, 0);
    let admin = Subsonic::admin(&cfg.server);
    let scanner = admin.as_ref().unwrap_or(server);
    match scanner.start_scan() {
        Ok(()) => {
            if !scanner.wait_for_scan(Duration::from_secs(cfg.server.scan_timeout_minutes.max(1) * 60), ctx) {
                ctx.warn("The library scan didn't report completion in time; checking anyway");
            }
        }
        Err(e) => {
            ctx.warn(format!("Couldn't start a library scan ({e:#}). If the server doesn't rescan by itself, set an admin account in Settings"));
            if downloaded {
                std::thread::sleep(Duration::from_secs(20)); // give the server's own scan time to find the new files
            }
        }
    }
    for round in 0..4 {
        ctx.check()?;
        check_tracks(server, tracks, cfg.server.match_score, ctx)?;
        if tracks.iter().all(|t| t.present || t.file.is_empty()) {
            return Ok(());
        }
        if round < 3 {
            ctx.debug("Some downloaded tracks aren't searchable yet, waiting 10s");
            for _ in 0..10 {
                ctx.check()?;
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trigger {
    Scheduled,
    /// All enabled playlists, started by the user.
    ManualAll,
    /// A single playlist, started by the user.
    ManualOne,
}

impl Trigger {
    fn name(self) -> &'static str {
        if self == Trigger::Scheduled {
            "scheduled"
        } else {
            "manual"
        }
    }
}

/// Runs the given playlists one after another, records the outcome in the state file.
pub fn run_all(cfg: &Config, kinds: &[String], trigger: Trigger, ctx: &Ctx) -> RunRecord {
    let started = Utc::now();
    let mut results = vec![];
    let mut error = None;
    for (n, kind) in kinds.iter().enumerate() {
        if kinds.len() > 1 {
            ctx.info(format!("— Playlist {} of {}: {} —", n + 1, kinds.len(), kind_label(kind)));
        }
        match run_playlist(cfg, kind, ctx) {
            Ok(r) => {
                ctx.info(r.summary());
                results.push(r);
            }
            Err(e) if e.downcast_ref::<Cancelled>().is_some() => {
                error = Some("cancelled".to_string());
                break;
            }
            Err(e) => {
                ctx.error(format!("{}: {e:#}", kind_label(kind)));
                results.push(PlaylistResult { kind: kind.clone(), name: kind_label(kind).into(), error: Some(format!("{e:#}")), ..Default::default() });
            }
        }
    }
    let ok = error.is_none() && !results.is_empty() && results.iter().all(|r| r.error.is_none());
    let record = RunRecord { started, finished: Utc::now(), trigger: trigger.name().into(), ok, playlists: results, error };
    let mut st = State::load();
    st.push_history(record.clone());
    if ok && trigger != Trigger::ManualOne {
        st.last_success = Some(record.finished);
    }
    if let Err(e) = st.save() {
        ctx.warn(format!("Couldn't save run history: {e:#}"));
    }
    record
}

/// Any HTTP response at all counts as "online"; connection errors don't.
fn wait_until_online(cfg: &Config, ctx: &Ctx, max: Duration) {
    let client = crate::http::client(8);
    let mut targets = vec!["https://api.listenbrainz.org/1/".to_string()];
    if cfg.library.backend == LibraryBackend::Subsonic {
        targets.push(format!("{}/rest/ping", cfg.server.url.trim().trim_end_matches('/')));
    }
    let start = Instant::now();
    loop {
        let missing: Vec<&String> = targets.iter().filter(|u| client.get(u.as_str()).send().is_err()).collect();
        if missing.is_empty() {
            return;
        }
        if start.elapsed() > max || ctx.cancelled() {
            ctx.warn(format!("Still can't reach {} — trying anyway", missing.iter().map(|u| crate::http::redact(u)).collect::<Vec<_>>().join(", ")));
            return;
        }
        ctx.info("Waiting for the network (a Mac that just woke up may need a moment)…");
        std::thread::sleep(Duration::from_secs(15));
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScheduledOutcome {
    NotDue(String),
    AlreadyRunning,
    Ran { ok: bool },
}

/// Entry point for `explr --scheduled` (started by launchd). `force` skips the due-check.
pub fn scheduled(ctx: &Ctx, force: bool) -> Result<ScheduledOutcome> {
    let cfg = Config::load()?;
    let problems = cfg.problems();
    if !problems.is_empty() {
        bail!("not configured: {}", problems.join("; "));
    }
    let mut state = State::load();
    let slot = match schedule::is_due(&state, Local::now(), &cfg.schedule) {
        Due::Yes(slot) => Some(slot),
        Due::No(reason) if !force => {
            ctx.info(format!("Nothing to do: {reason}"));
            return Ok(ScheduledOutcome::NotDue(reason));
        }
        Due::No(_) => None,
    };
    let Some(_lock) = RunLock::try_acquire()? else {
        ctx.info("Another Explr run is already in progress");
        return Ok(ScheduledOutcome::AlreadyRunning);
    };
    if let Some(slot) = slot {
        let key = slot.to_rfc3339();
        state.attempts = if state.slot == key { state.attempts + 1 } else { 1 };
        state.slot = key;
        state.save()?;
        ctx.info(format!("Starting scheduled run (attempt {} for this week's slot)", state.attempts));
    } else {
        ctx.info("Starting forced run");
    }
    let _awake = KeepAwake::new();
    wait_until_online(&cfg, ctx, Duration::from_secs(300));
    let record = run_all(&cfg, &cfg.playlists.enabled, Trigger::Scheduled, ctx);
    if cfg.notify {
        let body = if record.ok { record.summary() } else { format!("Run failed: {}", record.summary().lines().next().unwrap_or("see the log")) };
        notify("Explr", &body);
    }
    if !record.ok {
        return Err(anyhow!("run failed: {}", record.summary().replace('\n', "; ")));
    }
    Ok(ScheduledOutcome::Ran { ok: true })
}

/// Quick connectivity check used by the Settings screen.
pub fn test_connections(cfg: &Config) -> Vec<(String, Result<String>)> {
    let library = match cfg.library.backend {
        LibraryBackend::Subsonic => ("Music server".to_string(), Subsonic::new(&cfg.server).ping()),
        LibraryBackend::Database => ("Library database".to_string(), library_db::check(&cfg.library.database, &cfg.library.database_search)),
    };
    vec![("ListenBrainz".into(), ListenBrainz::new(cfg).check_user()), library]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::LibraryBackend;
    use crate::state::State;
    use crate::subsonic::mock;
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::sync::Arc;


    const FAKE_YTDLP: &str = r#"#!/bin/bash
last="${@: -1}"
case "$last" in
  ytsearch5:*) echo '{"id":"FAKEVID001","title":"A fine song","channel":"Someone - Topic"}'; exit 0;;
esac
out=""; prev=""
for a in "$@"; do [ "$prev" = "-o" ] && out="$a"; prev="$a"; done
out="${out//%(ext)s/m4a}"
exec ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=440:duration=1" -c:a aac "$out"
"#;

    fn lb_track(title: &str, artist: &str, album: &str, mbid: &str) -> Value {
        json!({"album": album, "creator": artist, "duration": 120000, "title": title,
               "identifier": [format!("https://musicbrainz.org/recording/{mbid}")], "extension": {}})
    }

    #[test]
    fn full_run_against_mock_services() {
        let _env = crate::env_lock();
        let tmp = std::env::temp_dir().join(format!("explr-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("EXPLR_HOME", tmp.join("home"));
        let music = tmp.join("music");

        // --- mock ListenBrainz
        let lb = mock::serve(|path, _| match path {
            "/user/bob/playlists/createdfor" => json!({"count": 1, "offset": 0, "playlist_count": 1, "playlists": [
                {"playlist": {"date": "2026-11-23T00:00:00+00:00", "identifier": "https://listenbrainz.org/playlist/abc",
                  "extension": {"https://musicbrainz.org/doc/jspf#playlist": {"additional_metadata": {"algorithm_metadata": {"source_patch": "weekly-exploration"}}}}}}]}).to_string(),
            "/playlist/abc" => json!({"playlist": {"title": "Weekly Exploration for bob", "track": [
                lb_track("Already Here", "Band A", "Alb A", "m1"),
                lb_track("Song Two", "Band B", "Alb B", "m2"),
                lb_track("Song Three", "Band C", "Alb C", "m3")]}}).to_string(),
            _ => "{}".into(),
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);

        // --- mock Navidrome: a library that grows when "scanned"
        let library: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![
            json!({"id": "lib1", "title": "Already Here", "artist": "Band A", "album": "Alb A", "path": "Elsewhere/Already.mp3", "duration": 120, "musicBrainzId": "m1"}),
        ]));
        let created: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(vec![]));
        let (lib, made, scan_dir) = (library.clone(), created.clone(), music.join("Weekly-Exploration"));
        let server = mock::serve(move |path, query| {
            let url = reqwest::Url::parse(&format!("http://x{path}?{query}")).unwrap();
            let ok = |extra: Value| {
                let mut v = json!({"status": "ok"});
                v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                json!({"subsonic-response": v}).to_string()
            };
            match path {
                "/rest/ping" => ok(json!({"version": "1.16.1", "type": "navidrome", "serverVersion": "test"})),
                "/rest/search3" => ok(json!({"searchResult3": {"song": *lib.lock().unwrap()}})),
                "/rest/startScan" => {
                    let mut lib = lib.lock().unwrap();
                    if let Ok(rd) = std::fs::read_dir(&scan_dir) {
                        for e in rd.flatten() {
                            let file = e.file_name().to_string_lossy().into_owned();
                            if file.starts_with('.') || lib.iter().any(|s| s["path"].as_str().is_some_and(|p| p.ends_with(&file))) {
                                continue;
                            }
                            let stem = file.rsplit_once('.').unwrap().0;
                            let (t, a) = stem.rsplit_once('-').unwrap();
                            let n = lib.len();
                            lib.push(json!({"id": format!("new{n}"), "title": t.replace('_', " "), "artist": a.replace('_', " "), "album": "", "path": format!("Explr/Weekly-Exploration/{file}"), "duration": 1}));
                        }
                    }
                    ok(json!({}))
                }
                "/rest/getScanStatus" => ok(json!({"scanStatus": {"scanning": false}})),
                "/rest/getPlaylists" => {
                    let has = !made.lock().unwrap().is_empty();
                    ok(json!({"playlists": {"playlist": if has { vec![json!({"id": "pl1", "name": "Weekly-Exploration", "owner": "bob"})] } else { vec![] }}}))
                }
                "/rest/createPlaylist" => {
                    made.lock().unwrap().push(url.query_pairs().filter(|(k, _)| k == "songId").map(|(_, v)| v.into_owned()).collect());
                    ok(json!({"playlist": {"id": "pl1"}}))
                }
                "/rest/updatePlaylist" => ok(json!({})),
                _ => json!({"subsonic-response": {"status": "failed", "error": {"code": 70, "message": "unknown"}}}).to_string(),
            }
        });

        // --- fake yt-dlp (real ffmpeg makes the audio)
        let ytdlp = tmp.join("yt-dlp");
        std::fs::write(&ytdlp, FAKE_YTDLP).unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.server.url = server.url.clone();
        cfg.server.user = "bob".into();
        cfg.server.password = "pw".into();
        cfg.download.dir = music.to_string_lossy().into_owned();
        cfg.download.extension = "m4a".into();
        cfg.download.ytdlp_path = ytdlp.to_string_lossy().into_owned();
        cfg.download.parallel = 2;
        assert!(cfg.problems().is_empty());

        // first run: 1 track already in the library, 2 get downloaded
        let ctx = Ctx::new(|e| {
            if let crate::events::Event::Log(l, m) = e {
                eprintln!("[{l:?}] {m}");
            }
        });
        let r = run_playlist(&cfg, "weekly-exploration", &ctx).expect("first run");
        assert_eq!((r.total, r.already_in_library, r.downloaded, r.download_failed, r.in_playlist), (3, 1, 2, 0, 3), "{r:?}");
        assert_eq!(r.name, "Weekly-Exploration");

        let file = music.join("Weekly-Exploration/Song_Two-Band_B.m4a");
        assert!(file.is_file(), "missing {}", file.display());
        let out = Command::new("ffprobe").args(["-v", "error", "-show_entries", "format_tags=title,artist,album", "-of", "default=nw=1"]).arg(&file).output().unwrap();
        let tags = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(tags.contains("title=Song Two") && tags.contains("artist=Band B") && tags.contains("album=Alb B"), "{tags}");
        // no partial files left behind
        assert!(std::fs::read_dir(music.join("Weekly-Exploration")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains("partial")));
        assert_eq!(created.lock().unwrap().len(), 1);
        let ids = created.lock().unwrap()[0].clone();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], "lib1");

        // second run (through run_all): everything is in the library now, nothing downloaded, playlist replaced in place
        let rec = run_all(&cfg, &["weekly-exploration".to_string()], Trigger::ManualAll, &ctx);
        assert!(rec.ok, "{rec:?}");
        assert_eq!((rec.playlists[0].downloaded, rec.playlists[0].already_in_library, rec.playlists[0].in_playlist), (0, 3, 3));
        assert_eq!(created.lock().unwrap().len(), 2);
        let st = State::load();
        assert!(st.last_success.is_some());
        assert_eq!(st.history.len(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Database mode: the library database says what is owned, new tracks land in a dated folder
    /// (one folder per album), and a deleted download is never fetched again.
    #[test]
    fn database_library_end_to_end() {
        let (Some(sqlite), Some(_)) = (crate::tools::find("sqlite3", ""), crate::tools::find("ffmpeg", "")) else { return };
        let _env = crate::env_lock();
        let tmp = std::env::temp_dir().join(format!("explr-e2e-database-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("EXPLR_HOME", tmp.join("home"));
        let music = tmp.join("music");

        let lb = mock::serve(|path, _| match path {
            "/user/bob/playlists/createdfor" => json!({"count": 1, "offset": 0, "playlist_count": 1, "playlists": [
                {"playlist": {"date": "2026-11-23T00:00:00+00:00", "identifier": "https://listenbrainz.org/playlist/abc",
                  "extension": {"https://musicbrainz.org/doc/jspf#playlist": {"additional_metadata": {"algorithm_metadata": {"source_patch": "weekly-exploration"}}}}}}]}).to_string(),
            "/playlist/abc" => json!({"playlist": {"title": "Weekly Exploration for bob", "track": [
                lb_track("Already Here", "Band A", "Alb A", "m1"),
                lb_track("Song Two", "Band B", "Alb B", "m2"),
                lb_track("Song Three", "Band C", "Alb C", "m3")]}}).to_string(),
            _ => "{}".into(),
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);
        let mb = mock::serve(|path, _| match path {
            "/recording/m2" => json!({"releases": [{"id": "rel-2", "status": "Official", "country": "US", "release-group": {"id": "rg-2", "primary-type": "Album"},
                "artist-credit": [{"artist": {"id": "aa-2", "sort-name": "B, Band"}}],
                "media": [{"position": 1, "format": "CD", "track-count": 10, "tracks": [{"id": "tr-2", "position": 3}]}]}]})
            .to_string(),
            _ => "not found".into(),
        });
        std::env::set_var("EXPLR_MUSICBRAINZ_API", &mb.url);

        // a player's database with the view Explr reads
        let db = tmp.join("library.db");
        let setup = "PRAGMA journal_mode=WAL; \
            CREATE TABLE tracks (id INTEGER PRIMARY KEY, title TEXT, artist TEXT, album_artist TEXT, album TEXT, path TEXT, duration REAL, is_duplicate INTEGER DEFAULT 0, extended_metadata TEXT, rating INTEGER, is_favorite INTEGER NOT NULL DEFAULT 0); \
            INSERT INTO tracks (title, artist, album, path, duration, extended_metadata) VALUES ('Already Here','Band A','Alb A','/Music/Elsewhere/Already.mp3',120.0,'{\"musicBrainzTrackId\":\"m1\"}'); \
            CREATE VIEW explr_library AS SELECT id AS track_id, title, artist, album_artist, album, path, duration, json_extract(extended_metadata, '$.musicBrainzTrackId') AS recording_mbid, rating, is_favorite FROM tracks WHERE is_duplicate = 0;";
        assert!(Command::new(sqlite).arg(&db).arg(setup).output().unwrap().status.success());

        // "Song Three" was downloaded in an earlier run and has since been deleted from the library
        let mut history = crate::history::History::default();
        history.record(&Track { title: "Song Three".into(), clean_title: "Song Three".into(), artist: "Band C".into(), main_artist: "Band C".into(), mb_track_id: "m3".into(), ..Default::default() }, "weekly-exploration");
        history.save().unwrap();

        let ytdlp = tmp.join("yt-dlp");
        std::fs::write(&ytdlp, FAKE_YTDLP).unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.library.backend = LibraryBackend::Database;
        cfg.listenbrainz.enrich_track_metadata = true;
        cfg.library.database = db.to_string_lossy().into_owned();
        cfg.download.dir = music.to_string_lossy().into_owned();
        cfg.download.extension = "m4a".into();
        cfg.download.ytdlp_path = ytdlp.to_string_lossy().into_owned();
        cfg.download.parallel = 2;
        assert!(cfg.problems().is_empty(), "{:?}", cfg.problems());

        let ctx = Ctx::new(|e| {
            if let crate::events::Event::Log(l, m) = e {
                eprintln!("[{l:?}] {m}");
            }
        });
        let r = run_playlist(&cfg, "weekly-exploration", &ctx).expect("first run");
        assert_eq!((r.total, r.already_in_library, r.remembered, r.downloaded, r.download_failed, r.in_playlist), (3, 1, 1, 1, 0, 1), "{r:?}");

        // a dated folder, one folder per artist and album
        let folder = playlist_name("weekly-exploration", "", crate::config::NameFormat::Week, false, Local::now().date_naive());
        assert!(folder.starts_with("Weekly-Exploration-"), "{folder}");
        let file = music.join(&folder).join("Band B/Alb B/Song_Two-Band_B.m4a");
        assert!(file.is_file(), "missing {}", file.display());
        assert!(!music.join(&folder).join("Band C").exists(), "a remembered track must not come back");

        // the MusicBrainz IDs were fetched and tagged the way Picard does
        use lofty::file::TaggedFileExt;
        let tagged = lofty::probe::Probe::open(&file).unwrap().guess_file_type().unwrap().read().unwrap();
        let tag = tagged.primary_tag().expect("tags");
        let id = |k: lofty::tag::ItemKey| tag.get_string(&k).map(str::to_string);
        assert_eq!(id(lofty::tag::ItemKey::MusicBrainzRecordingId).as_deref(), Some("m2"));
        assert_eq!(id(lofty::tag::ItemKey::MusicBrainzTrackId).as_deref(), Some("tr-2"));
        assert_eq!(id(lofty::tag::ItemKey::MusicBrainzReleaseId).as_deref(), Some("rel-2"));
        assert_eq!(id(lofty::tag::ItemKey::MusicBrainzReleaseGroupId).as_deref(), Some("rg-2"));
        assert_eq!(id(lofty::tag::ItemKey::MusicBrainzReleaseArtistId).as_deref(), Some("aa-2"));

        // the download is remembered; the library (database) doesn't know it, as if the user deleted it
        let r2 = run_playlist(&cfg, "weekly-exploration", &ctx).expect("second run");
        assert_eq!((r2.already_in_library, r2.remembered, r2.downloaded, r2.in_playlist), (1, 2, 0, 0), "{r2:?}");
        std::env::remove_var("EXPLR_MUSICBRAINZ_API");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// "Studio albums and singles only": a recording that MusicBrainz only lists on a live album is
    /// skipped, and not remembered.
    #[test]
    fn studio_only_skips_recordings_that_are_only_on_live_releases() {
        let (Some(sqlite), Some(_)) = (crate::tools::find("sqlite3", ""), crate::tools::find("ffmpeg", "")) else { return };
        let _env = crate::env_lock();
        let tmp = std::env::temp_dir().join(format!("explr-e2e-studio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("EXPLR_HOME", tmp.join("home"));
        let music = tmp.join("music");

        let lb = mock::serve(|path, _| match path {
            "/user/bob/playlists/createdfor" => json!({"count": 1, "offset": 0, "playlist_count": 1, "playlists": [
                {"playlist": {"date": "2026-11-23T00:00:00+00:00", "identifier": "https://listenbrainz.org/playlist/abc",
                  "extension": {"https://musicbrainz.org/doc/jspf#playlist": {"additional_metadata": {"algorithm_metadata": {"source_patch": "weekly-exploration"}}}}}}]}).to_string(),
            "/playlist/abc" => json!({"playlist": {"title": "Weekly Exploration for bob", "track": [
                lb_track("Studio Song", "Band A", "Alb A", "m1"),
                lb_track("Live Song", "Band B", "Alb B", "m2")]}}).to_string(),
            _ => "{}".into(),
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);
        let release = |id: &str, title: &str, secondary: Value| {
            json!({"releases": [{"id": id, "title": title, "status": "Official", "country": "US",
                "release-group": {"id": format!("rg-{id}"), "primary-type": "Album", "secondary-types": secondary},
                "artist-credit": [{"artist": {"id": "aa", "sort-name": "A"}}],
                "media": [{"position": 1, "format": "CD", "track-count": 10, "tracks": [{"id": format!("tr-{id}"), "position": 1}]}]}]})
            .to_string()
        };
        let mb = mock::serve(move |path, _| match path {
            "/recording/m1" => release("rel-1", "Alb A", json!([])),
            "/recording/m2" => release("rel-2", "Alb B (Live)", json!(["Live"])),
            _ => "not found".into(),
        });
        std::env::set_var("EXPLR_MUSICBRAINZ_API", &mb.url);

        let db = tmp.join("library.db");
        let setup = "CREATE TABLE explr_library (track_id INTEGER, title TEXT, artist TEXT, album_artist TEXT, album TEXT, path TEXT, duration REAL, recording_mbid TEXT, rating INTEGER, is_favorite INTEGER);";
        assert!(Command::new(sqlite).arg(&db).arg(setup).output().unwrap().status.success());

        let ytdlp = tmp.join("yt-dlp");
        std::fs::write(&ytdlp, FAKE_YTDLP).unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.listenbrainz.studio_only = true;
        cfg.library.backend = LibraryBackend::Database;
        cfg.library.database = db.to_string_lossy().into_owned();
        cfg.download.dir = music.to_string_lossy().into_owned();
        cfg.download.extension = "m4a".into();
        cfg.download.ytdlp_path = ytdlp.to_string_lossy().into_owned();
        let ctx = Ctx::new(|_| {});
        let r = run_playlist(&cfg, "weekly-exploration", &ctx).expect("run");
        assert_eq!((r.total, r.downloaded, r.not_studio, r.remembered), (2, 1, 1, 0), "{r:?}");

        let folder = playlist_name("weekly-exploration", "", crate::config::NameFormat::Week, false, Local::now().date_naive());
        assert!(music.join(&folder).join("Band A/Alb A/Studio_Song-Band_A.m4a").is_file());
        assert!(!music.join(&folder).join("Band B").exists());
        let live = Track { title: "Live Song".into(), clean_title: "Live Song".into(), artist: "Band B".into(), main_artist: "Band B".into(), mb_track_id: "m2".into(), ..Default::default() };
        assert!(!crate::history::History::load().knows(&live), "a skipped track must not be remembered");
        std::env::remove_var("EXPLR_MUSICBRAINZ_API");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Database mode with cleaning on: the tracks of earlier runs are deleted, except those the
    /// library database says are rated or favorited (found by their tags, with the real ffprobe).
    #[test]
    fn database_cleanup_keeps_rated_and_favorite_tracks_and_deletes_the_rest() {
        let (Some(sqlite), Some(ffmpeg)) = (crate::tools::find("sqlite3", ""), crate::tools::find("ffmpeg", "")) else { return };
        if crate::tools::find_ffprobe(&ffmpeg).is_none() {
            return;
        }
        let _env = crate::env_lock();
        let tmp = std::env::temp_dir().join(format!("explr-e2e-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("EXPLR_HOME", tmp.join("home"));
        let music = tmp.join("music");

        // an earlier run's folder with three tracks
        let old = music.join("Weekly-Exploration-2026-Week40");
        std::fs::create_dir_all(&old).unwrap();
        for (file, title, artist) in [("rated.mp3", "Rated Song", "Band R"), ("loved.mp3", "Loved Song", "Band L"), ("dropped.mp3", "Dropped Song", "Band D")] {
            let ok = Command::new(&ffmpeg)
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=mono", "-t", "1", "-c:a", "libmp3lame", "-metadata"])
                .arg(format!("title={title}"))
                .arg("-metadata")
                .arg(format!("artist={artist}"))
                .arg(old.join(file))
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                return; // this ffmpeg can't make mp3s
            }
        }

        let lb = mock::serve(|path, _| match path {
            "/user/bob/playlists/createdfor" => json!({"count": 1, "offset": 0, "playlist_count": 1, "playlists": [
                {"playlist": {"date": "2026-11-23T00:00:00+00:00", "identifier": "https://listenbrainz.org/playlist/abc",
                  "extension": {"https://musicbrainz.org/doc/jspf#playlist": {"additional_metadata": {"algorithm_metadata": {"source_patch": "weekly-exploration"}}}}}}]}).to_string(),
            "/playlist/abc" => json!({"playlist": {"title": "Weekly Exploration for bob", "track": [lb_track("New Song", "Band N", "Alb N", "m9")]}}).to_string(),
            _ => "{}".into(),
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);

        // the library database: two of the old tracks are in it, one rated and one favorited
        let db = tmp.join("library.db");
        let setup = "CREATE TABLE explr_library (track_id INTEGER, title TEXT, artist TEXT, album_artist TEXT, album TEXT, path TEXT, duration REAL, recording_mbid TEXT, rating INTEGER, is_favorite INTEGER); \
            INSERT INTO explr_library VALUES (1,'Rated Song','Band R',NULL,'x','/m/rated.mp3',1.0,NULL,4,0); \
            INSERT INTO explr_library VALUES (2,'Loved Song','Band L',NULL,'x','/m/loved.mp3',1.0,NULL,NULL,1); \
            INSERT INTO explr_library VALUES (3,'Dropped Song','Band D',NULL,'x','/m/dropped.mp3',1.0,NULL,0,0);";
        assert!(Command::new(sqlite).arg(&db).arg(setup).output().unwrap().status.success());

        let ytdlp = tmp.join("yt-dlp");
        std::fs::write(&ytdlp, FAKE_YTDLP).unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.library.backend = LibraryBackend::Database;
        cfg.library.database = db.to_string_lossy().into_owned();
        cfg.download.dir = music.to_string_lossy().into_owned();
        cfg.download.extension = "m4a".into();
        cfg.download.ytdlp_path = ytdlp.to_string_lossy().into_owned();
        cfg.download.clean_downloads = true;
        assert!(cfg.cleaning_active());

        let r = run_playlist(&cfg, "weekly-exploration", &Ctx::silent()).expect("run");
        assert_eq!((r.cleaned, r.keepers_moved, r.downloaded), (1, 0, 1), "{r:?}");
        assert!(old.join("rated.mp3").is_file() && old.join("loved.mp3").is_file(), "rated and favorited tracks stay");
        assert!(!old.join("dropped.mp3").exists(), "an unrated track of an earlier run is deleted");

        let folder = playlist_name("weekly-exploration", "", crate::config::NameFormat::Week, false, Local::now().date_naive());
        assert!(music.join(&folder).join("Band N/Alb N/New_Song-Band_N.m4a").is_file(), "this run's download is not touched");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Weekly run #1 downloads into a templated folder structure with enriched tags; run #2 (a new
    /// playlist the next week) cleans up: starred songs are kept, last week's others are removed.
    #[test]
    fn templates_enrichment_and_cleanup_end_to_end() {
        let _env = crate::env_lock();
        let tmp = std::env::temp_dir().join(format!("explr-e2e2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("EXPLR_HOME", tmp.join("home"));
        let music = tmp.join("music");
        let keepers = tmp.join("keepers");
        let week_dir = music.join("Weekly-Exploration");

        // --- mock ListenBrainz + MusicBrainz: the playlist changes between the two runs
        let playlist: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![
            lb_track("Song Two", "Band B", "Alb B", "m2"),
            lb_track("Song Three", "Band C", "Alb C", "m3"),
            lb_track("Song Five", "Band E", "Alb E", "m5"),
        ]));
        let current = playlist.clone();
        // mbid -> (title, artist, album, genre, track number)
        let details = |mbid: &str| match mbid {
            "m2" => ("Song Two", "Band B", "Alb B", "jazz", 5),
            "m3" => ("Song Three", "Band C", "Alb C", "folk", 2),
            "m4" => ("Song Four", "Band D", "Alb D", "punk", 1),
            _ => ("Song Five", "Band E", "Alb E", "soul", 7),
        };
        let lb = mock::serve(move |path, query| match path {
            "/user/bob/playlists/createdfor" => json!({"count": 1, "offset": 0, "playlist_count": 1, "playlists": [
                {"playlist": {"date": "2026-11-23T00:00:00+00:00", "identifier": "https://listenbrainz.org/playlist/abc",
                  "extension": {"https://musicbrainz.org/doc/jspf#playlist": {"additional_metadata": {"algorithm_metadata": {"source_patch": "weekly-exploration"}}}}}}]}).to_string(),
            "/playlist/abc" => json!({"playlist": {"title": "Weekly Exploration for bob", "track": *current.lock().unwrap()}}).to_string(),
            "/metadata/recording/" => {
                let ids = query.split('&').find_map(|p| p.strip_prefix("recording_mbids=")).unwrap_or("");
                let mut out = serde_json::Map::new();
                for id in ids.split(',').filter(|i| !i.is_empty()) {
                    let (title, artist, album, genre, _) = details(id);
                    out.insert(id.to_string(), json!({
                        "tag": {"recording": [{"count": 3, "tag": genre}]},
                        "artist": {"name": artist, "artists": [{"artist_mbid": format!("art-{id}"), "name": artist}]},
                        "recording": {"first_release_date": "2019-03-08", "length": 1000, "name": title},
                        "release": {"name": album, "album_artist_name": artist, "caa_release_mbid": format!("rel-{id}"), "year": 2019}}));
                }
                serde_json::Value::Object(out).to_string()
            }
            _ => "{}".into(),
        });
        let mb = mock::serve(move |path, _| match path.strip_prefix("/recording/") {
            Some(id) => json!({"releases": [{"id": format!("rel-{id}"), "country": "GB", "status": "Official", "release-group": {"id": format!("rg-{id}"), "primary-type": "Album"},
                "media": [{"position": 1, "format": "Digital Media", "track-count": 10, "tracks": [{"id": format!("rt-{id}"), "position": details(id).4}]}]}]}).to_string(),
            None => "{}".into(),
        });
        std::env::set_var("EXPLR_LISTENBRAINZ_API", &lb.url);
        std::env::set_var("EXPLR_MUSICBRAINZ_API", &mb.url);

        // --- mock Navidrome: a scan indexes new files (reading their real tags) and forgets deleted ones
        let library: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
        let created: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(vec![]));
        let (lib, made, scan_root) = (library.clone(), created.clone(), week_dir.clone());
        let server = mock::serve(move |path, query| {
            let url = reqwest::Url::parse(&format!("http://x{path}?{query}")).unwrap();
            let ok = |extra: Value| {
                let mut v = json!({"status": "ok"});
                v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                json!({"subsonic-response": v}).to_string()
            };
            match path {
                "/rest/ping" => ok(json!({"version": "1.16.1", "type": "navidrome", "serverVersion": "test"})),
                "/rest/search3" => ok(json!({"searchResult3": {"song": *lib.lock().unwrap()}})),
                "/rest/startScan" => {
                    let mut lib = lib.lock().unwrap();
                    lib.retain(|s| std::path::Path::new(s["abs"].as_str().unwrap()).exists());
                    let mut stack = vec![scan_root.clone()];
                    while let Some(d) = stack.pop() {
                        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                            let p = e.path();
                            if p.is_dir() {
                                stack.push(p);
                            } else if !e.file_name().to_string_lossy().starts_with('.') && !lib.iter().any(|s| s["abs"].as_str() == p.to_str()) {
                                let out = Command::new("ffprobe").args(["-v", "error", "-show_entries", "format_tags", "-of", "json"]).arg(&p).output().unwrap();
                                let tags: Value = serde_json::from_slice(&out.stdout).unwrap();
                                let t = |k: &str| tags["format"]["tags"][k].as_str().unwrap_or("").to_string();
                                lib.push(json!({"id": format!("id:{}", p.to_string_lossy()), "title": t("title"), "artist": t("artist"), "album": t("album"), "duration": 1,
                                    "musicBrainzId": t("MusicBrainz Track Id"), "abs": p.to_str().unwrap(),
                                    "path": format!("Explr/Weekly-Exploration/{}", p.strip_prefix(&scan_root).unwrap().to_string_lossy())}));
                            }
                        }
                    }
                    ok(json!({}))
                }
                "/rest/getScanStatus" => ok(json!({"scanStatus": {"scanning": false}})),
                "/rest/getStarred2" => ok(json!({"starred2": {"song": [{"id": "x", "title": "Song Two", "artist": "Band B", "musicBrainzId": "m2"}]}})),
                "/rest/getPlaylists" => {
                    let has = !made.lock().unwrap().is_empty();
                    ok(json!({"playlists": {"playlist": if has { vec![json!({"id": "pl1", "name": "Weekly-Exploration", "owner": "bob"})] } else { vec![] }}}))
                }
                "/rest/createPlaylist" => {
                    made.lock().unwrap().push(url.query_pairs().filter(|(k, _)| k == "songId").map(|(_, v)| v.into_owned()).collect());
                    ok(json!({"playlist": {"id": "pl1"}}))
                }
                "/rest/updatePlaylist" => ok(json!({})),
                _ => json!({"subsonic-response": {"status": "failed", "error": {"code": 70, "message": "unknown"}}}).to_string(),
            }
        });

        let ytdlp = tmp.join("yt-dlp");
        std::fs::write(&ytdlp, FAKE_YTDLP).unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.listenbrainz.enrich_track_metadata = true;
        cfg.server.url = server.url.clone();
        cfg.server.user = "bob".into();
        cfg.server.password = "pw".into();
        cfg.download.dir = music.to_string_lossy().into_owned();
        cfg.download.extension = "mp3".into();
        cfg.download.ytdlp_path = ytdlp.to_string_lossy().into_owned();
        cfg.download.parallel = 2;
        cfg.download.path_template = "{{Artist}}/{{Album}}/{{TrackNumber}} - {{TrackName}}.{{ext}}".into();
        cfg.download.clean_downloads = true;
        cfg.download.keepers_dir = keepers.to_string_lossy().into_owned();
        assert!(cfg.problems().is_empty(), "{:?}", cfg.problems());
        assert!(cfg.cleaning_active());
        let ctx = Ctx::new(|e| {
            if let crate::events::Event::Log(l, m) = e {
                eprintln!("[{l:?}] {m}");
            }
        });

        // ---- run 1: nothing to clean yet; files land in the template's folders
        let r = run_playlist(&cfg, "weekly-exploration", &ctx).expect("first run");
        assert_eq!((r.total, r.downloaded, r.cleaned, r.keepers_moved, r.in_playlist), (3, 3, 0, 0, 3), "{r:?}");
        let two = week_dir.join("Band B/Alb B/05 - Song Two.mp3");
        let three = week_dir.join("Band C/Alb C/02 - Song Three.mp3");
        let five = week_dir.join("Band E/Alb E/07 - Song Five.mp3");
        for f in [&two, &three, &five] {
            assert!(f.is_file(), "missing {}", f.display());
        }
        let probe = |f: &std::path::Path| {
            let out = Command::new("ffprobe").args(["-v", "error", "-show_entries", "format_tags", "-of", "json"]).arg(f).output().unwrap();
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            v["format"]["tags"].clone()
        };
        let tags = probe(&two);
        let tag = |k: &str| tags[k].as_str().unwrap_or("").to_string();
        assert_eq!((tag("title"), tag("artist"), tag("album")), ("Song Two".into(), "Band B".into(), "Alb B".into()), "{tags}");
        assert_eq!((tag("genre"), tag("MusicBrainz Album Id"), tag("MusicBrainz Release Track Id")), ("jazz".into(), "rel-m2".into(), "rt-m2".into()), "{tags}");
        // Picard keeps the recording ID of an mp3 in a UFID frame, which ffprobe doesn't show
        assert_eq!(crate::id3::read_ufid(&two, crate::id3::MUSICBRAINZ_OWNER).as_deref(), Some("m2"));
        assert_eq!(tag("track"), "5", "{tags}");
        assert!(tag("date").starts_with("2019"), "{tags}");
        assert_eq!(created.lock().unwrap()[0].len(), 3);

        // ---- run 2, next week: Song Two (starred) and Song Five are out, Song Four is in
        *playlist.lock().unwrap() = vec![lb_track("Song Three", "Band C", "Alb C", "m3"), lb_track("Song Four", "Band D", "Alb D", "m4")];
        let r = run_playlist(&cfg, "weekly-exploration", &ctx).expect("second run");
        assert_eq!((r.total, r.cleaned, r.keepers_moved, r.downloaded, r.in_playlist), (2, 1, 1, 1, 2), "{r:?}");
        assert!(r.summary().contains("1 old removed") && r.summary().contains("1 kept"), "{}", r.summary());
        assert!(keepers.join("Band B/Alb B/05 - Song Two.mp3").is_file(), "the starred song was moved to the keepers folder");
        assert!(!two.exists() && !five.exists(), "last week's other files are gone");
        assert!(!week_dir.join("Band B").exists() && !week_dir.join("Band E").exists(), "empty folders are removed");
        assert!(three.is_file(), "this week's track from last week stays");
        assert!(week_dir.join("Band D/Alb D/01 - Song Four.mp3").is_file());
        // the playlist has exactly this week's two songs, resolved against the rescanned library
        let ids = created.lock().unwrap()[1].clone();
        let lib = library.lock().unwrap().clone();
        let titles: Vec<String> = ids.iter().map(|id| lib.iter().find(|s| s["id"] == id.as_str()).unwrap()["title"].as_str().unwrap().to_string()).collect();
        assert_eq!(titles, ["Song Three", "Song Four"]);
        assert_eq!(lib.len(), 2, "the library forgot the removed files");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn scheduled_does_nothing_when_not_due() {
        let _env = crate::env_lock();
        let tmp = std::env::temp_dir().join(format!("explr-sched-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("EXPLR_HOME", tmp.join("home"));

        // not configured: a clear error, no run
        let err = scheduled(&Ctx::silent(), false).unwrap_err();
        assert!(format!("{err:#}").contains("not configured"), "{err:#}");

        let mut cfg = Config::default();
        cfg.listenbrainz.user = "bob".into();
        cfg.server.user = "bob".into();
        cfg.server.password = "pw".into();
        cfg.save().unwrap();
        // installed long ago, and this week's slot already succeeded
        let st = State { installed_at: Some(Utc::now() - chrono::Duration::days(30)), last_success: Some(Utc::now()), ..Default::default() };
        st.save().unwrap();
        match scheduled(&Ctx::silent(), false).unwrap() {
            ScheduledOutcome::NotDue(reason) => assert!(reason.contains("already ran"), "{reason}"),
            other => panic!("expected NotDue, got {other:?}"),
        }
        assert!(State::load().history.is_empty());

        // a run holding the lock blocks a forced run
        let _held = RunLock::try_acquire().unwrap().expect("lock is free");
        assert_eq!(scheduled(&Ctx::silent(), true).unwrap(), ScheduledOutcome::AlreadyRunning);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
