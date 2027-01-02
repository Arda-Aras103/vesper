use super::state::vault_upsert;
use super::workers::WorkerResult;
use super::{Controller, VaultBucket};
use crate::config::{save_config, save_vault};
use crate::downloads::{
    delete_downloaded_file, download_track_to_disk, expected_download_path, list_downloaded_files,
    DownloadedItem,
};
use crate::lyrics::fetch_lyrics_with_fallback;
use crate::models::{DownloadFormat, LyricsData, Track};
use crate::track_id::{is_songrec_available, recognize_system_audio};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

impl Controller {
    pub(super) fn handle_toggle_discovery_mode(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.config.discovery_mode = !s.config.discovery_mode;
            s.status_toast = Some(if s.config.discovery_mode {
                format!(
                    "Fresh Discovery Mode ON ({} tracks hidden in vault)",
                    s.vault.total_count()
                )
            } else {
                "Fresh Discovery Mode OFF".into()
            });
            save_config(&s.config);
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_toggle_like(&mut self, track: Track) {
        if track.video_id.starts_with("local:") {
            return;
        }
        if !self.innertube.is_authenticated() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast =
                    Some("Connect your Zen account in Settings to like tracks.".into());
            }
            self.request_ui_repaint();
            return;
        }
        let (next_liked, updated_current) = if let Ok(mut s) = self.state.write() {
            let currently = s.liked_ids.contains(&track.video_id) || track.is_liked;
            let nl = !currently;
            let mut cur_changed = false;
            if nl {
                s.liked_ids.insert(track.video_id.clone());
                s.disliked_ids.remove(&track.video_id);
                let vault = Arc::make_mut(&mut s.vault);
                vault.disliked.retain(|e| e.track.video_id != track.video_id);
                vault.listened.retain(|e| e.track.video_id != track.video_id);
                vault_upsert(&mut vault.liked, &track);
            } else {
                s.liked_ids.remove(&track.video_id);
                let vault = Arc::make_mut(&mut s.vault);
                vault.liked.retain(|e| e.track.video_id != track.video_id);
            }
            if let Some(ref mut ct) = s.playback.current_track {
                if ct.video_id == track.video_id {
                    ct.is_liked = nl;
                    if nl {
                        ct.is_disliked = false;
                    }
                    cur_changed = true;
                }
            }
            save_vault(&s.vault);
            (nl, cur_changed)
        } else {
            return;
        };
        if updated_current {
            self.sync_playback_outputs(None);
        } else {
            self.request_ui_repaint();
        }
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        let vid = track.video_id;
        thread::spawn(move || {
            let res = client.set_like(&vid, next_liked);
            let _ = tx.send(WorkerResult::LikeResult {
                video_id: vid,
                liked: next_liked,
                res,
            });
        });
    }

    pub(super) fn handle_toggle_dislike(&mut self, track: Track) {
        if track.video_id.starts_with("local:") {
            return;
        }
        if !self.innertube.is_authenticated() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast =
                    Some("Connect your Zen account in Settings to rate tracks.".into());
            }
            self.request_ui_repaint();
            return;
        }
        let (next_disliked, should_skip, updated_current) = if let Ok(mut s) = self.state.write() {
            let currently = s.disliked_ids.contains(&track.video_id);
            let nd = !currently;
            let is_cur = s
                .playback
                .current_track
                .as_ref()
                .map(|c| c.video_id == track.video_id)
                .unwrap_or(false);
            if nd {
                s.disliked_ids.insert(track.video_id.clone());
                s.liked_ids.remove(&track.video_id);
                let vault = Arc::make_mut(&mut s.vault);
                vault.liked.retain(|e| e.track.video_id != track.video_id);
                vault.listened.retain(|e| e.track.video_id != track.video_id);
                vault_upsert(&mut vault.disliked, &track);
            } else {
                s.disliked_ids.remove(&track.video_id);
                let vault = Arc::make_mut(&mut s.vault);
                vault.disliked.retain(|e| e.track.video_id != track.video_id);
            }
            if let Some(ref mut ct) = s.playback.current_track {
                if ct.video_id == track.video_id {
                    ct.is_disliked = nd;
                    if nd {
                        ct.is_liked = false;
                    }
                }
            }
            save_vault(&s.vault);
            (nd, nd && is_cur, is_cur)
        } else {
            return;
        };
        if updated_current && !should_skip {
            self.sync_playback_outputs(None);
        } else {
            self.request_ui_repaint();
        }
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        let vid = track.video_id;
        thread::spawn(move || {
            let res = client.set_dislike(&vid, next_disliked);
            let _ = tx.send(WorkerResult::DislikeResult {
                video_id: vid,
                disliked: next_disliked,
                res,
            });
        });
        if should_skip {
            self.advance_track(false);
        }
    }

    pub(super) fn handle_vault_remove(&mut self, video_id: String) {
        if let Ok(mut s) = self.state.write() {
            let vault = Arc::make_mut(&mut s.vault);
            vault.liked.retain(|e| e.track.video_id != video_id);
            vault.disliked.retain(|e| e.track.video_id != video_id);
            vault.listened.retain(|e| e.track.video_id != video_id);
            save_vault(&s.vault);
            s.status_toast = Some("Removed from Discovery Vault".into());
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_vault_clear_bucket(&mut self, bucket: VaultBucket) {
        if let Ok(mut s) = self.state.write() {
            let vault = Arc::make_mut(&mut s.vault);
            match bucket {
                VaultBucket::Liked => vault.liked.clear(),
                VaultBucket::Disliked => vault.disliked.clear(),
                VaultBucket::Listened => vault.listened.clear(),
            }
            save_vault(&s.vault);
            s.status_toast = Some("Vault bucket cleared".into());
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_sync_vault_from_account(&mut self) {
        if !self.innertube.is_authenticated() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast =
                    Some("Connect your Zen account in Settings to sync vault.".into());
            }
            self.request_ui_repaint();
            return;
        }
        if let Ok(mut s) = self.state.write() {
            if s.vault_syncing {
                return;
            }
            s.vault_syncing = true;
            s.status_toast =
                Some("Syncing YouTube Music likes & history to Discovery Vault...".into());
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::Builder::new()
            .name("vesper-vault-sync".into())
            .spawn(move || {
                let liked = client.fetch_all_liked_tracks(25);
                let disliked = client.fetch_history_disliked_tracks(8).unwrap_or_default();
                let res = liked.map(|l| (l, disliked));
                let _ = tx.send(WorkerResult::VaultSynced(res));
            })
            .ok();
    }

    pub(super) fn handle_download_track(&mut self, track: Track, format: DownloadFormat) {
        if track.video_id.starts_with("local:") {
            return;
        }
        let vid = track.video_id.clone();
        if let Ok(mut s) = self.state.write() {
            if !s.downloading_ids.insert(vid.clone()) {
                return;
            }
            s.status_toast = Some(format!(
                "Downloading ({}) — {}...",
                format.short_label(),
                track.title
            ));
        }
        self.request_ui_repaint();

        let cached_path = self.audio_cache.get_cached_path(&vid);
        let resolver = self.resolver.clone();
        let cookies_file = self.innertube.auth_snapshot().netscape_file;
        let tx = self.worker_tx.clone();

        thread::Builder::new()
            .name(format!("vesper-dl-{vid}"))
            .spawn(move || {
                let res = if let Some(local) = cached_path {
                    download_track_to_disk(&track, &local.to_string_lossy(), true, None, format)
                } else {
                    match resolver.resolve(&vid, cookies_file.as_deref()) {
                        Ok(stream) => download_track_to_disk(
                            &track,
                            &stream.url,
                            false,
                            stream.user_agent.as_deref(),
                            format,
                        ),
                        Err(e) => Err(e),
                    }
                };
                let _ = tx.send(WorkerResult::TrackDownloaded { video_id: vid, res });
            })
            .ok();
    }

    pub(super) fn handle_download_playlist(
        &mut self,
        title: String,
        tracks: Vec<Track>,
        format: DownloadFormat,
    ) {
        let online_tracks: Vec<Track> = tracks
            .into_iter()
            .filter(|t| !t.video_id.starts_with("local:"))
            .collect();
        if online_tracks.is_empty() {
            return;
        }
        let total = online_tracks.len();
        if let Ok(mut s) = self.state.write() {
            if s.bulk_download_progress.is_some() {
                s.error_toast = Some("A batch download is already in progress.".into());
                self.request_ui_repaint();
                return;
            }
            s.bulk_download_progress = Some((0, total, title.clone()));
            s.status_toast = Some(format!(
                "Downloading {total} tracks ({}) from \"{title}\"...",
                format.short_label()
            ));
        }
        self.request_ui_repaint();

        let audio_cache = self.audio_cache.clone();
        let resolver = self.resolver.clone();
        let cookies_file = self.innertube.auth_snapshot().netscape_file;
        let tx = self.worker_tx.clone();
        thread::Builder::new()
            .name("vesper-bulk-dl".into())
            .spawn(move || {
                let mut done = 0usize;
                let mut skipped = 0usize;
                let mut failed = 0usize;
                for track in online_tracks {
                    if expected_download_path(&track, format).exists() {
                        skipped += 1;
                        done += 1;
                        let _ = tx.send(WorkerResult::BulkDownloadProgress {
                            done,
                            total,
                            skipped,
                            failed,
                            label: title.clone(),
                            finished: false,
                        });
                        continue;
                    }
                    let res = if let Some(local) = audio_cache.get_cached_path(&track.video_id) {
                        download_track_to_disk(&track, &local.to_string_lossy(), true, None, format)
                    } else {
                        match resolver.resolve(&track.video_id, cookies_file.as_deref()) {
                            Ok(stream) => download_track_to_disk(
                                &track,
                                &stream.url,
                                false,
                                stream.user_agent.as_deref(),
                                format,
                            ),
                            Err(e) => Err(e),
                        }
                    };
                    if res.is_err() {
                        failed += 1;
                    }
                    done += 1;
                    let _ = tx.send(WorkerResult::BulkDownloadProgress {
                        done,
                        total,
                        skipped,
                        failed,
                        label: title.clone(),
                        finished: false,
                    });
                }
                let _ = tx.send(WorkerResult::BulkDownloadProgress {
                    done,
                    total,
                    skipped,
                    failed,
                    label: title,
                    finished: true,
                });
            })
            .ok();
    }

    pub(super) fn handle_refresh_offline_library(&mut self) {
        let (cnt, bytes) = self.audio_cache.stats();
        let cached = self.audio_cache.list_cached_tracks();
        let downloaded = list_downloaded_files();
        if let Ok(mut s) = self.state.write() {
            s.audio_cache_count = cnt;
            s.audio_cache_bytes = bytes;
            s.cached_tracks = Arc::new(cached);
            s.downloaded_files = Arc::new(downloaded);
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_play_local_file(&mut self, item: DownloadedItem) {
        let track = item.to_local_track();
        if let Ok(mut s) = self.state.write() {
            s.set_queue_for_play(track, None, None);
        }
        self.play_queue_index(0);
    }

    pub(super) fn handle_delete_downloaded_file(&mut self, path: PathBuf) {
        match delete_downloaded_file(&path) {
            Ok(()) => {
                let downloaded = list_downloaded_files();
                if let Ok(mut s) = self.state.write() {
                    s.downloaded_files = Arc::new(downloaded);
                    s.status_toast = Some("Downloaded file deleted".into());
                }
            }
            Err(e) => {
                if let Ok(mut s) = self.state.write() {
                    s.error_toast = Some(e);
                }
            }
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_remove_cached_track(&mut self, video_id: String) {
        self.audio_cache.remove_track(&video_id);
        let (cnt, bytes) = self.audio_cache.stats();
        let cached = self.audio_cache.list_cached_tracks();
        if let Ok(mut s) = self.state.write() {
            s.audio_cache_count = cnt;
            s.audio_cache_bytes = bytes;
            s.cached_tracks = Arc::new(cached);
            s.status_toast = Some("Track removed from cache".into());
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_clear_audio_cache(&mut self) {
        self.audio_cache.clear();
        let (cnt, bytes) = self.audio_cache.stats();
        if let Ok(mut s) = self.state.write() {
            s.audio_cache_count = cnt;
            s.audio_cache_bytes = bytes;
            s.cached_tracks = Arc::new(Vec::new());
            s.status_toast = Some("Local audio cache cleared.".into());
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_start_track_id(&mut self) {
        let already = self
            .state
            .read()
            .map(|s| s.track_id_listening)
            .unwrap_or(false);
        if already {
            return;
        }
        let avail = is_songrec_available();
        let mut bail_unavail = false;
        if let Ok(mut s) = self.state.write() {
            s.track_id_available = avail;
            if !avail {
                s.error_toast =
                    Some("Track recognizer not available (install songrec or uv)".into());
                bail_unavail = true;
            } else {
                s.track_id_listening = true;
                s.track_id_result = None;
                s.error_toast = None;
                s.status_toast = Some("Listening to system audio (~6s)...".into());
            }
        }
        self.request_ui_repaint();
        if bail_unavail {
            return;
        }
        let tx = self.worker_tx.clone();
        thread::Builder::new()
            .name("vesper-track-id".into())
            .spawn(move || {
                let res = recognize_system_audio();
                let _ = tx.send(WorkerResult::TrackIdFinished(res));
            })
            .ok();
    }

    pub(super) fn handle_clear_track_id(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.track_id_result = None;
        }
        self.request_ui_repaint();
    }

    pub(super) fn spawn_lyrics_fetch(&self, video_id: String, force: bool) {
        let track_meta = if let Ok(mut s) = self.state.write() {
            if !force
                && s.lyrics_video_id.as_deref() == Some(video_id.as_str())
                && (!s.lyrics.is_empty() || s.lyrics_loading)
            {
                return;
            }
            s.lyrics_video_id = Some(video_id.clone());
            s.lyrics = LyricsData::default();
            s.lyrics_loading = true;
            s.playback
                .current_track
                .as_ref()
                .filter(|t| t.video_id == video_id)
                .cloned()
                .or_else(|| s.queue.iter().find(|t| t.video_id == video_id).cloned())
        } else {
            return;
        };
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let res = fetch_lyrics_with_fallback(&client, track_meta.as_ref(), &video_id);
            let _ = tx.send(WorkerResult::Lyrics { video_id, res });
        });
    }
}
