//! Download path templates, e.g. `{{Artist}}/{{Album}}/{{TrackNumber}} - {{TrackName}}.{{ext}}`.
//!
//! The template is relative to the download folder (or the playlist's sub-folder). Ported from
//! upstream Explo's `buildTrackPath`, with a few extra safety checks: unknown placeholders and
//! templates under which tracks would overwrite each other are rejected up front, values never
//! start with a dot (no hidden files/folders), and each path component is kept under 240 bytes.

use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};

use crate::model::Track;
use crate::util::dir_safe;

/// (placeholder, what it stands for)
pub const PLACEHOLDERS: [(&str, &str); 9] = [
    ("Artist", "main artist"),
    ("Album", "album title"),
    ("AlbumName", "same as Album"),
    ("TrackName", "track title (without \"feat.\")"),
    ("TrackNumber", "track number, two digits (needs \"Enrich track metadata\")"),
    ("DiscNumber", "disc number, two digits (needs \"Enrich track metadata\")"),
    ("Year", "original release year (needs \"Enrich track metadata\")"),
    ("File", "the default file name, \"Title-Artist.ext\""),
    ("ext", "file extension without the dot"),
];

/// (label, template)
pub const PRESETS: [(&str, &str); 4] = [
    ("Artist / Album / 01 - Title", "{{Artist}}/{{Album}}/{{TrackNumber}} - {{TrackName}}.{{ext}}"),
    ("Artist / Album / Title-Artist", "{{Artist}}/{{Album}}/{{File}}"),
    ("Artist / Title", "{{Artist}}/{{TrackName}}.{{ext}}"),
    ("Artist - Album / Title", "{{Artist}} - {{Album}}/{{TrackName}}.{{ext}}"),
];

const MAX_COMPONENT_BYTES: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// Path below the download folder.
    pub rel: PathBuf,
    /// Last component of `rel`.
    pub file_name: String,
}

enum Part<'a> {
    Text(&'a str),
    Var(&'a str),
}

fn parse(template: &str) -> Result<Vec<Part<'_>>> {
    let mut parts = vec![];
    let mut rest = template;
    while let Some(i) = rest.find("{{") {
        if i > 0 {
            parts.push(Part::Text(&rest[..i]));
        }
        let after = &rest[i + 2..];
        let j = after.find("}}").ok_or_else(|| anyhow!("\"{{{{\" without a closing \"}}}}\""))?;
        let name = &after[..j];
        if !PLACEHOLDERS.iter().any(|(p, _)| *p == name) {
            bail!("unknown placeholder {{{{{name}}}}} (known: {})", PLACEHOLDERS.iter().map(|(p, _)| format!("{{{{{p}}}}}")).collect::<Vec<_>>().join(", "));
        }
        parts.push(Part::Var(name));
        rest = &after[j + 2..];
    }
    if !rest.is_empty() {
        parts.push(Part::Text(rest));
    }
    Ok(parts)
}

/// Empty template = flat layout, always valid. Otherwise checks placeholders, that each track gets
/// its own file, and that the result stays inside the download folder.
pub fn validate(template: &str) -> Result<()> {
    if template.trim().is_empty() {
        return Ok(());
    }
    parse(template)?;
    let last = template.rsplit('/').next().unwrap_or("");
    if !last.contains("{{TrackName}}") && !last.contains("{{File}}") {
        bail!("the last part (the file name) must contain {{{{TrackName}}}} or {{{{File}}}}, otherwise tracks overwrite each other");
    }
    let sample = Track {
        main_artist: "Artist".into(),
        album: "Album".into(),
        clean_title: "Title".into(),
        file: "Title-Artist.mp3".into(),
        track_number: 1,
        disc_number: 1,
        original_year: 2020,
        ..Default::default()
    };
    render(template, &sample).map(|_| ())
}

/// True if the template uses fields that are only known after metadata enrichment.
pub fn needs_metadata(template: &str) -> bool {
    ["{{TrackNumber}}", "{{DiscNumber}}", "{{Year}}"].iter().any(|p| template.contains(p))
}

/// Fills the template for one track. `track.file` must already hold the default file name (it
/// supplies `{{File}}` and the extension).
pub fn render(template: &str, t: &Track) -> Result<Rendered> {
    let ext = Path::new(&t.file).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if ext.is_empty() {
        bail!("internal error: the file name has no extension yet");
    }
    if template.trim_start().starts_with('/') {
        bail!("the template must be relative to the download folder (it starts with \"/\")");
    }
    let mut out = String::new();
    for part in parse(template)? {
        match part {
            Part::Text(s) => out.push_str(s),
            Part::Var(name) => {
                let v = match name {
                    "Artist" => dir_safe(&t.main_artist),
                    "Album" | "AlbumName" => dir_safe(&t.album),
                    "TrackName" => dir_safe(&t.clean_title),
                    "TrackNumber" => format!("{:02}", t.track_number),
                    "DiscNumber" => format!("{:02}", t.disc_number),
                    "Year" => t.original_year.to_string(),
                    "File" => dir_safe(&t.file),
                    _ => ext.clone(),
                };
                out.push_str(&v);
            }
        }
    }

    // lexical clean: drop "", "."; ".." steps up but may never leave the download folder
    let mut parts: Vec<String> = vec![];
    for seg in out.split('/') {
        match seg.trim() {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    bail!("the template points outside the download folder");
                }
            }
            s => parts.push(unhide(s)),
        }
    }
    let Some(last) = parts.pop() else { bail!("the template produces an empty path") };
    let suffix = format!(".{ext}");
    let last = if last.to_lowercase().ends_with(&suffix) { last } else { format!("{last}{suffix}") };
    let last = clamp(&last, &suffix);

    let mut rel = PathBuf::new();
    for p in parts {
        rel.push(clamp(&p, ""));
    }
    rel.push(&last);
    Ok(Rendered { rel, file_name: last })
}

