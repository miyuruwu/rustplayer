//! Local library: SQLite storage, tag reading, directory scanning.

pub mod playlist_import;
mod downloads;
pub use downloads::Download;

use std::path::{Path, PathBuf};

use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::Accessor;
use player_core::{is_youtube_video_id, SearchResult, Track, TrackId};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

#[derive(Debug, thiserror::Error)]
pub enum LibraryError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, LibraryError>;

pub const AUDIO_EXTENSIONS: &[&str] = &["mp3", "m4a", "aac", "flac", "ogg", "wav", "opus"];

#[derive(Debug, Clone, Default)]
pub struct NewTrack {
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
    /// YouTube video id, if the track came from a download.
    pub video_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
}

#[derive(Debug)]
pub enum PlaylistEntry {
    Track {
        track: Track,
        import_position: Option<i64>,
    },
    Unavailable {
        position: i64,
        title: String,
        artist: String,
    },
}

impl PlaylistEntry {
    pub fn track(&self) -> Option<&Track> {
        match self {
            Self::Track { track, .. } => Some(track),
            Self::Unavailable { .. } => None,
        }
    }
}

pub struct Library {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tracks (
    id          INTEGER PRIMARY KEY,
    path        TEXT NOT NULL UNIQUE,
    title       TEXT NOT NULL,
    artist      TEXT NOT NULL DEFAULT '',
    album       TEXT NOT NULL DEFAULT '',
    duration_ms INTEGER NOT NULL DEFAULT 0,
    video_id    TEXT UNIQUE,
    liked       INTEGER NOT NULL DEFAULT 0,
    added_at    INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);
CREATE INDEX IF NOT EXISTS idx_tracks_title ON tracks(title COLLATE NOCASE);
CREATE TABLE IF NOT EXISTS music_folders (
    path TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS playlists (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS playlist_tracks (
    playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    track_id    INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    PRIMARY KEY (playlist_id, track_id)
);
CREATE TABLE IF NOT EXISTS imported_playlist_items (
    playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    title       TEXT NOT NULL,
    artist      TEXT NOT NULL,
    album       TEXT NOT NULL,
    video_id    TEXT,
    track_id    INTEGER REFERENCES tracks(id) ON DELETE SET NULL,
    PRIMARY KEY (playlist_id, position)
);
CREATE INDEX IF NOT EXISTS idx_imported_playlist_track ON imported_playlist_items(track_id);
";

const TRACK_COLS: &str = "id, path, title, artist, album, duration_ms, liked, video_id, added_at";

// Reserve a key for online sources without changing the legacy UNIQUE path column.
fn online_key(video_id: &str) -> String {
    format!("youtube:{video_id}")
}

fn row_to_track(r: &rusqlite::Row) -> rusqlite::Result<Track> {
    let path: String = r.get(1)?;
    let video_id: Option<String> = r.get(7)?;
    let online = video_id.as_deref().is_some_and(|id| path == online_key(id));
    Ok(Track {
        id: r.get(0)?,
        path: (!online).then(|| PathBuf::from(path)),
        video_id,
        title: r.get(2)?,
        artist: r.get(3)?,
        album: r.get(4)?,
        duration_ms: r.get::<_, i64>(5)? as u64,
        liked: r.get::<_, i64>(6)? != 0,
        added_at: r.get(8)?,
    })
}

fn save_youtube_source(
    conn: &Connection,
    video_id: &str,
    title: &str,
    artist: &str,
    duration_ms: u64,
) -> Result<TrackId> {
    if !is_youtube_video_id(video_id) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid YouTube video ID").into());
    }
    let fallback = format!("YouTube video {video_id}");
    let title = if title.trim().is_empty() { fallback.as_str() } else { title };
    Ok(conn.query_row(
        "INSERT INTO tracks (path, title, artist, duration_ms, video_id) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(video_id) DO UPDATE SET
             title = CASE WHEN tracks.path = excluded.path AND tracks.title = ?6
                          THEN excluded.title ELSE tracks.title END,
             artist = CASE WHEN tracks.path = excluded.path AND tracks.artist = ''
                           THEN excluded.artist ELSE tracks.artist END,
             duration_ms = CASE WHEN tracks.path = excluded.path AND tracks.duration_ms = 0
                                THEN excluded.duration_ms ELSE tracks.duration_ms END
         RETURNING id",
        params![online_key(video_id), title, artist, duration_ms as i64, video_id, fallback],
        |row| row.get(0),
    )?)
}

impl Library {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Library { conn })
    }

