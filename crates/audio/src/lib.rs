//! Audio engine: one dedicated thread owns the output device and the player,
//! so playback never blocks on the UI or the database.
//!
//! Talk to it with [`AudioCmd`]; it reports back with [`AudioEvent`] through
//! the callback given to [`AudioEngine::spawn`]. Every `Load` carries a
//! `generation` number that is echoed in events, so the app can ignore a stale
//! `Ended` from a track it already replaced.

use std::fs::File;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};
use tracing::{debug, info, warn};

mod online;
pub use online::OnlineAudio;
use online::StreamProcess;

#[derive(Debug)]
pub enum AudioCmd {
    /// Replace the current track. Starts playing unless `paused` is set.
    Load { generation: u64, path: PathBuf, paused: bool },
    LoadOnline { generation: u64, input: OnlineAudio, position_ms: u64, paused: bool },
    Play,
    Pause,
    Seek { ms: u64 },
    /// Linear 0.0..=1.0 slider value; a perceptual curve is applied internally.
    SetVolume(f32),
    Stop,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    Position { generation: u64, ms: u64 },
    /// The track finished on its own (not because of Stop/Load).
    Ended { generation: u64 },
    /// `fatal` means the current track could not play at all (as opposed to,
    /// say, a failed seek on a track that keeps playing).
    Error { generation: u64, message: String, fatal: bool },
}

pub struct AudioEngine {
    tx: Sender<AudioCmd>,
    handle: Option<JoinHandle<()>>,
}

