use super::state::vault_upsert;
use super::workers::WorkerResult;
use super::{AppCommand, Controller, NextStep};
use crate::audio::AudioEvent;
use crate::config::{apply_easyeffects_preset, save_config, save_vault};
use crate::models::{EqPreset, PlaybackSnapshot, PlaybackStatus, RepeatMode, Track};
use crate::mpris::MprisEvent;
use crate::resolver::compute_loudness_gain;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

impl Controller {
    pub(super) fn sync_playback_outputs(&mut self, seeked_to: Option<f64>) {
        let (snap, auto_ee, ee_rules) = self
            .state
            .read()
            .map(|s| {
                let mut pb = s.playback.clone();
                if let Some(ref mut ct) = pb.current_track {
                    s.sync_track_rating(ct);
                }
                (
                    pb,
                    s.config.auto_easyeffects_preset,
                    s.config.easyeffects_sink_rules.clone(),
                )
            })
            .unwrap_or_else(|_| (PlaybackSnapshot::default(), false, Vec::new()));

        if let Ok(mut ms) = self.mpris_snap.write() {
            *ms = snap.clone();
        }
        let _ = self.mpris_tx.send(MprisEvent::StateChanged);
        if let Some(pos) = seeked_to {
            let _ = self.mpris_tx.send(MprisEvent::Seeked(pos));
        }

        // Cache crisp 544x544 cover art locally so MPRIS2 serves `file://` to KDE lock screen & Plasma widgets
        if let Some(art_url) = snap
            .current_track
            .as_ref()
            .and_then(|t| t.thumbnail_url.clone())
        {
            if crate::covers::cached_cover_file_uri(&art_url).is_none() {
                let mpris_tx = self.mpris_tx.clone();
                crate::covers::ensure_cover_cached_async(art_url, move || {
                    let _ = mpris_tx.send(MprisEvent::StateChanged);
                });
            }
        }

        // Auto-select matching EasyEffects headphone preset when playback starts
        let is_now_playing = snap.status == PlaybackStatus::Playing;
        if is_now_playing && !self.was_playing_last_sync && auto_ee && !ee_rules.is_empty() {
            thread::spawn(move || {
                let _ = crate::system_audio::sync_easyeffects_for_current_sink_with_rules(&ee_rules);
            });
        }
        self.was_playing_last_sync = is_now_playing;

        let label = match &snap.current_track {
            Some(t) if !t.artist.is_empty() => format!("{} — {}", t.title, t.artist),
            Some(t) => t.title.clone(),
            None => "Stopped".into(),
        };
        let is_playing = matches!(
            snap.status,
            PlaybackStatus::Playing | PlaybackStatus::Loading
        );
        let _ = self.mpris_tx.send(MprisEvent::UpdateTray {
            now_playing: label,
            is_playing,
        });

        self.request_ui_repaint();
    }

