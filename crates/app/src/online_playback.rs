use player_audio::{AudioCmd, OnlineAudio};
use player_core::{format_duration, SearchResult, TrackId};
use player_downloader::{DownloadError, YoutubeAudio};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::{App, NetCmd};

pub(super) struct OnlinePlayback {
    pub(super) track: SearchResult,
    pub(super) track_id: Option<TrackId>,
    resolved: Option<YoutubeAudio>,
    cancel: Option<watch::Sender<()>>,
    requested_markers: bool,
    resume: ResumeState,
}

/// A stream that ends more than this far before the song's real end was cut off.
const CUT_OFF_MS: u64 = 3000;
/// How many times in a row a cut-off stream is restarted before giving up.
const MAX_RESUMES: u8 = 3;
/// Playback this far from the previous cut-off counts as progress (a new incident).
const PROGRESS_MS: u64 = 5000;

/// Bookkeeping for restarting a stream that the network cut off.
#[derive(Debug, Default)]
struct ResumeState {
    /// Where the previous cut-off happened.
    at_ms: u64,
    /// Restarts in a row that made no progress.
    attempts: u8,
}

#[derive(Debug, PartialEq, Eq)]
enum EndVerdict {
    /// The song really finished.
    Finished,
    /// The stream died early: restart it from the same position.
    Resume,
    /// It keeps dying at the same spot: stop trying.
    GiveUp,
}

/// Decide what an "ended" event means. Pure, so it is easy to test.
fn judge_end(state: &mut ResumeState, position_ms: u64, duration_ms: u64) -> EndVerdict {
    if duration_ms == 0 || duration_ms.saturating_sub(position_ms) <= CUT_OFF_MS {
        return EndVerdict::Finished;
    }
    if position_ms.abs_diff(state.at_ms) >= PROGRESS_MS {
        state.attempts = 0;
    }
    state.at_ms = position_ms;
    state.attempts += 1;
    if state.attempts > MAX_RESUMES {
        EndVerdict::GiveUp
    } else {
        EndVerdict::Resume
    }
}