    pub fn save_youtube_track(&self, track: &SearchResult) -> Result<TrackId> {
        save_youtube_source(
            &self.conn,
            &track.video_id,
            &track.title,
            &track.channel,
            track.duration_secs.unwrap_or_default().saturating_mul(1000),
        )
    }

    pub fn youtube_track(&self, video_id: &str) -> Result<Option<Track>> {
        Ok(self.conn.query_row(
            &format!("SELECT {TRACK_COLS} FROM tracks WHERE video_id = ?1"),
            [video_id],
            row_to_track,
        ).optional()?)
    }

    /// Index a local track. Downloads retain the ID of an existing YouTube entry.
    pub fn upsert_track(&self, t: &NewTrack) -> Result<TrackId> {
        let Some(video_id) = t.video_id.as_deref() else {
            return Self::upsert_local_path(&self.conn, t);
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let id = match self.youtube_track(video_id)? {
            Some(saved) => {
                let path = t.path.to_string_lossy();
                if let Some(scanned) = tx.query_row(
                    "SELECT id FROM tracks WHERE path = ?1 AND video_id IS NULL",
                    [path.as_ref()],
                    |row| row.get::<_, TrackId>(0),
                ).optional()? {
                    Self::merge_scanned_track(&tx, scanned, saved.id)?;
                }
                tx.execute(
                    "UPDATE tracks SET path = ?2, title = ?3, artist = ?4, album = ?5, duration_ms = ?6
                     WHERE id = ?1",
                    params![
                        saved.id, path,
                        if t.title.is_empty() { &saved.title } else { &t.title },
                        if t.artist.is_empty() { &saved.artist } else { &t.artist },
                        if t.album.is_empty() { &saved.album } else { &t.album },
                        if t.duration_ms == 0 { saved.duration_ms } else { t.duration_ms } as i64,
                    ],
                )?;
                saved.id
            }
            None => Self::upsert_local_path(&tx, t)?,
        };
        tx.commit()?;
        Ok(id)
    }

    fn merge_scanned_track(conn: &Connection, scanned: TrackId, saved: TrackId) -> Result<()> {
        conn.execute(
            "INSERT INTO playlist_tracks (playlist_id, track_id, position)
             SELECT playlist_id, ?2, position FROM playlist_tracks WHERE track_id = ?1
             ON CONFLICT(playlist_id, track_id) DO UPDATE SET position = MIN(position, excluded.position)",
            params![scanned, saved],
        )?;
        conn.execute(
            "UPDATE imported_playlist_items SET track_id = ?2 WHERE track_id = ?1",
            params![scanned, saved],
        )?;
        conn.execute(
            "UPDATE tracks SET
                liked = MAX(liked, (SELECT liked FROM tracks WHERE id = ?1)),
                added_at = MIN(added_at, (SELECT added_at FROM tracks WHERE id = ?1))
             WHERE id = ?2",
            params![scanned, saved],
        )?;
        conn.execute("DELETE FROM tracks WHERE id = ?1", [scanned])?;
        Ok(())
    }

    fn upsert_local_path(conn: &Connection, t: &NewTrack) -> Result<TrackId> {
        let path = t.path.to_string_lossy();
        Ok(conn.query_row(
            "INSERT INTO tracks (path, title, artist, album, duration_ms, video_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET
                title = excluded.title, artist = excluded.artist, album = excluded.album,
                duration_ms = excluded.duration_ms,
                video_id = COALESCE(excluded.video_id, tracks.video_id)
             RETURNING id",
            params![path, t.title, t.artist, t.album, t.duration_ms as i64, t.video_id],
            |row| row.get(0),
        )?)
    }

    pub fn all_tracks(&self) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TRACK_COLS} FROM tracks ORDER BY artist COLLATE NOCASE, album COLLATE NOCASE, title COLLATE NOCASE"
        ))?;
        let rows = stmt.query_map([], row_to_track)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn liked_tracks(&self) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TRACK_COLS} FROM tracks WHERE liked = 1 ORDER BY title COLLATE NOCASE"
        ))?;
        let rows = stmt.query_map([], row_to_track)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Case-insensitive substring search over title, artist and album.
    pub fn search(&self, query: &str) -> Result<Vec<Track>> {
        let like = format!("%{}%", query.replace('%', "\\%").replace('_', "\\_"));
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TRACK_COLS} FROM tracks
             WHERE title LIKE ?1 ESCAPE '\\' OR artist LIKE ?1 ESCAPE '\\' OR album LIKE ?1 ESCAPE '\\'
             ORDER BY artist COLLATE NOCASE, title COLLATE NOCASE"
        ))?;
        let rows = stmt.query_map([like], row_to_track)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn get_track(&self, id: TrackId) -> Result<Option<Track>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {TRACK_COLS} FROM tracks WHERE id = ?1"),
                [id],
                row_to_track,
            )
            .optional()?)
    }

    pub fn set_liked(&self, id: TrackId, liked: bool) -> Result<()> {
        self.conn
            .execute("UPDATE tracks SET liked = ?2 WHERE id = ?1", params![id, liked as i64])?;
        Ok(())
    }

    /// Flip the liked flag and return the new value.
    pub fn toggle_liked(&self, id: TrackId) -> Result<bool> {
        self.conn
            .execute("UPDATE tracks SET liked = 1 - liked WHERE id = ?1", [id])?;
        Ok(self
            .conn
            .query_row("SELECT liked FROM tracks WHERE id = ?1", [id], |r| r.get::<_, i64>(0))?
            != 0)
    }

    pub fn has_video_id(&self, video_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM tracks WHERE video_id = ?1", [video_id], |_| Ok(()))
            .optional()?
            .is_some())
    }

    pub fn remove_track(&self, id: TrackId) -> Result<()> {
        self.conn.execute("DELETE FROM tracks WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---- playlists -------------------------------------------------------

    pub fn create_playlist(&self, name: &str) -> Result<i64> {
        self.conn
            .execute("INSERT OR IGNORE INTO playlists (name) VALUES (?1)", [name])?;
        Ok(self
            .conn
            .query_row("SELECT id FROM playlists WHERE name = ?1", [name], |r| r.get(0))?)
    }

    pub fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name FROM playlists ORDER BY name COLLATE NOCASE")?;
        let rows = stmt.query_map([], |r| Ok(Playlist { id: r.get(0)?, name: r.get(1)? }))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn playlists_without_track(&self, track_id: TrackId) -> Result<Vec<Playlist>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id, p.name FROM playlists p
             WHERE NOT EXISTS (SELECT 1 FROM playlist_tracks WHERE playlist_id = p.id AND track_id = ?1)
               AND NOT EXISTS (SELECT 1 FROM imported_playlist_items WHERE playlist_id = p.id AND track_id = ?1)
             ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([track_id], |row| Ok(Playlist { id: row.get(0)?, name: row.get(1)? }))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn rename_playlist(&self, id: i64, name: &str) -> Result<()> {
        self.conn
            .execute("UPDATE playlists SET name = ?2 WHERE id = ?1", params![id, name])?;
        Ok(())
    }

    pub fn delete_playlist(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM playlists WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn add_to_playlist(&self, playlist_id: i64, track_id: TrackId) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position)
             SELECT ?1, ?2, COALESCE((
                SELECT MAX(position) + 1 FROM (
                    SELECT position FROM playlist_tracks WHERE playlist_id = ?1
                    UNION ALL
                    SELECT position FROM imported_playlist_items WHERE playlist_id = ?1
                )
             ), 0)
             WHERE NOT EXISTS (
                SELECT 1 FROM imported_playlist_items WHERE playlist_id = ?1 AND track_id = ?2
             )",
            params![playlist_id, track_id],
        )?;
        Ok(())
    }

    pub fn remove_from_playlist(&self, playlist_id: i64, track_id: TrackId) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
            params![playlist_id, track_id],
        )?;
        tx.execute(
            "DELETE FROM imported_playlist_items WHERE playlist_id = ?1 AND track_id = ?2",
            params![playlist_id, track_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn playlist_tracks(&self, playlist_id: i64) -> Result<Vec<Track>> {
        Ok(self.playlist_entries(playlist_id)?.into_iter().filter_map(|entry| match entry {
            PlaylistEntry::Track { track, .. } => Some(track),
            PlaylistEntry::Unavailable { .. } => None,
        }).collect())
    }

    pub fn playlist_entries(&self, playlist_id: i64) -> Result<Vec<PlaylistEntry>> {
        let mut stmt = self.conn.prepare(
            "WITH entries AS (
                    SELECT track_id, position, 0 AS imported, '' AS title, '' AS artist
                    FROM playlist_tracks WHERE playlist_id = ?1
                    UNION ALL
                    SELECT track_id, position, 1, title, artist
                    FROM imported_playlist_items WHERE playlist_id = ?1
             ), ordered AS (
                SELECT *, ROW_NUMBER() OVER (PARTITION BY track_id ORDER BY position) AS occurrence
                FROM entries
             )
             SELECT t.id, t.path, t.title, t.artist, t.album, t.duration_ms, t.liked, t.video_id, t.added_at,
                    e.position, e.imported, e.title, e.artist
             FROM ordered e LEFT JOIN tracks t ON t.id = e.track_id
             WHERE e.track_id IS NULL OR e.occurrence = 1
             ORDER BY e.position",
        )?;
        let rows = stmt.query_map([playlist_id], |row| {
            let position = row.get(9)?;
            if row.get::<_, Option<TrackId>>(0)?.is_some() {
                Ok(PlaylistEntry::Track {
                    track: row_to_track(row)?,
                    import_position: (row.get::<_, i64>(10)? != 0).then_some(position),
                })
            } else {
                Ok(PlaylistEntry::Unavailable {
                    position,
                    title: row.get(11)?,
                    artist: row.get(12)?,
                })
            }
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    // ---- scanning --------------------------------------------------------

    pub fn add_music_folder(&self, path: &Path) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO music_folders (path) VALUES (?1)",
            [path.to_string_lossy().as_ref()],
        )?;
        Ok(())
    }

    pub fn music_folders(&self) -> Result<Vec<PathBuf>> {
        let mut stmt = self.conn.prepare("SELECT path FROM music_folders ORDER BY path")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Recursively index audio files under `dir`. Returns how many were added/updated.
    /// Files that fail to parse are still indexed by file name.
    pub fn scan_dir(&self, dir: &Path) -> Result<usize> {
        let mut files = Vec::new();
        collect_audio_files(dir, &mut files)?;
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut count = 0;
        for f in files {
            if !f.is_file() {
                continue;
            }
            let meta = read_metadata(&f);
            match self.upsert_track(&meta) {
                Ok(_) => count += 1,
                Err(e) => tracing::warn!("skipping {}: {e}", f.display()),
            }
        }
        self.conn.execute_batch("COMMIT")?;
        Ok(count)
    }

    /// Drop missing local tracks and retain YouTube tracks as online entries.
    pub fn prune_missing(&self) -> Result<usize> {
        let tracks = self.all_tracks()?;
        let mut removed = 0;
        for t in tracks {
            if let Some(path) = t.path.filter(|path| !path.exists()) {
                let path = path.to_string_lossy();
                removed += match t.video_id {
                    Some(video_id) => self.conn.execute(
                        "UPDATE tracks SET path = ?3 WHERE id = ?1 AND path = ?2",
                        params![t.id, path, online_key(&video_id)],
                    )?,
                    None => self.conn.execute(
                        "DELETE FROM tracks WHERE id = ?1 AND path = ?2",
                        params![t.id, path],
                    )?,
                };
            }
        }
        Ok(removed)
    }
}

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn collect_audio_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            collect_audio_files(&path, out)?;
        } else if is_audio(&path) && path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// Read tags + duration; fall back to the file stem for the title.
pub fn read_metadata(path: &Path) -> NewTrack {
    let fallback_title = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut nt = NewTrack {
        path: path.to_path_buf(),
        title: fallback_title,
        ..Default::default()
    };
    match lofty::read_from_path(path) {
        Ok(tagged) => {
            nt.duration_ms = tagged.properties().duration().as_millis() as u64;
            if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
                if let Some(t) = tag.title() {
                    if !t.trim().is_empty() {
                        nt.title = t.into_owned();
                    }
                }
                nt.artist = tag.artist().map(|s| s.into_owned()).unwrap_or_default();
                nt.album = tag.album().map(|s| s.into_owned()).unwrap_or_default();
            }
        }
        Err(e) => tracing::debug!("no tags for {}: {e}", path.display()),
    }
    nt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nt(path: &str, title: &str, artist: &str) -> NewTrack {
        NewTrack {
            path: PathBuf::from(path),
            title: title.into(),
            artist: artist.into(),
            ..Default::default()
        }
    }

    #[test]
    fn upsert_is_idempotent_by_path() {
        let lib = Library::open_in_memory().unwrap();
        let a = lib.upsert_track(&nt("/m/a.mp3", "Song A", "X")).unwrap();
        let b = lib.upsert_track(&nt("/m/a.mp3", "Song A v2", "X")).unwrap();
        assert_eq!(a, b);
        assert_eq!(lib.all_tracks().unwrap().len(), 1);
        assert_eq!(lib.get_track(a).unwrap().unwrap().title, "Song A v2");
    }

    #[test]
    fn search_matches_title_and_artist_case_insensitively() {
        let lib = Library::open_in_memory().unwrap();
        lib.upsert_track(&nt("/m/a.mp3", "Hello World", "Alpha")).unwrap();
        lib.upsert_track(&nt("/m/b.mp3", "Other", "Hello Band")).unwrap();
        lib.upsert_track(&nt("/m/c.mp3", "Nope", "Nobody")).unwrap();
        assert_eq!(lib.search("hello").unwrap().len(), 2);
        assert_eq!(lib.search("100%").unwrap().len(), 0);
    }

    #[test]
    fn liked_toggle() {
        let lib = Library::open_in_memory().unwrap();
        let id = lib.upsert_track(&nt("/m/a.mp3", "A", "")).unwrap();
        assert!(lib.toggle_liked(id).unwrap());
        assert_eq!(lib.liked_tracks().unwrap().len(), 1);
        assert!(!lib.toggle_liked(id).unwrap());
        assert!(lib.liked_tracks().unwrap().is_empty());
    }

    #[test]
    fn playlists_keep_order_and_ignore_duplicates() {
        let lib = Library::open_in_memory().unwrap();
        let a = lib.upsert_track(&nt("/m/a.mp3", "A", "")).unwrap();
        let b = lib.upsert_track(&nt("/m/b.mp3", "B", "")).unwrap();
        let pl = lib.create_playlist("Road trip").unwrap();
        assert_eq!(lib.create_playlist("Road trip").unwrap(), pl);
        lib.add_to_playlist(pl, b).unwrap();
        lib.add_to_playlist(pl, a).unwrap();
        lib.add_to_playlist(pl, b).unwrap();
        let ids: Vec<_> = lib.playlist_tracks(pl).unwrap().iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![b, a]);
        lib.remove_from_playlist(pl, b).unwrap();
        assert_eq!(lib.playlist_tracks(pl).unwrap().len(), 1);
    }

    #[test]
    fn deleting_track_cascades_to_playlists() {
        let lib = Library::open_in_memory().unwrap();
        let a = lib.upsert_track(&nt("/m/a.mp3", "A", "")).unwrap();
        let pl = lib.create_playlist("P").unwrap();
        lib.add_to_playlist(pl, a).unwrap();
        lib.remove_track(a).unwrap();
        assert!(lib.playlist_tracks(pl).unwrap().is_empty());
    }

    #[test]
    fn video_id_dedupe() {
        let lib = Library::open_in_memory().unwrap();
        let mut t = nt("/m/a.mp3", "A", "");
        t.video_id = Some("abc123".into());
        lib.upsert_track(&t).unwrap();
        assert!(lib.has_video_id("abc123").unwrap());
        assert!(!lib.has_video_id("zzz").unwrap());
    }

    #[test]
    fn saving_and_downloading_one_youtube_video_keeps_its_library_entry() {
        let lib = Library::open_in_memory().unwrap();
        let video = SearchResult {
            video_id: "abc_def-123".into(),
            title: "Saved song".into(),
            channel: "Artist".into(),
            duration_secs: Some(240),
        };
        let saved = lib.save_youtube_track(&video).unwrap();
        assert_eq!(lib.save_youtube_track(&video).unwrap(), saved);
        assert_eq!(lib.download_track_id(&video.video_id).unwrap(), None);
        let online = lib.search("saved song").unwrap().pop().unwrap();
        assert_eq!(online.duration_ms, 240_000);
        assert!(online.path.is_none());
        assert_eq!(lib.prune_missing().unwrap(), 0);

        let file = nt("/music/Saved song.mp3", "Saved song", "Artist");
        let scanned = lib.upsert_track(&file).unwrap();
        lib.conn
            .execute("UPDATE tracks SET added_at = 100 WHERE id = ?1", [scanned])
            .unwrap();
        let playlist = lib.create_playlist("Mixed sources").unwrap();
        lib.add_to_playlist(playlist, scanned).unwrap();
        lib.set_liked(scanned, true).unwrap();
        assert_eq!(lib.upsert_track(&NewTrack {
            video_id: Some(video.video_id.clone()),
            ..file
        }).unwrap(), saved);

        assert_eq!(lib.download_track_id(&video.video_id).unwrap(), Some(saved));
        assert!(lib.get_track(scanned).unwrap().is_none());
        assert_eq!(lib.all_tracks().unwrap().len(), 1);
        let downloaded = lib.playlist_tracks(playlist).unwrap().pop().unwrap();
        assert_eq!(downloaded.id, saved);
        assert_eq!(downloaded.added_at, 100);
        assert!(downloaded.path.is_some() && downloaded.liked);
    }

    #[test]
    fn scan_indexes_files_without_tags_by_filename() {
        let dir = std::env::temp_dir().join(format!("pl_scan_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/My Song.mp3"), b"not really audio").unwrap();
        std::fs::write(dir.join("readme.txt"), b"x").unwrap();
        let lib = Library::open_in_memory().unwrap();
        assert_eq!(lib.scan_dir(&dir).unwrap(), 1);
        assert_eq!(lib.all_tracks().unwrap()[0].title, "My Song");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn music_folders_are_remembered_without_duplicates() {
        let dir = std::env::temp_dir().join(format!("pl_folders_{}", std::process::id()));
        let db = dir.join("library.db");
        let folder = dir.join("Música");
        {
            let lib = Library::open(&db).unwrap();
            assert!(lib.music_folders().unwrap().is_empty());
            lib.add_music_folder(&folder).unwrap();
            lib.add_music_folder(&folder).unwrap();
        }
        {
            let lib = Library::open(&db).unwrap();
            assert_eq!(lib.music_folders().unwrap(), [folder]);
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
