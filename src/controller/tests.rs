use super::external::{extract_youtube_playlist_id, extract_youtube_video_id};
use super::state::vault_upsert;
use super::{merge_synced_vault, NextStep, SharedAppState, StateStore};
use crate::audio_cache::AudioCache;
use crate::models::{
    AppConfig, DiscoveryVault, PlaybackSessionState, PlaybackStatus, RepeatMode, Track,
};
use std::collections::HashSet;
use std::sync::Arc;

fn sample_track(id: &str, dur: u64) -> Track {
    Track {
        video_id: id.into(),
        title: format!("Track {id}"),
        artist: "Artist".into(),
        album: String::new(),
        duration_text: "3:00".into(),
        duration_secs: Some(dur),
        thumbnail_url: None,
        is_liked: false,
        is_disliked: false,
        set_video_id: None,
        artist_browse_id: None,
        album_browse_id: None,
    }
}

#[test]
fn test_apply_restored_session_paused_and_clamped() {
    let mut cfg = AppConfig::default();
    cfg.liked_ids_cache.insert("b".into());
    let mut state = SharedAppState::new(cfg, "test".into(), true);
    let cache = AudioCache::new();

    let session = PlaybackSessionState {
        queue: vec![sample_track("a", 180), sample_track("b", 200)],
        queue_index: Some(1),
        played_history: vec![sample_track("a", 180)],
        current_track: None,
        position_secs: 250.0,
        duration_secs: 200.0,
    };

    state.apply_restored_session(session, &cache);

    assert_eq!(state.queue.len(), 2);
    assert_eq!(state.queue_index, Some(1));
    assert_eq!(state.played_history.len(), 1);
    assert_eq!(state.played_history[0].video_id, "a");
    assert_eq!(state.playback.status, PlaybackStatus::Paused);
    assert_eq!(state.playback.position_secs, 200.0);
    assert_eq!(state.playback.duration_secs, 200.0);
    assert!(state.playback.can_prev);
    let ct = state.playback.current_track.as_ref().expect("track restored");
    assert_eq!(ct.video_id, "b");
    assert!(ct.is_liked);

    let exported = state.to_session_state();
    assert_eq!(exported.queue_index, Some(1));
    assert_eq!(exported.position_secs, 200.0);
    assert_eq!(
        exported.current_track.as_ref().map(|t| t.video_id.as_str()),
        Some("b")
    );
}

#[test]
fn test_move_queue_item_tracks_active_index() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    state.queue = vec![
        sample_track("a", 100),
        sample_track("b", 100),
        sample_track("c", 100),
        sample_track("d", 100),
    ];
    state.queue_index = Some(1);

    assert!(state.move_queue_item(1, 2));
    assert_eq!(state.queue_index, Some(2));
    assert_eq!(state.queue[2].video_id, "b");

    assert!(state.move_queue_item(0, 3));
    assert_eq!(state.queue_index, Some(1));
    assert_eq!(state.queue[1].video_id, "b");

    assert!(state.move_queue_item(3, 0));
    assert_eq!(state.queue_index, Some(2));
    assert_eq!(state.queue[2].video_id, "b");

    assert!(!state.move_queue_item(2, 2));
    assert!(!state.move_queue_item(0, 99));
}

#[test]
fn test_discovery_vault_hides_seen_tracks_only_when_enabled() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    let t = sample_track("seen1", 180);
    vault_upsert(&mut Arc::make_mut(&mut state.vault).liked, &t);

    assert!(!state.is_hidden_by_discovery("seen1")); // off by default
    state.config.discovery_mode = true;
    assert!(state.is_hidden_by_discovery("seen1"));
    assert!(!state.is_hidden_by_discovery("fresh2"));
}

#[test]
fn test_state_store_reuses_arc_until_mutated() {
    let store = StateStore::new(SharedAppState::new(
        AppConfig::default(),
        "test".into(),
        true,
    ));
    let s1 = store.snapshot();
    let s2 = store.snapshot();
    assert!(Arc::ptr_eq(&s1, &s2));

    if let Ok(mut w) = store.write() {
        w.status_toast = Some("updated".into());
    }
    let s3 = store.snapshot();
    assert!(!Arc::ptr_eq(&s1, &s3));
    assert_eq!(s3.status_toast.as_deref(), Some("updated"));

    let s4 = store.snapshot();
    assert!(Arc::ptr_eq(&s3, &s4));
}

