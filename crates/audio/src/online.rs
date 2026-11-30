use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rodio::{ChannelCount, SampleRate, Source};
use tracing::{debug, info, warn};

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const SAMPLES_PER_MS: u64 = RATE as u64 * CHANNELS as u64 / 1000;
/// Bytes of PCM per second of audio (s16le, stereo).
const BYTES_PER_SEC: u64 = RATE as u64 * CHANNELS as u64 * 2;
/// How many of ffmpeg's last stderr lines to keep for the "stream ended" report.
const FFMPEG_TAIL_LINES: usize = 8;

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

/// Poisoned locks only mean another logging thread panicked; the data is still fine.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Host part of a URL. Stream URLs carry signed tokens in the path and query, so
/// only the host is ever logged.
fn host_of(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', '?']).next())
        .unwrap_or("?")
}

/// Replace every http(s) URL in `text` with `<url>`. ffmpeg error messages can
/// contain the full signed stream URL, and logs get pasted into bug reports.
fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("http") {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        if tail.starts_with("http://") || tail.starts_with("https://") {
            out.push_str("<url>");
            let end = tail
                .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ')' | '>'))
                .unwrap_or(tail.len());
            rest = &tail[end..];
        } else {
            out.push_str("http");
            rest = &tail[4..];
        }
    }
    out.push_str(rest);
    out
}

pub(crate) struct StreamProcess {
    child: Child,
    played: Arc<AtomicU64>,
    start_ms: u64,
    started: Instant,
    /// Why the reader thread stopped reading ffmpeg's output (EOF, read error...).
    pipe_end: Arc<Mutex<Option<String>>>,
    /// Last few ffmpeg stderr lines, URLs removed.
    ffmpeg_tail: Arc<Mutex<Vec<String>>>,
    /// ffmpeg's process state at the moment playback ran dry.
    status_at_end: Option<String>,
}

