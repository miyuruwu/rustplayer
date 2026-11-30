//! YouTube search and audio download via external `yt-dlp` (+ `ffmpeg`).
//!
//! Everything runs as a subprocess: no extraction logic lives in this app, so
//! when YouTube changes, updating `yt-dlp` is enough.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

pub use player_core::is_youtube_video_id as is_valid_video_id;
use player_core::{ImportedPlaylist, ImportedTrack, JobState, SearchResult};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DownloadError {
    #[error("yt-dlp was not found. Put it in the tools folder or on your PATH")]
    YtDlpMissing,
    #[error("ffmpeg was not found. Put it in the tools folder or on your PATH")]
    FfmpegMissing,
    #[error("no network connection")]
    Network,
    #[error("this video is unavailable")]
    VideoUnavailable,
    #[error("yt-dlp seems out of date; update it and try again")]
    YtDlpOutdated,
    #[error("the disk is full")]
    DiskFull,
    #[error("invalid video id")]
    InvalidVideoId,
    #[error("Paste a YouTube or YouTube Music playlist link that contains a list ID")]
    InvalidPlaylistLink,
    #[error("No songs could be read from this playlist. Check that the link is public or unlisted")]
    EmptyPlaylist,
    #[error("cancelled")]
    Cancelled,
    #[error("could not start yt-dlp: {0}")]
    Spawn(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, DownloadError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioFormat {
    #[default]
    Mp3,
    /// Keep AAC in an .m4a container: faster, no quality loss from re-encoding.
    M4a,
}

impl AudioFormat {
    fn ytdlp_name(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "mp3",
            AudioFormat::M4a => "m4a",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Tools {
    pub ytdlp: PathBuf,
    /// Folder that contains ffmpeg (passed to yt-dlp as --ffmpeg-location).
    pub ffmpeg_dir: Option<PathBuf>,
}

fn exe_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let name = exe_name(name);
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join(&name))
            .find(|p| p.is_file())
    })
}

impl Tools {
    /// Look for `yt-dlp`/`ffmpeg` in `<app_dir>/tools` first, then on PATH.
    pub fn locate(app_dir: &Path) -> Result<Tools> {
        let local = app_dir.join("tools");
        let ytdlp = [local.join(exe_name("yt-dlp"))]
            .into_iter()
            .find(|p| p.is_file())
            .or_else(|| find_in_path("yt-dlp"))
            .ok_or(DownloadError::YtDlpMissing)?;
        let ffmpeg_dir = if local.join(exe_name("ffmpeg")).is_file() {
            Some(local)
        } else {
            find_in_path("ffmpeg").and_then(|p| p.parent().map(Path::to_path_buf))
        };
        Ok(Tools { ytdlp, ffmpeg_dir })
    }

    pub fn require_ffmpeg(&self) -> Result<()> {
        if self.ffmpeg_dir.is_some() {
            Ok(())
        } else {
            Err(DownloadError::FfmpegMissing)
        }
    }

    pub fn ffmpeg(&self) -> Result<PathBuf> {
        self.require_ffmpeg()?;
        self.ffmpeg_dir.as_ref().map(|dir| dir.join(exe_name("ffmpeg"))).ok_or(DownloadError::FfmpegMissing)
    }
}

fn base_command(tools: &Tools) -> Command {
    let mut cmd = Command::new(&tools.ytdlp);
    cmd.stdin(Stdio::null())
        .kill_on_drop(true)
        // yt-dlp.exe is a Python program: without these it prints non-ASCII
        // titles (Japanese, Vietnamese...) in the console code page and mangles them.
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8");
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: don't flash a console window for every call.
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawResult {
    id: Option<String>,
    title: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    duration: Option<f64>,
}

/// Parse one `--dump-json` line from a flat search. Returns `None` for junk.
pub fn parse_search_line(line: &str) -> Option<SearchResult> {
    let raw: RawResult = serde_json::from_str(line.trim()).ok()?;
    let video_id = raw.id?;
    if !is_valid_video_id(&video_id) {
        return None;
    }
    Some(SearchResult {
        video_id,
        title: raw.title.unwrap_or_else(|| "(untitled)".into()),
        channel: raw.channel.or(raw.uploader).unwrap_or_default(),
        duration_secs: raw.duration.filter(|d| *d >= 0.0).map(|d| d as u64),
    })
}

pub async fn search(tools: &Tools, query: &str, limit: u32) -> Result<Vec<SearchResult>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, 25);
    let output = base_command(tools)
        .args(["--flat-playlist", "--dump-json", "--no-warnings", "--ignore-errors"])
        .arg(format!("ytsearch{limit}:{query}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| spawn_error(&e))?;

    let results: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse_search_line)
        .collect();

    if results.is_empty() && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(classify_error(&stderr));
    }
    Ok(results)
}

