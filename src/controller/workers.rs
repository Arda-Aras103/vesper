use super::{merge_synced_vault, ActiveStreamMeta, AppCommand, Controller, SharedAppState};
use crate::audio::StreamCacheTarget;
use crate::audio_cache::CachedTrackEntry;
use crate::config::{save_config, save_home_cache, save_vault};
use crate::downloads::{list_downloaded_files, DownloadedItem};
use crate::models::{
    ArtistDetail, HomeShelf, LyricsData, PlaybackStatus, PlaylistDetail, PlaylistSummary,
    SearchFilter, SearchResults, Track, YouTubeAccount,
};
use crate::resolver::{compute_loudness_gain, ResolvedStream};
use crate::sponsorblock::SkipSegment;
use crate::track_id::TrackIdMatch;
use rand::seq::SliceRandom;
use std::collections::HashSet;
use std::sync::Arc;

pub(super) enum WorkerResult {
    AccountsDetected {
        accounts: Vec<YouTubeAccount>,
        selected_page_id: Option<String>,
    },
    AudioCached {
        video_id: String,
        count: usize,
        bytes: u64,
        cached_tracks: Vec<CachedTrackEntry>,
    },
    Home(Result<Vec<HomeShelf>, String>),
    Library(Result<Vec<PlaylistSummary>, String>),
    Playlist(Result<PlaylistDetail, String>),
    Artist(Result<ArtistDetail, String>),
    PlaylistMore {
        browse_id: String,
        res: Result<(Vec<Track>, Option<String>), String>,
    },
    Search(Result<SearchResults, String>),
    StreamResolved {
        req_id: u64,
        track: Track,
        start_secs: f64,
        res: Result<ResolvedStream, String>,
    },
    SponsorSegments {
        video_id: String,
        segments: Vec<SkipSegment>,
    },
    RadioAppended(Result<Vec<Track>, String>),
    Lyrics {
        video_id: String,
        res: Result<LyricsData, String>,
    },
    LikeResult {
        video_id: String,
        liked: bool,
        res: Result<(), String>,
    },
    DislikeResult {
        video_id: String,
        disliked: bool,
        res: Result<(), String>,
    },
    PlaylistCreated {
        title: String,
        res: Result<String, String>,
    },
    AddedToPlaylist {
        playlist_title: String,
        track_title: String,
        res: Result<(), String>,
    },
    RemovedFromPlaylist {
        playlist_id: String,
        video_id: String,
        set_video_id: String,
        track_title: String,
        res: Result<(), String>,
    },
    QueueSavedAsPlaylist {
        title: String,
        count: usize,
        res: Result<String, String>,
    },
    TrackDownloaded {
        video_id: String,
        res: Result<DownloadedItem, String>,
    },
    BulkDownloadProgress {
        done: usize,
        total: usize,
        skipped: usize,
        failed: usize,
        label: String,
        finished: bool,
    },
    TrackIdFinished(Result<TrackIdMatch, String>),
    VaultSynced(Result<(Vec<Track>, Vec<Track>), String>),
}