impl StreamProcess {
    pub(crate) fn start(input: OnlineAudio, start_ms: u64) -> Result<(Self, PcmSource), String> {
        info!(
            host = host_of(&input.url),
            start_ms,
            ffmpeg = %input.ffmpeg.display(),
            "starting ffmpeg stream"
        );
        let mut cmd = Command::new(input.ffmpeg);
        // `warning` (not `error`) so network trouble such as reconnects and
        // HTTP errors is visible in the log.
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-nostdin",
            "-rw_timeout",
            "15000000",
        ]);
        cmd.args(["-protocol_whitelist", "https,tls,tcp,crypto"]);
        // YouTube resets long-lived connections now and then ("connection reset
        // by peer"). Without these flags ffmpeg treats that as the end of the
        // file and exits cleanly, cutting the song off mid-way. With them it
        // reopens the link at the byte where it broke (waiting at most 5 s
        // between tries, so a dead link still fails promptly).
        cmd.args([
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_on_network_error",
            "1",
            "-reconnect_delay_max",
            "5",
        ]);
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
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let child = cmd.spawn().map_err(|err| {
            warn!("could not start ffmpeg: {err}");
            format!("Could not start FFmpeg: {err}")
        })?;
        let played = Arc::new(AtomicU64::new(0));
        let mut process = Self {
            child,
            played: played.clone(),
            start_ms,
            started: Instant::now(),
            pipe_end: Arc::new(Mutex::new(None)),
            ffmpeg_tail: Arc::new(Mutex::new(Vec::new())),
            status_at_end: None,
        };

        // Drain ffmpeg's stderr. Without this its explanation of a dropped
        // connection would be lost (and a full pipe could even block it).
        let stderr = process.child.stderr.take().expect("piped stderr");
        let tail = process.ffmpeg_tail.clone();
        std::thread::Builder::new()
            .name("stream-stderr".into())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut raw = Vec::new();
                loop {
                    raw.clear();
                    match reader.read_until(b'\n', &mut raw) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let text = String::from_utf8_lossy(&raw);
                    let line: String = redact_urls(text.trim()).chars().take(300).collect();
                    if line.is_empty() {
                        continue;
                    }
                    warn!(target: "ffmpeg", "{line}");
                    let mut tail = lock(&tail);
                    if tail.len() >= FFMPEG_TAIL_LINES {
                        tail.remove(0);
                    }
                    tail.push(line);
                }
            })
            .map_err(|err| format!("Could not start the audio stream: {err}"))?;

        let mut stdout = process.child.stdout.take().expect("piped stdout");
        let pipe_end = process.pipe_end.clone();
        let (tx, rx) = mpsc::sync_channel(24);
        std::thread::Builder::new()
            .name("stream-audio".into())
            .spawn(move || {
                let mut buf = [0; SAMPLES_PER_MS as usize * 20 * 2];
                let mut total_bytes: u64 = 0;
                let secs = |bytes: u64| bytes as f64 / BYTES_PER_SEC as f64;
                let reason = 'outer: loop {
                    let mut bytes = 0;
                    while bytes < buf.len() {
                        match stdout.read(&mut buf[bytes..]) {
                            Ok(0) => break,
                            Ok(n) => bytes += n,
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(err) => {
                                break 'outer format!(
                                    "read error after {:.1}s of audio: {err}",
                                    secs(total_bytes)
                                )
                            }
                        }
                    }
                    // Keep stereo frames aligned even if the pipe ends during a frame.
                    let frame_bytes = bytes - bytes % (CHANNELS as usize * 2);
                    if frame_bytes == 0 {
                        break format!("EOF after {:.1}s of audio", secs(total_bytes));
                    }
                    let samples = buf[..frame_bytes]
                        .chunks_exact(2)
                        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32_768.0)
                        .collect::<Vec<_>>();
                    if tx.send(samples).is_err() {
                        break format!(
                            "player dropped the stream after {:.1}s of audio",
                            secs(total_bytes)
                        );
                    }
                    total_bytes += frame_bytes as u64;
                    if bytes < buf.len() {
                        break format!("EOF after {:.1}s of audio", secs(total_bytes));
                    }
                };
                // A stream dropped on purpose (skip, seek, next) is routine.
                if reason.starts_with("player dropped") {
                    debug!("stream reader stopped: {reason}");
                } else {
                    info!("stream reader stopped: {reason}");
                }
                *lock(&pipe_end) = Some(reason);
            })
            .map_err(|err| format!("Could not start the audio stream: {err}"))?;
        Ok((process, PcmSource::new(rx, played)))
    }

    pub(crate) fn position_ms(&self) -> u64 {
        self.start_ms + self.played.load(Ordering::Relaxed) / SAMPLES_PER_MS
    }

    pub(crate) fn failed(&mut self) -> bool {
        let status = self.child.try_wait();
        self.status_at_end = Some(match &status {
            Ok(Some(status)) => format!("exited ({status})"),
            Ok(None) => "still running".into(),
            Err(err) => format!("could not check: {err}"),
        });
        self.played.load(Ordering::Relaxed) == 0
            || matches!(status, Ok(Some(status)) if !status.success())
    }

    /// One-line account of how the stream ended, for the log. Call after
    /// [`failed`](Self::failed). It may wait up to ~160 ms for ffmpeg to exit,
    /// so call it after the end-of-track event has been sent.
    pub(crate) fn end_report(&mut self) -> String {
        let at_end = self
            .status_at_end
            .clone()
            .unwrap_or_else(|| "not checked".into());
        let mut after = String::new();
        if at_end == "still running" {
            // ffmpeg may simply not have been reaped yet when the pipe closed.
            // Showing both states tells "died right at EOF" from "alive but silent".
            let mut exited = None;
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(20));
                if let Ok(Some(status)) = self.child.try_wait() {
                    exited = Some(status);
                    break;
                }
            }
            after = match exited {
                Some(status) => format!(", then exited ({status}) within 160 ms"),
                None => ", still running 160 ms later".into(),
            };
        }
        let pipe = lock(&self.pipe_end)
            .clone()
            .unwrap_or_else(|| "reader still running".into());
        let tail = lock(&self.ffmpeg_tail).join(" | ");
        format!(
            "position {} ms (stream began at {} ms), ffmpeg ran {:.1}s, ffmpeg {at_end}{after}, pipe: {pipe}, last ffmpeg messages: [{tail}]",
            self.position_ms(),
            self.start_ms,
            self.started.elapsed().as_secs_f64(),
        )
    }
}

impl Drop for StreamProcess {
    fn drop(&mut self) {
        debug!(
            "stream process dropped after {:.1}s",
            self.started.elapsed().as_secs_f64()
        );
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
    /// Set while the player is being fed silence because ffmpeg has no data yet.
    underrun_since: Option<Instant>,
    underruns: u32,
}

impl PcmSource {
    fn new(rx: mpsc::Receiver<Vec<f32>>, played: Arc<AtomicU64>) -> Self {
        Self {
            rx,
            chunk: Vec::new().into_iter(),
            played,
            samples: 0,
            silence_remaining: 0,
            underrun_since: None,
            underruns: 0,
        }
    }