pub struct YoutubeAudio {
    pub ffmpeg: PathBuf,
    pub url: String,
    pub user_agent: Option<String>,
    pub duration_ms: u64,
    pub skip_ranges: Vec<(u64, u64)>,
}

pub async fn resolve_audio(tools: &Tools, video_id: &str, mark_segments: bool) -> Result<YoutubeAudio> {
    if !is_valid_video_id(video_id) {
        return Err(DownloadError::InvalidVideoId);
    }
    let ffmpeg = tools.ffmpeg()?;
    let mut cmd = base_command(tools);
    cmd.args([
        "--ignore-config", "--no-playlist", "--skip-download", "--no-warnings",
        "--socket-timeout", "10", "--extractor-retries", "1", "--dump-single-json",
        "-f", "bestaudio[protocol=https]/best[protocol=https]",
    ]);
    if mark_segments {
        cmd.args(["--sponsorblock-mark", "music_offtopic,sponsor"]);
    }
    cmd.args(["--", &format!("https://www.youtube.com/watch?v={video_id}")]);
    let started = std::time::Instant::now();
    tracing::info!(video_id, mark_segments, "resolving stream URL with yt-dlp");
    let output = tokio::time::timeout(Duration::from_secs(45), cmd.output())
        .await.map_err(|_| {
            tracing::warn!(video_id, "yt-dlp did not answer within 45 s");
            DownloadError::Other("Connecting to YouTube timed out".into())
        })?
        .map_err(|err| {
            tracing::warn!(video_id, "could not run yt-dlp: {err}");
            spawn_error(&err)
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let error = classify_error(&stderr);
        tracing::warn!(
            video_id, status = %output.status, elapsed_ms = started.elapsed().as_millis() as u64,
            "yt-dlp failed ({error:?}). Its last output: {}",
            stderr.lines().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ")
        );
        return Err(error);
    }
    tracing::info!(video_id, elapsed_ms = started.elapsed().as_millis() as u64, "yt-dlp resolved the stream");
    parse_stream(&output.stdout, ffmpeg)
}

fn parse_stream(contents: &[u8], ffmpeg: PathBuf) -> Result<YoutubeAudio> {
    #[derive(Deserialize)]
    struct Stream {
        url: String,
        duration: Option<f64>,
        http_headers: Option<Headers>,
        #[serde(default)]
        sponsorblock_chapters: Vec<Chapter>,
    }
    #[derive(Deserialize)]
    struct Headers {
        #[serde(rename = "User-Agent")]
        user_agent: Option<String>,
    }
    #[derive(Deserialize)]
    struct Chapter {
        start_time: f64,
        end_time: f64,
        category: String,
    }

    let stream: Stream = serde_json::from_slice(contents).map_err(|_| DownloadError::VideoUnavailable)?;
    let url = url::Url::parse(&stream.url).map_err(|_| DownloadError::VideoUnavailable)?;
    if url.scheme() != "https" || !url.host_str().is_some_and(|host| host.ends_with(".googlevideo.com")) {
        return Err(DownloadError::VideoUnavailable);
    }
    let duration_ms = (stream.duration.unwrap_or_default() * 1000.0) as u64;
    // Stream links are signed and expire. Log how long this one is valid for
    // (never the link itself): a song longer than that would be cut off.
    let expires_in_s = url
        .query_pairs()
        .find(|(key, _)| key == "expire")
        .and_then(|(_, value)| value.parse::<u64>().ok())
        .and_then(|at| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
            Some(at as i64 - now as i64)
        });
    tracing::info!(
        host = url.host_str().unwrap_or("?"), duration_ms, ?expires_in_s,
        skip_ranges = stream.sponsorblock_chapters.len(),
        "stream details"
    );
    let mut chapters: Vec<_> = stream.sponsorblock_chapters.into_iter().filter_map(|chapter| {
        if !matches!(chapter.category.as_str(), "music_offtopic" | "sponsor") {
            return None;
        }
        let start = (chapter.start_time * 1000.0) as u64;
        let mut end = (chapter.end_time * 1000.0) as u64;
        if duration_ms > 0 {
            end = end.min(duration_ms);
        }
        (end > start).then_some((start, end))
    }).collect();
    chapters.sort_unstable();
    let mut skip_ranges: Vec<(u64, u64)> = Vec::new();
    for (start, end) in chapters {
        if let Some(last) = skip_ranges.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            skip_ranges.push((start, end));
        }
    }
    Ok(YoutubeAudio {
        ffmpeg, url: stream.url, duration_ms, skip_ranges,
        user_agent: stream.http_headers.and_then(|headers| headers.user_agent)
            .filter(|agent| !agent.chars().any(char::is_control)),
    })
}

