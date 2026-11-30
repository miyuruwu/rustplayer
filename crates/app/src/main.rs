// No console window on Windows release builds.
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

//! UI layer + wiring. All state lives on the UI thread in `App`; background
//! threads (audio, network, library scan) talk to it through `dispatch(Msg)`.

slint::include_modules!();

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use player_audio::{AudioCmd, AudioEngine, AudioEvent};
use player_core::queue::Queue;
use player_core::{format_duration, ImportedPlaylist, JobState, RepeatMode, SearchResult, Track};
use player_downloader::{AudioFormat, DownloadError, Tools};
use player_library::{Download, Library, PlaylistEntry};
use slint::{ComponentHandle, ModelRc, VecModel};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

mod delete_download;
mod logging;
mod online_playback;
use online_playback::OnlinePlayback;

// ---------------------------------------------------------------------------
// Cross-thread messages
// ---------------------------------------------------------------------------

enum Msg {
    Audio(AudioEvent),
    OnlineReady { generation: u64, result: Result<player_downloader::YoutubeAudio, DownloadError> },
    SearchDone(Result<Vec<SearchResult>, String>),
    ImportDone(Result<Vec<i64>, String>),
    Job { video_id: String, state: JobState },
    JobDone { video_id: String, result: Result<PathBuf, DownloadError> },
    ScanDone { result: Result<(usize, usize), String>, announce: bool },
    Banner(String),
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` against the app state. Must be called on the UI thread.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        let app = guard.as_mut()?;
        Some(f(app))
    })
}

/// Deliver a message to the UI thread from anywhere.
fn dispatch(msg: Msg) {
    let _ = slint::invoke_from_event_loop(move || {
        with_app(|app| app.handle(msg));
    });
}

// ---------------------------------------------------------------------------
// Network thread (tokio, current-thread runtime)
// ---------------------------------------------------------------------------

enum NetCmd {
    Search(String),
    ResolveOnline { generation: u64, video_id: String, mark_segments: bool, cancel: watch::Receiver<()> },
    ReadPlaylist { link: String, db: PathBuf },
    Download { video_id: String, out_dir: PathBuf, cancel: watch::Receiver<bool> },
    UpdateYtdlp,
}

fn spawn_net_thread(app_dir: PathBuf) -> mpsc::UnboundedSender<NetCmd> {
    let (tx, mut rx) = mpsc::unbounded_channel::<NetCmd>();
    std::thread::Builder::new()
        .name("net".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to start tokio runtime");
            rt.block_on(async move {
                while let Some(cmd) = rx.recv().await {
                    // Locate tools per command so dropping yt-dlp into `tools/`
                    // works without restarting the app.
                    let tools = Tools::locate(&app_dir);
                    match cmd {
                        NetCmd::Search(query) => {
                            tokio::spawn(async move {
                                let started = Instant::now();
                                let result = match tools {
                                    Ok(t) => player_downloader::search(&t, &query, 12).await,
                                    Err(error) => Err(error),
                                };
                                let elapsed_ms = started.elapsed().as_millis() as u64;
                                match &result {
                                    Ok(results) => info!(results = results.len(), elapsed_ms, "YouTube search completed"),
                                    Err(error) => warn!(kind = logging::download_error_kind(error), elapsed_ms, "YouTube search failed"),
                                }
                                dispatch(Msg::SearchDone(result.map_err(|error| error.to_string())));
                            });
                        }
                        NetCmd::ResolveOnline { generation, video_id, mark_segments, mut cancel } => {
                            tokio::spawn(async move {
                                let result = match tools {
                                    Ok(tools) => tokio::select! {
                                        _ = cancel.changed() => return,
                                        result = player_downloader::resolve_audio(&tools, &video_id, mark_segments) => result,
                                    },
                                    Err(error) => Err(error),
                                };
                                dispatch(Msg::OnlineReady { generation, result });
                            });
                        }
                        NetCmd::ReadPlaylist { link, db } => {
                            tokio::spawn(async move {
                                let started = Instant::now();
                                let playlist = match tools {
                                    Ok(tools) => player_downloader::read_youtube_playlist(&tools, &link).await,
                                    Err(error) => Err(error),
                                };
                                match playlist {
                                    Ok(playlist) => {
                                        info!(
                                            songs = playlist.tracks.len(),
                                            elapsed_ms = started.elapsed().as_millis() as u64,
                                            "YouTube playlist read"
                                        );
                                        tokio::task::spawn_blocking(move || {
                                            dispatch(Msg::ImportDone(save_import(&db, &[playlist])));
                                        });
                                    }
                                    Err(error) => {
                                        warn!(
                                            kind = logging::download_error_kind(&error),
                                            elapsed_ms = started.elapsed().as_millis() as u64,
                                            "Could not read YouTube playlist"
                                        );
                                        dispatch(Msg::ImportDone(Err(error.to_string())));
                                    }
                                }
                            });
                        }
                        NetCmd::Download { video_id, out_dir, cancel } => {
                            tokio::spawn(async move {
                                let started = Instant::now();
                                let result = match tools {
                                    Ok(t) => {
                                        let id = video_id.clone();
                                        player_downloader::download(
                                            &t,
                                            &video_id,
                                            &out_dir,
                                            AudioFormat::Mp3,
                                            move |state| dispatch(Msg::Job { video_id: id.clone(), state }),
                                            cancel,
                                        )
                                        .await
                                    }
                                    Err(e) => Err(e),
                                };
                                let elapsed_ms = started.elapsed().as_millis() as u64;
                                match &result {
                                    Ok(_) => info!(%video_id, elapsed_ms, "Download file finished"),
                                    Err(DownloadError::Cancelled) => info!(%video_id, elapsed_ms, "Download canceled"),
                                    Err(error) => warn!(
                                        %video_id, elapsed_ms,
                                        kind = logging::download_error_kind(error),
                                        "Download failed"
                                    ),
                                }
                                dispatch(Msg::JobDone { video_id, result });
                            });
                        }
                        NetCmd::UpdateYtdlp => {
                            tokio::spawn(async move {
                                let started = Instant::now();
                                let text = match tools {
                                    Ok(t) => match player_downloader::update_ytdlp(&t).await {
                                        Ok(out) => {
                                            info!(elapsed_ms = started.elapsed().as_millis() as u64, "yt-dlp update completed");
                                            out.lines().last().unwrap_or("yt-dlp is up to date").to_string()
                                        }
                                        Err(error) => {
                                            warn!(kind = logging::download_error_kind(&error), "yt-dlp update failed");
                                            format!("yt-dlp update failed: {error}")
                                        }
                                    },
                                    Err(error) => {
                                        warn!(kind = logging::download_error_kind(&error), "Could not start yt-dlp update");
                                        error.to_string()
                                    }
                                };
                                dispatch(Msg::Banner(text));
                            });
                        }
                    }
                }
            });
        })
        .expect("failed to spawn network thread");
    tx
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

struct Job {
    video_id: String,
    title: String,
    state: JobState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SongList {
    Library,
    Liked,
    Playlist(i64),
}

#[derive(Debug, Clone, Copy)]
enum SongSort {
    Name = 0,
    DateAdded = 1,
    Original = 2,
}

struct App {
    ui: slint::Weak<AppWindow>,
    lib: Library,
    audio: AudioEngine,
    net: mpsc::UnboundedSender<NetCmd>,
    queue: Queue,

    music_dir: PathBuf,
    download_dir: PathBuf,
    db_path: PathBuf,

    view: i32,
    filter: String,
    selected_playlist: Option<i64>,
    displayed: Vec<PlaylistEntry>,
    song_sorts: HashMap<SongList, SongSort>,

    now: Option<Track>,
    online: Option<OnlinePlayback>,
    skip_non_music: bool,
    generation: u64,
    playing: bool,
    ended: bool,
    position_ms: u64,

    results: Vec<SearchResult>,
    jobs: Vec<Job>,
    queued_downloads: VecDeque<String>,
    active_downloads: HashMap<String, watch::Sender<bool>>,
    pending_download_delete: Option<Download>,
}

impl App {
    fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    fn banner(&self, text: impl Into<String>) {
        if let Some(ui) = self.ui() {
            ui.set_banner(text.into().into());
        }
    }

    // ---- views -----------------------------------------------------------

    fn set_view(&mut self, view: i32) {
        self.view = view;
        debug!(view, list = ?self.song_list(), "View changed");
        let title = match view {
            0 => "Library".to_string(),
            1 => "Liked songs".to_string(),
            2 => "Search YouTube".to_string(),
            3 => "Downloads".to_string(),
            5 => "Import playlists".to_string(),
            _ => self
                .lib
                .playlists()
                .ok()
                .and_then(|ps| ps.into_iter().find(|p| Some(p.id) == self.selected_playlist))
                .map(|p| p.name)
                .unwrap_or_else(|| "Playlist".into()),
        };
        if let Some(ui) = self.ui() {
            ui.set_view(view);
            ui.set_list_title(title.into());
            ui.set_banner("".into());
            ui.set_selected_playlist(self.selected_playlist.map(|i| i as i32).unwrap_or(-1));
            ui.set_song_sort_index(self.song_sort() as i32);
        }
        match view {
            0 | 1 | 4 => self.refresh_tracks(),
            2 => self.push_results(),
            3 => self.push_jobs(),
            _ => {}
        }
    }

    fn song_list(&self) -> Option<SongList> {
        match self.view {
            0 => Some(SongList::Library),
            1 => Some(SongList::Liked),
            4 => self.selected_playlist.map(SongList::Playlist),
            _ => None,
        }
    }

    fn song_sort(&self) -> SongSort {
        match self.song_list() {
            Some(list) => self.song_sorts.get(&list).copied().unwrap_or(match list {
                SongList::Liked => SongSort::Name,
                _ => SongSort::Original,
            }),
            None => SongSort::Original,
        }
    }

    fn set_song_sort(&mut self, index: i32) {
        let Some(list) = self.song_list() else { return };
        let sort = match index {
            0 => SongSort::Name,
            1 => SongSort::DateAdded,
            2 => SongSort::Original,
            _ => return,
        };
        debug!(?list, ?sort, "Song sort changed");
        self.song_sorts.insert(list, sort);
        self.refresh_tracks();
    }

    fn refresh_tracks(&mut self) {
        let started = Instant::now();
        let loaded = match self.view {
            0 if self.filter.trim().is_empty() => self.lib.all_tracks().map(Self::library_entries),
            0 => self.lib.search(self.filter.trim()).map(Self::library_entries),
            1 => self.lib.liked_tracks().map(Self::library_entries),
            4 => self.selected_playlist.map_or(Ok(Vec::new()), |id| self.lib.playlist_entries(id)),
            _ => return,
        };
        match loaded {
            Ok(mut tracks) => {
                match self.song_sort() {
                    SongSort::Name => tracks.sort_by_cached_key(|entry| match entry {
                        PlaylistEntry::Track { track, .. } => track.title.to_lowercase(),
                        PlaylistEntry::Unavailable { title, .. } => title.to_lowercase(),
                    }),
                    SongSort::DateAdded => tracks.sort_by_key(|entry| {
                        Reverse(entry.track().map(|track| (track.added_at, track.id)))
                    }),
                    SongSort::Original => {}
                }
                self.displayed = tracks;
                self.push_tracks();
                debug!(
                    list = ?self.song_list(),
                    songs = self.displayed.len(),
                    filtered = self.view == 0 && !self.filter.trim().is_empty(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "Song list refreshed"
                );
            }
            Err(error) => {
                warn!(list = ?self.song_list(), %error, "Could not refresh song list");
                self.banner(format!("Library error: {error}"));
            }
        }
    }

    fn library_entries(tracks: Vec<Track>) -> Vec<PlaylistEntry> {
        tracks.into_iter().map(|track| PlaylistEntry::Track {
            track,
            import_position: None,
        }).collect()
    }

    fn push_tracks(&self) {
        let Some(ui) = self.ui() else { return };
        let now_id = self.now.as_ref().map(|t| t.id)
            .or_else(|| self.online.as_ref().and_then(|online| online.track_id));
        let downloaded = self.lib.downloaded_track_ids(&self.download_dir).unwrap_or_default();
        let rows: Vec<TrackRow> = self
            .displayed
            .iter()
            .map(|entry| match entry {
                PlaylistEntry::Track { track, import_position } => {
                    let video_id = track.video_id.as_deref().unwrap_or_default();
                    TrackRow {
                        id: track.id as i32,
                        position: import_position.map_or(-1, |position| position as i32),
                        title: track.title.clone().into(),
                        artist: track.display_artist().into(),
                        duration: if track.duration_ms > 0 {
                            format_duration(track.duration_ms).into()
                        } else {
                            "".into()
                        },
                        liked: track.liked,
                        playing: Some(track.id) == now_id,
                        downloaded: downloaded.contains(&track.id),
                        downloading: self.download_pending(video_id),
                        online: track.path.is_none(),
                        video_id: video_id.into(),
                    }
                }
                PlaylistEntry::Unavailable { position, title, artist } => TrackRow {
                    id: -1,
                    position: *position as i32,
                    title: title.as_str().into(),
                    artist: artist.as_str().into(),
                    ..Default::default()
                },
            })
            .collect();
        ui.set_can_download_playlist(rows.iter().any(|row| row.online && !row.downloading));
        ui.set_tracks(ModelRc::new(VecModel::from(rows)));
    }

    fn push_playlists(&self) {
        let Some(ui) = self.ui() else { return };
        let rows: Vec<PlaylistRow> = self
            .lib
            .playlists()
            .unwrap_or_default()
            .into_iter()
            .map(|p| PlaylistRow { id: p.id as i32, name: p.name.into() })
            .collect();
        ui.set_playlists(ModelRc::new(VecModel::from(rows)));
    }

    fn push_results(&self) {
        let Some(ui) = self.ui() else { return };
        let downloaded = self.lib.downloaded_track_ids(&self.download_dir).unwrap_or_default();
        let rows: Vec<SearchRow> = self
            .results
            .iter()
            .map(|r| {
                let track = self.lib.youtube_track(&r.video_id).ok().flatten();
                let track_id = track.as_ref().map(|track| track.id);
                SearchRow {
                    video_id: r.video_id.clone().into(),
                    title: r.title.clone().into(),
                    channel: r.channel.clone().into(),
                    duration: r
                        .duration_secs
                        .map(|s| format_duration(s * 1000))
                        .unwrap_or_default()
                        .into(),
                    track_id: track_id.map_or(-1, |id| id as i32),
                    deletable: track_id.is_some_and(|id| downloaded.contains(&id)),
                    local: track.is_some_and(|track| track.path.is_some()),
                    downloading: self.download_pending(&r.video_id),
                }
            })
            .collect();
        ui.set_can_download_results(rows.iter().any(|row| !row.local && !row.downloading));
        ui.set_results(ModelRc::new(VecModel::from(rows)));
    }

    fn push_jobs(&self) {
        let Some(ui) = self.ui() else { return };
        let downloaded = self.lib.downloaded_track_ids(&self.download_dir).unwrap_or_default();
        let rows: Vec<JobRow> = self
            .jobs
            .iter()
            .rev()
            .map(|j| JobRow {
                video_id: j.video_id.clone().into(),
                title: j.title.clone().into(),
                status: j.state.label().into(),
                percent: match &j.state {
                    JobState::Downloading { percent, .. } => *percent,
                    JobState::Done { .. } => 100.0,
                    JobState::Converting | JobState::Tagging | JobState::Indexing => 100.0,
                    _ => 0.0,
                },
                failed: matches!(j.state, JobState::Failed { .. }),
                finished: j.state.is_finished(),
                track_id: if matches!(j.state, JobState::Done { .. }) {
                    self.lib.download_track_id(&j.video_id)
                        .ok()
                        .flatten()
                        .filter(|id| downloaded.contains(id))
                        .map_or(-1, |id| id as i32)
                } else {
                    -1
                },
            })
            .collect();
        ui.set_has_finished_jobs(self.jobs.iter().any(|j| j.state.is_finished()));
        ui.set_jobs(ModelRc::new(VecModel::from(rows)));
    }

    // ---- playback --------------------------------------------------------

    fn play_index(&mut self, idx: usize) {
        let Some(track) = self.displayed.get(idx).and_then(PlaylistEntry::track) else { return };
        let ids: Vec<_> = self.displayed.iter().filter_map(PlaylistEntry::track).map(|t| t.id).collect();
        let start = ids.iter().position(|id| *id == track.id).expect("selected track is in the queue");
        debug!(track_id = track.id, songs = ids.len(), start, list = ?self.song_list(), "Playback queue selected");
        self.queue.set(ids, start);
        self.play_current();
    }

    fn play_saved_track(&mut self, track_id: i64) {
        self.queue.set(vec![track_id], 0);
        self.play_current();
    }

    fn play_current(&mut self) {
        let Some(id) = self.queue.current() else { return };
        let Ok(Some(track)) = self.lib.get_track(id) else {
            warn!(track_id = id, "Queued song could not be loaded");
            self.banner("This song is no longer in the library.");
            return;
        };
        if let Some(video_id) = track.video_id.as_ref().filter(|_| {
            track.path.as_ref().is_none_or(|path| !path.is_file())
        }) {
            self.request_online(SearchResult {
                video_id: video_id.clone(),
                title: track.title,
                channel: track.artist,
                duration_secs: (track.duration_ms > 0).then_some(track.duration_ms / 1000),
            }, Some(id), 0, true);
            return;
        }
        let Some(path) = track.path.clone() else { return };

        self.online = None;
        self.generation += 1;
        debug!(track_id = id, generation = self.generation, "Playing local copy from queue");
        self.audio.send(AudioCmd::Load {
            generation: self.generation,
            path,
            paused: false,
        });
        self.playing = true;
        self.ended = false;
        self.position_ms = 0;
        if let Some(ui) = self.ui() {
            ui.set_playing_online(false);
            ui.set_online_buffering(false);
            ui.set_now_title(track.title.clone().into());
            ui.set_now_artist(track.display_artist().into());
            ui.set_is_playing(true);
            ui.set_position_ms(0.0);
            ui.set_position_text("0:00".into());
            ui.set_duration_ms(track.duration_ms as f32);
            ui.set_duration_text(format_duration(track.duration_ms).into());
        }
        self.now = Some(track);
        self.push_tracks();
    }

    fn toggle_play(&mut self) {
        if self.ended {
            if let Some(online) = self.online.as_ref().filter(|online| online.track_id.is_none()) {
                self.request_online(online.track.clone(), None, 0, true);
                return;
            }
        }
        if self.now.is_none() && self.online.is_none() {
            if let Some(index) = self.displayed.iter().position(|entry| entry.track().is_some()) {
                self.play_index(index);
            }
            return;
        }
        if self.ended {
            self.play_current();
            return;
        }
        if self.playing {
            self.audio.send(AudioCmd::Pause);
        } else {
            self.audio.send(AudioCmd::Play);
        }
        self.playing = !self.playing;
        if let Some(ui) = self.ui() {
            ui.set_is_playing(self.playing);
        }
    }

    fn next(&mut self) {
        if let Some(track_id) = self.queue.next(false) {
            debug!(track_id, "Skipped to next song");
            self.play_current();
        }
    }

    fn prev(&mut self) {
        if self.online.as_ref().is_some_and(|online| online.track_id.is_none()) {
            self.seek(0);
            return;
        }
        // Like most players: restart the track if we are past the first seconds.
        if self.position_ms > 3000 {
            self.seek(0);
        } else if let Some(track_id) = self.queue.prev() {
            debug!(track_id, "Returned to previous song");
            self.play_current();
        }
    }

    fn seek(&mut self, ms: u64) {
        if self.ended {
            return;
        }
        if self.online.is_some() {
            self.seek_online(ms);
            return;
        }
        if self.now.is_none() {
            return;
        }
        self.audio.send(AudioCmd::Seek { ms });
        self.show_position(ms);
    }

    fn show_position(&mut self, ms: u64) {
        self.position_ms = ms;
        if let Some(ui) = self.ui() {
            ui.set_position_ms(ms as f32);
            ui.set_position_text(format_duration(ms).into());
        }
    }

    fn toggle_shuffle(&mut self) {
        let on = !self.queue.shuffle();
        self.queue.set_shuffle(on);
        debug!(enabled = on, "Shuffle changed");
        if let Some(ui) = self.ui() {
            ui.set_shuffle(on);
        }
    }

    fn cycle_repeat(&mut self) {
        let mode = self.queue.repeat().cycle();
        self.queue.set_repeat(mode);
        debug!(?mode, "Repeat mode changed");
        if let Some(ui) = self.ui() {
            ui.set_repeat_mode(match mode {
                RepeatMode::Off => 0,
                RepeatMode::All => 1,
                RepeatMode::One => 2,
            });
        }
    }

    fn on_track_ended(&mut self) {
        if let Some(online) = self.online.as_ref().filter(|online| online.track_id.is_none() && self.queue.repeat() != RepeatMode::Off) {
            self.request_online(online.track.clone(), None, 0, true);
        } else if let Some(track_id) = self.queue.next(true) {
            debug!(track_id, "Advanced playback queue automatically");
            self.play_current();
        } else if self.online.is_some() {
            self.finish_online();
        } else {
            self.playing = false;
            self.ended = true;
            self.position_ms = 0;
            if let Some(ui) = self.ui() {
                ui.set_is_playing(false);
                ui.set_position_ms(0.0);
                ui.set_position_text("0:00".into());
            }
        }
    }

    // ---- library actions -------------------------------------------------

    fn toggle_like(&mut self, id: i64) {
        match self.lib.toggle_liked(id) {
            Ok(liked) => {
                debug!(track_id = id, liked, "Favorite updated");
                self.refresh_tracks();
            }
            Err(error) => {
                warn!(track_id = id, %error, "Could not update favorite");
                self.banner(format!("Could not update favorite: {error}"));
            }
        }
    }

    fn create_playlist(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        match self.lib.create_playlist(name) {
            Ok(id) => {
                debug!(playlist_id = id, "Playlist saved");
                self.push_playlists();
            }
            Err(error) => {
                warn!(%error, "Could not create playlist");
                self.banner(format!("Could not create playlist: {error}"));
            }
        }
    }

    fn delete_playlist(&mut self, id: i64) {
        if let Err(error) = self.lib.delete_playlist(id) {
            warn!(playlist_id = id, %error, "Could not delete playlist");
            self.banner(format!("Could not delete playlist: {error}"));
            return;
        }
        info!(playlist_id = id, "Playlist deleted");
        self.selected_playlist = None;
        self.song_sorts.remove(&SongList::Playlist(id));
        self.push_playlists();
        self.set_view(0);
    }

    fn open_playlist(&mut self, id: i64) {
        self.selected_playlist = Some(id);
        self.set_view(4);
    }

    fn begin_import(&self) -> bool {
        let Some(ui) = self.ui() else { return false };
        if ui.get_importing() {
            return false;
        }
        ui.set_importing(true);
        self.banner("");
        true
    }

    fn import_file(&self, path: PathBuf) {
        if !self.begin_import() {
            return;
        }
        info!(source = "file", "Playlist import started");
        let db = self.db_path.clone();
        std::thread::Builder::new()
            .name("playlist-import".into())
            .spawn(move || {
                let result = player_library::playlist_import::read_export(&path)
                    .map_err(|error| {
                        warn!(%error, "Could not read playlist export");
                        error.to_string()
                    })
                    .and_then(|playlists| save_import(&db, &playlists));
                dispatch(Msg::ImportDone(result));
            })
            .expect("failed to spawn playlist import thread");
    }

    fn import_youtube(&mut self, link: &str) {
        let link = link.trim();
        if link.is_empty() || !self.begin_import() {
            return;
        }
        info!(source = "youtube", "Playlist import started");
        if self.net.send(NetCmd::ReadPlaylist { link: link.into(), db: self.db_path.clone() }).is_err() {
            warn!(reason = "network worker stopped", "Could not queue playlist import");
            self.handle(Msg::ImportDone(Err("Could not start the playlist import. Restart Rust Player and try again".into())));
        }
    }

    fn attach_playlist_file(&mut self, position: i64, path: &Path) {
        if let Some(playlist) = self.selected_playlist.filter(|_| self.view == 4) {
            match self.lib.attach_playlist_file(playlist, position, path) {
                Ok(true) => {
                    debug!(playlist_id = playlist, position, "Linked local audio to playlist entry");
                    self.refresh_tracks();
                    self.banner("Audio file added to the playlist.");
                }
                Ok(false) => self.refresh_tracks(),
                Err(error) => {
                    warn!(playlist_id = playlist, position, %error, "Could not link playlist audio");
                    self.banner(format!("Could not add the audio file. {error}"));
                }
            }
        }
    }

    fn add_to_playlist(&mut self, track: i64, playlist: i64) {
        match self.lib.add_to_playlist(playlist, track) {
            Ok(()) => {
                debug!(playlist_id = playlist, track_id = track, "Playlist song added");
                let name = self
                    .lib
                    .playlists()
                    .ok()
                    .and_then(|ps| ps.into_iter().find(|p| p.id == playlist))
                    .map(|p| p.name)
                    .unwrap_or_default();
                self.banner(format!("Added to \"{name}\""));
            }
            Err(error) => {
                warn!(playlist_id = playlist, track_id = track, %error, "Could not add playlist song");
                self.banner(format!("Could not add to playlist: {error}"));
            }
        }
    }

    fn choose_playlist(&self, track_id: i32) {
        match self.lib.playlists_without_track(track_id as i64) {
            Ok(playlists) => {
                if let Some(ui) = self.ui() {
                    let rows: Vec<_> = playlists.into_iter()
                        .map(|playlist| PlaylistRow { id: playlist.id as i32, name: playlist.name.into() }).collect();
                    ui.set_menu_playlists(ModelRc::new(VecModel::from(rows)));
                    ui.set_menu_track(track_id);
                }
            }
            Err(error) => self.banner(format!("Could not load playlists. {error}")),
        }
    }

    fn remove_from_playlist(&mut self, track: i64) {
        if let Some(pl) = self.selected_playlist.filter(|_| self.view == 4) {
            match self.lib.remove_from_playlist(pl, track) {
                Ok(()) => debug!(playlist_id = pl, track_id = track, "Playlist song removed"),
                Err(error) => {
                    warn!(playlist_id = pl, track_id = track, %error, "Could not remove playlist song");
                    self.banner(format!("Could not remove: {error}"));
                }
            }
            self.refresh_tracks();
        }
    }

    fn remove_playlist_entry(&mut self, playlist: i64, position: i64) {
        if self.view == 4 && self.selected_playlist == Some(playlist) {
            match self.lib.remove_playlist_entry(playlist, position) {
                Ok(()) => {
                    debug!(playlist_id = playlist, position, "Playlist entry removed");
                    self.refresh_tracks();
                }
                Err(error) => {
                    warn!(playlist_id = playlist, position, %error, "Could not remove playlist entry");
                    self.banner(format!("Could not remove the song. {error}"));
                }
            }
        }
    }

    fn scan_music(&self, added_folder: Option<PathBuf>, announce: bool) {
        let Some(ui) = self.ui() else { return };
        if ui.get_scanning() {
            return;
        }
        ui.set_scanning(true);
        if announce {
            self.banner("");
        }

        let source = if added_folder.is_some() { "added_folder" } else if announce { "refresh" } else { "startup" };
        info!(source, "Library scan started");
        let started = Instant::now();
        let db = self.db_path.clone();
        let music_dir = self.music_dir.clone();
        let download_dir = self.download_dir.clone();
        std::thread::Builder::new()
            .name("library-scan".into())
            .spawn(move || {
                // Separate connection: scanning must not block the UI thread.
                let result = (|| -> player_library::Result<(usize, usize)> {
                    let lib = Library::open(&db)?;
                    if let Some(folder) = added_folder {
                        std::fs::read_dir(&folder)?;
                        let count = lib.scan_dir(&folder)?;
                        lib.add_music_folder(&folder)?;
                        lib.restore_download_video_ids(&download_dir)?;
                        lib.resolve_playlist_imports()?;
                        return Ok((count, 0));
                    }

                    let folders = lib.music_folders()?;
                    let mut count = lib.scan_dir(&music_dir)?;
                    let mut unavailable = 0;
                    for folder in folders.into_iter().filter(|folder| folder != &music_dir) {
                        if std::fs::read_dir(&folder).is_ok() {
                            count += lib.scan_dir(&folder)?;
                        } else {
                            unavailable += 1;
                        }
                    }
                    // Keep tracks and playlist entries when an added drive is disconnected.
                    if unavailable == 0 {
                        lib.prune_missing()?;
                    }
                    lib.restore_download_video_ids(&download_dir)?;
                    lib.resolve_playlist_imports()?;
                    Ok((count, unavailable))
                })();
                let elapsed_ms = started.elapsed().as_millis() as u64;
                match &result {
                    Ok((songs, unavailable_folders)) => {
                        info!(source, songs, unavailable_folders, elapsed_ms, "Library scan completed");
                    }
                    Err(error) => warn!(source, %error, elapsed_ms, "Library scan failed"),
                }
                dispatch(Msg::ScanDone { result: result.map_err(|error| error.to_string()), announce });
            })
            .expect("failed to spawn library scan thread");
    }

    // ---- YouTube ---------------------------------------------------------

    fn search_youtube(&mut self, query: &str) {
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        if let Some(ui) = self.ui() {
            ui.set_searching(true);
            ui.set_banner("".into());
        }
        debug!("YouTube search requested");
        if self.net.send(NetCmd::Search(query.to_string())).is_err() {
            warn!(reason = "network worker stopped", "Could not queue YouTube search");
        }
    }

    fn save_youtube_track(&self, video_id: &str) {
        let Some(track) = self.results.iter().find(|result| result.video_id == video_id) else { return };
        match self.lib.save_youtube_track(track) {
            Ok(track_id) => {
                debug!(track_id, %video_id, "YouTube song saved to library");
                self.push_results();
                self.banner("Song added to your library.");
            }
            Err(error) => {
                warn!(%video_id, %error, "Could not save YouTube song");
                self.banner(format!("Could not add the song to your library. {error}"));
            }
        }
    }

    fn start_download(&mut self, video_id: &str, title: &str) {
        self.queue_downloads(std::iter::once((video_id.to_owned(), title.to_owned())));
    }

    fn download_pending(&self, video_id: &str) -> bool {
        self.active_downloads.contains_key(video_id) || self.queued_downloads.iter().any(|id| id == video_id)
    }

    fn download_all(&mut self) {
        let entries: Vec<_> = match self.view {
            2 => self.results.iter().map(|r| (r.video_id.clone(), r.title.clone())).collect(),
            4 => self.displayed.iter().filter_map(PlaylistEntry::track)
                .filter(|track| track.path.is_none())
                .filter_map(|track| Some((track.video_id.clone()?, track.title.clone())))
                .collect(),
            _ => return,
        };
        self.queue_downloads(entries);
    }

    fn queue_downloads(&mut self, entries: impl IntoIterator<Item = (String, String)>) {
        if let Err(error) = Tools::locate(&app_dir()).and_then(|t| t.require_ffmpeg()) {
            warn!(kind = logging::download_error_kind(&error), "Downloads could not be queued");
            self.banner(error.to_string());
            return;
        }
        let mut added = 0;
        for (video_id, title) in entries {
            if !player_core::is_youtube_video_id(&video_id) || self.download_pending(&video_id) {
                continue;
            }
            match self.lib.download_track_id(&video_id) {
                Ok(None) => {}
                Ok(Some(_)) => continue,
                Err(error) => {
                    warn!(%video_id, %error, "Could not check whether song is downloaded");
                    continue;
                }
            }
            debug!(%video_id, "Download queued");
            self.jobs.retain(|job| job.video_id != video_id);
            self.jobs.push(Job { video_id: video_id.clone(), title, state: JobState::Queued });
            self.queued_downloads.push_back(video_id);
            added += 1;
        }
        self.pump_downloads();
        self.refresh_download_views();
        info!(added, queued = self.queued_downloads.len(), active = self.active_downloads.len(), "Download queue updated");
        self.banner(match added {
            0 => "All available songs are already downloaded or queued.".into(),
            1 => "Queued 1 song. See Downloads for progress.".into(),
            count => format!("Queued {count} songs. See Downloads for progress."),
        });
    }

    fn pump_downloads(&mut self) {
        const MAX_ACTIVE: usize = 2;
        while self.active_downloads.len() < MAX_ACTIVE {
            let Some(video_id) = self.queued_downloads.pop_front() else { break };
            let (tx, cancel) = watch::channel(false);
            if self.net.send(NetCmd::Download { video_id: video_id.clone(), out_dir: self.download_dir.clone(), cancel }).is_ok() {
                debug!(%video_id, "Download dispatched");
                self.active_downloads.insert(video_id, tx);
            } else {
                warn!(%video_id, reason = "network worker stopped", "Could not dispatch download");
                self.set_job_state(&video_id, JobState::Failed { reason: "Restart Rust Player and try again".into() });
            }
        }
    }

    fn cancel_download(&mut self, video_id: &str) {
        if let Some(cancel) = self.active_downloads.get(video_id) {
            debug!(%video_id, "Requested cancellation for active download");
            let _ = cancel.send(true);
        } else if let Some(index) = self.queued_downloads.iter().position(|id| id == video_id) {
            info!(%video_id, "Queued download canceled");
            self.queued_downloads.remove(index);
            self.set_job_state(video_id, JobState::Failed { reason: DownloadError::Cancelled.to_string() });
            self.refresh_download_views();
        }
    }

    fn refresh_download_views(&self) {
        self.push_results();
        self.push_jobs();
        if matches!(self.view, 0 | 1 | 4) {
            self.push_tracks();
        }
    }

    fn set_job_state(&mut self, video_id: &str, state: JobState) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.video_id == video_id) {
            if std::mem::discriminant(&job.state) != std::mem::discriminant(&state)
                && !matches!(state, JobState::Failed { .. })
            {
                debug!(%video_id, phase = %state.label(), "Download phase changed");
            }
            job.state = state;
        }
    }

    // ---- message handling ------------------------------------------------

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Audio(AudioEvent::Position { generation, ms }) if generation == self.generation => {
                if self.online.is_some() {
                    self.online_position(ms);
                } else {
                    self.show_position(ms);
                }
            }
            Msg::Audio(AudioEvent::Ended { generation }) if generation == self.generation => {
                self.log_online_ended();
                if !self.resume_cut_off_online() {
                    self.on_track_ended();
                }
            }
            Msg::Audio(AudioEvent::Error { generation, message, fatal }) if generation == self.generation => {
                warn!(generation, fatal, online = self.online.is_some(), "audio error: {message}");
                self.banner(message);
                if fatal {
                    self.playing = false;
                    self.ended = true;
                    if let Some(ui) = self.ui() {
                        ui.set_is_playing(false);
                        ui.set_online_buffering(false);
                    }
                }
            }
            // Stale event from a track we already replaced. Position ticks are far
            // too frequent to log; anything else (an Ended or Error that got
            // dropped) is worth seeing when hunting a "stopped by itself" bug.
            Msg::Audio(AudioEvent::Position { .. }) => {}
            Msg::Audio(event) => {
                debug!(?event, current = self.generation, "ignored stale audio event");
            }
            Msg::OnlineReady { generation, result } if generation == self.generation => self.online_ready(result),
            Msg::OnlineReady { generation, .. } => {
                debug!(generation, current = self.generation, "ignored stale stream lookup");
            }

            Msg::SearchDone(result) => {
                if let Some(ui) = self.ui() {
                    ui.set_searching(false);
                }
                match result {
                    Ok(results) => {
                        if results.is_empty() {
                            self.banner("No results.");
                        }
                        self.results = results;
                        self.push_results();
                    }
                    Err(e) => self.banner(format!("Search failed: {e}")),
                }
            }

            Msg::ImportDone(result) => {
                if let Some(ui) = self.ui() {
                    ui.set_importing(false);
                }
                match result {
                    Ok(ids) => {
                        self.push_playlists();
                        if let Some(&id) = ids.first().filter(|_| self.view == 5) {
                            self.open_playlist(id);
                        } else {
                            self.refresh_tracks();
                        }
                        if ids.len() == 1 {
                            self.banner("Playlist imported. Find it under Playlists.");
                        } else {
                            self.banner(format!("Imported {} playlists. Find them under Playlists.", ids.len()));
                        }
                    }
                    Err(error) => self.banner(format!("Import failed. {error}")),
                }
            }

            Msg::Job { video_id, state } => {
                self.set_job_state(&video_id, state);
                if self.view == 3 {
                    self.push_jobs();
                }
            }

            Msg::JobDone { video_id, result } => {
                self.active_downloads.remove(&video_id);
                match result {
                    Ok(path) => {
                        let indexing_started = Instant::now();
                        self.set_job_state(&video_id, JobState::Indexing);
                        let mut meta = player_library::read_metadata(&path);
                        meta.video_id = Some(video_id.clone());
                        match self.lib.upsert_track(&meta) {
                            Ok(track_id) => {
                                info!(%video_id, track_id, elapsed_ms = indexing_started.elapsed().as_millis() as u64, "Download indexed");
                                self.set_job_state(&video_id, JobState::Done { path });
                                if let Err(error) = self.lib.resolve_playlist_imports() {
                                    warn!("could not match imported playlist tracks: {error}");
                                }
                            }
                            Err(error) => {
                                warn!(%video_id, %error, "Download finished but indexing failed");
                                self.set_job_state(
                                    &video_id,
                                    JobState::Failed { reason: format!("saved, but indexing failed: {error}") },
                                );
                            }
                        }
                    }
                    Err(e) => self.set_job_state(&video_id, JobState::Failed { reason: e.to_string() }),
                }
                self.pump_downloads();
                self.refresh_tracks();
                self.push_results();
                self.push_jobs();
            }

            Msg::ScanDone { result, announce } => {
                if let Some(ui) = self.ui() {
                    ui.set_scanning(false);
                }
                match result {
                    Ok((_, unavailable)) if unavailable > 0 => {
                        self.banner("Some music folders are unavailable. Reconnect them and refresh the library.");
                    }
                    Ok((0, _)) if announce => self.banner("No supported audio files were found."),
                    Ok((1, _)) if announce => self.banner("1 audio file scanned."),
                    Ok((count, _)) if announce => self.banner(format!("{count} audio files scanned.")),
                    Ok(_) => {}
                    Err(e) => self.banner(format!("Could not scan your music: {e}")),
                }
                match self.view {
                    2 => self.push_results(),
                    3 => self.push_jobs(),
                    _ => self.refresh_tracks(),
                }
            }

            Msg::Banner(text) => self.banner(text),
        }
    }
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn save_import(db: &Path, playlists: &[ImportedPlaylist]) -> Result<Vec<i64>, String> {
    let started = Instant::now();
    let result = Library::open(db).and_then(|lib| lib.import_playlists(playlists));
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(ids) => {
            info!(
                playlists = ids.len(),
                songs = playlists.iter().map(|playlist| playlist.tracks.len()).sum::<usize>(),
                elapsed_ms,
                "Playlist import indexed"
            );
            Ok(ids)
        }
        Err(error) => {
            warn!(%error, elapsed_ms, "Could not index playlist import");
            Err(error.to_string())
        }
    }
}

fn seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
}

fn main() {
    if let Err(error) = run() {
        tracing::error!(%error, "Rust Player could not start");
        eprintln!("Rust Player could not start: {error}");
        #[cfg(windows)]
        rfd::MessageDialog::new()
            .set_title("Rust Player could not start")
            .set_description(error.to_string())
            .set_level(rfd::MessageLevel::Error)
            .show();
        std::process::exit(1);
    }
}

fn run() -> Result<(), slint::PlatformError> {
    // Start logging first so a failure during startup is recorded too.
    let db_path = directories::ProjectDirs::from("", "", "RustPlayer")
        .map(|d| d.data_dir().join("library.db"))
        .unwrap_or_else(|| PathBuf::from("library.db"));
    logging::init(&db_path.with_file_name("rustplayer.log"));
    match Tools::locate(&app_dir()) {
        Ok(tools) => {
            let local = app_dir().join("tools");
            info!(
                ytdlp_in_tools_folder = tools.ytdlp.starts_with(&local),
                ffmpeg_found = tools.ffmpeg_dir.is_some(),
                "found yt-dlp"
            );
            logging::log_tool_versions(tools.ytdlp, tools.ffmpeg_dir);
        }
        Err(error) => info!("yt-dlp not found: {error}"),
    }
    let music_dir = directories::UserDirs::new()
        .and_then(|u| u.audio_dir().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("Music"));
    let download_dir = music_dir.join("RustPlayer");
    let lib = Library::open(&db_path)
        .map_err(|e| slint::PlatformError::Other(format!("cannot open library: {e}")))?;

    let ui = AppWindow::new()?;
    let audio = AudioEngine::spawn(|event| dispatch(Msg::Audio(event)));
    let net = spawn_net_thread(app_dir());

    let app = App {
        ui: ui.as_weak(),
        lib,
        audio,
        net,
        queue: Queue::new(seed()),
        music_dir,
        download_dir,
        db_path,
        view: 0,
        filter: String::new(),
        selected_playlist: None,
        displayed: Vec::new(),
        song_sorts: HashMap::new(),
        now: None,
        online: None,
        skip_non_music: true,
        generation: 0,
        playing: false,
        ended: false,
        position_ms: 0,
        results: Vec::new(),
        jobs: Vec::new(),
        queued_downloads: VecDeque::new(),
        active_downloads: HashMap::new(),
        pending_download_delete: None,
    };
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    // ---- wire UI callbacks -------------------------------------------------
    ui.on_play_track(|i| {
        with_app(|a| a.play_index(i.max(0) as usize));
    });
    ui.on_play_saved_track(|track| {
        with_app(|a| a.play_saved_track(track as i64));
    });
    ui.on_toggle_play(|| {
        with_app(|a| a.toggle_play());
    });
    ui.on_next(|| {
        with_app(|a| a.next());
    });
    ui.on_prev(|| {
        with_app(|a| a.prev());
    });
    ui.on_seek(|ms| {
        with_app(|a| a.seek(ms.max(0.0) as u64));
    });
    ui.on_set_volume(|v| {
        with_app(|a| a.audio.send(AudioCmd::SetVolume(v)));
    });
    ui.on_toggle_shuffle(|| {
        with_app(|a| a.toggle_shuffle());
    });
    ui.on_cycle_repeat(|| {
        with_app(|a| a.cycle_repeat());
    });
    ui.on_toggle_like(|id| {
        with_app(|a| a.toggle_like(id as i64));
    });
    ui.on_add_to_playlist(|track, playlist| {
        with_app(|a| a.add_to_playlist(track as i64, playlist as i64));
    });
    ui.on_choose_playlist(|track| { with_app(|a| a.choose_playlist(track)); });
    ui.on_remove_from_playlist(|track| {
        with_app(|a| a.remove_from_playlist(track as i64));
    });
    ui.on_remove_playlist_entry(|playlist, position| {
        with_app(|a| a.remove_playlist_entry(playlist as i64, position as i64));
    });
    ui.on_delete_download(|track| {
        with_app(|a| a.ask_to_delete_download(track as i64));
    });
    ui.on_finish_delete_download(|confirmed| {
        with_app(|a| a.finish_delete_download(confirmed));
    });
    ui.on_navigate(|view| {
        with_app(|a| a.set_view(view));
    });
    ui.on_open_playlist(|id| {
        with_app(|a| a.open_playlist(id as i64));
    });
    ui.on_create_playlist(|name| {
        with_app(|a| a.create_playlist(name.as_str()));
    });
    ui.on_delete_playlist(|id| {
        with_app(|a| a.delete_playlist(id as i64));
    });
    ui.on_filter_changed(|text| {
        with_app(|a| {
            a.filter = text.to_string();
            a.refresh_tracks();
        });
    });
    ui.on_sort_songs(|index| {
        with_app(|a| a.set_song_sort(index));
    });
    ui.on_search_youtube(|q| {
        with_app(|a| a.search_youtube(q.as_str()));
    });
    ui.on_play_youtube(|id| {
        with_app(|a| {
            if let Some(track) = a.results.iter().find(|result| result.video_id == id.as_str()).cloned() {
                a.queue.set(Vec::new(), 0);
                a.request_online(track, None, 0, true);
            }
        });
    });
    ui.on_save_youtube_track(|id| {
        with_app(|a| a.save_youtube_track(id.as_str()));
    });
    ui.on_skip_non_music_changed(|enabled| { with_app(|a| a.set_skip_non_music(enabled)); });
    ui.on_download_track(|id, title| {
        with_app(|a| a.start_download(id.as_str(), title.as_str()));
    });
    ui.on_find_imported_song(|title, artist| {
        with_app(|a| {
            let query = format!("{title} {artist}");
            a.set_view(2);
            if let Some(ui) = a.ui() {
                ui.set_youtube_query(query.trim().into());
            }
            a.search_youtube(&query);
        });
    });
    ui.on_import_youtube_playlist(|link| {
        with_app(|a| a.import_youtube(link.as_str()));
    });
    let audio_window = ui.as_weak();
    ui.on_attach_playlist_file(move |position| {
        let Some(window) = audio_window.upgrade() else { return };
        let file = rfd::FileDialog::new()
            .set_title("Choose an audio file for this song")
            .set_parent(&window.window().window_handle())
            .add_filter("Audio files", player_library::AUDIO_EXTENSIONS)
            .pick_file();
        if let Some(file) = file {
            with_app(|a| a.attach_playlist_file(position as i64, &file));
        }
    });
    let import_window = ui.as_weak();
    ui.on_import_playlist_file(move || {
        let Some(window) = import_window.upgrade() else { return };
        let file = rfd::FileDialog::new()
            .set_title("Choose a playlist export")
            .set_parent(&window.window().window_handle())
            .add_filter("Playlist exports", &["json", "csv"])
            .pick_file();
        if let Some(file) = file {
            with_app(|a| a.import_file(file));
        }
    });
    ui.on_cancel_job(|id| {
        with_app(|a| a.cancel_download(id.as_str()));
    });
    ui.on_download_all(|| { with_app(|a| a.download_all()); });
    ui.on_clear_finished(|| {
        with_app(|a| {
            a.jobs.retain(|j| !j.state.is_finished());
            a.push_jobs();
        });
    });
    ui.on_rescan(|| {
        with_app(|a| a.scan_music(None, true));
    });
    let window = ui.as_weak();
    ui.on_add_music_folder(move || {
        let Some(window) = window.upgrade() else { return };
        let folder = rfd::FileDialog::new()
            .set_title("Choose a music folder")
            .set_parent(&window.window().window_handle())
            .pick_folder();
        if let Some(folder) = folder {
            with_app(|a| a.scan_music(Some(folder), true));
        }
    });
    ui.on_update_ytdlp(|| {
        with_app(|a| {
            a.banner("Updating yt-dlp...");
            if a.net.send(NetCmd::UpdateYtdlp).is_ok() {
                info!("yt-dlp update requested");
            } else {
                warn!(reason = "network worker stopped", "Could not queue yt-dlp update");
            }
        });
    });

    // ---- first paint, then index the music folder in the background ----------
    with_app(|a| {
        a.push_playlists();
        a.set_view(0);
        a.scan_music(None, false);
    });

    ui.run()?;
    info!("Rust Player exited");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use player_core::ImportedTrack;
    use player_library::NewTrack;

    #[test]
    fn playlist_queue_advances_between_online_and_local_tracks() {
        let lib = Library::open_in_memory().unwrap();
        let local = lib.upsert_track(&NewTrack {
            path: "local-fixture.mp3".into(),
            title: "Local".into(),
            artist: "Artist".into(),
            ..Default::default()
        }).unwrap();
        let item = |title: &str, video_id: Option<&str>| ImportedTrack {
            title: title.into(),
            artist: "Artist".into(),
            album: String::new(),
            video_id: video_id.map(str::to_owned),
        };
        let playlist = lib.import_playlists(&[ImportedPlaylist {
            name: "Mixed".into(),
            tracks: vec![
                item("First", Some("abc_def-123")),
                item("Unavailable", None),
                item("Local", None),
                item("Last", Some("dQw4w9WgXcQ")),
            ],
        }]).unwrap()[0];
        let first = lib.youtube_track("abc_def-123").unwrap().unwrap().id;
        let last = lib.youtube_track("dQw4w9WgXcQ").unwrap().unwrap().id;
        let (net, mut requests) = mpsc::unbounded_channel();
        let mut app = App {
            ui: slint::Weak::default(),
            lib,
            audio: AudioEngine::spawn(|_| {}),
            net,
            queue: Queue::new(1),
            music_dir: PathBuf::new(),
            download_dir: PathBuf::new(),
            db_path: PathBuf::new(),
            view: 4,
            filter: String::new(),
            selected_playlist: Some(playlist),
            displayed: Vec::new(),
            song_sorts: HashMap::new(),
            now: None,
            online: None,
            skip_non_music: true,
            generation: 0,
            playing: false,
            ended: false,
            position_ms: 0,
            results: Vec::new(),
            jobs: Vec::new(),
            queued_downloads: VecDeque::new(),
            active_downloads: HashMap::new(),
            pending_download_delete: None,
        };
        app.refresh_tracks();
        app.play_index(0);
        assert_eq!(app.queue.current(), Some(first));
        assert!(matches!(requests.try_recv(), Ok(NetCmd::ResolveOnline { video_id, .. }) if video_id == "abc_def-123"));

        app.on_track_ended();
        assert_eq!(app.queue.current(), Some(local));
        assert!(app.online.is_none());
        app.on_track_ended();
        assert_eq!(app.queue.current(), Some(last));
        assert!(matches!(requests.try_recv(), Ok(NetCmd::ResolveOnline { video_id, .. }) if video_id == "dQw4w9WgXcQ"));

        app.prev();
        assert_eq!(app.queue.current(), Some(local));
        app.next();
        assert_eq!(app.queue.current(), Some(last));
        app.on_track_ended();
        assert!(app.ended);
        app.queue.set_repeat(RepeatMode::All);
        app.on_track_ended();
        assert_eq!(app.queue.current(), Some(first));

        let displayed_ids = |app: &App| {
            app.displayed
                .iter()
                .map(|entry| entry.track().map(|track| track.id))
                .collect::<Vec<_>>()
        };
        app.set_song_sort(SongSort::DateAdded as i32);
        assert_eq!(displayed_ids(&app), [Some(last), Some(first), Some(local), None]);
        app.set_song_sort(SongSort::Name as i32);
        assert_eq!(displayed_ids(&app), [Some(first), Some(last), Some(local), None]);
        app.play_index(0);
        app.next();
        assert_eq!(app.queue.current(), Some(last));

        app.set_view(0);
        assert!(matches!(app.song_sort(), SongSort::Original));
        app.filter = "local".into();
        app.set_song_sort(SongSort::DateAdded as i32);
        assert_eq!(displayed_ids(&app), [Some(local)]);
        app.open_playlist(playlist);
        assert!(matches!(app.song_sort(), SongSort::Name));
        app.set_song_sort(SongSort::Original as i32);
        assert_eq!(displayed_ids(&app), [Some(first), None, Some(local), Some(last)]);
    }
}
