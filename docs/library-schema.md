# Explr library schema (version 1)

Explr can use a music player's own database as the library instead of a Subsonic server
(*Settings > Music library > Library database*). A player takes part by exposing one read-only SQLite
view, `explr_library`, and by watching the folder Explr downloads into. Explr never writes to the
database and never calls the player.

## The view

One row per track the player has in its library, with exactly these columns (a player may add more;
Explr ignores them):

| column | type | meaning |
| --- | --- | --- |
| `track_id` | integer | the player's own ID of the track |
| `title` | text | track title |
| `artist` | text | track artist credit; if empty, Explr uses `album_artist` |
| `album_artist` | text | album artist, may be NULL |
| `album` | text | album title, may be NULL |
| `path` | text | absolute path of the audio file |
| `duration` | real | length in seconds |
| `recording_mbid` | text | MusicBrainz recording ID (`musicbrainz_recordingid`), lower case; NULL or empty when the file has none |
| `rating` | integer | star rating 0 to 5; 0 or NULL = unrated |
| `is_favorite` | integer | 1 when the user marked the track as a favorite, else 0 |

Rules for the view:

- Duplicates and hidden tracks are left out.
- `recording_mbid` is the *recording* ID: what Picard writes as `musicbrainz_recordingid` (ID3
  `UFID:http://musicbrainz.org`, MP4 `MusicBrainz Track Id`, Vorbis `MUSICBRAINZ_TRACKID`). It is not
  the ID of the track on a release (`musicbrainz_trackid`).
- The database should be in WAL mode, so Explr can read while the player writes. Explr opens it
  read-only through the `sqlite3` command line tool, and needs permission to read the file.
- Column names and types of version 1 won't change; additions are allowed.

Example for a player whose `tracks` table has these columns:

```sql
CREATE VIEW explr_library AS
SELECT id AS track_id, title, artist, album_artist, album, path, duration,
       lower(mbid) AS recording_mbid, rating, is_favorite
FROM tracks WHERE is_duplicate = 0;
```

## How Explr uses it

- **Already owned?** A recommended song is in the library when a row has the same
  `recording_mbid`. A row with a different recording ID is a different recording (a live version, say).
  Rows without an ID are matched by title and artist.
- **Keepers:** when cleaning up earlier runs, songs with `rating > 0` or `is_favorite = 1` are never
  deleted. They stay in place, or are moved to the keepers folder when one is set.

## Where Explr puts the files

Into a folder the player watches (*Settings > Downloads > Folder*), one dated folder per run and
playlist, as `Artist/Album/Title-Artist.ext`:

```
Weekly-Exploration-2026-Week48     Weekly-Jams-2026-Week48     Daily-Jams-2026-Day337
On-Repeat-2026-Week48              Fresh-Releases-2026-Week48  (or ...-2026-11-26 with date names)
```

Each album folder gets a `cover.jpg`, `cover.webp` or `cover.avif`. A player that wants to show what
is new can look for the newest folder of each of those names at the root of a watched folder.

## Finding the database

Set `library.database` to the file, or list places to look in `library.database_search` (`~` is
expanded); the most recently used existing file wins. The player's documentation says where its
database is.

If neither gives a file, Explr searches `~/Library` for `*.db` files, sorts them by file name and
then by path, and uses the first one that has the `explr_library` view.
Development builds are skipped: folders and files named like a bundle id ending in `dev` or `debug`
(`org.bar.dev`, `org.foo-debug`).