    pub(super) fn tick_position(&mut self) {
        let (is_playing, sb_enabled, hide_70, cur_track, dur) = self
            .state
            .read()
            .map(|s| {
                (
                    s.playback.status == PlaybackStatus::Playing,
                    s.config.sponsorblock_enabled,
                    s.config.vault_hide_listened_70,
                    s.playback.current_track.clone(),
                    s.playback.duration_secs,
                )
            })
            .unwrap_or((false, false, false, None, 0.0));
        if !is_playing {
            return;
        }
        let pos = self.audio.position_secs();
        let visible = if let Ok(mut s) = self.state.write() {
            s.playback.position_secs = pos;
            s.window_visible
        } else {
            false
        };
        if let Ok(mut ms) = self.mpris_snap.write() {
            ms.position_secs = pos;
        }

        // SponsorBlock: skip music_offtopic segments automatically
        if sb_enabled {
            if let Some(ref ct) = cur_track {
                if self.active_skip_video_id.as_deref() == Some(ct.video_id.as_str()) {
                    let mut jump_to: Option<(usize, f64)> = None;
                    for (idx, seg) in self.active_skip_segments.iter().enumerate() {
                        if !self.skipped_segment_indices.contains(&idx)
                            && pos >= seg.start
                            && pos < seg.end - 0.6
                        {
                            jump_to = Some((idx, seg.end));
                            break;
                        }
                    }
                    if let Some((idx, target)) = jump_to {
                        self.skipped_segment_indices.insert(idx);
                        if dur > 0.0 && target >= dur - 1.5 {
                            self.advance_track(true);
                        } else {
                            if let Ok(mut s) = self.state.write() {
                                s.status_toast =
                                    Some("SponsorBlock: skipped non-music segment".into());
                            }
                            self.handle_command(AppCommand::Seek(target));
                        }
                        return;
                    }
                }
            }
        }

        // Discovery Vault: auto-record tracks listened >= 70%
        if hide_70 && dur >= 30.0 && pos / dur >= 0.70 {
            if let Some(ref ct) = cur_track {
                if !ct.video_id.starts_with("local:")
                    && self.listened_logged_vid.as_deref() != Some(ct.video_id.as_str())
                {
                    self.listened_logged_vid = Some(ct.video_id.clone());
                    if let Ok(mut s) = self.state.write() {
                        let already_rated = s
                            .vault
                            .liked
                            .iter()
                            .any(|e| e.track.video_id == ct.video_id)
                            || s.vault
                                .disliked
                                .iter()
                                .any(|e| e.track.video_id == ct.video_id);
                        if !already_rated {
                            let vault = Arc::make_mut(&mut s.vault);
                            vault_upsert(&mut vault.listened, ct);
                            save_vault(&s.vault);
                        }
                    }
                }
            }
        }

        if self.last_state_save.elapsed() >= Duration::from_secs(10) {
            self.persist_session_state();
        }
        if visible {
            self.request_ui_repaint();
        }
    }

