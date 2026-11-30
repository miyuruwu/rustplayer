use player_audio::AudioCmd;
use player_core::TrackId;
use player_library::Download;

use crate::App;

impl App {
    pub(super) fn ask_to_delete_download(&mut self, track_id: TrackId) {
        let Some(ui) = self.ui() else { return };
        match self.lib.download_for_track(track_id, &self.download_dir) {
            Ok(Some(download)) => {
                let title = download.title.as_str().into();
                let path = download.path.to_string_lossy().as_ref().into();
                self.pending_download_delete = Some(download);
                ui.invoke_show_delete_download(title, path);
            }
            Ok(None) => self.banner("This song has no download managed by Rust Player."),
            Err(error) => self.banner(format!("Could not find the download. {error}")),
        }
    }

    pub(super) fn finish_delete_download(&mut self, confirmed: bool) {
        if let Some(download) = self.pending_download_delete.take().filter(|_| confirmed) {
            self.delete_download(&download);
        }
    }

    fn delete_download(&mut self, download: &Download) {
        match self.lib.delete_download(download, &self.download_dir) {
            Ok(true) => {
                if self
                    .now
                    .as_ref()
                    .is_some_and(|track| track.id == download.track_id)
                {
                    self.generation += 1;
                    self.audio.send(AudioCmd::Stop);
                    self.playing = false;
                    self.ended = true;
                    self.show_position(0);
                    if let Some(ui) = self.ui() {
                        ui.set_is_playing(false);
                    }
                }
                self.jobs.retain(|job| job.video_id != download.video_id);
                self.refresh_tracks();
                self.push_results();
                self.push_jobs();
                self.banner("Download deleted from this computer.");
            }
            Ok(false) => self.banner("This download changed. Select the song again to delete it."),
            Err(error) => self.banner(format!("Could not delete the download. {error}")),
        }
    }
}
