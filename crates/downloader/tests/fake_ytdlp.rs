//! Runs the real subprocess plumbing against a fake `yt-dlp` shell script.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use player_core::JobState;
use player_downloader::{download, search, AudioFormat, DownloadError, Tools};
use tokio::sync::watch;

fn fake_tools(dir: &Path, script: &str) -> Tools {
    let path = dir.join("yt-dlp");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    Tools { ytdlp: path, ffmpeg_dir: Some(dir.to_path_buf()) }
}

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pl_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[tokio::test(flavor = "current_thread")]
async fn search_parses_fake_output() {
    let dir = temp("search");
    let tools = fake_tools(
        &dir,
        r#"#!/bin/sh
echo '{"id":"aaaaaaaaaaa","title":"One","channel":"Ch","duration":61}'
echo 'garbage line'
echo '{"id":"bbbbbbbbbbb","title":"Two","uploader":"Up","duration":null}'
"#,
    );
    let r = search(&tools, "anything", 5).await.unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].duration_secs, Some(61));
    assert_eq!(r[1].channel, "Up");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "current_thread")]
async fn download_reports_progress_and_returns_final_path() {
    let dir = temp("dl_ok");
    let out = dir.join("out");
    let final_file = out.join("Song [aaaaaaaaaaa].mp3");
    let tools = fake_tools(
        &dir,
        &format!(
            r#"#!/bin/sh
echo "PGR|downloading|  10.0%|1.0MiB/s"
echo "PGR|downloading|  80.0%|2.0MiB/s"
echo "PGR|finished|100%|NA"
touch "{p}"
echo "{p}"
"#,
            p = final_file.display()
        ),
    );
    let (_tx, rx) = watch::channel(false);
    let mut states = Vec::new();
    let path = download(&tools, "aaaaaaaaaaa", &out, AudioFormat::Mp3, |s| states.push(s), rx)
        .await
        .unwrap();
    assert_eq!(path, final_file);
    assert_eq!(states.first(), Some(&JobState::Resolving));
    assert!(states.contains(&JobState::Downloading { percent: 80.0, speed: "2.0MiB/s".into() }));
    assert_eq!(states.last(), Some(&JobState::Converting));
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "current_thread")]
async fn download_failure_is_classified_from_stderr() {
    let dir = temp("dl_fail");
    let tools = fake_tools(&dir, "#!/bin/sh\necho 'ERROR: Video unavailable' >&2\nexit 1\n");
    let (_tx, rx) = watch::channel(false);
    let err = download(&tools, "aaaaaaaaaaa", &dir.join("o"), AudioFormat::Mp3, |_| {}, rx)
        .await
        .unwrap_err();
    assert_eq!(err, DownloadError::VideoUnavailable);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_kills_the_process() {
    let dir = temp("dl_cancel");
    let tools = fake_tools(&dir, "#!/bin/sh\necho 'PGR|downloading|  1.0%|1MiB/s'\nsleep 30\n");
    let (tx, rx) = watch::channel(false);
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tx.send(true).unwrap();
    });
    let started = std::time::Instant::now();
    let err = download(&tools, "aaaaaaaaaaa", &dir.join("o"), AudioFormat::Mp3, |_| {}, rx)
        .await
        .unwrap_err();
    canceller.await.unwrap();
    assert_eq!(err, DownloadError::Cancelled);
    assert!(started.elapsed().as_secs() < 5, "cancel must not wait for the process");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_video_id_never_spawns() {
    let dir = temp("dl_bad");
    let tools = fake_tools(&dir, "#!/bin/sh\ntouch spawned\n");
    let (_tx, rx) = watch::channel(false);
    let err = download(&tools, "--exec evil", &dir, AudioFormat::Mp3, |_| {}, rx).await.unwrap_err();
    assert_eq!(err, DownloadError::InvalidVideoId);
    assert!(!dir.join("spawned").exists());
    std::fs::remove_dir_all(dir).ok();
}
