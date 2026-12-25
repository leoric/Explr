//! Album cover art as a file next to the album (`cover.jpg`, `cover.webp`, `cover.avif`), not
//! embedded in the audio files. JPEG, WebP and AVIF are saved as they are; a PNG is converted to a
//! small AVIF (with ffmpeg's libaom encoder) and kept as a PNG if that fails.

use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tools;

/// File extension for image data, from its first bytes.
pub fn detect_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 {
        return None;
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        return Some("png");
    }
    if &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if &bytes[4..8] == b"ftyp" && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis") {
        return Some("avif");
    }
    None
}

/// Does the folder already have cover art (`cover.*` or `folder.*`)?
pub fn has_cover(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries.filter_map(|e| e.ok()).any(|e| {
                let path = e.path();
                let stem = path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
                let ext = path.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
                matches!(stem.as_str(), "cover" | "folder") && matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "avif" | "tif" | "tiff" | "bmp")
            })
        })
        .unwrap_or(false)
}

/// ffmpeg arguments that turn a PNG into a still AVIF.
pub fn avif_args(input: &Path, output: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-y", "-loglevel", "error", "-i"].iter().map(OsString::from).collect();
    a.push(input.into());
    a.extend(["-c:v", "libaom-av1", "-crf", "30", "-b:v", "0", "-cpu-used", "4", "-still-picture", "1", "-pix_fmt", "yuv420p"].iter().map(OsString::from));
    a.push(output.into());
    a
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(".{}.partial", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    std::fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("saving {}", path.display()))?;
    Ok(())
}

fn png_to_avif(ffmpeg: &Path, png: &[u8], dir: &Path) -> Result<Vec<u8>> {
    let input = dir.join(".cover-input.png");
    let output = dir.join(".cover-output.avif");
    std::fs::write(&input, png)?;
    let mut c = tools::command(ffmpeg);
    c.args(avif_args(&input, &output));
    let result = tools::run_capture(c, Duration::from_secs(120), None);
    let data = std::fs::read(&output);
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&output);
    let out = result?;
    if !out.success {
        bail!("ffmpeg: {}", tools::last_line(&out.stderr));
    }
    let data = data?;
    if data.len() < 100 {
        bail!("ffmpeg wrote an empty AVIF");
    }
    Ok(data)
}

/// Saves `data` as `cover.<ext>` in `dir` unless the folder already has cover art. Returns the
/// file written.
pub fn save(dir: &Path, data: &[u8], ffmpeg: Option<&Path>) -> Result<Option<PathBuf>> {
    if has_cover(dir) {
        return Ok(None);
    }
    let Some(ext) = detect_ext(data) else { bail!("not a JPEG, PNG, WebP or AVIF image") };
    std::fs::create_dir_all(dir)?;
    if ext == "png" {
        if let Some(ffmpeg) = ffmpeg {
            if let Ok(avif) = png_to_avif(ffmpeg, data, dir) {
                let path = dir.join("cover.avif");
                write_atomic(&path, &avif)?;
                return Ok(Some(path));
            }
        }
    }
    let path = dir.join(format!("cover.{ext}"));
    write_atomic(&path, data)?;
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(mut v: Vec<u8>) -> Vec<u8> {
        v.resize(v.len().max(16), 0);
        v
    }

    #[test]
    fn detects_image_formats() {
        assert_eq!(detect_ext(&pad(vec![0xFF, 0xD8, 0xFF, 0xE0])), Some("jpg"));
        assert_eq!(detect_ext(&pad(vec![0x89, b'P', b'N', b'G'])), Some("png"));
        assert_eq!(detect_ext(&pad(b"RIFF\0\0\0\0WEBP".to_vec())), Some("webp"));
        assert_eq!(detect_ext(&pad(b"\0\0\0\x1cftypavif".to_vec())), Some("avif"));
        assert_eq!(detect_ext(&pad(b"GIF89a".to_vec())), None);
        assert_eq!(detect_ext(b"short"), None);
    }

    #[test]
    fn keeps_jpeg_as_is_and_never_overwrites_existing_art() {
        let tmp = std::env::temp_dir().join(format!("explr-cover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let jpeg = pad(vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]);
        let written = save(&tmp, &jpeg, None).unwrap().unwrap();
        assert_eq!(written, tmp.join("cover.jpg"));
        assert_eq!(std::fs::read(&written).unwrap(), jpeg);
        assert!(has_cover(&tmp));
        assert!(save(&tmp, &jpeg, None).unwrap().is_none());
        assert!(save(&tmp.join("other"), b"not an image at all", None).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn png_stays_a_png_without_ffmpeg() {
        let tmp = std::env::temp_dir().join(format!("explr-cover-png-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let png = pad(vec![0x89, b'P', b'N', b'G', 9]);
        assert_eq!(save(&tmp, &png, None).unwrap().unwrap(), tmp.join("cover.png"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn builds_the_avif_command() {
        let s: Vec<String> = avif_args(Path::new("in.png"), Path::new("out.avif")).iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let joined = s.join(" ");
        assert!(joined.starts_with("-y -loglevel error -i in.png -c:v libaom-av1 -crf 30"));
        assert!(joined.ends_with("-pix_fmt yuv420p out.avif"));
    }
}