impl Controller {
    pub(super) fn handle_worker_result(&mut self, res: WorkerResult) {
        match res {
            WorkerResult::AccountsDetected {
                accounts,
                selected_page_id,
            } => {
                let needs_initial_vault_sync = if let Ok(mut s) = self.state.write() {
                    s.accounts = accounts;
                    s.active_page_id = selected_page_id.clone();
                    if s.config.selected_page_id != selected_page_id {
                        s.config.selected_page_id = selected_page_id;
                        save_config(&s.config);
                    }
                    s.vault.liked.is_empty()
                } else {
                    false
                };
                self.handle_command(AppCommand::LoadHome);
                self.handle_command(AppCommand::LoadLibrary);
                if needs_initial_vault_sync {
                    self.handle_command(AppCommand::SyncVaultFromAccount);
                }
                self.request_ui_repaint();
            }
            WorkerResult::AudioCached {
                video_id,
                count,
                bytes,
                cached_tracks,
            } => {
                if let Ok(mut s) = self.state.write() {
                    s.audio_cache_count = count;
                    s.audio_cache_bytes = bytes;
                    s.cached_tracks = Arc::new(cached_tracks);
                    if s.playback
                        .current_track
                        .as_ref()
                        .map(|t| t.video_id == video_id)
                        .unwrap_or(false)
                    {
                        s.playback.is_cached_playback = true;
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::Home(r) => {
                let mut top_prefetch = Vec::new();
                if let Ok(mut s) = self.state.write() {
                    s.home_loading = false;
                    match r {
                        Ok(shelves) => {
                            let tracks: Vec<Track> = shelves
                                .iter()
                                .flat_map(|sh| sh.items.iter())
                                .filter_map(|it| match it {
                                    crate::models::ShelfItem::Track(t) => Some(t.clone()),
                                    _ => None,
                                })
                                .collect();
                            for t in tracks.iter().take(3) {
                                if !self.audio_cache.is_cached(&t.video_id) {
                                    top_prefetch.push(t.video_id.clone());
                                }
                            }
                            if self.audio_cache.backfill_meta(&tracks) {
                                s.cached_tracks = Arc::new(self.audio_cache.list_cached_tracks());
                            }
                            if !shelves.is_empty() {
                                save_home_cache(&shelves);
                            }
                            s.home_shelves = Arc::new(shelves);
                        }
                        Err(e) => s.error_toast = Some(e),
                    }
                }
                let cf = self.innertube.auth_snapshot().netscape_file;
                for vid in top_prefetch {
                    self.resolver.prefetch_async(vid, cf.clone());
                }
                self.request_ui_repaint();
            }
            WorkerResult::Library(r) => {
                if let Ok(mut s) = self.state.write() {
                    s.library_loading = false;
                    match r {
                        Ok(list) => s.library_playlists = Arc::new(list),
                        Err(e) => s.error_toast = Some(e),
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::Playlist(r) => {
                let mut top_prefetch = Vec::new();
                if let Ok(mut s) = self.state.write() {
                    s.playlist_loading = false;
                    match r {
                        Ok(detail) => {
                            let mut liked_batch = Vec::new();
                            let mut disliked_batch = Vec::new();
                            for t in &detail.tracks {
                                if detail.browse_id == "VLLM" || t.is_liked {
                                    liked_batch.push(t.clone());
                                } else if t.is_disliked {
                                    disliked_batch.push(t.clone());
                                }
                            }
                            for t in detail.tracks.iter().take(3) {
                                if !self.audio_cache.is_cached(&t.video_id) {
                                    top_prefetch.push(t.video_id.clone());
                                }
                            }
                            if !liked_batch.is_empty() || !disliked_batch.is_empty() {
                                let SharedAppState {
                                    ref mut vault,
                                    ref mut liked_ids,
                                    ref mut disliked_ids,
                                    ref mut config,
                                    ..
                                } = *s;
                                let (al, ad) = merge_synced_vault(
                                    Arc::make_mut(vault),
                                    liked_ids,
                                    disliked_ids,
                                    liked_batch,
                                    disliked_batch,
                                );
                                if al > 0 || ad > 0 {
                                    config.liked_ids_cache = liked_ids.clone();
                                    config.disliked_ids_cache = disliked_ids.clone();
                                    save_vault(vault);
                                    save_config(config);
                                }
                            }
                            if self.audio_cache.backfill_meta(&detail.tracks) {
                                s.cached_tracks = Arc::new(self.audio_cache.list_cached_tracks());
                            }
                            s.active_playlist = Some(Arc::new(detail));
                        }
                        Err(e) => s.error_toast = Some(e),
                    }
                }
                let cf = self.innertube.auth_snapshot().netscape_file;
                for vid in top_prefetch {
                    self.resolver.prefetch_async(vid, cf.clone());
                }
                self.request_ui_repaint();
            }
            WorkerResult::Artist(r) => {
                if let Ok(mut s) = self.state.write() {
                    s.artist_loading = false;
                    match r {
                        Ok(detail) => s.active_artist = Some(Arc::new(detail)),
                        Err(e) => s.error_toast = Some(e),
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::PlaylistMore { browse_id, res } => {
                if let Ok(mut s) = self.state.write() {
                    s.playlist_loading = false;
                    match res {
                        Ok((mut more, next_cont)) => {
                            if browse_id == "VLLM" {
                                for t in &mut more {
                                    t.is_liked = true;
                                    s.liked_ids.insert(t.video_id.clone());
                                }
                            }
                            if let Some(ref mut pl_arc) = s.active_playlist {
                                if pl_arc.browse_id == browse_id {
                                    let pl = Arc::make_mut(pl_arc);
                                    pl.tracks.extend(more);
                                    pl.continuation = next_cont;
                                }
                            }
                        }
                        Err(e) => s.error_toast = Some(e),
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::Search(r) => {
                if let Ok(mut s) = self.state.write() {
                    s.search_loading = false;
                    match r {
                        Ok(sr) => s.search_results = Some(Arc::new(sr)),
                        Err(e) => s.error_toast = Some(e),
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::StreamResolved {
                req_id,
                track,
                start_secs,
                res,
            } => {
                if req_id != self.play_req_seq {
                    return;
                }
                match res {
                    Ok(stream) => {
                        let (norm_enabled, cache_enabled, max_mb) = self
                            .state
                            .read()
                            .map(|s| {
                                (
                                    s.config.normalize_loudness,
                                    s.config.audio_cache_enabled,
                                    s.config.audio_cache_max_mb,
                                )
                            })
                            .unwrap_or((true, false, 0));
                        let loud_gain = compute_loudness_gain(stream.loudness_db, norm_enabled);
                        self.active_stream = Some(ActiveStreamMeta {
                            video_id: track.video_id.clone(),
                            url: stream.url.clone(),
                            user_agent: stream.user_agent.clone(),
                            loudness_db: stream.loudness_db,
                        });
                        // Tee live playback stream directly to disk cache (1 HTTP connection total!)
                        let tee_cache = if cache_enabled
                            && max_mb > 0
                            && start_secs <= 0.25
                            && !self.audio_cache.is_cached(&track.video_id)
                        {
                            Some(StreamCacheTarget {
                                video_id: track.video_id.clone(),
                                part_path: self
                                    .audio_cache
                                    .part_path_for(&track.video_id, self.play_req_seq),
                                loudness_db: stream.loudness_db,
                            })
                        } else {
                            None
                        };
                        let used_tee = tee_cache.is_some();
                        self.active_audio_gen = self.audio.play_source(
                            stream.url.clone(),
                            false,
                            start_secs,
                            stream.user_agent.clone(),
                            loud_gain,
                            tee_cache,
                        );
                        self.has_active_audio = true;
                        if let Ok(mut s) = self.state.write() {
                            s.playback.status = PlaybackStatus::Playing;
                            s.playback.position_secs = start_secs;
                            s.playback.is_cached_playback = false;
                            if let Some(d) = stream.duration_secs {
                                if d > 0.0 {
                                    s.playback.duration_secs = d;
                                }
                            }
                            s.error_toast = None;
                        }

                        self.sync_playback_outputs(if start_secs > 0.0 {
                            Some(start_secs)
                        } else {
                            None
                        });
                        self.persist_session_state();

                        // Only launch separate background cache download when mid-track seek bypassed tee
                        if !used_tee && cache_enabled && max_mb > 0 {
                            let tx = self.worker_tx.clone();
                            let cache_for_stats = self.audio_cache.clone();
                            self.audio_cache.download_in_background(
                                track,
                                stream.url,
                                stream.user_agent,
                                stream.loudness_db,
                                max_mb,
                                move |vid, _path| {
                                    let (count, bytes) = cache_for_stats.stats();
                                    let cached_tracks = cache_for_stats.list_cached_tracks();
                                    let _ = tx.send(WorkerResult::AudioCached {
                                        video_id: vid,
                                        count,
                                        bytes,
                                        cached_tracks,
                                    });
                                },
                            );
                        }
                    }
                    Err(e) => {
                        self.has_active_audio = false;
                        self.resolver.invalidate(&track.video_id);
                        if let Ok(mut s) = self.state.write() {
                            s.playback.status = PlaybackStatus::Stopped;
                            s.error_toast = Some(e);
                        }
                        self.persist_session_state();
                        self.sync_playback_outputs(None);
                    }
                }
            }
            WorkerResult::SponsorSegments { video_id, segments } => {
                if self.active_skip_video_id.as_deref() == Some(video_id.as_str()) {
                    self.active_skip_segments = segments;
                }
            }
            WorkerResult::RadioAppended(res) => {
                let mut auto_play_idx: Option<usize> = None;
                if let Ok(mut s) = self.state.write() {
                    match res {
                        Ok(radio_tracks) => {
                            let existing: HashSet<String> =
                                s.queue.iter().map(|t| t.video_id.clone()).collect();
                            let before_len = s.queue.len();
                            let mut skipped_seen = 0usize;
                            for t in radio_tracks {
                                if existing.contains(&t.video_id) {
                                    continue;
                                }
                                if s.is_hidden_by_discovery(&t.video_id) {
                                    skipped_seen += 1;
                                    continue;
                                }
                                s.queue.push(t);
                            }
                            let added = s.queue.len().saturating_sub(before_len);
                            if added > 0 {
                                if s.unshuffled_queue.is_some() {
                                    let tail: Vec<Track> = s.queue[before_len..].to_vec();
                                    if let Some(ref mut orig) = s.unshuffled_queue {
                                        orig.extend(tail);
                                    }
                                }
                                if s.config.shuffle && added > 1 {
                                    let mut rng = rand::thread_rng();
                                    s.queue[before_len..].shuffle(&mut rng);
                                }
                                s.status_toast = Some(if skipped_seen > 0 {
                                    format!(
                                        "Radio: +{added} fresh tracks ({skipped_seen} seen filtered)"
                                    )
                                } else {
                                    format!("Radio: +{added} tracks queued")
                                });
                                if s.playback.status == PlaybackStatus::Stopped {
                                    let incoming = s.queue[before_len].video_id.clone();
                                    s.record_current_to_history(Some(&incoming));
                                    auto_play_idx = Some(before_len);
                                }
                            }
                            s.refresh_can_nav();
                        }
                        Err(e) => s.error_toast = Some(format!("Failed to load radio: {e}")),
                    }
                }
                if let Some(i) = auto_play_idx {
                    self.play_queue_index(i);
                } else {
                    self.persist_session_state();
                    self.prefetch_upcoming_tracks();
                    self.sync_playback_outputs(None);
                }
            }
            WorkerResult::Lyrics { video_id, res } => {
                if let Ok(mut s) = self.state.write() {
                    if s.lyrics_video_id.as_deref() == Some(video_id.as_str()) {
                        s.lyrics_loading = false;
                        match res {
                            Ok(data) => s.lyrics = data,
                            Err(e) => s.error_toast = Some(e),
                        }
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::LikeResult {
                video_id,
                liked,
                res,
            } => {
                if let Ok(mut s) = self.state.write() {
                    match res {
                        Ok(()) => {
                            s.status_toast = Some(if liked {
                                "Liked (saved to Vault)".into()
                            } else {
                                "Like removed".into()
                            });
                            s.config.liked_ids_cache = s.liked_ids.clone();
                            s.config.disliked_ids_cache = s.disliked_ids.clone();
                            save_config(&s.config);
                        }
                        Err(e) => {
                            if liked {
                                s.liked_ids.remove(&video_id);
                            } else {
                                s.liked_ids.insert(video_id);
                            }
                            s.error_toast = Some(format!("Like error: {e}"));
                        }
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::DislikeResult {
                video_id,
                disliked,
                res,
            } => {
                if let Ok(mut s) = self.state.write() {
                    match res {
                        Ok(()) => {
                            s.status_toast = Some(if disliked {
                                "Disliked (moved to Vault)".into()
                            } else {
                                "Dislike removed".into()
                            });
                            s.config.liked_ids_cache = s.liked_ids.clone();
                            s.config.disliked_ids_cache = s.disliked_ids.clone();
                            save_config(&s.config);
                        }
                        Err(e) => {
                            if disliked {
                                s.disliked_ids.remove(&video_id);
                            } else {
                                s.disliked_ids.insert(video_id);
                            }
                            s.error_toast = Some(format!("Rating error: {e}"));
                        }
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::PlaylistCreated { title, res } => {
                match res {
                    Ok(_) => {
                        if let Ok(mut s) = self.state.write() {
                            s.status_toast = Some(format!("Playlist created: {title}"));
                        }
                        self.handle_command(AppCommand::LoadLibrary);
                    }
                    Err(e) => {
                        if let Ok(mut s) = self.state.write() {
                            s.error_toast = Some(format!("Failed to create playlist: {e}"));
                        }
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::AddedToPlaylist {
                playlist_title,
                track_title,
                res,
            } => {
                if let Ok(mut s) = self.state.write() {
                    match res {
                        Ok(()) => {
                            s.status_toast =
                                Some(format!("Added \"{track_title}\" to {playlist_title}"));
                        }
                        Err(e) => s.error_toast = Some(format!("Failed to add to playlist: {e}")),
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::RemovedFromPlaylist {
                playlist_id,
                video_id,
                set_video_id,
                track_title,
                res,
            } => {
                if let Ok(mut s) = self.state.write() {
                    match res {
                        Ok(()) => {
                            if let Some(ref mut pl_arc) = s.active_playlist {
                                if pl_arc.browse_id == playlist_id {
                                    let pl = Arc::make_mut(pl_arc);
                                    pl.tracks.retain(|t| {
                                        !(t.video_id == video_id
                                            && t.set_video_id.as_deref()
                                                == Some(set_video_id.as_str()))
                                    });
                                }
                            }
                            s.status_toast =
                                Some(format!("Removed \"{track_title}\" from playlist"));
                        }
                        Err(e) => {
                            s.error_toast = Some(format!("Failed to remove from playlist: {e}"));
                        }
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::QueueSavedAsPlaylist { title, count, res } => {
                match res {
                    Ok(_) => {
                        if let Ok(mut s) = self.state.write() {
                            s.status_toast =
                                Some(format!("Saved {count} tracks to playlist \"{title}\""));
                        }
                        self.handle_command(AppCommand::LoadLibrary);
                    }
                    Err(e) => {
                        if let Ok(mut s) = self.state.write() {
                            s.error_toast = Some(format!("Failed to save queue: {e}"));
                        }
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::TrackDownloaded { video_id, res } => {
                let downloaded = list_downloaded_files();
                if let Ok(mut s) = self.state.write() {
                    s.downloading_ids.remove(&video_id);
                    s.downloaded_files = Arc::new(downloaded);
                    match res {
                        Ok(item) => {
                            s.status_toast = Some(format!(
                                "Downloaded ({}) → ~/Downloads/Vesper/{}",
                                item.format,
                                item.path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("track")
                            ));
                        }
                        Err(e) => s.error_toast = Some(e),
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::BulkDownloadProgress {
                done,
                total,
                skipped,
                failed,
                label,
                finished,
            } => {
                let downloaded = list_downloaded_files();
                if let Ok(mut s) = self.state.write() {
                    s.downloaded_files = Arc::new(downloaded);
                    if finished {
                        s.bulk_download_progress = None;
                        let saved = done.saturating_sub(skipped + failed);
                        s.status_toast = Some(format!(
                            "Finished \"{label}\": {saved} downloaded, {skipped} already existed, {failed} failed"
                        ));
                    } else {
                        s.bulk_download_progress = Some((done, total, label.clone()));
                        s.status_toast =
                            Some(format!("Downloading \"{label}\" ({done}/{total})..."));
                    }
                }
                self.request_ui_repaint();
            }
            WorkerResult::TrackIdFinished(res) => {
                let notify_desktop = self.track_id_notify_desktop;
                self.track_id_notify_desktop = false;
                let mut desktop_msg: Option<(String, String, &'static str)> = None;
                let auto_search_query = if let Ok(mut s) = self.state.write() {
                    s.track_id_listening = false;
                    match res {
                        Ok(m) => {
                            let q = m.search_query();
                            let body = format!("{} — {}", m.title, m.artist);
                            s.status_toast = Some(format!("Track ID match: {body}"));
                            if notify_desktop {
                                desktop_msg =
                                    Some(("Vesper Track ID".into(), body, "audio-x-generic"));
                            }
                            s.track_id_result = Some(m);
                            Some(q)
                        }
                        Err(e) => {
                            if notify_desktop {
                                desktop_msg = Some((
                                    "Vesper Track ID — No Match".into(),
                                    e.clone(),
                                    "dialog-information",
                                ));
                            }
                            s.error_toast = Some(e);
                            None
                        }
                    }
                } else {
                    None
                };
                if let Some((title, body, icon)) = desktop_msg {
                    crate::system_audio::show_desktop_notification(&title, &body, icon);
                }
                if let Some(q) = auto_search_query {
                    self.handle_command(AppCommand::Search {
                        query: q,
                        filter: SearchFilter::Songs,
                    });
                }
                self.request_ui_repaint();
            }
            WorkerResult::VaultSynced(res) => {
                if let Ok(mut s) = self.state.write() {
                    s.vault_syncing = false;
                    match res {
                        Ok((liked, disliked)) => {
                            let SharedAppState {
                                ref mut vault,
                                ref mut liked_ids,
                                ref mut disliked_ids,
                                ref mut config,
                                ..
                            } = *s;
                            let (al, ad) = merge_synced_vault(
                                Arc::make_mut(vault),
                                liked_ids,
                                disliked_ids,
                                liked,
                                disliked,
                            );
                            config.liked_ids_cache = liked_ids.clone();
                            config.disliked_ids_cache = disliked_ids.clone();
                            save_vault(vault);
                            save_config(config);
                            s.status_toast = Some(format!(
                                "Vault synced: {} liked (+{al}), {} disliked (+{ad})",
                                s.vault.liked.len(),
                                s.vault.disliked.len(),
                            ));
                        }
                        Err(e) => s.error_toast = Some(format!("Vault sync failed: {e}")),
                    }
                }
                self.request_ui_repaint();
            }
        }
    }
}
