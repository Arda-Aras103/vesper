use super::{AppCommand, Controller};
use crate::config::save_config;
use crate::models::{PlaybackStatus, Track};
use crate::mpris::ExternalControl;
use eframe::egui;
use std::thread;

impl Controller {
    pub(super) fn handle_external(&mut self, ev: ExternalControl) {
        match ev {
            ExternalControl::Play => {
                let status = self
                    .state
                    .read()
                    .map(|s| s.playback.status)
                    .unwrap_or(PlaybackStatus::Stopped);
                if matches!(status, PlaybackStatus::Paused | PlaybackStatus::Stopped) {
                    self.handle_command(AppCommand::TogglePlayPause);
                }
            }
            ExternalControl::Pause => {
                let playing = self
                    .state
                    .read()
                    .map(|s| s.playback.status == PlaybackStatus::Playing)
                    .unwrap_or(false);
                if playing {
                    self.handle_command(AppCommand::TogglePlayPause);
                }
            }
            ExternalControl::PlayPause => self.handle_command(AppCommand::TogglePlayPause),
            ExternalControl::Stop => {
                self.audio.stop();
                self.has_active_audio = false;
                if let Ok(mut s) = self.state.write() {
                    s.playback.status = PlaybackStatus::Stopped;
                    s.playback.position_secs = 0.0;
                }
                self.persist_session_state();
                self.sync_playback_outputs(None);
            }
            ExternalControl::Next => self.handle_command(AppCommand::Next),
            ExternalControl::Previous => self.handle_command(AppCommand::Previous),
            ExternalControl::SeekOffset(delta) => {
                let cur = self.audio.position_secs();
                self.handle_command(AppCommand::Seek((cur + delta).max(0.0)));
            }
            ExternalControl::SetPosition(pos) => self.handle_command(AppCommand::Seek(pos)),
            ExternalControl::SetVolume(vol) => self.handle_command(AppCommand::SetVolume(vol)),
            ExternalControl::SetShuffle(enabled) => {
                let changed = if let Ok(mut s) = self.state.write() {
                    if s.config.shuffle != enabled {
                        s.config.shuffle = enabled;
                        s.playback.shuffle = enabled;
                        s.apply_shuffle_state(enabled);
                        save_config(&s.config);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if changed {
                    self.persist_session_state();
                    self.prefetch_upcoming_tracks();
                    self.sync_playback_outputs(None);
                }
            }
            ExternalControl::SetLoopStatus(mode) => {
                let changed = if let Ok(mut s) = self.state.write() {
                    if s.config.repeat != mode {
                        s.config.repeat = mode;
                        s.playback.repeat = mode;
                        s.refresh_can_nav();
                        save_config(&s.config);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if changed {
                    self.sync_playback_outputs(None);
                }
            }
            ExternalControl::ShowWindow => {
                if let Ok(mut s) = self.state.write() {
                    s.window_visible = true;
                }
                let ctx = self.egui_ctx.clone();
                thread::spawn(move || {
                    if !crate::system_audio::control_kwin_window(
                        crate::system_audio::KWinWindowAction::ShowAndRaise,
                    ) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    ctx.request_repaint();
                });
            }
            ExternalControl::HideWindow => {
                if let Ok(mut s) = self.state.write() {
                    s.window_visible = false;
                }
                let ctx = self.egui_ctx.clone();
                thread::spawn(move || {
                    if !crate::system_audio::control_kwin_window(
                        crate::system_audio::KWinWindowAction::HideToTray,
                    ) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                });
            }
            ExternalControl::ToggleWindow => {
                let next_vis = if let Ok(mut s) = self.state.write() {
                    s.window_visible = !s.window_visible;
                    s.window_visible
                } else {
                    true
                };
                let ctx = self.egui_ctx.clone();
                thread::spawn(move || {
                    if !crate::system_audio::control_kwin_window(
                        crate::system_audio::KWinWindowAction::Toggle,
                    ) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(!next_vis));
                        if next_vis {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        }
                    }
                    if next_vis {
                        ctx.request_repaint();
                    }
                });
            }
            ExternalControl::LikeCurrent => {
                let info = self.state.read().ok().and_then(|s| {
                    let t = s.playback.current_track.clone()?;
                    let currently_liked = s.liked_ids.contains(&t.video_id) || t.is_liked;
                    Some((t, currently_liked))
                });
                if let Some((track, currently_liked)) = info {
                    let title = track.title.clone();
                    self.handle_command(AppCommand::ToggleLike(track));
                    let msg = if currently_liked {
                        format!("Removed like: {title}")
                    } else {
                        format!("Liked & vaulted: {title}")
                    };
                    let icon = if currently_liked {
                        "emblem-remove"
                    } else {
                        "emblem-favorite"
                    };
                    crate::system_audio::show_kde_osd(icon, &msg);
                } else {
                    crate::system_audio::show_kde_osd("audio-volume-muted", "No track playing");
                }
            }
            ExternalControl::DislikeCurrent => {
                let info = self.state.read().ok().and_then(|s| {
                    let t = s.playback.current_track.clone()?;
                    let currently_disliked = s.disliked_ids.contains(&t.video_id);
                    Some((t, currently_disliked))
                });
                if let Some((track, currently_disliked)) = info {
                    let title = track.title.clone();
                    self.handle_command(AppCommand::ToggleDislike(track));
                    let msg = if currently_disliked {
                        format!("Removed dislike: {title}")
                    } else {
                        format!("Disliked & skipped: {title}")
                    };
                    crate::system_audio::show_kde_osd("dialog-cancel", &msg);
                } else {
                    crate::system_audio::show_kde_osd("audio-volume-muted", "No track playing");
                }
            }
            ExternalControl::StartTrackId => {
                self.track_id_notify_desktop = true;
                crate::system_audio::show_desktop_notification(
                    "Vesper Track ID",
                    "Listening to system audio (~8s)...",
                    "audio-input-microphone",
                );
                self.handle_command(AppCommand::StartTrackId);
            }
            ExternalControl::OpenUri(uri) => {
                if let Some(vid) = extract_youtube_video_id(&uri) {
                    let track = Track {
                        video_id: vid,
                        title: "YouTube Music Track".into(),
                        artist: "Loading...".into(),
                        album: String::new(),
                        duration_text: String::new(),
                        duration_secs: None,
                        thumbnail_url: None,
                        is_liked: false,
                        is_disliked: false,
                        set_video_id: None,
                        artist_browse_id: None,
                        album_browse_id: None,
                    };
                    self.handle_command(AppCommand::PlayTrack {
                        track,
                        replace_queue: None,
                        start_index: None,
                    });
                    crate::system_audio::show_kde_osd(
                        "media-playback-start",
                        "Opening track in Vesper",
                    );
                } else if let Some(list_id) = extract_youtube_playlist_id(&uri) {
                    let browse = if list_id.starts_with("VL") || list_id.starts_with("MPREb_") {
                        list_id
                    } else {
                        format!("VL{list_id}")
                    };
                    self.handle_command(AppCommand::LoadPlaylist(browse));
                    self.handle_external(ExternalControl::ShowWindow);
                }
            }
            ExternalControl::SinkDisconnectedToSpeaker => {
                let (should_pause, is_playing) = self
                    .state
                    .read()
                    .map(|s| {
                        (
                            s.config.auto_pause_on_sink_change,
                            s.playback.status == PlaybackStatus::Playing,
                        )
                    })
                    .unwrap_or((false, false));
                if should_pause && is_playing {
                    self.handle_command(AppCommand::TogglePlayPause);
                    crate::system_audio::show_kde_osd(
                        "audio-volume-muted",
                        "Headphones disconnected — Vesper paused",
                    );
                }
            }
            ExternalControl::ActiveSinkChanged(_desc) => {
                let (auto_ee, is_playing, ee_rules) = self
                    .state
                    .read()
                    .map(|s| {
                        (
                            s.config.auto_easyeffects_preset,
                            s.playback.status == PlaybackStatus::Playing,
                            s.config.easyeffects_sink_rules.clone(),
                        )
                    })
                    .unwrap_or((false, false, Vec::new()));
                if auto_ee && is_playing && !ee_rules.is_empty() {
                    thread::spawn(move || {
                        let _ = crate::system_audio::sync_easyeffects_for_current_sink_with_rules(
                            &ee_rules,
                        );
                    });
                }
            }
            ExternalControl::Quit => {}
        }
    }
}

pub(super) fn extract_youtube_video_id(uri: &str) -> Option<String> {
    if let Some(idx) = uri.find("v=") {
        let rest = &uri[idx + 2..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if id.len() == 11 {
            return Some(id);
        }
    }
    if let Some(idx) = uri.find("youtu.be/") {
        let rest = &uri[idx + 9..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if id.len() == 11 {
            return Some(id);
        }
    }
    None
}

pub(super) fn extract_youtube_playlist_id(uri: &str) -> Option<String> {
    let idx = uri.find("list=")?;
    let rest = &uri[idx + 5..];
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if id.len() >= 4 {
        Some(id)
    } else {
        None
    }
}
