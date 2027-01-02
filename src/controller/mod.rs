mod external;
mod library;
mod playback;
mod state;
#[cfg(test)]
mod tests;
mod vault_offline;
mod workers;

pub use state::{merge_synced_vault, NextStep, SharedAppState, StateStore};

use crate::audio::{AudioEngine, AudioEvent};
use crate::audio_cache::AudioCache;
use crate::config::{
    load_config, load_home_cache, load_session_state, load_vault, save_config, save_session_state,
    save_vault,
};
use crate::cookies::load_best_cookies;
use crate::downloads::{list_downloaded_files, DownloadedItem};
use crate::innertube::InnerTubeClient;
use crate::models::{AppConfig, DownloadFormat, EqPreset, PlaybackSnapshot, SearchFilter, Track};
use crate::mpris::{spawn_mpris_server, ExternalControl, MprisEvent};
use crate::resolver::StreamResolver;
use crate::sponsorblock::{SkipSegment, SponsorBlockClient};
use crossbeam_channel::{select, tick, unbounded, Receiver, Sender};
use eframe::egui;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use workers::WorkerResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultBucket {
    Liked,
    Disliked,
    Listened,
}

#[derive(Debug, Clone)]
pub enum AppCommand {
    LoadHome,
    LoadLibrary,
    LoadLiked,
    LoadHistory,
    LoadPlaylist(String),
    LoadArtist(String),
    LoadMorePlaylist {
        browse_id: String,
        continuation: String,
    },
    Search {
        query: String,
        filter: SearchFilter,
    },
    PlayTrack {
        track: Track,
        replace_queue: Option<Vec<Track>>,
        start_index: Option<usize>,
    },
    PlayNext(Track),
    PlayQueueIndex(usize),
    PlayFromHistory(usize),
    ClearPlayedHistory,
    PrefetchTrack(String),
    AddToQueue(Track),
    RemoveFromQueue(usize),
    MoveQueueItem {
        from: usize,
        to: usize,
    },
    DeduplicateQueue,
    ClearQueue,
    RemoveSearchHistory(String),
    ClearSearchHistory,
    StartRadio(Track),
    TogglePlayPause,
    Next,
    Previous,
    Seek(f64),
    SetVolume(f32),
    ToggleMute,
    ToggleShuffle,
    CycleRepeat,
    ToggleAutoplay,
    ToggleDiscoveryMode,
    ToggleLike(Track),
    ToggleDislike(Track),
    VaultRemove(String),
    VaultClearBucket(VaultBucket),
    SyncVaultFromAccount,
    CreatePlaylist {
        title: String,
        description: String,
        privacy: String,
    },
    AddTrackToPlaylist {
        playlist_id: String,
        playlist_title: String,
        track: Track,
    },
    RemoveTrackFromPlaylist {
        playlist_id: String,
        video_id: String,
        set_video_id: String,
        track_title: String,
    },
    SaveQueueAsPlaylist {
        title: String,
        privacy: String,
    },
    DownloadTrack {
        track: Track,
        format: DownloadFormat,
    },
    DownloadPlaylist {
        title: String,
        tracks: Vec<Track>,
        format: DownloadFormat,
    },
    RefreshOfflineLibrary,
    PlayLocalFile(DownloadedItem),
    DeleteDownloadedFile(PathBuf),
    RemoveCachedTrack(String),
    SetEq {
        enabled: bool,
        preset: EqPreset,
        bands_db: [f32; 10],
    },
    ApplyEasyEffectsPreset(String),
    StartTrackId,
    ClearTrackId,
    LoadLyrics(String),
    RefreshLyrics(String),
    ReloadAuth {
        preferred_profile: Option<String>,
        manual_cookie: Option<String>,
    },
    SelectAccount(Option<String>),
    ClearAudioCache,
    UpdateConfig(AppConfig),
    HideWindow,
    ShowToast(String),
    Quit,
}

pub struct AppControllerHandle {
    pub cmd_tx: Sender<AppCommand>,
    pub state: Arc<StateStore>,
}

