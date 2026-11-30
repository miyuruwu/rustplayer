//! Log to `rustplayer.log` next to the library database and mirror it to the
//! terminal in debug builds. `RUSTPLAYER_LOG` overrides the default verbosity.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use player_downloader::DownloadError;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::{filter::Targets, fmt, prelude::*, registry::LookupSpan};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

fn log_level(value: Option<&str>) -> LevelFilter {
    value
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(if cfg!(debug_assertions) {
            LevelFilter::DEBUG
        } else {
            LevelFilter::INFO
        })
}

fn log_targets(level: LevelFilter) -> Targets {
    Targets::new()
        .with_default(level.min(LevelFilter::WARN))
        .with_targets(
            [
                "rustplayer",
                "player_core",
                "player_audio",
                "player_library",
                "player_downloader",
                "ffmpeg",
            ]
            .into_iter()
            .map(|target| (target, level)),
        )
}

fn format_logs<S>() -> fmt::Layer<S>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fmt::layer().with_ansi(false).with_thread_names(true)
}

fn open_log(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Keep one previous log so a crash right before a restart is not lost.
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    OpenOptions::new().create(true).append(true).open(path)
}

pub fn init(path: &Path) {
    let level = log_level(std::env::var("RUSTPLAYER_LOG").ok().as_deref());
    let (file_layer, file_error) = match open_log(path) {
        Ok(file) => (Some(format_logs().with_writer(Mutex::new(file))), None),
        Err(error) => (None, Some(error)),
    };
    let console_layer = (cfg!(debug_assertions) || file_layer.is_none())
        .then(|| format_logs().with_writer(std::io::stderr));
    if tracing_subscriber::registry()
        .with(log_targets(level))
        .with(file_layer)
        .with(console_layer)
        .try_init()
        .is_err()
    {
        return;
    }
    if let Some(error) = file_error {
        tracing::warn!(%error, "Could not open the Rust Player log");
    }

    // With `panic = "abort"` a panic on any thread ends the app at once.
    // Record where it happened before that.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        tracing::error!(
            "PANIC on thread '{}': {info}",
            thread.name().unwrap_or("unnamed")
        );
        default_hook(info);
    }));

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        profile = if cfg!(debug_assertions) { "debug" } else { "release" },
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        pid = std::process::id(),
        log_level = %level,
        "Rust Player starting"
    );
}

/// Classify failures without copying subprocess output into the log.
pub fn download_error_kind(error: &DownloadError) -> &'static str {
    match error {
        DownloadError::YtDlpMissing => "yt_dlp_missing",
        DownloadError::FfmpegMissing => "ffmpeg_missing",
        DownloadError::Network => "network",
        DownloadError::VideoUnavailable => "video_unavailable",
        DownloadError::YtDlpOutdated => "yt_dlp_outdated",
        DownloadError::DiskFull => "disk_full",
        DownloadError::InvalidVideoId => "invalid_video_id",
        DownloadError::InvalidPlaylistLink => "invalid_playlist_link",
        DownloadError::EmptyPlaylist => "empty_playlist",
        DownloadError::Cancelled => "cancelled",
        DownloadError::Spawn(_) => "spawn",
        DownloadError::Other(_) => "other",
    }
}

/// Record the yt-dlp and ffmpeg versions. An outdated yt-dlp is a common cause
/// of broken streams. Runs on a background thread so startup is not delayed.
pub fn log_tool_versions(ytdlp: PathBuf, ffmpeg_dir: Option<PathBuf>) {
    let ffmpeg = ffmpeg_dir.map(|dir| {
        dir.join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        })
    });
    let _ = std::thread::Builder::new()
        .name("tool-versions".into())
        .spawn(move || {
            let probe = |tool: &str, program: &Path, arg: &str| {
                let mut cmd = std::process::Command::new(program);
                cmd.arg(arg).stdin(std::process::Stdio::null());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x0800_0000); // no console window flash
                }
                match cmd.output() {
                    Ok(out) if out.status.success() => {
                        let version = String::from_utf8_lossy(&out.stdout);
                        match version
                            .lines()
                            .next()
                            .map(str::trim)
                            .filter(|line| !line.is_empty())
                        {
                            Some(version) => tracing::info!(tool, version, "Tool version"),
                            None => tracing::warn!(tool, "Tool version probe returned no output"),
                        }
                    }
                    Ok(out) => {
                        tracing::warn!(tool, status = %out.status, "Tool version probe failed")
                    }
                    Err(error) => {
                        tracing::warn!(tool, %error, "Could not start tool version probe")
                    }
                };
            };
            probe("yt-dlp", &ytdlp, "--version");
            if let Some(ffmpeg) = ffmpeg {
                probe("ffmpeg", &ffmpeg, "-version");
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_messages_to_the_file_and_rotates_big_logs() {
        let dir = std::env::temp_dir().join(format!("pl_log_{}", std::process::id()));
        let path = dir.join("rustplayer.log");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, vec![b'x'; MAX_LOG_BYTES as usize + 1]).unwrap();

        let subscriber = tracing_subscriber::registry()
            .with(log_targets(LevelFilter::DEBUG))
            .with(format_logs().with_writer(Mutex::new(open_log(&path).unwrap())));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("hello from the test");
            tracing::debug!(target: "player_library", "development detail");
            tracing::debug!(target: "winit", "dependency noise");
            tracing::warn!(target: "winit", "dependency warning");
        });

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("hello from the test"), "{text}");
        assert!(text.contains("development detail"), "{text}");
        assert!(text.contains("dependency warning"), "{text}");
        assert!(!text.contains("dependency noise"), "{text}");
        let old_log = path.with_extension("old.log");
        assert!(old_log.exists(), "old log should be kept");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(old_log).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn explicit_log_level_overrides_build_default() {
        assert_eq!(log_level(Some(" warn ")), LevelFilter::WARN);
        assert_eq!(log_level(Some("off")), LevelFilter::OFF);
        assert_eq!(log_level(Some("unknown")), log_level(None));
    }
}