#[test]
fn test_merge_synced_vault_dedups_and_updates_sets() {
    let mut vault = DiscoveryVault::default();
    let mut liked_ids = HashSet::new();
    let mut disliked_ids = HashSet::new();

    let (al, ad) = merge_synced_vault(
        &mut vault,
        &mut liked_ids,
        &mut disliked_ids,
        vec![sample_track("l1", 180), sample_track("l2", 200)],
        vec![sample_track("d1", 150), sample_track("l1", 180)],
    );
    assert_eq!(al, 2);
    assert_eq!(ad, 1); // l1 already liked, must not be duplicated into disliked
    assert_eq!(vault.liked.len(), 2);
    assert_eq!(vault.disliked.len(), 1);
    assert!(liked_ids.contains("l1") && liked_ids.contains("l2"));
    assert!(disliked_ids.contains("d1") && !disliked_ids.contains("l1"));

    // Re-running with same tracks adds 0 duplicates
    let (al2, ad2) = merge_synced_vault(
        &mut vault,
        &mut liked_ids,
        &mut disliked_ids,
        vec![sample_track("l1", 180)],
        vec![sample_track("d1", 150)],
    );
    assert_eq!((al2, ad2), (0, 0));
}

#[test]
fn test_extract_youtube_uri_ids() {
    assert_eq!(
        extract_youtube_video_id("https://music.youtube.com/watch?v=khnokW3Mw24&feature=share"),
        Some("khnokW3Mw24".into())
    );
    assert_eq!(
        extract_youtube_video_id("https://youtu.be/XoFDZ1R36jQ?si=123"),
        Some("XoFDZ1R36jQ".into())
    );
    assert_eq!(
        extract_youtube_playlist_id("https://music.youtube.com/playlist?list=PL1234567890"),
        Some("PL1234567890".into())
    );
}

#[test]
fn test_previous_and_next_follow_real_played_history_with_shuffle() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    let tracks: Vec<Track> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|id| sample_track(id, 180))
        .collect();
    let idx = state.set_queue_for_play(tracks[2].clone(), Some(tracks.clone()), Some(2));
    state.playback.current_track = Some(state.queue[idx].clone());
    assert_eq!(state.queue[idx].video_id, "c");

    // Turn shuffle ON: current track "c" stays at index 0, remaining 4 are shuffled
    state.config.shuffle = true;
    state.apply_shuffle_state(true);
    assert_eq!(state.queue_index, Some(0));
    assert_eq!(state.queue[0].video_id, "c");
    assert_eq!(state.queue.len(), 5);

    let second_id = state.queue[1].video_id.clone();
    let third_id = state.queue[2].video_id.clone();

    // Advance twice: c -> second -> third
    assert_eq!(state.step_next(false), NextStep::PlayIndex(1));
    state.playback.current_track = Some(state.queue[1].clone());
    assert_eq!(state.step_next(false), NextStep::PlayIndex(2));
    state.playback.current_track = Some(state.queue[2].clone());

    // Previous must return to `second_id`, then `c` — never an unrelated track!
    let prev1 = state.step_previous().expect("prev 1");
    assert_eq!(state.queue[prev1].video_id, second_id);
    state.playback.current_track = Some(state.queue[prev1].clone());

    let prev2 = state.step_previous().expect("prev 2");
    assert_eq!(state.queue[prev2].video_id, "c");
    state.playback.current_track = Some(state.queue[prev2].clone());

    // Next must walk forward through `forward_history`: second -> third
    let NextStep::PlayIndex(fwd1) = state.step_next(false) else {
        panic!("expected forward track 1");
    };
    assert_eq!(state.queue[fwd1].video_id, second_id);
    state.playback.current_track = Some(state.queue[fwd1].clone());

    let NextStep::PlayIndex(fwd2) = state.step_next(false) else {
        panic!("expected forward track 2");
    };
    assert_eq!(state.queue[fwd2].video_id, third_id);
    state.playback.current_track = Some(state.queue[fwd2].clone());

    // Turn shuffle OFF: restores original [a, b, c, d, e] order with queue_index on `third_id`
    state.config.shuffle = false;
    state.apply_shuffle_state(false);
    let ids: Vec<&str> = state.queue.iter().map(|t| t.video_id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c", "d", "e"]);
    assert_eq!(state.queue[state.queue_index.unwrap()].video_id, third_id);
}

