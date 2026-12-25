//! Reading and writing one ID3v2 frame by hand: `UFID` ("unique file identifier").
//!
//! Picard keeps the MusicBrainz recording ID of an mp3 in a `UFID` frame whose owner is
//! `http://musicbrainz.org`. ffmpeg can't write that frame, and `ffprobe` doesn't show it, so Explr
//! writes and reads it itself. Every other frame, and the audio, is copied through untouched.
//!
//! Supports ID3v2.3 and v2.4 tags without unsynchronisation, extended header or footer (what
//! ffmpeg and lofty write); anything else is refused and the file left alone.

use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::Path;

/// Owner of the `UFID` frame that holds the MusicBrainz recording ID.
pub const MUSICBRAINZ_OWNER: &str = "http://musicbrainz.org";

fn synchsafe_to_u32(b: &[u8]) -> u32 {
    b.iter().fold(0u32, |acc, &x| (acc << 7) | (x as u32 & 0x7F))
}

fn u32_to_synchsafe(n: u32) -> [u8; 4] {
    [((n >> 21) & 0x7F) as u8, ((n >> 14) & 0x7F) as u8, ((n >> 7) & 0x7F) as u8, (n & 0x7F) as u8]
}

/// Splits a file into (ID3v2 version, tag body, the rest). `None` when there is no ID3v2 tag.
fn split(data: &[u8]) -> Result<Option<(u8, &[u8], &[u8])>> {
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return Ok(None);
    }
    let version = data[3];
    if version != 3 && version != 4 {
        bail!("unsupported ID3v2.{version} tag");
    }
    let flags = data[5];
    if flags & 0x80 != 0 {
        bail!("unsynchronised ID3 tags are not supported");
    }
    if flags & 0x40 != 0 {
        bail!("ID3 tags with an extended header are not supported");
    }
    if version == 4 && flags & 0x10 != 0 {
        bail!("ID3 tags with a footer are not supported");
    }
    let size = synchsafe_to_u32(&data[6..10]) as usize;
    if 10 + size > data.len() {
        bail!("truncated ID3 tag");
    }
    Ok(Some((version, &data[10..10 + size], &data[10 + size..])))
}

/// The frames of a tag body as (id, the whole frame with its header, the frame's data). Stops at the
/// padding.
fn frames(version: u8, body: &[u8]) -> Result<Vec<(String, &[u8], &[u8])>> {
    let mut out = vec![];
    let mut pos = 0;
    while pos + 10 <= body.len() {
        if body[pos] == 0 {
            break; // padding
        }
        let id = &body[pos..pos + 4];
        if !id.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
            bail!("corrupt ID3 frame header");
        }
        let size = if version == 4 { synchsafe_to_u32(&body[pos + 4..pos + 8]) } else { u32::from_be_bytes([body[pos + 4], body[pos + 5], body[pos + 6], body[pos + 7]]) } as usize;
        let end = pos + 10 + size;
        if end > body.len() {
            bail!("corrupt ID3 frame size");
        }
        out.push((String::from_utf8_lossy(id).into_owned(), &body[pos..end], &body[pos + 10..end]));
        pos = end;
    }
    Ok(out)
}

/// A `UFID` frame's data: the owner, a zero byte, the identifier.
fn ufid_parts(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let nul = data.iter().position(|&b| b == 0)?;
    Some((&data[..nul], &data[nul + 1..]))
}

fn ufid_in(data: &[u8], owner: &str) -> Option<String> {
    let (version, body, _) = split(data).ok()??;
    for (id, _, d) in frames(version, body).ok()? {
        if id != "UFID" {
            continue;
        }
        if let Some((o, ident)) = ufid_parts(d) {
            if o == owner.as_bytes() {
                return String::from_utf8(ident.to_vec()).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            }
        }
    }
    None
}

/// The identifier in the file's `UFID` frame of this owner, if there is one.
pub fn read_ufid(path: &Path, owner: &str) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut data = vec![0u8; 10];
    f.read_exact(&mut data).ok()?;
    if &data[0..3] != b"ID3" {
        return None;
    }
    let size = synchsafe_to_u32(&data[6..10]) as usize;
    data.resize(10 + size, 0);
    f.read_exact(&mut data[10..]).ok()?;
    ufid_in(&data, owner)
}

