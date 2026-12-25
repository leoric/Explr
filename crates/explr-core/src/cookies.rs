//! YouTube cookies taken from a browser with yt-dlp, for downloads that need a signed-in session.
//!
//! yt-dlp exports the cookies of every site the browser knows. That export goes into a private
//! temporary folder, only the youtube.com lines are kept, and the rest is deleted right away.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Local};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{cache_dir, DownloadCfg};
use crate::tools;

/// What `yt-dlp --cookies-from-browser` accepts.
pub const BROWSERS: [&str; 9] = ["brave", "chrome", "chromium", "edge", "firefox", "opera", "safari", "vivaldi", "whale"];

pub fn path() -> PathBuf {
    cache_dir().join("cookies.txt")
}

/// When the cookies file was last written: by an export, or by yt-dlp refreshing it on use.
pub fn saved_at() -> Option<DateTime<Local>> {
    std::fs::metadata(path()).and_then(|m| m.modified()).ok().map(DateTime::from)
}

/// Keeps the youtube.com cookies of a Netscape cookies file. Returns the new file and how many
/// cookies it has.
fn youtube_only(text: &str) -> (String, usize) {
    let mut out = String::from("# Netscape HTTP Cookie File\n\n");
    let mut n = 0;
    for line in text.lines() {
        // "#HttpOnly_" marks a cookie, any other "#" line is a comment
        let cookie = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if cookie.starts_with('#') || cookie.split('\t').count() != 7 {
            continue;
        }
        let domain = cookie.split('\t').next().unwrap_or("").trim_start_matches('.').to_ascii_lowercase();
        if domain == "youtube.com" || domain.ends_with(".youtube.com") {
            out.push_str(line);
            out.push('\n');
            n += 1;
        }
    }
    (out, n)
}

/// A new file only the current user can read.
fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(text.as_bytes())?;
    Ok(())
}

/// A shell command that does by hand what [`save_from_browser`] does, writing to `dest`. It is
/// for people who would rather run it in Terminal than give the app access to the browser's data.
/// A failed export leaves an existing file as it was.
pub fn manual_command(browser: &str, dest: &Path) -> String {
    let quote = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"));
    format!(
        r#"(
  umask 077
  f={file}
  mkdir -p "$(dirname "$f")"
  yt-dlp --no-config --cookies-from-browser {browser} --cookies "$f.all"
  if [ -s "$f.all" ]; then
    awk -F'\t' 'NR==1 || $1 ~ /(^|\.|_)youtube\.com$/' "$f.all" > "$f"
    rm "$f.all"
  fi
)"#,
        file = quote(dest),
    )
}

/// Saves the YouTube cookies of `browser` to [`path`] and returns how many there are. On failure
/// the previously saved file stays as it was.
pub fn save_from_browser(cfg: &DownloadCfg, browser: &str) -> Result<usize> {
    let ytdlp = tools::find("yt-dlp", &cfg.ytdlp_path).ok_or_else(|| anyhow!("yt-dlp not found"))?;
    std::fs::create_dir_all(cache_dir())?;
    let tmp = cache_dir().join(format!("cookies-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let result = export(&ytdlp, browser, &tmp.join("all.txt"));
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn export(ytdlp: &Path, browser: &str, all: &Path) -> Result<usize> {
    let mut c = tools::command(ytdlp);
    c.args(["--no-config", "--cookies-from-browser", browser, "--cookies"]).arg(all);
    // generous: the system may ask for permission to read the browser's keychain entry
    let out = tools::run_capture(c, Duration::from_secs(120), None)?;
    // with no URL to download yt-dlp exits with an error even when it wrote the cookies, so the
    // file is what counts
    let Ok(bytes) = std::fs::read(all) else {
        bail!("yt-dlp couldn't read the cookies of {browser}: {}", tools::last_line(&out.stderr));
    };
    let (text, n) = youtube_only(&String::from_utf8_lossy(&bytes));
    if n == 0 {
        // e.g. cookies that couldn't be decrypted: yt-dlp says so in a warning
        let why = out.stderr.lines().find(|l| l.starts_with("WARNING:") && l.to_lowercase().contains("decrypt")).map(|l| format!(" ({l})")).unwrap_or_default();
        bail!("no YouTube cookies found in {browser}. Sign in to youtube.com in that browser and try again{why}");
    }
    let new = path().with_extension("txt.tmp");
    write_private(&new, &text)?;
    std::fs::rename(&new, path())?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(domain: &str) -> String {
        format!("{domain}\tTRUE\t/\tTRUE\t2000000000\tname\tvalue")
    }

    #[test]
    fn keeps_only_youtube_cookies() {
        let http_only = format!("#HttpOnly_{}", line(".youtube.com"));
        let text = ["# comment".to_string(), line(".youtube.com"), http_only.clone(), line("music.youtube.com"), line(".google.com"), line(".notyoutube.com"), line("youtube.com.evil.example")].join("\n");
        let (out, n) = youtube_only(&text);
        assert_eq!(n, 3);
        assert!(out.contains(&http_only) && !out.contains("google") && !out.contains("notyoutube") && !out.contains("evil"));
        assert_eq!(youtube_only(&line(".google.com")).1, 0);
    }

    /// Runs the hand-made export in `sh` with a stand-in for yt-dlp.
    #[cfg(unix)]
    #[test]
    fn manual_command_keeps_only_youtube_cookies() {
        let dir = std::env::temp_dir().join(format!("explr cookie's {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("cookies.txt");
        let fake = format!("yt_fake() {{ for a; do out=$a; done; printf '# Netscape HTTP Cookie File\\n{}\\n{}\\n' > \"$out\"; return 1; }}\n", line(".youtube.com").replace('\t', "\\t"), line(".google.com").replace('\t', "\\t"));
        let run = |script: String| std::process::Command::new("sh").arg("-c").arg(script).status().unwrap();
        assert!(run(fake + &manual_command("firefox", &dest).replace("yt-dlp ", "yt_fake ")).success());
        let text = std::fs::read_to_string(&dest).unwrap();
        assert!(text.contains("youtube") && !text.contains("google"), "{text}");
        // a failed export keeps the old file
        run(format!("yt_fake() {{ return 1; }}\n{}", manual_command("firefox", &dest).replace("yt-dlp ", "yt_fake ")));
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), text);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