pub fn start_controller(
    egui_ctx: egui::Context,
    initial_uri: Option<String>,
) -> AppControllerHandle {
    let config = load_config();
    let auth = load_best_cookies(
        config.preferred_zen_profile.as_deref(),
        config.manual_cookie_header.as_deref(),
    );
    let auth_label = auth.source_label.clone();
    let is_auth = auth.is_authenticated();

    let audio_cache = AudioCache::new();
    let (init_cache_cnt, init_cache_bytes) = audio_cache.stats();
    let saved_session = load_session_state();
    let saved_vault = load_vault();
    let cached_home = load_home_cache();

    let mut initial_state = SharedAppState::new(config.clone(), auth_label, is_auth);
    initial_state.audio_cache_count = init_cache_cnt;
    initial_state.audio_cache_bytes = init_cache_bytes;
    initial_state.cached_tracks = Arc::new(audio_cache.list_cached_tracks());
    initial_state.downloaded_files = Arc::new(list_downloaded_files());
    initial_state.vault = Arc::new(saved_vault);
    initial_state.home_shelves = Arc::new(cached_home);
    initial_state.apply_restored_session(saved_session, &audio_cache);

    let initial_playback = initial_state.playback.clone();
    let state = Arc::new(StateStore::new(initial_state));
    let mpris_snap = Arc::new(RwLock::new(initial_playback));

    let (cmd_tx, cmd_rx) = unbounded::<AppCommand>();
    let (ext_tx, ext_rx) = unbounded::<ExternalControl>();
    let (audio_tx, audio_rx) = unbounded::<AudioEvent>();
    let (worker_tx, worker_rx) = unbounded::<WorkerResult>();

    let innertube = InnerTubeClient::new(
        auth,
        config.selected_page_id.clone(),
        config.language.clone(),
        config.country.clone(),
    );
    let resolver = StreamResolver::new();
    resolver.prewarm_async();
    let sponsorblock = SponsorBlockClient::new();
    let audio = AudioEngine::new(
        config.volume,
        config.muted,
        config.eq_enabled,
        config.eq_bands_db,
        audio_tx,
    );
    let mpris_tx = spawn_mpris_server(Arc::clone(&mpris_snap), ext_tx.clone());
    crate::system_audio::spawn_sink_watcher(ext_tx);

    let state_bg = Arc::clone(&state);
    let cmd_tx_init = cmd_tx.clone();

    thread::Builder::new()
        .name("vesper-controller".into())
        .spawn(move || {
            let mut ctrl = Controller {
                state: state_bg,
                mpris_snap,
                mpris_tx,
                innertube,
                resolver,
                sponsorblock,
                audio,
                audio_cache,
                worker_tx,
                egui_ctx,
                play_req_seq: 0,
                active_stream: None,
                active_audio_gen: 0,
                has_active_audio: false,
                last_state_save: Instant::now(),
                active_skip_video_id: None,
                active_skip_segments: Vec::new(),
                skipped_segment_indices: HashSet::new(),
                listened_logged_vid: None,
                retry_state: None,
                track_id_notify_desktop: false,
                was_playing_last_sync: false,
            };

            ctrl.sync_playback_outputs(None);
            if ctrl.innertube.is_authenticated() {
                ctrl.spawn_account_detect();
            } else {
                ctrl.handle_command(AppCommand::LoadHome);
            }
            if let Some(uri) = initial_uri {
                ctrl.handle_external(ExternalControl::OpenUri(uri));
            }

            ctrl.run_loop(cmd_rx, ext_rx, audio_rx, worker_rx);
        })
        .expect("failed to spawn controller thread");

    AppControllerHandle {
        cmd_tx: cmd_tx_init,
        state,
    }
}

struct ActiveStreamMeta {
    video_id: String,
    url: String,
    user_agent: Option<String>,
    loudness_db: Option<f32>,
}

struct Controller {
    state: Arc<StateStore>,
    mpris_snap: Arc<RwLock<PlaybackSnapshot>>,
    mpris_tx: tokio::sync::mpsc::UnboundedSender<MprisEvent>,
    innertube: InnerTubeClient,
    resolver: StreamResolver,
    sponsorblock: SponsorBlockClient,
    audio: AudioEngine,
    audio_cache: AudioCache,
    worker_tx: Sender<WorkerResult>,
    egui_ctx: egui::Context,
    play_req_seq: u64,
    active_stream: Option<ActiveStreamMeta>,
    active_audio_gen: u64,
    has_active_audio: bool,
    last_state_save: Instant,
    active_skip_video_id: Option<String>,
    active_skip_segments: Vec<SkipSegment>,
    skipped_segment_indices: HashSet<usize>,
    listened_logged_vid: Option<String>,
    /// Tracks automatic 2-stage stream error recovery: `(video_id, stage)`
    /// stage 1 = rotated verified VISIONOS visitorData, stage 2 = yt-dlp fallback.
    retry_state: Option<(String, u8)>,
    /// Whether the active Track ID recognition was triggered externally (shortcut/CLI).
    track_id_notify_desktop: bool,
    /// Tracks playback transitions so auto-EasyEffects preset sync runs on play start without spamming.
    was_playing_last_sync: bool,
}