// ---------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------

fn youtube_playlist_url(link: &str) -> Result<String> {
    let url = url::Url::parse(link.trim()).map_err(|_| DownloadError::InvalidPlaylistLink)?;
    if url.scheme() != "https"
        || !matches!(url.host_str(), Some("music.youtube.com" | "www.youtube.com" | "youtube.com" | "m.youtube.com" | "youtu.be"))
    {
        return Err(DownloadError::InvalidPlaylistLink);
    }
    let id = url.query_pairs().find(|(key, _)| key == "list").map(|(_, value)| value);
    let id = id.filter(|id| {
        (2..=128).contains(&id.len())
            && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    }).ok_or(DownloadError::InvalidPlaylistLink)?;
    Ok(format!("https://www.youtube.com/playlist?list={id}"))
}

pub async fn read_youtube_playlist(tools: &Tools, link: &str) -> Result<ImportedPlaylist> {
    let url = youtube_playlist_url(link)?;
    let mut cmd = base_command(tools);
    cmd.args([
        "--ignore-config", "--yes-playlist", "--flat-playlist", "--dump-single-json",
        "--skip-download", "--no-warnings", "--",
    ]).arg(url);
    let output = tokio::time::timeout(Duration::from_secs(90), cmd.output())
        .await
        .map_err(|_| DownloadError::Other("Reading the playlist timed out. Try the link again".into()))?
        .map_err(|e| spawn_error(&e))?;
    if !output.status.success() {
        let error = classify_error(&String::from_utf8_lossy(&output.stderr));
        return Err(match error {
            DownloadError::VideoUnavailable => DownloadError::EmptyPlaylist,
            other => other,
        });
    }
    parse_youtube_playlist(&output.stdout)
}

fn parse_youtube_playlist(contents: &[u8]) -> Result<ImportedPlaylist> {
    #[derive(Deserialize)]
    struct RawPlaylist {
        title: Option<String>,
        entries: Vec<Option<RawEntry>>,
    }
    #[derive(Deserialize)]
    struct RawEntry {
        id: Option<String>,
        title: Option<String>,
        track: Option<String>,
        artist: Option<String>,
        channel: Option<String>,
        uploader: Option<String>,
        album: Option<String>,
    }

    let raw: RawPlaylist = serde_json::from_slice(contents).map_err(|_| DownloadError::EmptyPlaylist)?;
    let tracks: Vec<_> = raw.entries.into_iter().flatten().filter_map(|entry| {
        let video_id = entry.id.filter(|id| is_valid_video_id(id))?;
        let title = entry.track.or(entry.title).unwrap_or_default();
        let artist = entry.artist.or(entry.channel).or(entry.uploader).unwrap_or_default();
        Some(ImportedTrack {
            title,
            artist: artist.strip_suffix(" - Topic").unwrap_or(&artist).to_owned(),
            album: entry.album.unwrap_or_default(),
            video_id: Some(video_id),
        })
    }).collect();
    if tracks.is_empty() {
        return Err(DownloadError::EmptyPlaylist);
    }
    let name = raw.title.unwrap_or_else(|| "YouTube playlist".into());
    Ok(ImportedPlaylist { name, tracks })
}

#[cfg(test)]
mod playlist_tests {
    use super::*;