#[test]
fn test_previous_after_queue_replacement_restores_prior_track() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    let a = sample_track("a", 180);
    let x = sample_track("x", 200);
    let idx_a = state.set_queue_for_play(a.clone(), None, None);
    state.playback.current_track = Some(state.queue[idx_a].clone());

    // Click completely different single track X (replaces queue with [X])
    let idx_x = state.set_queue_for_play(x.clone(), None, None);
    state.playback.current_track = Some(state.queue[idx_x].clone());
    assert_eq!(state.played_history.len(), 1);
    assert_eq!(state.played_history[0].video_id, "a");

    // Pressing Previous must return to A even though queue was replaced with [X]
    let prev = state.step_previous().expect("returns to A");
    assert_eq!(state.queue[prev].video_id, "a");
    state.playback.current_track = Some(state.queue[prev].clone());

    // Pressing Next returns right back to X
    let NextStep::PlayIndex(fwd) = state.step_next(false) else {
        panic!("expected return to X");
    };
    assert_eq!(state.queue[fwd].video_id, "x");
}

#[test]
fn test_play_from_history_preserves_up_next() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    let list = vec![
        sample_track("a", 180),
        sample_track("b", 180),
        sample_track("c", 180),
    ];
    state.set_queue_for_play(list[0].clone(), Some(list), Some(0));
    state.playback.current_track = Some(state.queue[0].clone());
    state.played_history.push(sample_track("old", 150));

    let idx = state.play_from_history(0).expect("plays old");
    assert_eq!(state.queue[idx].video_id, "old");
    // Upcoming tracks b and c are still in queue after `old`
    assert!(state.queue.iter().any(|t| t.video_id == "b"));
    assert!(state.queue.iter().any(|t| t.video_id == "c"));
}

#[test]
fn test_deduplicate_queue_preserves_current_track_and_updates_index() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    state.queue = vec![
        sample_track("a", 180),
        sample_track("b", 180),
        sample_track("a", 180),
        sample_track("c", 180),
        sample_track("b", 180),
        sample_track("d", 180),
    ];
    // Current track is index 2 ("a") — must stay active even though "a" also appeared at 0
    state.queue_index = Some(2);
    let removed = state.deduplicate_queue();
    assert_eq!(removed, 2);
    let ids: Vec<&str> = state.queue.iter().map(|t| t.video_id.as_str()).collect();
    assert_eq!(ids, vec!["b", "a", "c", "d"]);
    assert_eq!(state.queue_index, Some(1));
    assert_eq!(state.queue[state.queue_index.unwrap()].video_id, "a");
}

#[test]
fn test_sync_track_rating_preserves_and_clears_like_and_dislike() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    let mut track = sample_track("vid1", 180);
    track.is_liked = true;
    track.is_disliked = false;

    // Disliked set overrides stale queue flags when switching back to the track
    state.disliked_ids.insert("vid1".into());
    state.sync_track_rating(&mut track);
    assert!(!track.is_liked);
    assert!(track.is_disliked);

    // Removing dislike clears the flag instead of keeping stale true
    state.disliked_ids.remove("vid1");
    state.sync_track_rating(&mut track);
    assert!(!track.is_liked);
    assert!(!track.is_disliked);

    // Liked set restores is_liked
    state.liked_ids.insert("vid1".into());
    state.sync_track_rating(&mut track);
    assert!(track.is_liked);
    assert!(!track.is_disliked);
}

#[test]
fn test_step_next_repeat_modes_and_eof_autoplay_radio() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    // Empty queue always stops
    assert_eq!(state.step_next(false), NextStep::Stop);
    assert_eq!(state.step_next(true), NextStep::Stop);

    state.queue = vec![sample_track("a", 180), sample_track("b", 180)];
    state.queue_index = Some(1);
    state.playback.current_track = Some(sample_track("b", 180));

    // RepeatMode::Off + manual Next at end of queue -> Stop (even if autoplay_radio is on)
    state.config.repeat = RepeatMode::Off;
    state.config.autoplay_radio = true;
    assert_eq!(state.step_next(false), NextStep::Stop);

    // RepeatMode::Off + EOF + autoplay_radio ON -> FetchRadio seeded by last track
    assert_eq!(state.step_next(true), NextStep::FetchRadio("b".into()));

    // RepeatMode::Off + EOF + autoplay_radio OFF -> Stop
    state.config.autoplay_radio = false;
    assert_eq!(state.step_next(true), NextStep::Stop);

    // RepeatMode::All wraps to index 0 and records previous track to history
    state.config.repeat = RepeatMode::All;
    assert_eq!(state.step_next(true), NextStep::PlayIndex(0));
    assert_eq!(state.queue_index, Some(0));
    assert_eq!(
        state.played_history.last().map(|t| t.video_id.as_str()),
        Some("b")
    );
}