impl AudioEngine {
    pub fn spawn(on_event: impl Fn(AudioEvent) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || run(rx, on_event))
            .expect("failed to spawn audio thread");
        AudioEngine { tx, handle: Some(handle) }
    }

    pub fn send(&self, cmd: AudioCmd) {
        // If the thread is gone there is nothing useful to do with the error.
        let _ = self.tx.send(cmd);
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.tx.send(AudioCmd::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Slider position -> gain. Squaring feels closer to how loudness is perceived.
fn gain(slider: f32) -> f32 {
    let v = slider.clamp(0.0, 1.0);
    v * v
}

struct State {
    sink: Option<MixerDeviceSink>,
    player: Option<Player>,
    stream: Option<StreamProcess>,
    generation: u64,
    loaded: bool,
    slider_volume: f32,
}

impl State {
    fn ensure_sink(&mut self) -> Result<&MixerDeviceSink, String> {
        if self.sink.is_none() {
            let sink = DeviceSinkBuilder::open_default_sink()
                .map_err(|e| format!("could not open audio device: {e}"))?;
            self.sink = Some(sink);
        }
        Ok(self.sink.as_ref().expect("just set"))
    }

    fn stop(&mut self) {
        if self.stream.is_some() {
            debug!(generation = self.generation, "stopping online stream");
        }
        if let Some(p) = self.player.take() {
            p.stop();
        }
        self.stream = None;
        self.loaded = false;
    }

    fn play_source(&mut self, source: impl Source + Send + 'static, paused: bool) -> Result<(), String> {
        let volume = gain(self.slider_volume);
        let mixer = self.ensure_sink()?.mixer().clone();
        let player = Player::connect_new(&mixer);
        player.set_volume(volume);
        if paused {
            player.pause();
        }
        player.append(source);
        self.player = Some(player);
        self.loaded = true;
        Ok(())
    }

    fn load(&mut self, generation: u64, path: PathBuf, paused: bool) -> Result<(), String> {
        self.stop();
        self.generation = generation;
        let file = File::open(&path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let source = Decoder::try_from(file)
            .map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
        self.play_source(source, paused)
    }

    fn load_online(&mut self, generation: u64, input: OnlineAudio, position_ms: u64, paused: bool) -> Result<(), String> {
        self.stop();
        self.generation = generation;
        let (stream, source) = StreamProcess::start(input, position_ms)?;
        self.play_source(source, paused)?;
        self.stream = Some(stream);
        Ok(())
    }
}

fn run(rx: mpsc::Receiver<AudioCmd>, on_event: impl Fn(AudioEvent)) {
    let mut st = State { sink: None, player: None, stream: None, generation: 0, loaded: false, slider_volume: 0.8 };

    loop {
        let tick_ms = if st.stream.is_some() { 75 } else { 250 };
        match rx.recv_timeout(Duration::from_millis(tick_ms)) {
            Ok(AudioCmd::Load { generation, path, paused }) => {
                info!(
                    generation,
                    paused,
                    file = ?path.file_name().unwrap_or_default(),
                    "load local file"
                );
                if let Err(message) = st.load(generation, path, paused) {
                    tracing::warn!("{message}");
                    on_event(AudioEvent::Error { generation, message, fatal: true });
                }
            }
            Ok(AudioCmd::LoadOnline { generation, input, position_ms, paused }) => {
                info!(generation, position_ms, paused, "load online stream");
                if let Err(message) = st.load_online(generation, input, position_ms, paused) {
                    warn!(generation, "online stream could not start: {message}");
                    on_event(AudioEvent::Error { generation, message, fatal: true });
                }
            }
            Ok(AudioCmd::Play) => {
                info!(generation = st.generation, online = st.stream.is_some(), "play");
                if let Some(p) = &st.player {
                    p.play();
                }
            }
            Ok(AudioCmd::Pause) => {
                info!(generation = st.generation, online = st.stream.is_some(), "pause");
                if let Some(p) = &st.player {
                    p.pause();
                }
            }
            Ok(AudioCmd::Seek { ms }) => {
                info!(generation = st.generation, ms, "seek");
                if let Some(p) = &st.player {
                    if let Err(e) = p.try_seek(Duration::from_millis(ms)) {
                        on_event(AudioEvent::Error {
                            generation: st.generation,
                            message: format!("seek failed: {e}"),
                            fatal: false,
                        });
                    }
                }
            }
            Ok(AudioCmd::SetVolume(v)) => {
                st.slider_volume = v.clamp(0.0, 1.0);
                if let Some(p) = &st.player {
                    p.set_volume(gain(st.slider_volume));
                }
            }
            Ok(AudioCmd::Stop) => {
                info!(generation = st.generation, "stop");
                st.stop();
            }
            Ok(AudioCmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }

        // Tick: report position, detect natural end of track.
        if st.loaded {
            if let Some(p) = &st.player {
                if p.empty() {
                    let generation = st.generation;
                    let mut stream = st.stream.take();
                    let failed = stream.as_mut().is_some_and(|stream| stream.failed());
                    st.loaded = false;
                    if failed {
                        on_event(AudioEvent::Error {
                            generation, fatal: true,
                            message: "The YouTube audio stream stopped. Try playing the song again.".into(),
                        });
                    } else {
                        on_event(AudioEvent::Ended { generation });
                    }
                    // Log after the event so the short wait for ffmpeg's exit
                    // status in `end_report` cannot delay playback.
                    match stream.as_mut().map(|stream| stream.end_report()) {
                        Some(report) if failed => warn!(generation, "online stream FAILED: {report}"),
                        Some(report) => info!(generation, "online stream ended: {report}"),
                        None => debug!(generation, "local track ended"),
                    }
                } else if !p.is_paused() {
                    on_event(AudioEvent::Position {
                        generation: st.generation,
                        ms: st.stream.as_ref().map_or_else(|| p.get_pos().as_millis() as u64, StreamProcess::position_ms),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn gain_curve_is_clamped_and_monotonic() {
        assert_eq!(gain(-1.0), 0.0);
        assert_eq!(gain(2.0), 1.0);
        assert!(gain(0.3) < gain(0.6));
    }

    #[test]
    fn loading_a_missing_file_reports_an_error_instead_of_panicking() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        {
            let engine = AudioEngine::spawn(move |e| sink.lock().unwrap().push(e));
            engine.send(AudioCmd::Load {
                generation: 7,
                path: PathBuf::from("/definitely/not/here.mp3"),
                paused: false,
            });
            std::thread::sleep(Duration::from_millis(100));
        } // drop joins the thread
        let events = events.lock().unwrap();
        assert!(matches!(
            events.first(),
            Some(AudioEvent::Error { generation: 7, .. })
        ));
    }
}