    #[test]
    fn accepts_youtube_music_share_links_and_rejects_other_hosts() {
        assert_eq!(
            youtube_playlist_url("https://music.youtube.com/playlist?list=PL_example&si=ignored").unwrap(),
            "https://www.youtube.com/playlist?list=PL_example",
        );
        assert_eq!(
            youtube_playlist_url("https://www.youtube.com.example/playlist?list=PL_example"),
            Err(DownloadError::InvalidPlaylistLink),
        );
        assert!(youtube_playlist_url("https://music.youtube.com/playlist?list=%2Fnot-an-id").is_err());
    }

    #[test]
    fn keeps_metadata_in_playlist_order() {
        let playlist = parse_youtube_playlist(br#"{"title":"Road trip","entries":[
            {"id":"abc_def-123","title":"Track 1","channel":"Artist - Topic"},
            null,
            {"id":"invalid"},
            {"id":"dQw4w9WgXcQ","title":"Video title","track":"Track 2","artist":"Artist"}
        ]}"#).unwrap();
        assert_eq!(playlist.name, "Road trip");
        assert_eq!(playlist.tracks.len(), 2);
        assert_eq!(playlist.tracks[0].artist, "Artist");
        assert_eq!(playlist.tracks[1].title, "Track 2");
    }

    #[test]
    fn stream_metadata_merges_only_marked_sponsor_and_non_music_segments() {
        let json = br#"{"url":"https://example.googlevideo.com/videoplayback","duration":12.5,
            "http_headers":{"User-Agent":"test"},"sponsorblock_chapters":[
                {"start_time":8,"end_time":15,"category":"sponsor"},
                {"start_time":6,"end_time":9,"category":"music_offtopic"},
                {"start_time":1,"end_time":5,"category":"intro"}
            ]}"#;
        let stream = parse_stream(json, "ffmpeg".into()).unwrap();
        assert_eq!(stream.duration_ms, 12_500);
        assert_eq!(stream.skip_ranges, [(6000, 12_500)]);
        assert_eq!(stream.user_agent.as_deref(), Some("test"));
        assert!(parse_stream(br#"{"url":"https://evil-googlevideo.com/"}"#, "ffmpeg".into()).is_err());
    }
}

