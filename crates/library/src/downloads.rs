use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use player_core::TrackId;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::{Library, Result};

#[derive(Debug, PartialEq, Eq)]
pub struct Download {
    pub track_id: TrackId,
    pub video_id: String,
    pub title: String,
    pub path: PathBuf,
}

impl Library {
    pub fn downloaded_track_ids(&self, folder: &Path) -> Result<HashSet<TrackId>> {
        let mut query = self
            .conn
            .prepare("SELECT id, path FROM tracks WHERE video_id IS NOT NULL")?;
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
                "SELECT id FROM tracks WHERE video_id = ?1",
                [video_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn download_for_track(&self, id: TrackId, folder: &Path) -> Result<Option<Download>> {
        let download = self
            .conn
            .query_row(
                "SELECT video_id, title, path FROM tracks WHERE id = ?1 AND video_id IS NOT NULL",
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

    /// Remove the confirmed file and keep its YouTube entry in any playlists.
    pub fn delete_download(&self, confirmed: &Download, folder: &Path) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(current) = self.download_for_track(confirmed.track_id, folder)? else {
            return Ok(false);
        };
        if current.path != confirmed.path || current.video_id != confirmed.video_id {
            return Ok(false);
        }
        tx.execute(
            "UPDATE imported_playlist_items SET video_id = COALESCE(video_id, ?2) WHERE track_id = ?1",
            params![current.track_id, current.video_id],
        )?;
        tx.execute(
            "INSERT INTO imported_playlist_items (playlist_id, position, title, artist, album, video_id)
             SELECT p.playlist_id, p.position, t.title, t.artist, t.album, t.video_id
             FROM playlist_tracks p JOIN tracks t ON t.id = p.track_id
             WHERE p.track_id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM imported_playlist_items i WHERE i.playlist_id = p.playlist_id AND i.track_id = p.track_id
             )",
            [current.track_id],
        )?;
        self.remove_track(current.track_id)?;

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
    path.parent() == Some(folder) && crate::is_audio(path)
}

#[cfg(test)]
mod tests {
    use crate::NewTrack;

    use super::*;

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
        assert!(!lib.has_video_id(&target.video_id).unwrap());
        let missing = lib.resolve_playlist_import(playlist).unwrap();
        assert_eq!(missing[0].0, 0);
        assert_eq!(
            missing[0].1.video_id.as_deref(),
            Some(target.video_id.as_str())
        );

        let redownloaded = lib.upsert_track(&download).unwrap();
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
