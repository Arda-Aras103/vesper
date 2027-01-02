use super::workers::WorkerResult;
use super::{AppCommand, Controller};
use crate::config::{clear_home_cache, save_config};
use crate::cookies::{discover_browser_profiles, load_best_cookies};
use crate::models::{record_search_query, AppConfig, SearchFilter, Track};
use crate::resolver::compute_loudness_gain;
use std::collections::HashSet;
use std::sync::Arc;
use std::thread;

impl Controller {
    pub(super) fn handle_load_home(&mut self) {
        let (blocked, clean) = if let Ok(mut s) = self.state.write() {
            s.home_loading = true;
            s.error_toast = None;
            (
                s.config.blocked_shelf_titles.clone(),
                s.config.clean_home_shelves,
            )
        } else {
            return;
        };
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let res = client.fetch_home(&blocked, clean);
            let _ = tx.send(WorkerResult::Home(res));
        });
    }

    pub(super) fn handle_load_library(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.library_loading = true;
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerResult::Library(client.fetch_library_playlists()));
        });
    }

    pub(super) fn handle_load_history(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.playlist_loading = true;
            s.error_toast = None;
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerResult::Playlist(client.fetch_history()));
        });
    }

    pub(super) fn handle_load_playlist(&mut self, browse_id: String) {
        if let Ok(mut s) = self.state.write() {
            s.playlist_loading = true;
            s.error_toast = None;
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerResult::Playlist(client.fetch_playlist(&browse_id)));
        });
    }

    pub(super) fn handle_load_artist(&mut self, browse_id: String) {
        if let Ok(mut s) = self.state.write() {
            s.artist_loading = true;
            s.active_artist = None;
            s.error_toast = None;
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerResult::Artist(client.fetch_artist(&browse_id)));
        });
    }

    pub(super) fn handle_load_more_playlist(&mut self, browse_id: String, continuation: String) {
        if let Ok(mut s) = self.state.write() {
            s.playlist_loading = true;
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let res = client.fetch_playlist_continuation(&continuation);
            let _ = tx.send(WorkerResult::PlaylistMore { browse_id, res });
        });
    }

    pub(super) fn handle_search(&mut self, query: String, filter: SearchFilter) {
        let trimmed = query.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(mut s) = self.state.write() {
            s.search_loading = true;
            s.error_toast = None;
            record_search_query(&mut s.config.search_history, &trimmed);
            save_config(&s.config);
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerResult::Search(client.search(&trimmed, filter)));
        });
    }

    pub(super) fn handle_remove_search_history(&mut self, query: String) {
        if let Ok(mut s) = self.state.write() {
            let lower = query.to_lowercase();
            s.config
                .search_history
                .retain(|q| q.to_lowercase() != lower);
            save_config(&s.config);
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_clear_search_history(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.config.search_history.clear();
            save_config(&s.config);
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_create_playlist(
        &mut self,
        title: String,
        description: String,
        privacy: String,
    ) {
        if title.trim().is_empty() {
            return;
        }
        if !self.innertube.is_authenticated() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast =
                    Some("Connect your Zen account in Settings to create playlists.".into());
            }
            self.request_ui_repaint();
            return;
        }
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        let t_clone = title.trim().to_string();
        thread::spawn(move || {
            let res = client.create_playlist(&t_clone, &description, &privacy);
            let _ = tx.send(WorkerResult::PlaylistCreated {
                title: t_clone,
                res,
            });
        });
    }

    pub(super) fn handle_add_track_to_playlist(
        &mut self,
        playlist_id: String,
        playlist_title: String,
        track: Track,
    ) {
        if track.video_id.starts_with("local:") {
            return;
        }
        if !self.innertube.is_authenticated() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast = Some("Connect your Zen account in Settings to add tracks.".into());
            }
            self.request_ui_repaint();
            return;
        }
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        let track_title = track.title.clone();
        thread::spawn(move || {
            let res = client.add_to_playlist(&playlist_id, &track.video_id);
            let _ = tx.send(WorkerResult::AddedToPlaylist {
                playlist_title,
                track_title,
                res,
            });
        });
    }

    pub(super) fn handle_remove_track_from_playlist(
        &mut self,
        playlist_id: String,
        video_id: String,
        set_video_id: String,
        track_title: String,
    ) {
        if !self.innertube.is_authenticated() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast =
                    Some("Connect your Zen account in Settings to edit playlists.".into());
            }
            self.request_ui_repaint();
            return;
        }
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let res = client.remove_from_playlist(&playlist_id, &video_id, &set_video_id);
            let _ = tx.send(WorkerResult::RemovedFromPlaylist {
                playlist_id,
                video_id,
                set_video_id,
                track_title,
                res,
            });
        });
    }

    pub(super) fn handle_save_queue_as_playlist(&mut self, title: String, privacy: String) {
        let trimmed = title.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if !self.innertube.is_authenticated() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast =
                    Some("Connect your Zen account in Settings to save playlists.".into());
            }
            self.request_ui_repaint();
            return;
        }
        let video_ids: Vec<String> = self
            .state
            .read()
            .map(|s| {
                let mut seen = HashSet::new();
                s.queue
                    .iter()
                    .filter(|t| !t.video_id.starts_with("local:"))
                    .filter(|t| seen.insert(t.video_id.clone()))
                    .map(|t| t.video_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        if video_ids.is_empty() {
            if let Ok(mut s) = self.state.write() {
                s.error_toast = Some("Queue has no online tracks to save.".into());
            }
            self.request_ui_repaint();
            return;
        }
        let count = video_ids.len();
        if let Ok(mut s) = self.state.write() {
            s.status_toast = Some(format!(
                "Saving {count} track(s) as playlist \"{trimmed}\"..."
            ));
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let res = client
                .create_playlist(&trimmed, "Saved from Vesper queue", &privacy)
                .and_then(|pid| {
                    client.add_tracks_to_playlist(&pid, &video_ids)?;
                    Ok(pid)
                });
            let _ = tx.send(WorkerResult::QueueSavedAsPlaylist {
                title: trimmed,
                count,
                res,
            });
        });
    }

    pub(super) fn handle_reload_auth(
        &mut self,
        preferred_profile: Option<String>,
        manual_cookie: Option<String>,
    ) {
        let auth = load_best_cookies(preferred_profile.as_deref(), manual_cookie.as_deref());
        let label = auth.source_label.clone();
        let ok = auth.is_authenticated();
        self.innertube.update_auth(auth);
        self.innertube.set_page_id(None);
        if let Ok(mut s) = self.state.write() {
            s.config.preferred_zen_profile = preferred_profile;
            s.config.manual_cookie_header = manual_cookie;
            s.config.selected_page_id = None;
            s.active_page_id = None;
            s.auth_label = label.clone();
            s.is_authenticated = ok;
            s.browser_profiles = discover_browser_profiles();
            s.status_toast = Some(if ok {
                format!("Account connected: {label}")
            } else {
                "Continuing in anonymous mode (no valid SAPISID found)".into()
            });
            save_config(&s.config);
        }
        if ok {
            self.spawn_account_detect();
        } else {
            self.handle_command(AppCommand::LoadHome);
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_select_account(&mut self, page_id: Option<String>) {
        self.innertube.set_page_id(page_id.clone());
        clear_home_cache();
        if let Ok(mut s) = self.state.write() {
            s.active_page_id = page_id.clone();
            s.config.selected_page_id = page_id;
            s.home_shelves = Arc::new(Vec::new());
            s.library_playlists = Arc::new(Vec::new());
            s.active_playlist = None;
            s.status_toast = Some("Switched YouTube channel, refreshing library...".into());
            save_config(&s.config);
        }
        self.handle_command(AppCommand::LoadHome);
        self.handle_command(AppCommand::LoadLibrary);
        self.request_ui_repaint();
    }

    pub(super) fn handle_update_config(&mut self, new_cfg: AppConfig) {
        let max_bytes = new_cfg.audio_cache_max_mb * 1024 * 1024;
        if new_cfg.audio_cache_enabled && max_bytes > 0 {
            self.audio_cache.evict_lru(max_bytes);
        }
        self.audio.set_eq(new_cfg.eq_enabled, new_cfg.eq_bands_db);
        let cur_loud = self
            .active_stream
            .as_ref()
            .and_then(|a| a.loudness_db)
            .or_else(|| {
                self.state
                    .read()
                    .ok()
                    .and_then(|s| {
                        s.playback
                            .current_track
                            .as_ref()
                            .map(|t| t.video_id.clone())
                    })
                    .and_then(|vid| self.audio_cache.get_loudness_db(&vid))
            });
        self.audio
            .set_loudness_gain(compute_loudness_gain(cur_loud, new_cfg.normalize_loudness));
        let (cnt, bytes) = self.audio_cache.stats();
        let cached = self.audio_cache.list_cached_tracks();
        if let Ok(mut s) = self.state.write() {
            s.config = new_cfg.clone();
            s.playback.shuffle = new_cfg.shuffle;
            s.playback.repeat = new_cfg.repeat;
            s.audio_cache_count = cnt;
            s.audio_cache_bytes = bytes;
            s.cached_tracks = Arc::new(cached);
            save_config(&s.config);
        }
        self.sync_playback_outputs(None);
    }

    pub(super) fn spawn_account_detect(&self) {
        if let Ok(mut s) = self.state.write() {
            s.home_loading = true;
            s.library_loading = true;
        }
        self.request_ui_repaint();
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let (accounts, selected_page_id) = client.detect_best_account();
            let _ = tx.send(WorkerResult::AccountsDetected {
                accounts,
                selected_page_id,
            });
        });
    }
}