/// The file's bytes with the `UFID` frame of `owner` set to `identifier` (any frame of that owner is
/// replaced) and everything else kept. A file with no ID3v2 tag gets a new one.
pub fn set_ufid_in(data: &[u8], owner: &str, identifier: &str) -> Result<Vec<u8>> {
    let (version, body, audio) = match split(data)? {
        Some(parts) => parts,
        None => (4, &data[0..0], data),
    };
    let mut kept: Vec<u8> = vec![];
    for (id, whole, d) in frames(version, body)? {
        let same_owner = id == "UFID" && ufid_parts(d).map(|(o, _)| o == owner.as_bytes()).unwrap_or(false);
        if !same_owner {
            kept.extend_from_slice(whole);
        }
    }
    let mut payload = owner.as_bytes().to_vec();
    payload.push(0);
    payload.extend_from_slice(identifier.as_bytes());
    let len = payload.len() as u32;
    kept.extend_from_slice(b"UFID");
    kept.extend_from_slice(&if version == 4 { u32_to_synchsafe(len) } else { len.to_be_bytes() });
    kept.extend_from_slice(&[0, 0]);
    kept.extend_from_slice(&payload);
    if kept.len() > 0x0FFF_FFFF {
        bail!("the ID3 tag would be too large");
    }
    let mut out = Vec::with_capacity(10 + kept.len() + audio.len());
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[version, 0, 0]);
    out.extend_from_slice(&u32_to_synchsafe(kept.len() as u32));
    out.extend_from_slice(&kept);
    out.extend_from_slice(audio);
    Ok(out)
}

