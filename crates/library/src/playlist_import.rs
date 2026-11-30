use std::collections::HashMap;
use std::path::Path;

use player_core::{is_youtube_video_id, ImportedPlaylist, ImportedTrack, TrackId};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde::Deserialize;

use crate::{save_youtube_source, Library, Result as LibraryResult};

impl Library {
    pub fn import_playlists(&self, playlists: &[ImportedPlaylist]) -> LibraryResult<Vec<i64>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut ids = Vec::with_capacity(playlists.len());
        for playlist in playlists {
            let name = playlist.name.trim();
            let name = if name.is_empty() {
                "Imported playlist"
            } else {
                name
            };
            let mut candidate = name.to_owned();
            let mut copy = 2;
            while tx.execute(
                "INSERT INTO playlists (name) VALUES (?1) ON CONFLICT(name) DO NOTHING",
                [&candidate],
            )? == 0
            {
                candidate = format!("{name} ({copy})");
                copy += 1;
            }
            let id = tx.last_insert_rowid();
            let mut insert = tx.prepare_cached(
                "INSERT INTO imported_playlist_items (playlist_id, position, title, artist, album, video_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (position, track) in playlist.tracks.iter().enumerate() {
                insert.execute(params![
                    id,
                    position as i64,
                    track.title,
                    track.artist,
                    track.album,
                    track.video_id
                ])?;
            }
            ids.push(id);
        }
        Self::resolve_import_entries(&tx, None)?;
        tx.commit()?;
        Ok(ids)
    }

    pub fn resolve_playlist_import(
        &self,
        playlist_id: i64,
    ) -> LibraryResult<Vec<(i64, ImportedTrack)>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let unmatched = Self::resolve_import_entries(&tx, Some(playlist_id))?;
        tx.commit()?;
        Ok(unmatched)
    }

    pub fn resolve_playlist_imports(&self) -> LibraryResult<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::resolve_import_entries(&tx, None)?;
        tx.commit()?;
        Ok(())
    }

    fn resolve_import_entries(
        conn: &Connection,
        playlist_id: Option<i64>,
    ) -> LibraryResult<Vec<(i64, ImportedTrack)>> {
        let pending = {
            let mut stmt = conn.prepare(
                "SELECT playlist_id, position, title, artist, album, video_id FROM imported_playlist_items
                 WHERE track_id IS NULL AND (?1 IS NULL OR playlist_id = ?1)
                 ORDER BY playlist_id, position",
            )?;
            let rows = stmt.query_map([playlist_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    ImportedTrack {
                        title: row.get(2)?,
                        artist: row.get(3)?,
                        album: row.get(4)?,
                        video_id: row.get(5)?,
                    },
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if pending.is_empty() {
            return Ok(Vec::new());
        }

        let mut by_video = HashMap::new();
        let mut by_song: HashMap<_, Vec<_>> = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT id, title, artist, album, video_id,
                        video_id IS NOT NULL AND path = 'youtube:' || video_id FROM tracks",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: TrackId = row.get(0)?;
                let title: String = row.get(1)?;
                let artist: String = row.get(2)?;
                let album: String = row.get(3)?;
                if let Some(video_id) = row.get::<_, Option<String>>(4)? {
                    by_video.insert(video_id, id);
                }
                let online = row.get::<_, bool>(5)?;
                if !online && !title.trim().is_empty() && !artist.trim().is_empty() {
                    by_song
                        .entry((normalized(&title), normalized(&artist)))
                        .or_default()
                        .push((id, normalized(&album)));
                }
            }
        }

        let mut unmatched = Vec::new();
        {
            let mut update = conn.prepare_cached(
                "UPDATE imported_playlist_items SET track_id = ?3 WHERE playlist_id = ?1 AND position = ?2",
            )?;
            for (playlist_id, position, item) in pending {
                let id = item
                    .video_id
                    .as_ref()
                    .and_then(|id| by_video.get(id).copied())
                    .or_else(|| {
                        let candidates =
                            by_song.get(&(normalized(&item.title), normalized(&item.artist)))?;
                        if let [(id, _)] = candidates.as_slice() {
                            return Some(*id);
                        }
                        let album = normalized(&item.album);
                        if album.is_empty() {
                            return None;
                        }
                        let mut matches = candidates
                            .iter()
                            .filter(|(_, candidate)| candidate == &album);
                        let first = matches.next()?;
                        matches.next().is_none().then_some(first.0)
                    });
                let id = match (id, item.video_id.as_deref()) {
                    (None, Some(video_id)) if is_youtube_video_id(video_id) => {
                        Some(save_youtube_source(conn, video_id, &item.title, &item.artist, 0)?)
                    }
                    _ => id,
                };
                if let Some(id) = id {
                    update.execute(params![playlist_id, position, id])?;
                } else {
                    unmatched.push((position, item));
                }
            }
        }
        Ok(unmatched)
    }

    pub fn attach_playlist_file(
        &self,
        playlist_id: i64,
        position: i64,
        path: &Path,
    ) -> LibraryResult<bool> {
        if !crate::is_audio(path) || !path.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Choose a supported audio file",
            )
            .into());
        }
        let metadata = crate::read_metadata(path);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let track_id = self.upsert_track(&metadata)?;
        let changed = tx.execute(
            "UPDATE imported_playlist_items SET track_id = ?3
             WHERE playlist_id = ?1 AND position = ?2 AND (
                 track_id IS NULL OR EXISTS (
                     SELECT 1 FROM tracks WHERE id = track_id AND path = 'youtube:' || video_id
                 )
             )",
            params![playlist_id, position, track_id],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn remove_playlist_entry(&self, playlist_id: i64, position: i64) -> LibraryResult<()> {
        self.conn.execute(
            "DELETE FROM imported_playlist_items WHERE playlist_id = ?1 AND position = ?2",
            params![playlist_id, position],
        )?;
        Ok(())
    }
}

