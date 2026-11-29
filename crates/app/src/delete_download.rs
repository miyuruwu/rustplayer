use player_audio::AudioCmd;
use player_core::TrackId;
use player_library::Download;
use slint::ComponentHandle;

use crate::{with_app, App};

pub(super) fn confirm_delete_download(track_id: TrackId) {
    let target = with_app(
        |app| match app.lib.download_for_track(track_id, &app.download_dir) {
            Ok(Some(download)) => app.ui().map(|ui| (ui, download)),
            Ok(None) => {
                app.banner("This song has no download managed by Rust Player.");
                None
            }
            Err(error) => {
                app.banner(format!("Could not find the download. {error}"));
                None
            }
        },
    )
    .flatten();
    let Some((ui, download)) = target else { return };
    let message = format!(
        "Permanently delete the local file for “{}”?\n\n{}\n\nPlaylist entries will remain available online.",
        download.title, download.path.display(),
    );
    let choice = rfd::MessageDialog::new()
        .set_title("Delete downloaded song")
        .set_parent(&ui.window().window_handle())
        .set_level(rfd::MessageLevel::Warning)
        .set_description(message)
        .set_buttons(rfd::MessageButtons::YesNo)
        .show();
    if choice == rfd::MessageDialogResult::Yes {
        with_app(|app| app.delete_download(&download));
    }
}

impl App {
    fn delete_download(&mut self, download: &Download) {
        match self.lib.delete_download(download, &self.download_dir) {
            Ok(true) => {
                self.queue.remove(download.track_id);
                if self
                    .now
                    .as_ref()
                    .is_some_and(|track| track.id == download.track_id)
                {
                    self.generation += 1;
                    self.audio.send(AudioCmd::Stop);
                    self.now = None;
                    self.playing = false;
                    self.ended = false;
                    self.show_position(0);
                    if let Some(ui) = self.ui() {
                        ui.set_now_title("".into());
                        ui.set_now_artist("".into());
                        ui.set_is_playing(false);
                        ui.set_duration_ms(0.0);
                        ui.set_duration_text("0:00".into());
                    }
                }
                self.jobs.retain(|job| job.video_id != download.video_id);
                self.refresh_tracks();
                self.refresh_download_views();
                self.banner("Download deleted from this computer.");
            }
            Ok(false) => self.banner("This download changed. Select the song again to delete it."),
            Err(error) => self.banner(format!("Could not delete the download. {error}")),
        }
    }
}
