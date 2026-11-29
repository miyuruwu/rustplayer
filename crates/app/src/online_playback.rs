use player_audio::{AudioCmd, OnlineAudio};
use player_core::{format_duration, SearchResult};
use player_downloader::{DownloadError, YoutubeAudio};
use tokio::sync::watch;

use crate::{App, NetCmd};

pub(super) struct OnlinePlayback {
    pub(super) track: SearchResult,
    resolved: Option<YoutubeAudio>,
    cancel: Option<watch::Sender<()>>,
    requested_markers: bool,
}

impl App {
    pub(super) fn request_online(&mut self, track: SearchResult, position: u64, playing: bool) {
        self.generation += 1;
        self.audio.send(AudioCmd::Stop);
        let (cancel, receiver) = watch::channel(());
        let duration = track.duration_secs.unwrap_or_default().saturating_mul(1000);
        if let Some(ui) = self.ui() {
            ui.set_now_title(track.title.clone().into());
            let artist = if track.channel.is_empty() {
                "YouTube".into()
            } else {
                format!("YouTube · {}", track.channel)
            };
            ui.set_now_artist(artist.into());
            ui.set_playing_online(true);
            ui.set_online_buffering(true);
            ui.set_is_playing(playing);
            ui.set_duration_ms(duration as f32);
            ui.set_duration_text(format_duration(duration).into());
        }
        self.now = None;
        self.playing = playing;
        self.ended = false;
        self.show_position(position);
        self.banner("");
        self.push_tracks();
        let video_id = track.video_id.clone();
        self.online = Some(OnlinePlayback {
            track,
            resolved: None,
            cancel: Some(cancel),
            requested_markers: self.skip_non_music,
        });
        if self
            .net
            .send(NetCmd::ResolveOnline {
                generation: self.generation,
                video_id,
                mark_segments: self.skip_non_music,
                cancel: receiver,
            })
            .is_err()
        {
            self.online_ready(Err(DownloadError::Other(
                "Restart Rust Player and try again".into(),
            )));
        }
    }

    pub(super) fn online_ready(&mut self, result: Result<YoutubeAudio, DownloadError>) {
        let Some(online) = &mut self.online else {
            return;
        };
        online.cancel = None;
        match result {
            Ok(audio) => {
                if let Some(ui) = self.ui() {
                    if audio.duration_ms > 0 {
                        ui.set_duration_ms(audio.duration_ms as f32);
                        ui.set_duration_text(format_duration(audio.duration_ms).into());
                    }
                    if !self.playing {
                        ui.set_online_buffering(false);
                    }
                }
                self.online
                    .as_mut()
                    .expect("online playback exists")
                    .resolved = Some(audio);
                self.seek_online(self.position_ms);
            }
            Err(error) => {
                self.finish_online();
                self.banner(format!("Could not play from YouTube. {error}"));
            }
        }
    }

    pub(super) fn seek_online(&mut self, ms: u64) {
        let resolved = self
            .online
            .as_ref()
            .and_then(|online| online.resolved.as_ref());
        let Some(audio) = resolved else {
            self.show_position(ms);
            return;
        };
        let mut position = if audio.duration_ms > 0 {
            ms.min(audio.duration_ms - 1)
        } else {
            ms
        };
        if self.skip_non_music {
            if let Some(end) = skip_target(&audio.skip_ranges, position) {
                if audio.duration_ms > 0 && end >= audio.duration_ms {
                    self.on_online_tail_skipped(position);
                    return;
                }
                position = end;
            }
        }
        self.generation += 1;
        self.audio.send(AudioCmd::LoadOnline {
            generation: self.generation,
            input: OnlineAudio {
                ffmpeg: audio.ffmpeg.clone(),
                url: audio.url.clone(),
                user_agent: audio.user_agent.clone(),
            },
            position_ms: position,
            paused: !self.playing,
        });
        if let Some(ui) = self.ui() {
            ui.set_online_buffering(self.playing);
        }
        self.show_position(position);
    }

    pub(super) fn online_position(&mut self, ms: u64) {
        if ms > self.position_ms {
            if let Some(ui) = self.ui() {
                ui.set_online_buffering(false);
            }
        }
        self.show_position(ms);
        let audio = self
            .online
            .as_ref()
            .and_then(|online| online.resolved.as_ref());
        if let Some(audio) = audio.filter(|_| self.skip_non_music && self.playing) {
            if skip_target(&audio.skip_ranges, ms).is_some() {
                self.seek_online(ms);
            }
        }
    }

    pub(super) fn set_skip_non_music(&mut self, enabled: bool) {
        self.skip_non_music = enabled;
        if let Some(online) = self.online.as_ref().filter(|_| enabled && !self.ended) {
            if online.requested_markers {
                self.online_position(self.position_ms);
            } else {
                self.request_online(online.track.clone(), self.position_ms, self.playing);
            }
        }
    }

    fn on_online_tail_skipped(&mut self, position: u64) {
        if position == 0 {
            self.finish_online();
        } else {
            self.on_track_ended();
        }
    }

    pub(super) fn finish_online(&mut self) {
        self.generation += 1;
        self.audio.send(AudioCmd::Stop);
        self.ended = true;
        self.playing = false;
        self.show_position(0);
        if let Some(ui) = self.ui() {
            ui.set_is_playing(false);
            ui.set_online_buffering(false);
        }
    }
}

fn skip_target(ranges: &[(u64, u64)], position: u64) -> Option<u64> {
    ranges
        .iter()
        .find(|&&(start, end)| position >= start && position < end)
        .map(|&(_, end)| end)
}

#[cfg(test)]
mod tests {
    use super::skip_target;

    #[test]
    fn skips_only_while_inside_a_marked_segment() {
        let ranges = [(0, 1200), (20_500, 22_000)];
        assert_eq!(skip_target(&ranges, 0), Some(1200));
        assert_eq!(skip_target(&ranges, 1200), None);
        assert_eq!(skip_target(&ranges, 21_000), Some(22_000));
        assert_eq!(skip_target(&ranges, 22_000), None);
    }
}