fn normalized(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("Could not open the export file ({0})")]
    Io(#[from] std::io::Error),
    #[error("Choose a Spotify Playlist JSON file from your account data export ({0})")]
    Json(#[from] serde_json::Error),
    #[error("Could not read the playlist CSV ({0})")]
    Csv(#[from] csv::Error),
    #[error("Choose a Spotify Playlist JSON or a playlist CSV with song names and artists or YouTube video IDs")]
    Unsupported,
    #[error("The export does not contain any songs to import")]
    Empty,
}

pub fn read_export(path: &Path) -> Result<Vec<ImportedPlaylist>, ImportError> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if !extension.eq_ignore_ascii_case("json") && !extension.eq_ignore_ascii_case("csv") {
        return Err(ImportError::Unsupported);
    }
    let contents = std::fs::read(path)?;
    let contents = contents.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&contents);
    if extension.eq_ignore_ascii_case("json") {
        return parse_spotify(contents);
    }
    let name = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Imported playlist");
    let name = name.strip_suffix("-videos").unwrap_or(name);
    Ok(vec![parse_csv(name, contents)?])
}

fn parse_spotify(contents: &[u8]) -> Result<Vec<ImportedPlaylist>, ImportError> {
    let export: SpotifyExport = serde_json::from_slice(contents)?;
    let playlists = export
        .playlists
        .into_iter()
        .filter_map(|playlist| {
            let tracks: Vec<_> = playlist
                .items
                .into_iter()
                .filter_map(SpotifyItem::into_track)
                .collect();
            (!tracks.is_empty()).then_some(ImportedPlaylist {
                name: playlist.name,
                tracks,
            })
        })
        .collect::<Vec<_>>();
    if playlists.is_empty() {
        Err(ImportError::Empty)
    } else {
        Ok(playlists)
    }
}

#[derive(Deserialize)]
struct SpotifyExport {
    playlists: Vec<SpotifyPlaylist>,
}