impl Controller {
    fn run_loop(
        &mut self,
        cmd_rx: Receiver<AppCommand>,
        ext_rx: Receiver<ExternalControl>,
        audio_rx: Receiver<AudioEvent>,
        worker_rx: Receiver<WorkerResult>,
    ) {
        let ticker = tick(Duration::from_millis(200));

        loop {
            select! {
                recv(cmd_rx) -> msg => {
                    match msg {
                        Ok(cmd) => {
                            if matches!(cmd, AppCommand::Quit) {
                                self.shutdown();
                                break;
                            }
                            self.handle_command(cmd);
                        }
                        Err(_) => break,
                    }
                }
                recv(ext_rx) -> msg => {
                    if let Ok(ev) = msg {
                        if matches!(ev, ExternalControl::Quit) {
                            self.shutdown();
                            break;
                        }
                        self.handle_external(ev);
                    }
                }
                recv(audio_rx) -> msg => {
                    if let Ok(ev) = msg {
                        self.handle_audio_event(ev);
                    }
                }
                recv(worker_rx) -> msg => {
                    if let Ok(res) = msg {
                        self.handle_worker_result(res);
                    }
                }
                recv(ticker) -> _ => {
                    self.tick_position();
                }
            }
        }
    }

    fn persist_session_state(&mut self) {
        if let Ok(s) = self.state.read() {
            save_session_state(&s.to_session_state());
        }
        self.last_state_save = Instant::now();
    }

    fn shutdown(&mut self) {
        static SHUTDOWN_FALLBACK_ARMED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);