    pub(super) fn handle_audio_event(&mut self, ev: AudioEvent) {
        match ev {
            AudioEvent::TrackFinished { generation } => {
                if generation != self.active_audio_gen {
                    return;
                }
                self.has_active_audio = false;
                let repeat = self
                    .state
                    .read()
                    .map(|s| s.config.repeat)
                    .unwrap_or(RepeatMode::Off);
                if repeat == RepeatMode::One {
                    if let Some(idx) = self.state.read().ok().and_then(|s| s.queue_index) {
                        self.play_queue_index(idx);
                        return;
                    }
                }
                self.advance_track(true);
            }
            AudioEvent::Error {
                generation,
                message,
                had_audio,
            } => {
                if generation != self.active_audio_gen {
                    return;
                }
                self.has_active_audio = false;

                // Automatic 2-stage recovery if stream failed before producing audio:
                // Stage 1 (on HTTP 403): rotate to a freshly verified HTTP-200 visitorData & retry VISIONOS
                // Stage 2 (if still failing or non-403): fall back to yt-dlp
                if !had_audio {
                    let retry_target = self.state.read().ok().and_then(|s| {
                        let t = s.playback.current_track.clone()?;
                        if t.video_id.starts_with("local:") || s.playback.is_cached_playback {
                            return None;
                        }
                        let cur_stage = match self.retry_state {
                            Some((ref v, st)) if v == &t.video_id => st,
                            _ => 0,
                        };
                        if cur_stage >= 2 {
                            return None;
                        }
                        Some((t, s.playback.position_secs, cur_stage))
                    });
                    if let Some((track, pos, cur_stage)) = retry_target {
                        let is_403 = message.contains("403");
                        if cur_stage == 0 && is_403 {
                            self.retry_state = Some((track.video_id.clone(), 1));
                            self.resolver.rotate_visitor_data();
                            if let Ok(mut s) = self.state.write() {
                                s.playback.status = PlaybackStatus::Loading;
                                s.status_toast = Some("Refreshing stream session...".into());
                            }
                            self.sync_playback_outputs(None);
                            self.start_rotate_and_play(track, pos);
                            return;
                        } else {
                            self.retry_state = Some((track.video_id.clone(), 2));
                            self.resolver.invalidate(&track.video_id);
                            if let Ok(mut s) = self.state.write() {
                                s.playback.status = PlaybackStatus::Loading;
                                s.status_toast =
                                    Some("Trying fallback stream resolver (yt-dlp)...".into());
                            }
                            self.sync_playback_outputs(None);
                            self.start_fallback_resolve_and_play(track, pos);
                            return;
                        }
                    }
                } else if message.contains("Stream read error")
                    || message.contains("HTTP 403")
                    || message.contains("HTTP 410")
                    || message.contains("connection error")
                {
                    // Mid-track recovery (e.g. expired URL after long pause): re-resolve once & resume at `pos`
                    let resume_target = self.state.read().ok().and_then(|s| {
                        let t = s.playback.current_track.clone()?;
                        if t.video_id.starts_with("local:") || s.playback.is_cached_playback {
                            return None;
                        }
                        let cur_stage = match self.retry_state {
                            Some((ref v, st)) if v == &t.video_id => st,
                            _ => 0,
                        };
                        if cur_stage >= 3 {
                            return None;
                        }
                        Some((t, s.playback.position_secs))
                    });
                    if let Some((track, pos)) = resume_target {
                        self.retry_state = Some((track.video_id.clone(), 3));
                        self.resolver.invalidate(&track.video_id);
                        if let Ok(mut s) = self.state.write() {
                            s.playback.status = PlaybackStatus::Loading;
                            s.status_toast = Some("Reconnecting audio stream...".into());
                        }
                        self.sync_playback_outputs(None);
                        self.start_resolve_and_play(track, pos);
                        return;
                    }
                }

                if let Ok(mut s) = self.state.write() {
                    s.playback.status = PlaybackStatus::Stopped;
                    s.error_toast = Some(message);
                }
                self.persist_session_state();
                self.sync_playback_outputs(None);
            }
            AudioEvent::StreamCached {
                video_id,
                part_path,
                loudness_db,
            } => {
                let (track_opt, max_mb) = self
                    .state
                    .read()
                    .ok()
                    .map(|s| {
                        let t = s
                            .playback
                            .current_track
                            .as_ref()
                            .filter(|c| c.video_id == video_id)
                            .cloned()
                            .or_else(|| s.queue.iter().find(|c| c.video_id == video_id).cloned());
                        (t, s.config.audio_cache_max_mb)
                    })
                    .unwrap_or((None, 0));
                if let Some(track) = track_opt {
                    if self
                        .audio_cache
                        .commit_streamed_part(&track, &part_path, loudness_db, max_mb)
                        .is_some()
                    {
                        let (count, bytes) = self.audio_cache.stats();
                        let cached_tracks = self.audio_cache.list_cached_tracks();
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
                } else {
                    let _ = std::fs::remove_file(part_path);
                }
            }
        }
    }

    pub(super) fn handle_play_track(
        &mut self,
        track: Track,
        replace_queue: Option<Vec<Track>>,
        start_index: Option<usize>,
    ) {
        let target_idx = if let Ok(mut s) = self.state.write() {
            s.set_queue_for_play(track.clone(), replace_queue, start_index)
        } else {
            return;
        };
        self.play_queue_index(target_idx);
        let should_radio = !track.video_id.starts_with("local:")
            && self
                .state
                .read()
                .map(|s| s.queue.len() <= 1 && s.config.autoplay_radio)
                .unwrap_or(false);
        if should_radio {
            self.spawn_radio_fetch(track.video_id);
        }
    }

    pub(super) fn handle_play_next(&mut self, track: Track) {
        if let Ok(mut s) = self.state.write() {
            let insert_at = match s.queue_index {
                Some(cur) if cur < s.queue.len() => cur + 1,
                _ => 0,
            };
            s.queue.insert(insert_at, track.clone());
            if let Some(ref mut orig) = s.unshuffled_queue {
                orig.push(track.clone());
            }
            s.status_toast = Some(format!("Playing next: {}", track.title));
            s.refresh_can_nav();
        }
        self.persist_session_state();
        self.prefetch_upcoming_tracks();
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_play_queue_index(&mut self, idx: usize) {
        let valid = if let Ok(mut s) = self.state.write() {
            if idx < s.queue.len() {
                let incoming = s.queue[idx].video_id.clone();
                s.record_current_to_history(Some(&incoming));
                s.forward_history.clear();
                true
            } else {
                false
            }
        } else {
            false
        };
        if valid {
            self.play_queue_index(idx);
        }
    }

    pub(super) fn handle_play_from_history(&mut self, hist_idx: usize) {
        let target = self
            .state
            .write()
            .ok()
            .and_then(|mut s| s.play_from_history(hist_idx));
        if let Some(idx) = target {
            self.play_queue_index(idx);
        }
    }

    pub(super) fn handle_clear_played_history(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.played_history.clear();
            s.forward_history.clear();
            s.refresh_can_nav();
        }
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_prefetch_track(&mut self, video_id: String) {
        if !video_id.starts_with("local:") && !self.audio_cache.is_cached(&video_id) {
            let cookies_file = self.innertube.auth_snapshot().netscape_file;
            self.resolver.prefetch_async(video_id, cookies_file);
        }
    }

    pub(super) fn handle_add_to_queue(&mut self, track: Track) {
        if let Ok(mut s) = self.state.write() {
            s.queue.push(track.clone());
            if let Some(ref mut orig) = s.unshuffled_queue {
                orig.push(track.clone());
            }
            s.status_toast = Some(format!("Added to queue: {}", track.title));
            s.refresh_can_nav();
        }
        self.persist_session_state();
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_remove_from_queue(&mut self, idx: usize) {
        if let Ok(mut s) = self.state.write() {
            if idx < s.queue.len() {
                let removed = s.queue.remove(idx);
                if let Some(ref mut orig) = s.unshuffled_queue {
                    if let Some(pos) = orig.iter().position(|t| t.video_id == removed.video_id) {
                        orig.remove(pos);
                    }
                }
                if let Some(cur) = s.queue_index {
                    if idx < cur {
                        s.queue_index = Some(cur - 1);
                    } else if idx == cur {
                        if s.queue.is_empty() {
                            s.queue_index = None;
                        } else {
                            s.queue_index = Some(cur.min(s.queue.len() - 1));
                        }
                    }
                }
                s.refresh_can_nav();
            }
        }
        self.persist_session_state();
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_move_queue_item(&mut self, from: usize, to: usize) {
        let moved = self
            .state
            .write()
            .map(|mut s| s.move_queue_item(from, to))
            .unwrap_or(false);
        if moved {
            self.persist_session_state();
            self.sync_playback_outputs(None);
        }
    }

    pub(super) fn handle_deduplicate_queue(&mut self) {
        let removed = if let Ok(mut s) = self.state.write() {
            let n = s.deduplicate_queue();
            s.status_toast = Some(if n > 0 {
                format!("Removed {n} duplicate track(s) from queue")
            } else {
                "No duplicate tracks in queue".into()
            });
            n
        } else {
            0
        };
        if removed > 0 {
            self.persist_session_state();
            self.prefetch_upcoming_tracks();
            self.sync_playback_outputs(None);
        } else {
            self.request_ui_repaint();
        }
    }

    pub(super) fn handle_clear_queue(&mut self) {
        self.audio.stop();
        self.has_active_audio = false;
        if let Ok(mut s) = self.state.write() {
            s.queue.clear();
            s.queue_index = None;
            s.unshuffled_queue = None;
            s.forward_history.clear();
            s.playback.status = PlaybackStatus::Stopped;
            s.playback.current_track = None;
            s.playback.position_secs = 0.0;
            s.playback.duration_secs = 0.0;
            s.playback.is_cached_playback = false;
            s.refresh_can_nav();
        }
        self.persist_session_state();
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_start_radio(&mut self, track: Track) {
        let vid = track.video_id.clone();
        if let Ok(mut s) = self.state.write() {
            s.set_queue_for_play(track, None, None);
            s.status_toast = Some("Starting radio...".into());
        }
        self.play_queue_index(0);
        self.spawn_radio_fetch(vid);
    }

    pub(super) fn handle_toggle_play_pause(&mut self) {
        let status = self
            .state
            .read()
            .map(|s| s.playback.status)
            .unwrap_or(PlaybackStatus::Stopped);
        match status {
            PlaybackStatus::Playing => {
                self.audio.set_paused(true);
                if let Ok(mut s) = self.state.write() {
                    s.playback.status = PlaybackStatus::Paused;
                }
                self.persist_session_state();
                self.sync_playback_outputs(None);
            }
            PlaybackStatus::Paused => {
                if self.has_active_audio {
                    self.audio.set_paused(false);
                    if let Ok(mut s) = self.state.write() {
                        s.playback.status = PlaybackStatus::Playing;
                    }
                    self.sync_playback_outputs(None);
                } else {
                    let resume_info = self.state.read().ok().and_then(|s| {
                        let idx = s.queue_index?;
                        (idx < s.queue.len()).then_some((idx, s.playback.position_secs))
                    });
                    if let Some((idx, pos)) = resume_info {
                        self.play_queue_index_at(idx, pos);
                    }
                }
            }
            PlaybackStatus::Stopped => {
                let resume_info = self.state.read().ok().and_then(|s| {
                    if s.queue.is_empty() {
                        return None;
                    }
                    let idx = s.queue_index.unwrap_or(0).min(s.queue.len() - 1);
                    Some((idx, s.playback.position_secs))
                });
                if let Some((idx, pos)) = resume_info {
                    self.play_queue_index_at(idx, pos);
                }
            }
            PlaybackStatus::Loading => {}
        }
    }

    pub(super) fn handle_previous(&mut self) {
        let pos = if self.has_active_audio {
            self.audio.position_secs()
        } else {
            self.state
                .read()
                .map(|s| s.playback.position_secs)
                .unwrap_or(0.0)
        };
        if pos > 4.0 {
            self.handle_command(AppCommand::Seek(0.0));
            return;
        }
        let prev_idx = self.state.write().ok().and_then(|mut s| s.step_previous());
        if let Some(i) = prev_idx {
            self.play_queue_index(i);
        }
    }

    pub(super) fn handle_seek(&mut self, secs: f64) {
        let target = secs.max(0.0);
        let (cur_track, is_paused_without_audio, norm_enabled) = self
            .state
            .read()
            .ok()
            .map(|s| {
                (
                    s.playback.current_track.clone(),
                    !self.has_active_audio
                        && matches!(
                            s.playback.status,
                            PlaybackStatus::Paused | PlaybackStatus::Stopped
                        ),
                    s.config.normalize_loudness,
                )
            })
            .unwrap_or((None, false, true));
        let Some(track) = cur_track else {
            return;
        };
        if is_paused_without_audio {
            if let Ok(mut s) = self.state.write() {
                let dur = s.playback.duration_secs;
                s.playback.position_secs = if dur > 0.0 {
                    target.min(dur)
                } else {
                    target
                };
            }
            self.persist_session_state();
            self.sync_playback_outputs(Some(target));
            return;
        }
        // 0. Direct local downloaded file
        if let Some(local_file) = track.video_id.strip_prefix("local:") {
            let was_paused = self.audio.is_paused();
            self.active_audio_gen = self.audio.play_source(
                local_file.to_string(),
                true,
                target,
                None,
                1.0,
                None,
            );
            self.has_active_audio = true;
            if was_paused {
                self.audio.set_paused(true);
            }
            if let Ok(mut s) = self.state.write() {
                s.playback.position_secs = target;
                s.playback.is_cached_playback = true;
                s.playback.status = if was_paused {
                    PlaybackStatus::Paused
                } else {
                    PlaybackStatus::Playing
                };
            }
            self.persist_session_state();
            self.sync_playback_outputs(Some(target));
            return;
        }
        // 1. Prefer local cached audio file for near-0ms instant seek
        if let Some(local_path) = self.audio_cache.get_cached_path(&track.video_id) {
            let was_paused = self.audio.is_paused();
            let loud_db = self.audio_cache.get_loudness_db(&track.video_id);
            let loud_gain = compute_loudness_gain(loud_db, norm_enabled);
            self.active_audio_gen = self.audio.play_source(
                local_path.to_string_lossy().into_owned(),
                true,
                target,
                None,
                loud_gain,
                None,
            );
            self.has_active_audio = true;
            if was_paused {
                self.audio.set_paused(true);
            }
            if let Ok(mut s) = self.state.write() {
                s.playback.position_secs = target;
                s.playback.is_cached_playback = true;
                s.playback.status = if was_paused {
                    PlaybackStatus::Paused
                } else {
                    PlaybackStatus::Playing
                };
            }
            self.persist_session_state();
            self.sync_playback_outputs(Some(target));
            return;
        }
        // 2. Fallback to active HTTP stream URL
        if let Some(ref active) = self.active_stream {
            if active.video_id == track.video_id {
                let was_paused = self.audio.is_paused();
                let loud_gain = compute_loudness_gain(active.loudness_db, norm_enabled);
                self.active_audio_gen = self.audio.play_source(
                    active.url.clone(),
                    false,
                    target,
                    active.user_agent.clone(),
                    loud_gain,
                    None,
                );
                self.has_active_audio = true;
                if was_paused {
                    self.audio.set_paused(true);
                }
                if let Ok(mut s) = self.state.write() {
                    s.playback.position_secs = target;
                    s.playback.status = if was_paused {
                        PlaybackStatus::Paused
                    } else {
                        PlaybackStatus::Playing
                    };
                }
                self.persist_session_state();
                self.sync_playback_outputs(Some(target));
                return;
            }
        }
        // 3. Stream not resolved yet
        self.start_resolve_and_play(track, target);
    }

    pub(super) fn handle_set_volume(&mut self, v: f32) {
        let clamped = v.clamp(0.0, 1.0);
        self.audio.set_volume(clamped);
        if clamped > 0.001 {
            self.audio.set_muted(false);
        }
        if let Ok(mut s) = self.state.write() {
            s.playback.volume = clamped;
            if clamped > 0.001 {
                s.playback.muted = false;
                s.config.muted = false;
            }
            s.config.volume = clamped;
            save_config(&s.config);
        }
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_toggle_mute(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.playback.muted = !s.playback.muted;
            s.config.muted = s.playback.muted;
            self.audio.set_muted(s.playback.muted);
            save_config(&s.config);
        }
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_toggle_shuffle(&mut self) {
        if let Ok(mut s) = self.state.write() {
            let next = !s.config.shuffle;
            s.config.shuffle = next;
            s.playback.shuffle = next;
            s.apply_shuffle_state(next);
            save_config(&s.config);
        }
        self.persist_session_state();
        self.prefetch_upcoming_tracks();
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_cycle_repeat(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.config.repeat = s.config.repeat.cycle();
            s.playback.repeat = s.config.repeat;
            s.refresh_can_nav();
            save_config(&s.config);
        }
        self.sync_playback_outputs(None);
    }

    pub(super) fn handle_toggle_autoplay(&mut self) {
        if let Ok(mut s) = self.state.write() {
            s.config.autoplay_radio = !s.config.autoplay_radio;
            s.status_toast = Some(if s.config.autoplay_radio {
                "Autoplay (Radio) enabled".into()
            } else {
                "Autoplay disabled".into()
            });
            save_config(&s.config);
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_set_eq(&mut self, enabled: bool, preset: EqPreset, bands_db: [f32; 10]) {
        self.audio.set_eq(enabled, bands_db);
        if let Ok(mut s) = self.state.write() {
            s.config.eq_enabled = enabled;
            s.config.eq_preset = preset;
            s.config.eq_bands_db = bands_db;
            save_config(&s.config);
        }
        self.request_ui_repaint();
    }

    pub(super) fn handle_apply_easyeffects_preset(&mut self, name: String) {
        match apply_easyeffects_preset(&name) {
            Ok(()) => {
                if let Ok(mut s) = self.state.write() {
                    s.config.selected_easyeffects_preset = Some(name.clone());
                    s.status_toast = Some(format!("EasyEffects preset applied: {name}"));
                    save_config(&s.config);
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

    pub(super) fn spawn_sponsorblock_fetch(&mut self, video_id: &str) {
        self.active_skip_video_id = Some(video_id.to_string());
        self.active_skip_segments.clear();
        self.skipped_segment_indices.clear();
        let enabled = self
            .state
            .read()
            .map(|s| s.config.sponsorblock_enabled)
            .unwrap_or(false);
        if !enabled || video_id.starts_with("local:") {
            return;
        }
        let sb = self.sponsorblock.clone();
        let vid = video_id.to_string();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let segments = sb.fetch_music_offtopic(&vid);
            let _ = tx.send(WorkerResult::SponsorSegments {
                video_id: vid,
                segments,
            });
        });
    }

    pub(super) fn play_queue_index(&mut self, idx: usize) {
        self.play_queue_index_at(idx, 0.0);
    }

    pub(super) fn play_queue_index_at(&mut self, idx: usize, start_secs: f64) {
        let start = start_secs.max(0.0);
        let (track, cache_enabled, norm_enabled) = if let Ok(mut s) = self.state.write() {
            if idx >= s.queue.len() {
                return;
            }
            s.queue_index = Some(idx);
            let mut t = s.queue[idx].clone();
            s.sync_track_rating(&mut t);
            let dur = t.duration_secs.unwrap_or(0) as f64;
            let clamped_start = if dur > 0.0 { start.min(dur) } else { start };
            s.playback.current_track = Some(t.clone());
            s.playback.status = PlaybackStatus::Loading;
            s.playback.position_secs = clamped_start;
            if dur > 0.0 || s.playback.duration_secs <= 0.0 {
                s.playback.duration_secs = dur;
            }
            s.playback.is_cached_playback = false;
            s.error_toast = None;
            self.update_can_nav_locked(&mut s);
            (t, s.config.audio_cache_enabled, s.config.normalize_loudness)
        } else {
            return;
        };

        self.audio.stop();
        self.has_active_audio = false;
        self.active_stream = None;
        self.listened_logged_vid = None;
        self.retry_state = None;
        self.spawn_sponsorblock_fetch(&track.video_id);

        // 0. Direct local downloaded audio file
        if let Some(local_file) = track.video_id.strip_prefix("local:") {
            self.play_req_seq += 1;
            self.active_audio_gen = self.audio.play_source(
                local_file.to_string(),
                true,
                start,
                None,
                1.0,
                None,
            );
            self.has_active_audio = true;
            if let Ok(mut s) = self.state.write() {
                s.playback.status = PlaybackStatus::Playing;
                s.playback.is_cached_playback = true;
            }
            self.sync_playback_outputs(if start > 0.0 { Some(start) } else { None });
            self.persist_session_state();
            return;
        }

        // 1. Instant offline/local playback (~15-20ms in-process decode) if already in LRU cache
        if cache_enabled {
            if let Some(local_path) = self.audio_cache.get_cached_path(&track.video_id) {
                let loud_db = self.audio_cache.get_loudness_db(&track.video_id);
                let loud_gain = compute_loudness_gain(loud_db, norm_enabled);
                self.play_req_seq += 1;
                self.active_audio_gen = self.audio.play_source(
                    local_path.to_string_lossy().into_owned(),
                    true,
                    start,
                    None,
                    loud_gain,
                    None,
                );
                self.has_active_audio = true;
                if let Ok(mut s) = self.state.write() {
                    s.playback.status = PlaybackStatus::Playing;
                    s.playback.is_cached_playback = true;
                }
                self.sync_playback_outputs(if start > 0.0 { Some(start) } else { None });
                self.audio_cache.record_meta(&track, loud_db);
                self.prefetch_upcoming_tracks();
                self.persist_session_state();
                return;
            }
        }

        // 2. Start resolution IMMEDIATELY before persisting session state to disk!
        self.start_resolve_and_play(track, start);
        self.sync_playback_outputs(None);
        self.prefetch_upcoming_tracks();
        self.persist_session_state();
    }

    pub(super) fn start_resolve_and_play(&mut self, track: Track, start_secs: f64) {
        self.play_req_seq += 1;
        let req_id = self.play_req_seq;
        let resolver = self.resolver.clone();
        let cookies_file = self.innertube.auth_snapshot().netscape_file;
        let tx = self.worker_tx.clone();

        thread::spawn(move || {
            let res = resolver.resolve(&track.video_id, cookies_file.as_deref());
            let _ = tx.send(WorkerResult::StreamResolved {
                req_id,
                track,
                start_secs,
                res,
            });
        });
    }

    pub(super) fn start_rotate_and_play(&mut self, track: Track, start_secs: f64) {
        self.play_req_seq += 1;
        let req_id = self.play_req_seq;
        let resolver = self.resolver.clone();
        let cookies_file = self.innertube.auth_snapshot().netscape_file;
        let tx = self.worker_tx.clone();

        thread::spawn(move || {
            let res = if resolver.ensure_verified_visitor(true) {
                resolver.resolve(&track.video_id, cookies_file.as_deref())
            } else {
                resolver.resolve_fallback(&track.video_id, cookies_file.as_deref())
            };
            let _ = tx.send(WorkerResult::StreamResolved {
                req_id,
                track,
                start_secs,
                res,
            });
        });
    }

    pub(super) fn start_fallback_resolve_and_play(&mut self, track: Track, start_secs: f64) {
        self.play_req_seq += 1;
        let req_id = self.play_req_seq;
        let resolver = self.resolver.clone();
        let cookies_file = self.innertube.auth_snapshot().netscape_file;
        let tx = self.worker_tx.clone();

        thread::spawn(move || {
            let res = resolver.resolve_fallback(&track.video_id, cookies_file.as_deref());
            let _ = tx.send(WorkerResult::StreamResolved {
                req_id,
                track,
                start_secs,
                res,
            });
        });
    }

    pub(super) fn prefetch_upcoming_tracks(&mut self) {
        let (next_track_for_cache, extra_vids, cache_enabled, max_mb) = self
            .state
            .read()
            .ok()
            .map(|s| {
                let next_track = s.forward_history.last().cloned().or_else(|| {
                    if s.queue.len() <= 1 {
                        return None;
                    }
                    let cur = s.queue_index.unwrap_or(0);
                    if cur + 1 < s.queue.len() {
                        s.queue.get(cur + 1).cloned()
                    } else if s.config.repeat == RepeatMode::All {
                        s.queue.first().cloned()
                    } else {
                        None
                    }
                });
                let mut extra = Vec::new();
                if let Some(idx) = s.queue_index {
                    for t in s.queue.iter().skip(idx + 1).take(2) {
                        if !t.video_id.starts_with("local:")
                            && !self.audio_cache.is_cached(&t.video_id)
                        {
                            extra.push(t.video_id.clone());
                        }
                    }
                }
                (
                    next_track,
                    extra,
                    s.config.audio_cache_enabled,
                    s.config.audio_cache_max_mb,
                )
            })
            .unwrap_or((None, Vec::new(), false, 0));

        let cookies_file = self.innertube.auth_snapshot().netscape_file;

        // Pre-resolve AND pre-cache the exact upcoming track (even in shuffle mode!)
        // so clicking Next / song transition plays locally in ~15-20ms!
        if let Some(nt) = next_track_for_cache {
            if !nt.video_id.starts_with("local:") && !self.audio_cache.is_cached(&nt.video_id) {
                let resolver = self.resolver.clone();
                let cf = cookies_file.clone();
                let cache = self.audio_cache.clone();
                let tx = self.worker_tx.clone();
                thread::Builder::new()
                    .name(format!("vesper-precache-{}", nt.video_id))
                    .spawn(move || {
                        if let Ok(stream) = resolver.resolve(&nt.video_id, cf.as_deref()) {
                            if cache_enabled && max_mb > 0 {
                                // Brief courtesy pause so current track's first bytes have full bandwidth
                                thread::sleep(Duration::from_millis(1200));
                                let cache_for_stats = cache.clone();
                                cache.download_in_background(
                                    nt,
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
                    })
                    .ok();
            }
        }

        for vid in extra_vids {
            self.resolver.prefetch_async(vid, cookies_file.clone());
        }
    }

    pub(super) fn spawn_radio_fetch(&self, seed_video_id: String) {
        if seed_video_id.starts_with("local:") {
            return;
        }
        let client = self.innertube.clone();
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            let res = client.fetch_radio(&seed_video_id, None);
            let _ = tx.send(WorkerResult::RadioAppended(res));
        });
    }

    pub(super) fn advance_track(&mut self, from_eof: bool) {
        let decision = self
            .state
            .write()
            .map(|mut s| s.step_next(from_eof))
            .unwrap_or(NextStep::Stop);

        match decision {
            NextStep::PlayIndex(next_idx) => self.play_queue_index(next_idx),
            NextStep::FetchRadio(seed_vid) => {
                if let Ok(mut s) = self.state.write() {
                    s.status_toast = Some("Loading similar tracks (Radio)...".into());
                }
                self.spawn_radio_fetch(seed_vid);
                self.request_ui_repaint();
            }
            NextStep::Stop => {
                self.audio.stop();
                self.has_active_audio = false;
                if let Ok(mut s) = self.state.write() {
                    s.playback.status = PlaybackStatus::Stopped;
                    s.playback.position_secs = 0.0;
                }
                self.persist_session_state();
                self.sync_playback_outputs(None);
            }
        }
    }
}