pub fn build_download_args(
    tools: &Tools,
    video_id: &str,
    out_dir: &Path,
    format: AudioFormat,
) -> Vec<String> {
    let template = out_dir.join("%(title).120B [%(id)s].%(ext)s");
    let mut args: Vec<String> = [
        "--no-playlist",
        "--no-warnings",
        "--no-colors",
        "--newline",
        "--progress",
        "-f",
        "bestaudio/best",
        "-x",
        "--audio-format",
        format.ytdlp_name(),
        "--audio-quality",
        "0",
        "--embed-metadata",
        "--embed-thumbnail",
        "--convert-thumbnails",
        "jpg",
        "--progress-template",
        "download:PGR|%(progress.status)s|%(progress._percent_str)s|%(progress._speed_str)s",
        "--print",
        "after_move:filepath",
        "-o",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(template.to_string_lossy().into_owned());
    if let Some(dir) = &tools.ffmpeg_dir {
        args.push("--ffmpeg-location".into());
        args.push(dir.to_string_lossy().into_owned());
    }
    args.push("--".into());
    args.push(format!("https://www.youtube.com/watch?v={video_id}"));
    args
}

/// Find the finished file for `video_id` by scanning `dir` for `... [<id>].<ext>`.
/// This is the fallback when yt-dlp's printed path can't be trusted (encoding
/// problems with non-ASCII titles). Picks the most recently modified match.
pub fn find_output_file(dir: &Path, video_id: &str, format: AudioFormat) -> Option<PathBuf> {
    let marker = format!("[{video_id}]");
    let ext = format.ytdlp_name();
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let p = e.path();
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            name.contains(&marker)
                && p.extension().map(|x| x.eq_ignore_ascii_case(ext)).unwrap_or(false)
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

/// Parse a line produced by our `--progress-template`.
pub fn parse_progress_line(line: &str) -> Option<JobState> {
    let rest = line.trim().strip_prefix("PGR|")?;
    let mut parts = rest.splitn(3, '|');
    let status = parts.next()?;
    let percent = parts.next().unwrap_or("").trim();
    let speed = parts.next().unwrap_or("").trim();
    match status {
        "downloading" => {
            let percent = percent.trim_end_matches('%').trim().parse::<f32>().unwrap_or(0.0);
            let speed = if speed.contains("Unknown") || speed == "NA" { "" } else { speed };
            Some(JobState::Downloading { percent: percent.clamp(0.0, 100.0), speed: speed.to_string() })
        }
        "finished" => Some(JobState::Converting),
        _ => None,
    }
}

/// Map yt-dlp's stderr to a friendly error.
pub fn classify_error(stderr: &str) -> DownloadError {
    let s = stderr.to_ascii_lowercase();
    if s.contains("ffmpeg") && (s.contains("not found") || s.contains("not installed") || s.contains("ffprobe")) {
        DownloadError::FfmpegMissing
    } else if s.contains("no space left") || s.contains("disk full") {
        DownloadError::DiskFull
    } else if s.contains("video unavailable")
        || s.contains("private video")
        || s.contains("has been removed")
        || s.contains("not available in your country")
        || s.contains("members-only")
    {
        DownloadError::VideoUnavailable
    } else if s.contains("getaddrinfo")
        || s.contains("temporary failure in name resolution")
        || s.contains("network is unreachable")
        || s.contains("timed out")
        || s.contains("connection reset")
        || s.contains("unable to download webpage")
    {
        DownloadError::Network
    } else if s.contains("sign in to confirm")
        || s.contains("http error 403")
        || s.contains("unable to extract")
        || s.contains("nsig")
    {
        DownloadError::YtDlpOutdated
    } else {
        let last = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("unknown error")
            .trim()
            .trim_start_matches("ERROR: ")
            .to_string();
        DownloadError::Other(last)
    }
}

fn spawn_error(e: &std::io::Error) -> DownloadError {
    if e.kind() == std::io::ErrorKind::NotFound {
        DownloadError::YtDlpMissing
    } else {
        DownloadError::Spawn(e.to_string())
    }
}

/// Download `video_id` into `out_dir`. `on_state` is called for every state
/// change. Send `true` on the `cancel` channel to abort (the process is killed).
/// Returns the final file path.
pub async fn download(
    tools: &Tools,
    video_id: &str,
    out_dir: &Path,
    format: AudioFormat,
    mut on_state: impl FnMut(JobState),
    mut cancel: watch::Receiver<bool>,
) -> Result<PathBuf> {
    if !is_valid_video_id(video_id) {
        return Err(DownloadError::InvalidVideoId);
    }
    tools.require_ffmpeg()?;
    std::fs::create_dir_all(out_dir).map_err(|e| DownloadError::Other(e.to_string()))?;

    on_state(JobState::Resolving);
    let mut child = base_command(tools)
        .args(build_download_args(tools, video_id, out_dir, format))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(&e))?;

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    // Keep only the tail of stderr; it is only used to explain failures.
    let stderr_task = tokio::spawn(async move {
        let mut tail: Vec<String> = Vec::new();
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            tail.push(l);
            if tail.len() > 30 {
                tail.remove(0);
            }
        }
        tail.join("\n")
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut final_path: Option<PathBuf> = None;
    loop {
        tokio::select! {
            changed = cancel.changed() => {
                if changed.is_err() || *cancel.borrow() {
                    let _ = child.kill().await;
                    return Err(DownloadError::Cancelled);
                }
            }
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        if let Some(state) = parse_progress_line(&line) {
                            on_state(state);
                        } else if !line.trim().is_empty() && !line.starts_with("PGR|") {
                            // Anything else on stdout is the --print after_move:filepath line.
                            final_path = Some(PathBuf::from(line.trim()));
                        }
                    }
                    Ok(None) => break,
                    // A line that isn't valid UTF-8 must not abort the download.
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
                    Err(e) => return Err(DownloadError::Other(e.to_string())),
                }
            }
        }
    }

    let status = child.wait().await.map_err(|e| DownloadError::Other(e.to_string()))?;
    let stderr_text = stderr_task.await.unwrap_or_default();
    if !status.success() {
        return Err(classify_error(&stderr_text));
    }
    // Trust the printed path only if it exists; otherwise look the file up by id.
    final_path
        .filter(|p| p.exists())
        .or_else(|| find_output_file(out_dir, video_id, format))
        .ok_or_else(|| {
            DownloadError::Other(format!(
                "download finished but the output file was not found in {}",
                out_dir.display()
            ))
        })
}

