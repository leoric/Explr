//! Explr core library: everything except the user interface.

pub mod library_db;
pub mod cleanup;
pub mod config;
pub mod cookies;
pub mod cover;
pub mod events;
pub mod history;
pub mod id3;
pub mod http;
pub mod listenbrainz;
pub mod logfile;
pub mod matching;
pub mod model;
pub mod pathtemplate;
pub mod pipeline;
pub mod platform;
pub mod schedule;
pub mod scheduler;
pub mod state;
pub mod subsonic;
pub mod tags;
pub mod tools;
pub mod util;
pub mod youtube;

/// Tests that point the API base URLs or `EXPLR_HOME` at mock servers/temp dirs must not run
/// concurrently. The guard also clears those variables when it's dropped, so a test that panics
/// can't leak them into the next one.
#[cfg(test)]
pub(crate) struct EnvGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

#[cfg(test)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        for v in ["EXPLR_HOME", "EXPLR_LISTENBRAINZ_API", "EXPLR_MUSICBRAINZ_API"] {
            std::env::remove_var(v);
        }
    }
}

#[cfg(test)]
pub(crate) fn env_lock() -> EnvGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    EnvGuard(LOCK.lock().unwrap_or_else(|e| e.into_inner()))
}
