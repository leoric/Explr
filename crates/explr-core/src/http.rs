//! Small blocking HTTP helpers with retries.

use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::time::Duration;

pub const USER_AGENT: &str = concat!("Explr/", env!("CARGO_PKG_VERSION"), " ( https://github.com/leoric/Explr )");

pub fn client(timeout_secs: u64) -> Client {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .expect("HTTP client")
}

/// Sends the request built by `build`, retrying on network errors, 429 and 5xx.
pub fn send_with_retry(build: impl Fn() -> RequestBuilder) -> Result<Response> {
    let mut last: Option<anyhow::Error> = None;
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(2 + attempt * 3));
        }
        match build().send() {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                if status.as_u16() == 429 {
                    let wait = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()).unwrap_or(5);
                    std::thread::sleep(Duration::from_secs(wait.min(30)));
                }
                let url = resp.url().to_string();
                let transient = status.is_server_error() || status.as_u16() == 429;
                let err = anyhow!("HTTP {} from {}", status.as_u16(), redact(&url));
                if !transient {
                    return Err(err);
                }
                last = Some(err);
            }
            Err(e) => last = Some(anyhow!(e.without_url()).context("request failed")),
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("request failed")))
}

/// One attempt, success status required. For lookups that have a fallback anyway.
pub fn send_once(rb: RequestBuilder) -> Result<Response> {
    let resp = rb.send().map_err(|e| anyhow!(e.without_url()).context("request failed"))?;
    if !resp.status().is_success() {
        bail!("HTTP {} from {}", resp.status().as_u16(), redact(resp.url().as_str()));
    }
    Ok(resp)
}

pub fn get_json<T: DeserializeOwned>(client: &Client, url: &str, headers: &[(&str, &str)]) -> Result<T> {
    let resp = send_with_retry(|| {
        let mut rb = client.get(url).header("Accept", "application/json");
        for (k, v) in headers {
            rb = rb.header(*k, *v);
        }
        rb
    })?;
    let body = resp.bytes().context("reading response")?;
    if body.is_empty() {
        bail!("empty response from {}", redact(url));
    }
    serde_json::from_slice(&body).with_context(|| format!("unexpected response from {}", redact(url)))
}

/// Like [`get_json`], but an empty body (e.g. ListenBrainz's `204 No Content` for stats it hasn't
/// calculated yet) is `Ok(None)` instead of an error.
pub fn get_json_or_none<T: DeserializeOwned>(client: &Client, url: &str, headers: &[(&str, &str)]) -> Result<Option<T>> {
    let resp = send_with_retry(|| {
        let mut rb = client.get(url).header("Accept", "application/json");
        for (k, v) in headers {
            rb = rb.header(*k, *v);
        }
        rb
    })?;
    let body = resp.bytes().context("reading response")?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&body).map(Some).with_context(|| format!("unexpected response from {}", redact(url)))
}

/// serde helper: a JSON `null` becomes the type's default (ListenBrainz sends null for many optional fields).
pub fn null_as_default<'de, D, T>(d: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Percent-encodes a value for use as one URL path segment (usernames can contain odd characters).
pub fn path_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Strips credentials that may sit in query strings (Subsonic `t=`/`s=`/`u=`).
pub fn redact(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _)) => format!("{base}?…"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_path_segments() {
        assert_eq!(path_escape("bob_1-x.y~"), "bob_1-x.y~");
        assert_eq!(path_escape("a b/c?é"), "a%20b%2Fc%3F%C3%A9");
    }
}