/// Run `yt-dlp -U` and return its output (for an "Update yt-dlp" button).
pub async fn update_ytdlp(tools: &Tools) -> Result<String> {
    let out = base_command(tools)
        .arg("-U")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| spawn_error(&e))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        Err(DownloadError::Other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_search_json() {
        let line = r#"{"id":"dQw4w9WgXcQ","title":"Never Gonna Give You Up","channel":"Rick Astley","duration":212.0}"#;
        let r = parse_search_line(line).unwrap();
        assert_eq!(r.video_id, "dQw4w9WgXcQ");
        assert_eq!(r.channel, "Rick Astley");
        assert_eq!(r.duration_secs, Some(212));
    }

    #[test]
    fn search_parser_handles_missing_fields_and_junk() {
        let r = parse_search_line(r#"{"id":"abcdefghijk","title":null,"duration":null,"uploader":"U"}"#).unwrap();
        assert_eq!(r.channel, "U");
        assert_eq!(r.duration_secs, None);
        assert!(parse_search_line("not json").is_none());
        assert!(parse_search_line(r#"{"id":"short"}"#).is_none());
    }

    #[test]
    fn video_id_validation_blocks_options() {
        assert!(is_valid_video_id("dQw4w9WgXcQ"));
        assert!(!is_valid_video_id("--exec rm -rf"));
        assert!(!is_valid_video_id("short"));
        assert!(!is_valid_video_id("has space!!"));
    }

    #[test]
    fn progress_lines() {
        assert_eq!(
            parse_progress_line("PGR|downloading|  45.3%|1.20MiB/s"),
            Some(JobState::Downloading { percent: 45.3, speed: "1.20MiB/s".into() })
        );
        assert_eq!(
            parse_progress_line("PGR|downloading| 10.0%|Unknown B/s"),
            Some(JobState::Downloading { percent: 10.0, speed: String::new() })
        );
        assert_eq!(parse_progress_line("PGR|finished|100%|NA"), Some(JobState::Converting));
        assert_eq!(parse_progress_line("/music/song.mp3"), None);
    }

    #[test]
    fn error_classification() {
        assert_eq!(classify_error("ERROR: Video unavailable"), DownloadError::VideoUnavailable);
        assert_eq!(classify_error("ERROR: ffprobe and ffmpeg not found"), DownloadError::FfmpegMissing);
        assert_eq!(classify_error("ERROR: Unable to download webpage: getaddrinfo failed"), DownloadError::Network);
        assert_eq!(classify_error("ERROR: unable to extract uploader id"), DownloadError::YtDlpOutdated);
        assert_eq!(classify_error("OSError: No space left on device"), DownloadError::DiskFull);
        assert_eq!(classify_error("ERROR: weird thing"), DownloadError::Other("weird thing".into()));
    }

    #[test]
    fn finds_output_by_video_id_even_with_unicode_titles() {
        let dir = std::env::temp_dir().join(format!("pl_find_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("一番の宝物 (Yui final Ver.) [XQWWS8f6X9I].mp3"), b"x").unwrap();
        std::fs::write(dir.join("Other [zzzzzzzzzzz].mp3"), b"x").unwrap();
        std::fs::write(dir.join("一番の宝物 [XQWWS8f6X9I].webm.part"), b"x").unwrap();
        let found = find_output_file(&dir, "XQWWS8f6X9I", AudioFormat::Mp3).unwrap();
        assert!(found.to_string_lossy().contains("Yui final Ver."));
        assert!(find_output_file(&dir, "nonexistent", AudioFormat::Mp3).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn download_args_are_safe_and_complete() {
        let tools = Tools { ytdlp: "yt-dlp".into(), ffmpeg_dir: Some("/opt/ff".into()) };
        let args = build_download_args(&tools, "dQw4w9WgXcQ", Path::new("/music"), AudioFormat::Mp3);
        let sep = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[sep + 1], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert!(args.windows(2).any(|w| w == ["--audio-format", "mp3"]));
        assert!(args.windows(2).any(|w| w == ["--ffmpeg-location", "/opt/ff"]));
    }
}