    /// Called when real audio data arrives (or the stream ends) after silence.
    fn end_underrun(&mut self) {
        if let Some(since) = self.underrun_since.take() {
            self.underruns += 1;
            let ms = since.elapsed().as_millis();
            let at = self.samples as f64 / (RATE as f64 * CHANNELS as f64);
            if ms >= 100 {
                warn!(
                    "audio underrun #{}: {ms} ms of silence after {at:.1}s of audio (the network or ffmpeg is too slow)",
                    self.underruns
                );
            } else {
                debug!("short audio underrun #{}: {ms} ms at {at:.1}s", self.underruns);
            }
        }
    }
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
                    self.end_underrun();
                    self.chunk = samples.into_iter();
                    self.chunk.next()?
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if self.underrun_since.is_none() {
                        self.underrun_since = Some(Instant::now());
                    }
                    self.silence_remaining = CHANNELS - 1;
                    return Some(0.0);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.end_underrun();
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
        let mut source = PcmSource::new(rx, played.clone());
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

    #[test]
    fn urls_are_removed_from_ffmpeg_messages() {
        let line = "[https @ 0x1] HTTP error 403 Forbidden for https://rr1.googlevideo.com/videoplayback?sig=SECRET&expire=1 (retrying)";
        let clean = redact_urls(line);
        assert!(!clean.contains("SECRET") && !clean.contains("googlevideo"), "{clean}");
        assert_eq!(
            clean,
            "[https @ 0x1] HTTP error 403 Forbidden for <url> (retrying)"
        );
        assert_eq!(redact_urls("no links, but http is a word"), "no links, but http is a word");
        assert_eq!(redact_urls("日本語 https://a.b/c?d=1"), "日本語 <url>");
    }

    #[test]
    fn only_the_host_is_logged() {
        assert_eq!(
            host_of("https://rr1---sn-abc.googlevideo.com/videoplayback?sig=SECRET"),
            "rr1---sn-abc.googlevideo.com"
        );
        assert_eq!(host_of("not a url"), "?");
    }

    /// The reconnect options must reach ffmpeg, and as *input* options (before -i).
    #[cfg(unix)]
    #[test]
    fn ffmpeg_is_started_with_reconnect_options_before_the_input() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pl_args_ffmpeg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("ffmpeg");
        let args_file = dir.join("args.txt");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$@\" > '{}'\nexit 0\n", args_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (_process, source) = StreamProcess::start(
            OnlineAudio { ffmpeg: script, url: "https://x.googlevideo.com/v".into(), user_agent: None },
            0,
        )
        .unwrap();
        let _ = source.count(); // wait for the fake ffmpeg to finish
        std::thread::sleep(Duration::from_millis(100));

        let args = std::fs::read_to_string(&args_file).unwrap();
        let input = args.find("-i https://").expect("input url");
        for option in ["-reconnect 1", "-reconnect_streamed 1", "-reconnect_on_network_error 1", "-reconnect_delay_max 5"] {
            let at = args.find(option).unwrap_or_else(|| panic!("missing {option} in: {args}"));
            assert!(at < input, "{option} must come before -i: {args}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A fake ffmpeg that delivers one second of audio, complains on stderr, and
    /// exits *successfully*: exactly the "connection dropped mid-song" shape.
    #[cfg(unix)]
    #[test]
    fn report_explains_a_stream_that_ends_early_without_leaking_the_url() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pl_fake_ffmpeg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("ffmpeg");
        std::fs::write(
            &script,
            "#!/bin/sh\nhead -c 192000 /dev/zero\necho 'Connection reset by peer while reading https://rr1.googlevideo.com/videoplayback?sig=SECRET' >&2\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (mut process, source) = StreamProcess::start(
            OnlineAudio {
                ffmpeg: script,
                url: "https://rr1.googlevideo.com/videoplayback?sig=SECRET".into(),
                user_agent: None,
            },
            5_000,
        )
        .unwrap();
        // Play the source to its end, the way the audio thread would.
        let samples = source.filter(|s| *s == 0.0).count();
        assert!(samples > 0);
        std::thread::sleep(Duration::from_millis(100));

        let failed = process.failed();
        let report = process.end_report();
        assert!(!failed, "a clean exit is not reported as a failure: {report}");
        assert!(report.contains("EOF after 1.0s of audio"), "{report}");
        assert!(report.contains("stream began at 5000 ms"), "{report}");
        assert!(report.contains("Connection reset by peer"), "{report}");
        assert!(report.contains("exited"), "{report}");
        assert!(!report.contains("SECRET") && !report.contains("googlevideo"), "{report}");
        std::fs::remove_dir_all(dir).ok();
    }
}