/// A leading dot would make a hidden file or folder, which music servers ignore: "_" instead.
fn unhide(seg: &str) -> String {
    let rest = seg.trim_start_matches('.');
    match (rest.len() == seg.len(), rest.is_empty()) {
        (true, _) => seg.to_string(),
        (false, true) => "_".to_string(),
        (false, false) => format!("_{rest}"),
    }
}

/// Keeps a path component under the file system's limit, cutting on a character boundary and
/// preserving `keep_suffix` (the extension).
fn clamp(name: &str, keep_suffix: &str) -> String {
    if name.len() <= MAX_COMPONENT_BYTES {
        return name.to_string();
    }
    let stem = name.strip_suffix(keep_suffix).unwrap_or(name);
    let mut end = MAX_COMPONENT_BYTES.saturating_sub(keep_suffix.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{keep_suffix}", stem[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Track {
        Track {
            main_artist: "Test Band".into(),
            album: "Test Album".into(),
            clean_title: "Song: One".into(),
            file: "Song_ One-Test_Band.mp3".into(),
            track_number: 3,
            disc_number: 1,
            original_year: 2021,
            ..Default::default()
        }
    }

    #[test]
    fn renders_the_documented_placeholders() {
        let r = render("{{Artist}}/{{Album}}/{{TrackNumber}} - {{TrackName}}.{{ext}}", &track()).unwrap();
        assert_eq!(r.rel, PathBuf::from("Test Band/Test Album/03 - Song- One.mp3"));
        assert_eq!(r.file_name, "03 - Song- One.mp3");
        let r = render("{{Year}}/{{DiscNumber}}-{{AlbumName}}/{{File}}", &track()).unwrap();
        assert_eq!(r.rel, PathBuf::from("2021/01-Test Album/Song_ One-Test_Band.mp3"));
    }

    #[test]
    fn appends_a_missing_extension_even_when_the_title_contains_dots() {
        let mut t = track();
        t.clean_title = "Mr. Brightside".into();
        assert_eq!(render("{{Artist}}/{{TrackName}}", &t).unwrap().file_name, "Mr. Brightside.mp3");
        assert_eq!(render("{{TrackName}}.MP3", &t).unwrap().file_name, "Mr. Brightside.MP3");
        assert_eq!(render("{{TrackName}}.mp3", &t).unwrap().file_name, "Mr. Brightside.mp3");
    }

    #[test]
    fn values_are_sanitised_and_never_hidden_or_traversing() {
        let mut t = track();
        t.main_artist = "AC/DC".into();
        t.album = "..".into();
        t.clean_title = ".38 Special?".into();
        let r = render("{{Artist}}/{{Album}}/{{TrackName}}.{{ext}}", &t).unwrap();
        assert_eq!(r.rel, PathBuf::from("AC-DC/_/_38 Special.mp3"));
        t.album = String::new();
        assert_eq!(render("{{Artist}}/{{Album}}/{{TrackName}}.{{ext}}", &t).unwrap().rel, PathBuf::from("AC-DC/_/_38 Special.mp3"));
    }

    #[test]
    fn rejects_paths_that_leave_the_download_folder() {
        assert!(render("/etc/{{TrackName}}", &track()).is_err());
        assert!(render("../{{TrackName}}", &track()).is_err());
        assert!(render("{{Artist}}/../../{{TrackName}}", &track()).is_err());
        // stepping up within the template is fine as long as it stays inside
        assert_eq!(render("{{Artist}}/../{{TrackName}}", &track()).unwrap().rel, PathBuf::from("Song- One.mp3"));
    }

    #[test]
    fn validate_catches_mistakes() {
        assert!(validate("").is_ok());
        assert!(validate("   ").is_ok());
        for (_, preset) in PRESETS {
            validate(preset).unwrap_or_else(|e| panic!("{preset}: {e}"));
        }
        let e = validate("{{Artist}}/{{Titel}}.{{ext}}").unwrap_err().to_string();
        assert!(e.contains("unknown placeholder {{Titel}}"), "{e}");
        assert!(validate("{{Artist}}/{{TrackName").is_err());
        let e = validate("{{Artist}}/{{Album}}.{{ext}}").unwrap_err().to_string();
        assert!(e.contains("overwrite"), "{e}");
        assert!(validate("../{{TrackName}}.{{ext}}").is_err());
    }

    #[test]
    fn long_names_are_clamped_on_char_boundaries() {
        let mut t = track();
        t.clean_title = "é".repeat(300);
        let r = render("{{Artist}}/{{TrackName}}.{{ext}}", &t).unwrap();
        assert!(r.file_name.len() <= MAX_COMPONENT_BYTES, "{}", r.file_name.len());
        assert!(r.file_name.ends_with(".mp3"));
        t.main_artist = "x".repeat(400);
        let r = render("{{Artist}}/{{TrackName}}.{{ext}}", &t).unwrap();
        assert!(r.rel.components().next().unwrap().as_os_str().len() <= MAX_COMPONENT_BYTES);
    }

    #[test]
    fn knows_when_metadata_is_needed() {
        assert!(needs_metadata("{{Artist}}/{{TrackNumber}} {{TrackName}}.{{ext}}"));
        assert!(needs_metadata("{{Year}}/{{TrackName}}.{{ext}}"));
        assert!(!needs_metadata("{{Artist}}/{{Album}}/{{File}}"));
    }
}
