use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use rodio::{ChannelCount, SampleRate, Source};

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const SAMPLES_PER_MS: u64 = RATE as u64 * CHANNELS as u64 / 1000;

#[derive(Clone)]
pub struct OnlineAudio {
    pub ffmpeg: PathBuf,
    pub url: String,
    pub user_agent: Option<String>,
}

impl std::fmt::Debug for OnlineAudio {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OnlineAudio")
            .finish_non_exhaustive()
    }
}

pub(crate) struct StreamProcess {
    child: Child,
    played: Arc<AtomicU64>,
    start_ms: u64,
}

impl StreamProcess {
    pub(crate) fn start(input: OnlineAudio, start_ms: u64) -> Result<(Self, PcmSource), String> {
        let mut cmd = Command::new(input.ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-rw_timeout",
            "15000000",
        ]);
        cmd.args(["-protocol_whitelist", "https,tls,tcp,crypto"]);
        if let Some(agent) = input.user_agent {
            cmd.args(["-user_agent", &agent]);
        }
        if start_ms > 0 {
            cmd.args([
                "-ss",
                &format!("{}.{:03}", start_ms / 1000, start_ms % 1000),
            ]);
        }
        cmd.args(["-i", &input.url, "-map", "0:a:0", "-vn", "-f", "s16le"])
            .args([
                "-ar",
                &RATE.to_string(),
                "-ac",
                &CHANNELS.to_string(),
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let child = cmd
            .spawn()
            .map_err(|err| format!("Could not start FFmpeg: {err}"))?;
        let played = Arc::new(AtomicU64::new(0));
        let mut process = Self {
            child,
            played: played.clone(),
            start_ms,
        };
        let mut stdout = process.child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::sync_channel(24);
        std::thread::Builder::new()
            .name("stream-audio".into())
            .spawn(move || {
                let mut buf = [0; SAMPLES_PER_MS as usize * 20 * 2];
                loop {
                    let mut bytes = 0;
                    while bytes < buf.len() {
                        match stdout.read(&mut buf[bytes..]) {
                            Ok(0) => break,
                            Ok(n) => bytes += n,
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => return,
                        }
                    }
                    // Keep stereo frames aligned even if the pipe ends during a frame.
                    let frame_bytes = bytes - bytes % (CHANNELS as usize * 2);
                    if frame_bytes == 0 {
                        return;
                    }
                    let samples = buf[..frame_bytes]
                        .chunks_exact(2)
                        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32_768.0)
                        .collect::<Vec<_>>();
                    if tx.send(samples).is_err() || bytes < buf.len() {
                        return;
                    }
                }
            })
            .map_err(|err| format!("Could not start the audio stream: {err}"))?;
        Ok((
            process,
            PcmSource {
                rx,
                chunk: Vec::new().into_iter(),
                played,
                samples: 0,
                silence_remaining: 0,
            },
        ))
    }

    pub(crate) fn position_ms(&self) -> u64 {
        self.start_ms + self.played.load(Ordering::Relaxed) / SAMPLES_PER_MS
    }

    pub(crate) fn failed(&mut self) -> bool {
        self.played.load(Ordering::Relaxed) == 0
            || matches!(self.child.try_wait(), Ok(Some(status)) if !status.success())
    }
}

impl Drop for StreamProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) struct PcmSource {
    rx: mpsc::Receiver<Vec<f32>>,
    chunk: std::vec::IntoIter<f32>,
    played: Arc<AtomicU64>,
    samples: u64,
    silence_remaining: u16,
}

impl Iterator for PcmSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.silence_remaining > 0 {
            self.silence_remaining -= 1;
            return Some(0.0);
        }
        let sample = match self.chunk.next() {
            Some(sample) => sample,
            None => match self.rx.try_recv() {
                Ok(samples) => {
                    self.chunk = samples.into_iter();
                    self.chunk.next()?
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.silence_remaining = CHANNELS - 1;
                    return Some(0.0);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.played.store(self.samples, Ordering::Relaxed);
                    return None;
                }
            },
        };
        self.samples += 1;
        if self.samples % SAMPLES_PER_MS == 0 {
            self.played.store(self.samples, Ordering::Relaxed);
        }
        Some(sample)
    }
}

impl Source for PcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        ChannelCount::new(CHANNELS).unwrap()
    }
    fn sample_rate(&self) -> SampleRate {
        SampleRate::new(RATE).unwrap()
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underrun_outputs_a_complete_silent_frame_without_advancing_media_position() {
        let (tx, rx) = mpsc::sync_channel(1);
        let played = Arc::new(AtomicU64::new(0));
        let mut source = PcmSource {
            rx,
            chunk: Vec::new().into_iter(),
            played: played.clone(),
            samples: 0,
            silence_remaining: 0,
        };
        assert_eq!(source.next(), Some(0.0));
        tx.send(vec![0.25, 0.5]).unwrap();
        assert_eq!(source.next(), Some(0.0));
        assert_eq!(played.load(Ordering::Relaxed), 0);
        assert_eq!(source.next(), Some(0.25));
        assert_eq!(source.next(), Some(0.5));
        drop(tx);
        assert_eq!(source.next(), None);
        assert_eq!(played.load(Ordering::Relaxed), 2);
    }
}