#[derive(Deserialize)]
struct SpotifyPlaylist {
    name: String,
    items: Vec<SpotifyItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotifyItem {
    track: Option<SpotifyTrack>,
    local_track: Option<SpotifyLocalTrack>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SpotifyLocalTrack {
    Name(String),
    Metadata(SpotifyTrack),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotifyTrack {
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
}

impl SpotifyItem {
    fn into_track(self) -> Option<ImportedTrack> {
        let track = match (self.track, self.local_track) {
            (Some(track), _) | (None, Some(SpotifyLocalTrack::Metadata(track))) => track,
            (None, Some(SpotifyLocalTrack::Name(name))) => SpotifyTrack {
                track_name: Some(name),
                artist_name: None,
                album_name: None,
            },
            _ => return None,
        };
        let title = track.track_name?;
        if title.trim().is_empty() {
            return None;
        }
        Some(ImportedTrack {
            title,
            artist: track.artist_name.unwrap_or_default(),
            album: track.album_name.unwrap_or_default(),
            video_id: None,
        })
    }
}

fn parse_csv(name: &str, contents: &[u8]) -> Result<ImportedPlaylist, ImportError> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(contents);
    let mut rows = reader.records();
    // Older Takeout exports can contain playlist metadata before the video rows.
    let (video_id, title, artist, album) = loop {
        let header = rows.next().ok_or(ImportError::Unsupported)??;
        let column = |aliases: &[&str]| {
            header.iter().position(|field| {
                aliases
                    .iter()
                    .any(|alias| field.eq_ignore_ascii_case(alias))
            })
        };
        let video_id = column(&["Video ID"]);
        let title = column(&["Track Name", "Track Title", "Title"]);
        let artist = column(&["Artist Name(s)", "Artist Name", "Artist"]);
        let album = column(&["Album Name", "Album"]);
        if video_id.is_some() || (title.is_some() && artist.is_some()) {
            break (video_id, title, artist, album);
        }
    };

    let mut tracks = Vec::new();
    for row in rows {
        let row = row?;
        let value = |column: Option<usize>| column.and_then(|i| row.get(i)).unwrap_or_default();
        let id = value(video_id);
        let title = value(title);
        let video_id = is_youtube_video_id(id).then(|| id.to_owned());
        if video_id.is_some() || !title.is_empty() {
            tracks.push(ImportedTrack {
                title: title.to_owned(),
                artist: value(artist).to_owned(),
                album: value(album).to_owned(),
                video_id,
            });
        }
    }
    if tracks.is_empty() {
        return Err(ImportError::Empty);
    }
    Ok(ImportedPlaylist {
        name: name.to_owned(),
        tracks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewTrack, PlaylistEntry};

    #[test]
    fn reads_takeout_and_quoted_spotify_rows() {
        let takeout = b"Playlist ID,Playlist Title\r\nPLabc,My Playlist\r\n\r\nVideo ID,Playlist Video Creation Timestamp\r\nabc_def-123,2025-01-01\r\n";
        let from_youtube = parse_csv("My Playlist", takeout).unwrap();
        assert_eq!(
            from_youtube.tracks[0].video_id.as_deref(),
            Some("abc_def-123")
        );
        let spotify = "Track Name,Artist Name(s),Album Name\n\"Hello, World\",Björk,Album\n";
        let from_spotify = parse_csv("Spotify", spotify.as_bytes()).unwrap();
        assert_eq!(from_spotify.tracks[0].title, "Hello, World");
        assert_eq!(from_spotify.tracks[0].artist, "Björk");
    }

    #[test]
    fn existing_imports_keep_online_local_and_unavailable_songs_in_order() {
        let lib = Library::open_in_memory().unwrap();
        let playlist = lib.create_playlist("Existing import").unwrap();
        let local = lib.upsert_track(&NewTrack {
            path: "Downloaded.mp3".into(),
            title: "Downloaded".into(),
            video_id: Some("dQw4w9WgXcQ".into()),
            ..Default::default()
        }).unwrap();
        // Older versions left these rows unlinked until a matching file was found.
        for (position, title, video_id) in [
            (0, "Online", Some("abc_def-123")),
            (1, "Unmatched", None),
            (2, "Downloaded", Some("dQw4w9WgXcQ")),
        ] {
            lib.conn.execute(
                "INSERT INTO imported_playlist_items (playlist_id, position, title, artist, album, video_id)
                 VALUES (?1, ?2, ?3, '', '', ?4)",
                params![playlist, position, title, video_id],
            ).unwrap();
        }

        lib.resolve_playlist_imports().unwrap();
        let entries = lib.playlist_entries(playlist).unwrap();
        assert_eq!(entries.len(), 3);
        let online = entries[0].track().unwrap();
        assert!(online.path.is_none());
        assert_eq!(online.video_id.as_deref(), Some("abc_def-123"));
        assert_eq!(lib.youtube_track("abc_def-123").unwrap().unwrap().id, online.id);
        assert!(matches!(entries[1], PlaylistEntry::Unavailable { position: 1, .. }));
        assert_eq!(entries[2].track().unwrap().id, local);
        assert!(entries[2].track().unwrap().path.is_some());
        lib.remove_playlist_entry(playlist, 1).unwrap();
        assert_eq!(lib.playlist_entries(playlist).unwrap().len(), 2);
    }

    #[test]
    fn spotify_export_matches_owned_tracks_and_keeps_unmatched_entries_in_source_order() {
        let export = br#"{"playlists":[{"name":"Road trip","items":[
            {"track":{"trackName":"First","artistName":"Artist"}},
            {"episode":{"name":"Podcast"}},
            {"track":{"trackName":"Second","artistName":"Artist","albumName":"Studio"}}
        ]}]}"#;
        let playlists = parse_spotify(export).unwrap();
        assert_eq!(playlists[0].tracks.len(), 2);
        let lib = Library::open_in_memory().unwrap();
        let local = |title: &str, album: &str| NewTrack {
            path: format!("/{album}/{title}.mp3").into(),
            title: title.into(),
            artist: "ARTIST".into(),
            album: album.into(),
            ..Default::default()
        };
        let second = lib.upsert_track(&local("Second", "Studio")).unwrap();
        lib.upsert_track(&local("Second", "Live")).unwrap();

        let existing = lib.create_playlist("Road trip").unwrap();
        let imported = lib.import_playlists(&playlists).unwrap()[0];
        assert_ne!(existing, imported);
        assert_eq!(lib.playlists().unwrap()[1].name, "Road trip (2)");
        assert_eq!(
            lib.resolve_playlist_import(imported).unwrap()[0].1.title,
            "First"
        );
        assert_eq!(lib.playlist_tracks(imported).unwrap()[0].id, second);
        let remaining = lib.playlists_without_track(second).unwrap();
        assert_eq!(
            remaining
                .iter()
                .map(|playlist| playlist.id)
                .collect::<Vec<_>>(),
            [existing]
        );

        let first = lib.upsert_track(&local("First", "Studio")).unwrap();
        assert!(lib.resolve_playlist_import(imported).unwrap().is_empty());
        let ids: Vec<_> = lib
            .playlist_tracks(imported)
            .unwrap()
            .into_iter()
            .map(|track| track.id)
            .collect();
        assert_eq!(ids, [first, second]);
        lib.remove_track(first).unwrap();
        assert_eq!(
            lib.resolve_playlist_import(imported).unwrap()[0].1.title,
            "First"
        );
    }
}
