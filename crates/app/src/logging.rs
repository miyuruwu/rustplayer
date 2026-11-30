//! Log file setup. The Windows release build has no console window, so
//! everything goes to `rustplayer.log` next to the library database.
//!
//! The default level is `info`, which records every playback decision
//! (load, pause, seek, skip, stream end) without per-tick noise. Set the
//! environment variable `RUSTPLAYER_LOG` to `debug` for more detail, or
//! `warn` for less.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing::level_filters::LevelFilter;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

fn level_from_env() -> LevelFilter {
    std::env::var("RUSTPLAYER_LOG")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(LevelFilter::INFO)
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

/// Start logging to `path`. Returns the path on success; logging problems must
/// never stop the player, so failures only return `None`.
pub fn init(path: &Path) -> Option<PathBuf> {
    let file = open_log(path).ok()?;
    tracing_subscriber::fmt()
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .with_max_level(level_from_env())
        .try_init()
        .ok()?;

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
        "Rust Player {} starting ({} {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    Some(path.to_path_buf())
}

/// Record the yt-dlp and ffmpeg versions. An outdated yt-dlp is a common cause
/// of broken streams. Runs on a background thread so startup is not delayed.
pub fn log_tool_versions(ytdlp: PathBuf, ffmpeg_dir: Option<PathBuf>) {
    let ffmpeg = ffmpeg_dir.map(|dir| dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" }));
    let _ = std::thread::Builder::new().name("tool-versions".into()).spawn(move || {
        let first_line = |program: &Path, arg: &str| -> String {
            let mut cmd = std::process::Command::new(program);
            cmd.arg(arg).stdin(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // no console window flash
            }
            match cmd.output() {
                Ok(out) => String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("(no output)")
                    .trim()
                    .to_string(),
                Err(err) => format!("could not run: {err}"),
            }
        };
        tracing::info!("yt-dlp version: {}", first_line(&ytdlp, "--version"));
        if let Some(ffmpeg) = ffmpeg {
            tracing::info!("ffmpeg: {}", first_line(&ffmpeg, "-version"));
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

        assert_eq!(init(&path), Some(path.clone()));
        tracing::info!("hello from the test");
        tracing::debug!("debug lines are hidden by default");

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("hello from the test"), "{text}");
        assert!(text.contains("starting"), "{text}");
        assert!(!text.contains("debug lines"), "{text}");
        assert!(dir.join("rustplayer.old.log").exists(), "old log should be kept");
        std::fs::remove_dir_all(&dir).ok();
    }
}