/// Sets the file's `UFID` frame of `owner` (see [`set_ufid_in`]).
pub fn set_ufid(path: &Path, owner: &str, identifier: &str) -> Result<()> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let out = set_ufid_in(&data, owner, identifier)?;
    if out == data {
        return Ok(());
    }
    let tmp = path.with_file_name(format!(".{}.id3", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    std::fs::write(&tmp, &out).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("saving {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUDIO: &[u8] = &[0xFF, 0xFB, 0x90, 0x00, 1, 2, 3, 4];

    /// An ID3 tag of `version` holding `frames` (id, data), then `padding` zero bytes, then audio.
    fn file(version: u8, frames: &[(&str, Vec<u8>)], padding: usize) -> Vec<u8> {
        let mut body = vec![];
        for (id, data) in frames {
            body.extend_from_slice(id.as_bytes());
            body.extend_from_slice(&if version == 4 { u32_to_synchsafe(data.len() as u32) } else { (data.len() as u32).to_be_bytes() });
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(data);
        }
        body.extend(std::iter::repeat(0).take(padding));
        let mut out = b"ID3".to_vec();
        out.extend_from_slice(&[version, 0, 0]);
        out.extend_from_slice(&u32_to_synchsafe(body.len() as u32));
        out.extend_from_slice(&body);
        out.extend_from_slice(AUDIO);
        out
    }

    /// (version, frames as (id, data), the audio after the tag), checking the header's size too.
    fn parse(data: &[u8]) -> (u8, Vec<(String, Vec<u8>)>, Vec<u8>) {
        let (version, body, audio) = split(data).unwrap().expect("an ID3 tag");
        let frames = frames(version, body).unwrap().into_iter().map(|(id, _, d)| (id, d.to_vec())).collect();
        (version, frames, audio.to_vec())
    }

    fn ufid(owner: &str, id: &str) -> Vec<u8> {
        let mut d = owner.as_bytes().to_vec();
        d.push(0);
        d.extend_from_slice(id.as_bytes());
        d
    }

    #[test]
    fn adds_the_frame_to_a_v23_tag_and_keeps_everything_else() {
        let input = file(3, &[("TIT2", b"\x03Song".to_vec()), ("TXXX", b"\x03MusicBrainz Album Id\0rel-1".to_vec())], 128);
        let out = set_ufid_in(&input, MUSICBRAINZ_OWNER, "rec-1").unwrap();
        let (version, frames, audio) = parse(&out);
        assert_eq!(version, 3);
        assert_eq!(frames.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["TIT2", "TXXX", "UFID"]);
        assert_eq!(frames[0].1, b"\x03Song");
        assert_eq!(frames[2].1, ufid(MUSICBRAINZ_OWNER, "rec-1"));
        assert_eq!(audio, AUDIO, "the audio is not touched");
        assert_eq!(ufid_in(&out, MUSICBRAINZ_OWNER).as_deref(), Some("rec-1"));
    }

    #[test]
    fn replaces_a_frame_of_the_same_owner_and_keeps_other_owners() {
        let input = file(4, &[("UFID", ufid(MUSICBRAINZ_OWNER, "old")), ("UFID", ufid("http://other.example", "x")), ("TIT2", b"\x03Song".to_vec())], 0);
        let out = set_ufid_in(&input, MUSICBRAINZ_OWNER, "new").unwrap();
        let (_, frames, _) = parse(&out);
        assert_eq!(frames.len(), 3);
        assert_eq!(ufid_in(&out, MUSICBRAINZ_OWNER).as_deref(), Some("new"));
        assert_eq!(ufid_in(&out, "http://other.example").as_deref(), Some("x"));
        // writing it again changes nothing
        assert_eq!(set_ufid_in(&out, MUSICBRAINZ_OWNER, "new").unwrap(), out);
    }

    #[test]
    fn v24_uses_synchsafe_frame_sizes_and_v23_plain_ones() {
        let long = "x".repeat(130); // frame data of 153 bytes: 0x99
        let out4 = set_ufid_in(&file(4, &[], 0), MUSICBRAINZ_OWNER, &long).unwrap();
        assert_eq!(&out4[10..14], b"UFID");
        assert_eq!(&out4[14..18], &[0, 0, 1, 0x19]);
        let out3 = set_ufid_in(&file(3, &[], 0), MUSICBRAINZ_OWNER, &long).unwrap();
        assert_eq!(&out3[14..18], &[0, 0, 0, 0x99]);
        assert_eq!(ufid_in(&out4, MUSICBRAINZ_OWNER).as_deref(), Some(long.as_str()));
        assert_eq!(ufid_in(&out3, MUSICBRAINZ_OWNER).as_deref(), Some(long.as_str()));
    }

    #[test]
    fn a_file_without_a_tag_gets_one() {
        let out = set_ufid_in(AUDIO, MUSICBRAINZ_OWNER, "rec").unwrap();
        let (version, frames, audio) = parse(&out);
        assert_eq!((version, frames.len()), (4, 1));
        assert_eq!(audio, AUDIO);
    }

    #[test]
    fn tags_it_cannot_rewrite_safely_are_refused() {
        let mut unsync = file(3, &[("TIT2", b"\x03S".to_vec())], 0);
        unsync[5] |= 0x80;
        assert!(set_ufid_in(&unsync, MUSICBRAINZ_OWNER, "r").is_err());
        let mut extended = file(4, &[("TIT2", b"\x03S".to_vec())], 0);
        extended[5] |= 0x40;
        assert!(set_ufid_in(&extended, MUSICBRAINZ_OWNER, "r").is_err());
        let mut truncated = file(3, &[("TIT2", b"\x03Song".to_vec())], 0);
        truncated.truncate(14);
        assert!(set_ufid_in(&truncated, MUSICBRAINZ_OWNER, "r").is_err());
        assert!(set_ufid_in(b"ID3\x02\0\0\0\0\0\0", MUSICBRAINZ_OWNER, "r").is_err(), "ID3v2.2");
    }

    #[test]
    fn reads_and_writes_files() {
        let tmp = std::env::temp_dir().join(format!("explr-id3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("t.mp3");
        std::fs::write(&path, file(3, &[("TIT2", b"\x03Song".to_vec())], 16)).unwrap();
        assert_eq!(read_ufid(&path, MUSICBRAINZ_OWNER), None);
        set_ufid(&path, MUSICBRAINZ_OWNER, "rec-9").unwrap();
        assert_eq!(read_ufid(&path, MUSICBRAINZ_OWNER).as_deref(), Some("rec-9"));
        assert_eq!(read_ufid(&tmp.join("missing.mp3"), MUSICBRAINZ_OWNER), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