        let live_pos = if self.has_active_audio {
            Some(self.audio.position_secs())
        } else {
            None
        };
        self.audio.stop();
        self.has_active_audio = false;
        if let Ok(mut s) = self.state.write() {
            if let Some(p) = live_pos {
                s.playback.position_secs = p;
            }
            s.should_quit = true;
            s.config.liked_ids_cache = s.liked_ids.clone();
            s.config.disliked_ids_cache = s.disliked_ids.clone();
            save_config(&s.config);
            save_session_state(&s.to_session_state());
            save_vault(&s.vault);
        }
        self.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::Close);
        self.egui_ctx.request_repaint();

        // Safety net: on Wayland when the window is hidden/minimized to tray, winit/eframe may
        // not pump the Close viewport command promptly. State is already flushed and audio stopped,
        // so exit cleanly after a short grace window if the main event loop hasn't terminated.
        if !SHUTDOWN_FALLBACK_ARMED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let _ = thread::Builder::new()
                .name("vesper-exit-guard".into())
                .spawn(|| {
                    thread::sleep(Duration::from_millis(1200));
                    std::process::exit(0);
                });
        }
    }

    fn request_ui_repaint(&self) {
        if self.state.read().map(|s| s.window_visible).unwrap_or(true) {
            self.egui_ctx.request_repaint();
        }
    }

    fn handle_command(&mut self, cmd: AppCommand) {
        match cmd {
            AppCommand::LoadHome => self.handle_load_home(),
            AppCommand::LoadLibrary => self.handle_load_library(),
            AppCommand::LoadLiked => {
                self.handle_command(AppCommand::LoadPlaylist("VLLM".into()));
            }
            AppCommand::LoadHistory => self.handle_load_history(),
            AppCommand::LoadPlaylist(browse_id) => self.handle_load_playlist(browse_id),
            AppCommand::LoadArtist(browse_id) => self.handle_load_artist(browse_id),
            AppCommand::LoadMorePlaylist {
                browse_id,
                continuation,
            } => self.handle_load_more_playlist(browse_id, continuation),
            AppCommand::Search { query, filter } => self.handle_search(query, filter),
            AppCommand::PlayTrack {
                track,
                replace_queue,
                start_index,
            } => self.handle_play_track(track, replace_queue, start_index),
            AppCommand::PlayNext(track) => self.handle_play_next(track),
            AppCommand::PlayQueueIndex(idx) => self.handle_play_queue_index(idx),
            AppCommand::PlayFromHistory(hist_idx) => self.handle_play_from_history(hist_idx),
            AppCommand::ClearPlayedHistory => self.handle_clear_played_history(),
            AppCommand::PrefetchTrack(video_id) => self.handle_prefetch_track(video_id),
            AppCommand::AddToQueue(track) => self.handle_add_to_queue(track),
            AppCommand::RemoveFromQueue(idx) => self.handle_remove_from_queue(idx),
            AppCommand::MoveQueueItem { from, to } => self.handle_move_queue_item(from, to),
            AppCommand::DeduplicateQueue => self.handle_deduplicate_queue(),
            AppCommand::ClearQueue => self.handle_clear_queue(),
            AppCommand::RemoveSearchHistory(query) => self.handle_remove_search_history(query),
            AppCommand::ClearSearchHistory => self.handle_clear_search_history(),
            AppCommand::StartRadio(track) => self.handle_start_radio(track),
            AppCommand::TogglePlayPause => self.handle_toggle_play_pause(),
            AppCommand::Next => self.advance_track(false),
            AppCommand::Previous => self.handle_previous(),
            AppCommand::Seek(secs) => self.handle_seek(secs),
            AppCommand::SetVolume(v) => self.handle_set_volume(v),
            AppCommand::ToggleMute => self.handle_toggle_mute(),
            AppCommand::ToggleShuffle => self.handle_toggle_shuffle(),
            AppCommand::CycleRepeat => self.handle_cycle_repeat(),
            AppCommand::ToggleAutoplay => self.handle_toggle_autoplay(),
            AppCommand::ToggleDiscoveryMode => self.handle_toggle_discovery_mode(),
            AppCommand::ToggleLike(track) => self.handle_toggle_like(track),
            AppCommand::ToggleDislike(track) => self.handle_toggle_dislike(track),
            AppCommand::VaultRemove(video_id) => self.handle_vault_remove(video_id),
            AppCommand::VaultClearBucket(bucket) => self.handle_vault_clear_bucket(bucket),
            AppCommand::SyncVaultFromAccount => self.handle_sync_vault_from_account(),
            AppCommand::CreatePlaylist {
                title,
                description,
                privacy,
            } => self.handle_create_playlist(title, description, privacy),
            AppCommand::AddTrackToPlaylist {
                playlist_id,
                playlist_title,
                track,
            } => self.handle_add_track_to_playlist(playlist_id, playlist_title, track),
            AppCommand::RemoveTrackFromPlaylist {
                playlist_id,
                video_id,
                set_video_id,
                track_title,
            } => self.handle_remove_track_from_playlist(
                playlist_id,
                video_id,
                set_video_id,
                track_title,
            ),
            AppCommand::SaveQueueAsPlaylist { title, privacy } => {
                self.handle_save_queue_as_playlist(title, privacy)
            }
            AppCommand::DownloadTrack { track, format } => {
                self.handle_download_track(track, format)
            }
            AppCommand::DownloadPlaylist {
                title,
                tracks,
                format,
            } => self.handle_download_playlist(title, tracks, format),
            AppCommand::RefreshOfflineLibrary => self.handle_refresh_offline_library(),
            AppCommand::PlayLocalFile(item) => self.handle_play_local_file(item),
            AppCommand::DeleteDownloadedFile(path) => self.handle_delete_downloaded_file(path),
            AppCommand::RemoveCachedTrack(video_id) => self.handle_remove_cached_track(video_id),
            AppCommand::SetEq {
                enabled,
                preset,
                bands_db,
            } => self.handle_set_eq(enabled, preset, bands_db),
            AppCommand::ApplyEasyEffectsPreset(name) => self.handle_apply_easyeffects_preset(name),
            AppCommand::StartTrackId => self.handle_start_track_id(),
            AppCommand::ClearTrackId => self.handle_clear_track_id(),
            AppCommand::LoadLyrics(video_id) => self.spawn_lyrics_fetch(video_id, false),
            AppCommand::RefreshLyrics(video_id) => self.spawn_lyrics_fetch(video_id, true),
            AppCommand::ReloadAuth {
                preferred_profile,
                manual_cookie,
            } => self.handle_reload_auth(preferred_profile, manual_cookie),
            AppCommand::SelectAccount(page_id) => self.handle_select_account(page_id),
            AppCommand::ClearAudioCache => self.handle_clear_audio_cache(),
            AppCommand::UpdateConfig(new_cfg) => self.handle_update_config(new_cfg),
            AppCommand::HideWindow => self.handle_external(ExternalControl::HideWindow),
            AppCommand::ShowToast(msg) => {
                if let Ok(mut s) = self.state.write() {
                    s.status_toast = Some(msg);
                }
                self.request_ui_repaint();
            }
            AppCommand::Quit => {}
        }
    }

    fn update_can_nav_locked(&self, s: &mut SharedAppState) {
        s.refresh_can_nav();
    }
}