#[test]
fn test_step_next_repeat_all_with_shuffle_avoids_immediate_repeat() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    state.config.repeat = RepeatMode::All;
    state.config.shuffle = true;
    state.queue = vec![sample_track("a", 180), sample_track("b", 180)];

    // Run multiple wraps to guarantee index 0 never equals the track that just ended
    for _ in 0..16 {
        state.queue_index = Some(1);
        let ending_vid = state.queue[1].video_id.clone();
        state.playback.current_track = Some(state.queue[1].clone());
        assert_eq!(state.step_next(true), NextStep::PlayIndex(0));
        assert_ne!(state.queue[0].video_id, ending_vid);
    }
}

#[test]
fn test_step_previous_fallback_without_history() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    assert_eq!(state.step_previous(), None);

    state.queue = vec![
        sample_track("a", 180),
        sample_track("b", 180),
        sample_track("c", 180),
    ];
    state.queue_index = Some(2);
    assert_eq!(state.step_previous(), Some(1));
    assert_eq!(state.step_previous(), Some(0));

    // At index 0 with RepeatMode::Off -> stays at 0
    state.config.repeat = RepeatMode::Off;
    assert_eq!(state.step_previous(), Some(0));

    // At index 0 with RepeatMode::All -> wraps to last index
    state.config.repeat = RepeatMode::All;
    assert_eq!(state.step_previous(), Some(2));
}

#[test]
fn test_played_history_cap_dedup_and_session_export_limits() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);

    // Same incoming video_id is not recorded
    state.playback.current_track = Some(sample_track("same", 180));
    state.record_current_to_history(Some("same"));
    assert!(state.played_history.is_empty());

    // Consecutive duplicates are ignored
    state.record_current_to_history(Some("other"));
    state.record_current_to_history(Some("other2"));
    assert_eq!(state.played_history.len(), 1);

    // Pushing > 100 distinct tracks caps played_history at 100 (evicting oldest)
    for i in 0..120 {
        state.playback.current_track = Some(sample_track(&format!("t{i}"), 180));
        state.record_current_to_history(None);
    }
    assert_eq!(state.played_history.len(), 100);
    assert_eq!(state.played_history.first().unwrap().video_id, "t20");
    assert_eq!(state.played_history.last().unwrap().video_id, "t119");

    // Session export caps persisted history to the last 30 and clamps negative times
    state.playback.position_secs = -12.5;
    state.playback.duration_secs = -1.0;
    let session = state.to_session_state();
    assert_eq!(session.played_history.len(), 30);
    assert_eq!(session.played_history.first().unwrap().video_id, "t90");
    assert_eq!(session.played_history.last().unwrap().video_id, "t119");
    assert_eq!(session.position_secs, 0.0);
    assert_eq!(session.duration_secs, 0.0);
}

#[test]
fn test_deduplicate_queue_also_dedups_unshuffled_order() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    state.config.shuffle = true;
    let tracks = vec![
        sample_track("a", 180),
        sample_track("b", 180),
        sample_track("a", 180),
        sample_track("c", 180),
    ];
    let idx = state.set_queue_for_play(tracks[1].clone(), Some(tracks), Some(1));
    assert_eq!(idx, 0);
    assert_eq!(state.queue[0].video_id, "b");
    state.playback.current_track = Some(state.queue[0].clone());

    let removed = state.deduplicate_queue();
    assert_eq!(removed, 1);
    assert_eq!(state.queue.len(), 3);

    // Disabling shuffle must restore a deduplicated original order without bringing "a" back twice
    state.config.shuffle = false;
    state.apply_shuffle_state(false);
    let ids: Vec<&str> = state.queue.iter().map(|t| t.video_id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
    assert_eq!(state.queue[state.queue_index.unwrap()].video_id, "b");
}

#[test]
fn test_apply_restored_session_edge_cases() {
    let cfg = AppConfig {
        audio_cache_enabled: false,
        ..Default::default()
    };
    let mut state = SharedAppState::new(cfg, "test".into(), true);
    let cache = AudioCache::new();

    // Case 1: Empty queue with current_track -> seeds queue and falls back to track duration
    let local_track = sample_track("local:/tmp/song.mp3", 245);
    let session = PlaybackSessionState {
        queue: vec![],
        queue_index: Some(5), // out of bounds
        played_history: vec![],
        current_track: Some(local_track),
        position_secs: -5.0,
        duration_secs: 0.0,
    };
    state.apply_restored_session(session, &cache);
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue_index, Some(0));
    assert_eq!(state.playback.duration_secs, 245.0);
    assert_eq!(state.playback.position_secs, 0.0);
    assert!(state.playback.is_cached_playback);
    assert_eq!(state.playback.status, PlaybackStatus::Paused);

    // Case 2: Non-empty queue with out-of-bounds queue_index and no current_track
    let mut state2 = SharedAppState::new(AppConfig::default(), "test".into(), true);
    let session2 = PlaybackSessionState {
        queue: vec![sample_track("x", 120)],
        queue_index: Some(99),
        played_history: vec![],
        current_track: None,
        position_secs: 10.0,
        duration_secs: 120.0,
    };
    state2.apply_restored_session(session2, &cache);
    assert_eq!(state2.queue.len(), 1);
    assert_eq!(state2.queue_index, None);
    assert!(state2.playback.current_track.is_none());
}