impl App {
    pub(super) fn request_online(
        &mut self,
        track: SearchResult,
        track_id: Option<TrackId>,
        position: u64,
        playing: bool,
    ) {
        self.generation += 1;
        info!(
            video_id = %track.video_id,
            ?track_id,
            position,
            playing,
            generation = self.generation,
            skip_non_music = self.skip_non_music,
            "play online"
        );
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
        let video_id = track.video_id.clone();
        self.online = Some(OnlinePlayback {
            track,
            track_id,
            resolved: None,
            cancel: Some(cancel),
            requested_markers: self.skip_non_music,
            resume: ResumeState::default(),
        });
        self.push_tracks();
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
                info!(
                    duration_ms = audio.duration_ms,
                    skip_ranges = ?audio.skip_ranges,
                    "online audio resolved"
                );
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
                warn!("could not resolve online audio: {error}");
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
                info!(from_ms = position, to_ms = end, duration_ms = audio.duration_ms, "skipping non-music segment");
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
                self.request_online(online.track.clone(), online.track_id, self.position_ms, self.playing);
            }
        }
    }

    fn on_online_tail_skipped(&mut self, position: u64) {
        info!(position, "the rest of the track is a skipped segment; ending playback");
        if position == 0 {
            self.finish_online();
        } else {
            self.on_track_ended();
        }
    }

    /// Log how an online track ended, and whether that was suspiciously early.
    /// A stream that dies mid-song still arrives here as a normal "ended" event
    /// when ffmpeg exits cleanly, so the position is the only giveaway.
    pub(super) fn log_online_ended(&self) {
        let Some(online) = &self.online else { return };
        let duration = online.resolved.as_ref().map_or(0, |audio| audio.duration_ms);
        let missing_ms = duration.saturating_sub(self.position_ms);
        if duration > 0 && missing_ms > CUT_OFF_MS {
            warn!(
                video_id = %online.track.video_id,
                position_ms = self.position_ms,
                duration_ms = duration,
                skip_non_music = self.skip_non_music,
                "online track ended {} s BEFORE its end: the stream was cut off (see the stream and ffmpeg lines just above)",
                missing_ms / 1000
            );
        } else {
            info!(
                video_id = %online.track.video_id,
                position_ms = self.position_ms,
                duration_ms = duration,
                "online track finished normally"
            );
        }
    }

    /// Called when an online track "ended". If it ended well before its real end
    /// the network cut it off, so restart the stream where it stopped. Returns
    /// `true` when playback was resumed (the caller must then not advance to the
    /// next track).
    pub(super) fn resume_cut_off_online(&mut self) -> bool {
        let position = self.position_ms;
        let Some(online) = &mut self.online else {
            return false;
        };
        let duration = online.resolved.as_ref().map_or(0, |audio| audio.duration_ms);
        match judge_end(&mut online.resume, position, duration) {
            EndVerdict::Finished => false,
            EndVerdict::Resume => {
                info!(
                    position_ms = position,
                    duration_ms = duration,
                    attempt = online.resume.attempts,
                    "stream was cut off; reconnecting from the same position"
                );
                self.seek_online(position);
                true
            }
            EndVerdict::GiveUp => {
                warn!(
                    position_ms = position,
                    duration_ms = duration,
                    "stream keeps getting cut off at the same place; giving up"
                );
                self.banner("The connection to YouTube keeps dropping. Try playing the song again.");
                false
            }
        }
    }

    pub(super) fn finish_online(&mut self) {
        info!(playing = self.playing, position_ms = self.position_ms, "online playback finished/stopped");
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
    use super::{judge_end, skip_target, EndVerdict, ResumeState};

    #[test]
    fn a_song_that_reaches_its_end_is_finished() {
        let mut state = ResumeState::default();
        assert_eq!(judge_end(&mut state, 271_000, 272_000), EndVerdict::Finished);
        assert_eq!(judge_end(&mut state, 272_000, 272_000), EndVerdict::Finished);
        // Unknown duration (live streams, missing metadata): never second-guess.
        assert_eq!(judge_end(&mut state, 10_000, 0), EndVerdict::Finished);
    }

    #[test]
    fn a_stream_cut_off_mid_song_is_resumed() {
        // The case from the bug report: ended at 141.9 s of 272 s.
        let mut state = ResumeState::default();
        assert_eq!(judge_end(&mut state, 141_890, 272_000), EndVerdict::Resume);
    }

    #[test]
    fn repeated_cut_offs_at_the_same_spot_give_up() {
        let mut state = ResumeState::default();
        assert_eq!(judge_end(&mut state, 50_000, 272_000), EndVerdict::Resume);
        assert_eq!(judge_end(&mut state, 50_100, 272_000), EndVerdict::Resume);
        assert_eq!(judge_end(&mut state, 50_100, 272_000), EndVerdict::Resume);
        assert_eq!(judge_end(&mut state, 50_100, 272_000), EndVerdict::GiveUp);
    }

    #[test]
    fn progress_between_cut_offs_resets_the_counter() {
        let mut state = ResumeState::default();
        for step in 1..=10 {
            // Each drop happens 30 s further on: this must never give up.
            assert_eq!(judge_end(&mut state, step * 20_000, 272_000), EndVerdict::Resume);
        }
    }

    #[test]
    fn skips_only_while_inside_a_marked_segment() {
        let ranges = [(0, 1200), (20_500, 22_000)];
        assert_eq!(skip_target(&ranges, 0), Some(1200));
        assert_eq!(skip_target(&ranges, 1200), None);
        assert_eq!(skip_target(&ranges, 21_000), Some(22_000));
        assert_eq!(skip_target(&ranges, 22_000), None);
    }
}
