use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use player_core::{is_youtube_video_id, TrackId};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::{online_key, Library, NewTrack, Result};

#[derive(Debug, PartialEq, Eq)]
pub struct Download {
    pub track_id: TrackId,
    pub video_id: String,
    pub title: String,
    pub path: PathBuf,
}

impl Library {
    /// Recover IDs for download files indexed by a library scan.
    pub fn restore_download_video_ids(&self, folder: &Path) -> Result<()> {
        let mut query = self
            .conn
            .prepare("SELECT id, path FROM tracks WHERE video_id IS NULL ORDER BY id")?;
        let rows = query.query_map([], |row| {
            Ok((row.get::<_, TrackId>(0)?, row.get::<_, String>(1)?))
        })?;
        let tracks = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, path) in tracks {
            let file = Path::new(&path);
            let Some(video_id) = file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.strip_suffix(']'))
                .and_then(|stem| stem.rsplit_once(" ["))
                .map(|(_, id)| id)
                .filter(|id| is_youtube_video_id(id))
            else {
                continue;
            };
            if !in_download_folder(file, folder)
                || !std::fs::symlink_metadata(file).is_ok_and(|meta| meta.file_type().is_file())
                || self.download_track_id(video_id)?.is_some()
            {
                continue;
            }
            let Some(track) = self.get_track(id)? else { continue };
            self.upsert_track(&NewTrack {
                path: file.to_path_buf(),
                title: track.title,
                artist: track.artist,
                album: track.album,
                duration_ms: track.duration_ms,
                video_id: Some(video_id.to_owned()),
            })?;
        }
        Ok(())
    }

    pub fn downloaded_track_ids(&self, folder: &Path) -> Result<HashSet<TrackId>> {
        let mut query = self
            .conn
            .prepare("SELECT id, path FROM tracks WHERE video_id IS NOT NULL AND path <> 'youtube:' || video_id")?;
        let rows = query.query_map([], |row| {
            Ok((row.get::<_, TrackId>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut ids = HashSet::new();
        for row in rows {
            let (id, path) = row?;
            if in_download_folder(Path::new(&path), folder) {
                ids.insert(id);
            }
        }
        Ok(ids)
    }

    pub fn download_track_id(&self, video_id: &str) -> Result<Option<TrackId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM tracks WHERE video_id = ?1 AND path <> 'youtube:' || video_id",
                [video_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn download_for_track(&self, id: TrackId, folder: &Path) -> Result<Option<Download>> {
        let download = self
            .conn
            .query_row(
                "SELECT video_id, title, path FROM tracks
                 WHERE id = ?1 AND video_id IS NOT NULL AND path <> 'youtube:' || video_id",
                [id],
                |row| {
                    Ok(Download {
                        track_id: id,
                        video_id: row.get(0)?,
                        title: row.get(1)?,
                        path: PathBuf::from(row.get::<_, String>(2)?),
                    })
                },
            )
            .optional()?;
        Ok(download.filter(|item| in_download_folder(&item.path, folder)))
    }

    /// Remove the confirmed file and retain the track as an online source.
    pub fn delete_download(&self, confirmed: &Download, folder: &Path) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(current) = self.download_for_track(confirmed.track_id, folder)? else {
            return Ok(false);
        };
        if current.path != confirmed.path || current.video_id != confirmed.video_id {
            return Ok(false);
        }
        tx.execute(
            "UPDATE tracks SET path = ?2 WHERE id = ?1",
            params![current.track_id, online_key(&current.video_id)],
        )?;

        // Reject links and directories. Treat a file already removed outside the app as gone.
        match std::fs::symlink_metadata(&current.path) {
            Ok(metadata) if metadata.file_type().is_file() => {
                if let Err(error) = std::fs::remove_file(&current.path) {
                    if error.kind() != ErrorKind::NotFound {
                        return Err(error.into());
                    }
                }
            }
            Ok(_) => {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "The download path is not a regular audio file",
                )
                .into())
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        tx.commit()?;
        Ok(true)
    }
}

fn in_download_folder(path: &Path, folder: &Path) -> bool {
    crate::is_audio(path)
        && path.parent().is_some_and(|parent| {
            parent == folder
                || matches!(
                    (std::fs::canonicalize(parent), std::fs::canonicalize(folder)),
                    (Ok(parent), Ok(folder)) if parent == folder
                )
        })
}

#[cfg(test)]
mod tests {
    use player_core::{ImportedPlaylist, ImportedTrack};

    use crate::NewTrack;

    use super::*;

    #[test]
    fn restores_a_scanned_download_before_importing_a_playlist() {
        let folder = std::env::temp_dir().join(format!("rustplayer-restore-{}", std::process::id()));
        let download_dir = folder.join("RustPlayer");
        std::fs::create_dir_all(&download_dir).unwrap();
        let video_id = "abc_def-123";
        let downloaded = download_dir.join(format!("Downloaded song [{video_id}].mp3"));
        let local = folder.join("Local song [dQw4w9WgXcQ].mp3");
        std::fs::write(&downloaded, b"fixture").unwrap();
        std::fs::write(&local, b"fixture").unwrap();

        let lib = Library::open_in_memory().unwrap();
        lib.scan_dir(&folder).unwrap();
        assert_eq!(lib.download_track_id(video_id).unwrap(), None);
        lib.restore_download_video_ids(&download_dir).unwrap();
        lib.restore_download_video_ids(&download_dir).unwrap();
        let track_id = lib.download_track_id(video_id).unwrap().unwrap();
        assert_eq!(lib.download_track_id("dQw4w9WgXcQ").unwrap(), None);

        let playlist = ImportedPlaylist {
            name: "YouTube playlist".into(),
            tracks: vec![ImportedTrack {
                title: String::new(),
                artist: String::new(),
                album: String::new(),
                video_id: Some(video_id.into()),
            }],
        };
        let ids = lib.import_playlists(&[playlist.clone(), playlist]).unwrap();
        for &id in &ids {
            assert!(lib.resolve_playlist_import(id).unwrap().is_empty());
            assert_eq!(lib.playlist_tracks(id).unwrap()[0].id, track_id);
        }
        assert!(lib
            .downloaded_track_ids(&download_dir)
            .unwrap()
            .contains(&track_id));
        let target = lib
            .download_for_track(track_id, &download_dir)
            .unwrap()
            .unwrap();
        assert!(lib.delete_download(&target, &download_dir).unwrap());
        assert!(lib.playlist_tracks(ids[0]).unwrap()[0].path.is_none());
        lib.remove_from_playlist(ids[0], track_id).unwrap();
        assert!(lib.resolve_playlist_import(ids[0]).unwrap().is_empty());
        assert!(lib.playlist_tracks(ids[1]).unwrap()[0].path.is_none());

        std::fs::write(&downloaded, b"fixture").unwrap();
        let redownloaded = lib
            .upsert_track(&NewTrack {
                path: downloaded.clone(),
                video_id: Some(video_id.into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(redownloaded, track_id);
        assert!(lib.resolve_playlist_import(ids[0]).unwrap().is_empty());
        assert!(lib.playlist_tracks(ids[0]).unwrap().is_empty());
        assert!(lib.resolve_playlist_import(ids[1]).unwrap().is_empty());
        assert_eq!(lib.playlist_tracks(ids[1]).unwrap()[0].id, redownloaded);

        std::fs::remove_file(downloaded).unwrap();
        std::fs::remove_file(local).unwrap();
        std::fs::remove_dir(download_dir).unwrap();
        std::fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn deletes_only_the_confirmed_download_and_keeps_its_place_in_the_playlist() {
        let folder = std::env::temp_dir().join(format!("rustplayer-delete-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let downloaded = folder.join("downloaded.mp3");
        let local = folder.join("local.mp3");
        let locked = folder.join("directory.mp3");
        std::fs::write(&downloaded, b"fixture").unwrap();
        std::fs::write(&local, b"fixture").unwrap();
        std::fs::create_dir_all(&locked).unwrap();

        let lib = Library::open_in_memory().unwrap();
        let download = NewTrack {
            title: "Downloaded track".into(),
            path: downloaded.clone(),
            video_id: Some("abc_def-123".into()),
            ..Default::default()
        };
        let downloaded_id = lib.upsert_track(&download).unwrap();
        let local_id = lib
            .upsert_track(&NewTrack {
                path: local.clone(),
                ..Default::default()
            })
            .unwrap();
        let locked_id = lib
            .upsert_track(&NewTrack {
                path: locked.clone(),
                video_id: Some("dQw4w9WgXcQ".into()),
                ..Default::default()
            })
            .unwrap();
        let playlist = lib.create_playlist("Test playlist").unwrap();
        lib.add_to_playlist(playlist, downloaded_id).unwrap();
        lib.add_to_playlist(playlist, local_id).unwrap();
        lib.set_liked(downloaded_id, true).unwrap();

        assert!(lib.download_for_track(local_id, &folder).unwrap().is_none());
        assert!(lib
            .download_for_track(downloaded_id, &folder.join("different"))
            .unwrap()
            .is_none());
        let target = lib.download_for_track(locked_id, &folder).unwrap().unwrap();
        assert!(lib.delete_download(&target, &folder).is_err());
        assert!(lib.get_track(locked_id).unwrap().is_some());

        let target = lib
            .download_for_track(downloaded_id, &folder)
            .unwrap()
            .unwrap();
        assert!(lib.delete_download(&target, &folder).unwrap());
        assert!(!downloaded.exists());
        assert!(local.exists());
        assert_eq!(lib.download_track_id(&target.video_id).unwrap(), None);
        let online = &lib.playlist_tracks(playlist).unwrap()[0];
        assert_eq!(online.id, downloaded_id);
        assert_eq!(online.video_id.as_deref(), Some(target.video_id.as_str()));
        assert!(online.path.is_none() && online.liked);

        let redownloaded = lib.upsert_track(&download).unwrap();
        assert_eq!(redownloaded, downloaded_id);
        assert!(lib.resolve_playlist_import(playlist).unwrap().is_empty());
        let tracks = lib.playlist_tracks(playlist).unwrap();
        assert_eq!(
            tracks.iter().map(|track| track.id).collect::<Vec<_>>(),
            [redownloaded, local_id]
        );
        std::fs::remove_file(local).unwrap();
        std::fs::remove_dir(locked).unwrap();
        std::fs::remove_dir(folder).unwrap();
    }
}