#[test]
fn test_vault_merge_promotes_and_skips_local_and_empty_ids() {
    let mut vault = DiscoveryVault::default();
    let mut liked_ids = HashSet::new();
    let mut disliked_ids = HashSet::new();

    // Pre-populate a track as disliked and another as listened
    vault_upsert(&mut vault.disliked, &sample_track("promote", 180));
    disliked_ids.insert("promote".into());
    vault_upsert(&mut vault.listened, &sample_track("heard", 180));
    // Re-upserting moves to front without duplicating
    vault_upsert(&mut vault.listened, &sample_track("other", 180));
    vault_upsert(&mut vault.listened, &sample_track("heard", 180));
    assert_eq!(vault.listened.len(), 2);
    assert_eq!(vault.listened[0].track.video_id, "heard");

    let (al, ad) = merge_synced_vault(
        &mut vault,
        &mut liked_ids,
        &mut disliked_ids,
        vec![
            sample_track("", 100),
            sample_track("local:/music/foo.flac", 200),
            sample_track("promote", 180),
            sample_track("heard", 180),
        ],
        vec![
            sample_track("", 100),
            sample_track("local:/music/bar.mp3", 200),
            sample_track("other", 180),
        ],
    );

    assert_eq!(al, 2);
    assert_eq!(ad, 1);
    assert!(liked_ids.contains("promote"));
    assert!(!disliked_ids.contains("promote"));
    assert!(vault.disliked.iter().all(|e| e.track.video_id != "promote"));
    assert!(vault.listened.is_empty());
    assert!(disliked_ids.contains("other"));
    assert!(!liked_ids.contains(""));
    assert!(!liked_ids.contains("local:/music/foo.flac"));
}

#[test]
fn test_discovery_filter_checks_id_sets_and_listened_vault() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    state.liked_ids.insert("liked_only".into());
    state.disliked_ids.insert("disliked_only".into());
    vault_upsert(
        &mut Arc::make_mut(&mut state.vault).listened,
        &sample_track("listened_only", 180),
    );

    // Off -> nothing hidden
    assert!(!state.is_hidden_by_discovery("liked_only"));
    assert!(!state.is_hidden_by_discovery("disliked_only"));
    assert!(!state.is_hidden_by_discovery("listened_only"));

    // On -> all three sources hidden, fresh track stays visible
    state.config.discovery_mode = true;
    assert!(state.is_hidden_by_discovery("liked_only"));
    assert!(state.is_hidden_by_discovery("disliked_only"));
    assert!(state.is_hidden_by_discovery("listened_only"));
    assert!(!state.is_hidden_by_discovery("brand_new"));
}

#[test]
fn test_refresh_can_nav_flags() {
    let mut state = SharedAppState::new(AppConfig::default(), "test".into(), true);
    state.refresh_can_nav();
    assert!(!state.playback.can_next);
    assert!(!state.playback.can_prev);

    state.queue = vec![sample_track("a", 180), sample_track("b", 180)];
    state.queue_index = Some(1);
    state.config.repeat = RepeatMode::Off;
    state.refresh_can_nav();
    assert!(!state.playback.can_next);
    assert!(state.playback.can_prev);

    state.config.repeat = RepeatMode::All;
    state.refresh_can_nav();
    assert!(state.playback.can_next);

    state.config.repeat = RepeatMode::Off;
    state.forward_history.push(sample_track("c", 180));
    state.refresh_can_nav();
    assert!(state.playback.can_next);
}

#[test]
fn test_extract_youtube_uri_ids_rejects_malformed() {
    assert_eq!(
        extract_youtube_video_id("https://music.youtube.com/watch?v=short"),
        None
    );
    assert_eq!(extract_youtube_video_id("https://youtu.be/12345"), None);
    assert_eq!(
        extract_youtube_playlist_id("https://music.youtube.com/playlist?list=abc"),
        None
    );
    assert_eq!(
        extract_youtube_playlist_id("https://music.youtube.com/watch?v=khnokW3Mw24&list=RDAMVMkhnokW3Mw24"),
        Some("RDAMVMkhnokW3Mw24".into())
    );
}
