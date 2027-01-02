use crate::audio_cache::{AudioCache, CachedTrackEntry};
use crate::config::list_easyeffects_presets;
use crate::cookies::{discover_browser_profiles, BrowserProfile};
use crate::downloads::DownloadedItem;
use crate::models::{
    AppConfig, ArtistDetail, DiscoveryVault, HomeShelf, LyricsData, PlaybackSessionState,
    PlaybackSnapshot, PlaybackStatus, PlaylistDetail, PlaylistSummary, RepeatMode, SearchResults,
    Track, VaultEntry, YouTubeAccount,
};
use crate::track_id::{is_songrec_available, TrackIdMatch};
use rand::seq::SliceRandom;
use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LockResult, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct SharedAppState {
    pub config: AppConfig,
    pub auth_label: String,
    pub is_authenticated: bool,
    pub browser_profiles: Vec<BrowserProfile>,
    pub accounts: Vec<YouTubeAccount>,
    pub active_page_id: Option<String>,

    pub audio_cache_count: usize,
    pub audio_cache_bytes: u64,
    pub cached_tracks: Arc<Vec<CachedTrackEntry>>,
    pub downloaded_files: Arc<Vec<DownloadedItem>>,
    pub downloading_ids: HashSet<String>,
    pub bulk_download_progress: Option<(usize, usize, String)>,

    pub home_shelves: Arc<Vec<HomeShelf>>,
    pub home_loading: bool,

    pub library_playlists: Arc<Vec<PlaylistSummary>>,
    pub library_loading: bool,

    pub active_playlist: Option<Arc<PlaylistDetail>>,
    pub playlist_loading: bool,

    pub active_artist: Option<Arc<ArtistDetail>>,
    pub artist_loading: bool,

    pub search_results: Option<Arc<SearchResults>>,
    pub search_loading: bool,

    pub queue: Vec<Track>,
    pub queue_index: Option<usize>,
    pub played_history: Vec<Track>,
    pub forward_history: Vec<Track>,
    pub(super) unshuffled_queue: Option<Vec<Track>>,
    pub playback: PlaybackSnapshot,

    pub lyrics_video_id: Option<String>,
    pub lyrics: LyricsData,
    pub lyrics_loading: bool,

    pub liked_ids: HashSet<String>,
    pub disliked_ids: HashSet<String>,
    pub vault: Arc<DiscoveryVault>,
    pub vault_syncing: bool,

    pub easyeffects_presets: Vec<String>,
    pub track_id_available: bool,
    pub track_id_listening: bool,
    pub track_id_result: Option<TrackIdMatch>,

    pub status_toast: Option<String>,
    pub error_toast: Option<String>,
    pub window_visible: bool,
    pub should_quit: bool,
}

impl SharedAppState {
    pub(super) fn new(config: AppConfig, auth_label: String, is_authenticated: bool) -> Self {
        let liked_ids = config.liked_ids_cache.clone();
        let disliked_ids = config.disliked_ids_cache.clone();
        let vol = config.volume;
        let muted = config.muted;
        let shuffle = config.shuffle;
        let repeat = config.repeat;
        let active_page_id = config.selected_page_id.clone();
        Self {
            config,
            auth_label,
            is_authenticated,
            browser_profiles: discover_browser_profiles(),
            accounts: Vec::new(),
            active_page_id,
            audio_cache_count: 0,
            audio_cache_bytes: 0,
            cached_tracks: Arc::new(Vec::new()),
            downloaded_files: Arc::new(Vec::new()),
            downloading_ids: HashSet::new(),
            bulk_download_progress: None,
            home_shelves: Arc::new(Vec::new()),
            home_loading: false,
            library_playlists: Arc::new(Vec::new()),
            library_loading: false,
            active_playlist: None,
            playlist_loading: false,
            active_artist: None,
            artist_loading: false,
            search_results: None,
            search_loading: false,
            queue: Vec::new(),
            queue_index: None,
            played_history: Vec::new(),
            forward_history: Vec::new(),
            unshuffled_queue: None,
            playback: PlaybackSnapshot {
                volume: vol,
                muted,
                shuffle,
                repeat,
                ..Default::default()
            },
            lyrics_video_id: None,
            lyrics: LyricsData::default(),
            lyrics_loading: false,
            liked_ids,
            disliked_ids,
            vault: Arc::new(DiscoveryVault::default()),
            vault_syncing: false,
            easyeffects_presets: list_easyeffects_presets(),
            track_id_available: is_songrec_available(),
            track_id_listening: false,
            track_id_result: None,
            status_toast: None,
            error_toast: None,
            window_visible: true,
            should_quit: false,
        }
    }

    pub fn is_hidden_by_discovery(&self, video_id: &str) -> bool {
        if !self.config.discovery_mode {
            return false;
        }
        self.vault.contains_video_id(video_id)
            || self.liked_ids.contains(video_id)
            || self.disliked_ids.contains(video_id)
    }

    pub fn to_session_state(&self) -> PlaybackSessionState {
        const PERSIST_HISTORY_MAX: usize = 30;
        let hist_start = self
            .played_history
            .len()
            .saturating_sub(PERSIST_HISTORY_MAX);
        PlaybackSessionState {
            queue: self.queue.clone(),
            queue_index: self.queue_index,
            played_history: self.played_history[hist_start..].to_vec(),
            current_track: self.playback.current_track.clone(),
            position_secs: self.playback.position_secs.max(0.0),
            duration_secs: self.playback.duration_secs.max(0.0),
        }
    }

    pub(super) fn sync_track_rating(&self, track: &mut Track) {
        track.is_liked = self.liked_ids.contains(&track.video_id);
        track.is_disliked = self.disliked_ids.contains(&track.video_id);
    }

    pub(super) fn apply_restored_session(
        &mut self,
        session: PlaybackSessionState,
        audio_cache: &AudioCache,
    ) {
        self.played_history = session.played_history;
        let mut queue = session.queue;
        let mut queue_index = session.queue_index.filter(|&i| i < queue.len());
        let restored_track = queue_index
            .and_then(|i| queue.get(i).cloned())
            .or(session.current_track);

        if let Some(mut track) = restored_track {
            self.sync_track_rating(&mut track);
            if queue.is_empty() {
                queue.push(track.clone());
                queue_index = Some(0);
            } else if queue_index.is_none() {
                queue_index = Some(0);
            }
            let dur = if session.duration_secs > 0.0 {
                session.duration_secs
            } else {
                track.duration_secs.unwrap_or(0) as f64
            };
            let pos = if dur > 0.0 {
                session.position_secs.clamp(0.0, dur)
            } else {
                session.position_secs.max(0.0)
            };
            let is_cached = track.video_id.starts_with("local:")
                || (self.config.audio_cache_enabled
                    && audio_cache.get_cached_path(&track.video_id).is_some());

            self.queue = queue;
            self.queue_index = queue_index;
            self.playback.status = PlaybackStatus::Paused;
            self.playback.current_track = Some(track);
            self.playback.position_secs = pos;
            self.playback.duration_secs = dur;
            self.playback.is_cached_playback = is_cached;
        } else {
            self.queue = queue;
            self.queue_index = queue_index;
        }

        let len = self.queue.len();
        let idx = self.queue_index.unwrap_or(0);
        self.playback.can_next = !self.forward_history.is_empty()
            || (len > 1 && (idx + 1 < len || self.config.repeat == RepeatMode::All));
        self.playback.can_prev = !self.played_history.is_empty() || len > 0;
    }

    pub fn move_queue_item(&mut self, from: usize, to: usize) -> bool {
        if from >= self.queue.len() || to >= self.queue.len() || from == to {
            return false;
        }
        let item = self.queue.remove(from);
        self.queue.insert(to, item);
        if let Some(cur) = self.queue_index {
            self.queue_index = Some(if cur == from {
                to
            } else if from < cur && cur <= to {
                cur - 1
            } else if to <= cur && cur < from {
                cur + 1
            } else {
                cur
            });
        }
        self.refresh_can_nav();
        true
    }

    /// Removes duplicate `video_id` entries from `queue` (and `unshuffled_queue` if active)
    /// while always preserving the currently playing track and updating `queue_index`.
    pub fn deduplicate_queue(&mut self) -> usize {
        if self.queue.len() <= 1 {
            return 0;
        }
        let orig_len = self.queue.len();
        let cur_idx = self.queue_index.filter(|&i| i < orig_len);
        let cur_vid = cur_idx.map(|i| self.queue[i].video_id.clone());

        let mut seen: HashSet<String> = HashSet::with_capacity(orig_len);
        if let Some(ref vid) = cur_vid {
            seen.insert(vid.clone());
        }

        let mut deduped: Vec<Track> = Vec::with_capacity(orig_len);
        let mut new_cur_idx: Option<usize> = None;
        for (idx, track) in self.queue.drain(..).enumerate() {
            if cur_idx == Some(idx) {
                new_cur_idx = Some(deduped.len());
                deduped.push(track);
            } else if seen.insert(track.video_id.clone()) {
                deduped.push(track);
            }
        }
        let removed = orig_len.saturating_sub(deduped.len());
        self.queue = deduped;
        self.queue_index = new_cur_idx;

        if let Some(ref mut unshuf) = self.unshuffled_queue {
            let mut seen_u = HashSet::with_capacity(unshuf.len());
            unshuf.retain(|t| seen_u.insert(t.video_id.clone()));
        }
        self.refresh_can_nav();
        removed
    }

    pub fn refresh_can_nav(&mut self) {
        let len = self.queue.len();
        let idx = self.queue_index.unwrap_or(0);
        self.playback.can_next = !self.forward_history.is_empty()
            || (len > 1 && (idx + 1 < len || self.config.repeat == RepeatMode::All));
        self.playback.can_prev = !self.played_history.is_empty() || len > 0;
    }

    /// Push the currently playing track onto `played_history` unless it matches `incoming_vid`
    /// or is already the latest entry on the stack.
    pub fn record_current_to_history(&mut self, incoming_vid: Option<&str>) {
        const MAX_PLAYED_HISTORY: usize = 100;
        let Some(cur) = self.playback.current_track.clone() else {
            return;
        };
        if incoming_vid == Some(cur.video_id.as_str()) {
            return;
        }
        if self
            .played_history
            .last()
            .map(|t| t.video_id == cur.video_id)
            .unwrap_or(false)
        {
            return;
        }
        self.played_history.push(cur);
        if self.played_history.len() > MAX_PLAYED_HISTORY {
            let excess = self.played_history.len() - MAX_PLAYED_HISTORY;
            self.played_history.drain(0..excess);
        }
    }

    /// Apply real Fisher-Yates shuffle (keeping the currently playing track at index 0 and
    /// saving the original order) or restore the original order when disabling shuffle.
    pub fn apply_shuffle_state(&mut self, enable: bool) {
        if enable {
            if self.queue.len() > 1 {
                if self.unshuffled_queue.is_none() {
                    self.unshuffled_queue = Some(self.queue.clone());
                }
                let cur = self
                    .queue_index
                    .unwrap_or(0)
                    .min(self.queue.len().saturating_sub(1));
                let cur_track = self.queue.remove(cur);
                let mut rng = rand::thread_rng();
                self.queue.shuffle(&mut rng);
                self.queue.insert(0, cur_track);
                self.queue_index = Some(0);
            }
        } else if let Some(orig) = self.unshuffled_queue.take() {
            let cur_vid = self
                .playback
                .current_track
                .as_ref()
                .map(|t| t.video_id.clone())
                .or_else(|| {
                    self.queue_index
                        .and_then(|i| self.queue.get(i))
                        .map(|t| t.video_id.clone())
                });
            self.queue = orig;
            self.queue_index = cur_vid
                .as_deref()
                .and_then(|vid| self.queue.iter().position(|t| t.video_id == vid))
                .or_else(|| (!self.queue.is_empty()).then_some(0));
        }
        self.refresh_can_nav();
    }

    /// Replace queue for a new `PlayTrack` selection, respecting `config.shuffle` with true
    /// Fisher-Yates shuffling while keeping the chosen track at index 0.
    pub fn set_queue_for_play(
        &mut self,
        track: Track,
        replace_queue: Option<Vec<Track>>,
        start_index: Option<usize>,
    ) -> usize {
        self.record_current_to_history(Some(&track.video_id));
        self.forward_history.clear();

        if let Some(mut list) = replace_queue {
            if list.is_empty() {
                list.push(track);
            }
            let raw_idx = start_index.unwrap_or(0).min(list.len().saturating_sub(1));
            if self.config.shuffle && list.len() > 1 {
                self.unshuffled_queue = Some(list.clone());
                let first = list.remove(raw_idx);
                let mut rng = rand::thread_rng();
                list.shuffle(&mut rng);
                list.insert(0, first);
                self.queue = list;
                self.queue_index = Some(0);
                self.refresh_can_nav();
                0
            } else {
                self.unshuffled_queue = None;
                self.queue = list;
                self.queue_index = Some(raw_idx);
                self.refresh_can_nav();
                raw_idx
            }
        } else {
            self.unshuffled_queue = None;
            self.queue = vec![track];
            self.queue_index = Some(0);
            self.refresh_can_nav();
            0
        }
    }

    /// Step backward using real `played_history` (saving current track to `forward_history`),
    /// falling back to `queue_index - 1` only when session history is empty.
    pub fn step_previous(&mut self) -> Option<usize> {
        if let Some(prev_track) = self.played_history.pop() {
            if let Some(cur_track) = self.playback.current_track.clone() {
                if cur_track.video_id != prev_track.video_id
                    && self
                        .forward_history
                        .last()
                        .map(|t| t.video_id != cur_track.video_id)
                        .unwrap_or(true)
                {
                    self.forward_history.push(cur_track);
                }
            }
            let target_idx = if let Some(found) = self
                .queue
                .iter()
                .position(|t| t.video_id == prev_track.video_id)
            {
                found
            } else {
                let insert_at = self.queue_index.unwrap_or(0).min(self.queue.len());
                self.queue.insert(insert_at, prev_track);
                insert_at
            };
            self.queue_index = Some(target_idx);
            self.refresh_can_nav();
            return Some(target_idx);
        }

        let cur = self.queue_index?;
        let fallback = if cur > 0 {
            Some(cur - 1)
        } else if self.config.repeat == RepeatMode::All && !self.queue.is_empty() {
            Some(self.queue.len() - 1)
        } else if !self.queue.is_empty() {
            Some(0)
        } else {
            None
        };
        if let Some(i) = fallback {
            self.queue_index = Some(i);
            self.refresh_can_nav();
        }
        fallback
    }

    /// Step forward: consumes `forward_history` first (when returning from `Previous`),
    /// otherwise advances linearly through the (already-shuffled if enabled) queue.
    pub fn step_next(&mut self, from_eof: bool) -> NextStep {
        if let Some(fwd_track) = self.forward_history.pop() {
            self.record_current_to_history(Some(&fwd_track.video_id));
            let target_idx = if let Some(found) = self
                .queue
                .iter()
                .position(|t| t.video_id == fwd_track.video_id)
            {
                found
            } else {
                let insert_at = self
                    .queue_index
                    .map(|c| (c + 1).min(self.queue.len()))
                    .unwrap_or(self.queue.len());
                self.queue.insert(insert_at, fwd_track);
                insert_at
            };
            self.queue_index = Some(target_idx);
            self.refresh_can_nav();
            return NextStep::PlayIndex(target_idx);
        }

        if self.queue.is_empty() {
            return NextStep::Stop;
        }
        let cur = self.queue_index.unwrap_or(0);
        if cur + 1 < self.queue.len() {
            let next_vid = self.queue[cur + 1].video_id.clone();
            self.record_current_to_history(Some(&next_vid));
            self.queue_index = Some(cur + 1);
            self.refresh_can_nav();
            NextStep::PlayIndex(cur + 1)
        } else if self.config.repeat == RepeatMode::All {
            let last_vid = self.queue.get(cur).map(|t| t.video_id.clone());
            self.record_current_to_history(None);
            if self.config.shuffle && self.queue.len() > 1 {
                let mut rng = rand::thread_rng();
                self.queue.shuffle(&mut rng);
                if last_vid.as_deref() == self.queue.first().map(|t| t.video_id.as_str()) {
                    self.queue.swap(0, 1);
                }
            }
            self.queue_index = Some(0);
            self.refresh_can_nav();
            NextStep::PlayIndex(0)
        } else if from_eof && self.config.autoplay_radio {
            if let Some(seed) = self.queue.get(cur).map(|t| t.video_id.clone()) {
                NextStep::FetchRadio(seed)
            } else {
                NextStep::Stop
            }
        } else {
            NextStep::Stop
        }
    }

    /// Play a track from `played_history` (by index) without wiping the current `Up Next` queue.
    pub fn play_from_history(&mut self, hist_idx: usize) -> Option<usize> {
        let track = self.played_history.get(hist_idx)?.clone();
        self.record_current_to_history(Some(&track.video_id));
        self.forward_history.clear();
        let target_idx = if let Some(found) = self
            .queue
            .iter()
            .position(|t| t.video_id == track.video_id)
        {
            found
        } else {
            let insert_at = self
                .queue_index
                .map(|c| (c + 1).min(self.queue.len()))
                .unwrap_or(0);
            self.queue.insert(insert_at, track.clone());
            if let Some(ref mut orig) = self.unshuffled_queue {
                orig.push(track);
            }
            insert_at
        };
        self.queue_index = Some(target_idx);
        self.refresh_can_nav();
        Some(target_idx)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStep {
    PlayIndex(usize),
    FetchRadio(String),
    Stop,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn vault_upsert(bucket: &mut Vec<VaultEntry>, track: &Track) {
    bucket.retain(|e| e.track.video_id != track.video_id);
    bucket.insert(
        0,
        VaultEntry {
            track: track.clone(),
            added_unix: now_unix(),
        },
    );
}

/// Merges remotely fetched liked & disliked tracks into the local Discovery Vault and ID sets.
/// Preserves existing local entries at the top and appends unseen account tracks in order.
/// Returns `(added_liked, added_disliked)`.
pub fn merge_synced_vault(
    vault: &mut DiscoveryVault,
    liked_ids: &mut HashSet<String>,
    disliked_ids: &mut HashSet<String>,
    remote_liked: Vec<Track>,
    remote_disliked: Vec<Track>,
) -> (usize, usize) {
    let ts = now_unix();
    let mut existing_liked: HashSet<String> =
        vault.liked.iter().map(|e| e.track.video_id.clone()).collect();
    let mut added_liked = 0usize;

    for mut t in remote_liked {
        if t.video_id.is_empty() || t.video_id.starts_with("local:") {
            continue;
        }
        t.is_liked = true;
        t.is_disliked = false;
        liked_ids.insert(t.video_id.clone());
        disliked_ids.remove(&t.video_id);
        vault.disliked.retain(|e| e.track.video_id != t.video_id);
        vault.listened.retain(|e| e.track.video_id != t.video_id);
        if existing_liked.insert(t.video_id.clone()) {
            vault.liked.push(VaultEntry {
                track: t,
                added_unix: ts,
            });
            added_liked += 1;
        }
    }

    let mut existing_disliked: HashSet<String> = vault
        .disliked
        .iter()
        .map(|e| e.track.video_id.clone())
        .collect();
    let mut added_disliked = 0usize;

    for mut t in remote_disliked {
        if t.video_id.is_empty()
            || t.video_id.starts_with("local:")
            || liked_ids.contains(&t.video_id)
        {
            continue;
        }
        t.is_liked = false;
        t.is_disliked = true;
        disliked_ids.insert(t.video_id.clone());
        vault.listened.retain(|e| e.track.video_id != t.video_id);
        if existing_disliked.insert(t.video_id.clone()) {
            vault.disliked.push(VaultEntry {
                track: t,
                added_unix: ts,
            });
            added_disliked += 1;
        }
    }

    (added_liked, added_disliked)
}

/// Thread-safe state store that caches an immutable `Arc<SharedAppState>` snapshot
/// so UI frames reuse the existing `Arc` in O(1) with zero heap cloning when nothing changed.
pub struct StateStore {
    inner: RwLock<SharedAppState>,
    cached: RwLock<Arc<SharedAppState>>,
    dirty: AtomicBool,
}

pub struct StateWriteGuard<'a> {
    dirty: &'a AtomicBool,
    guard: RwLockWriteGuard<'a, SharedAppState>,
}

impl Deref for StateWriteGuard<'_> {
    type Target = SharedAppState;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for StateWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for StateWriteGuard<'_> {
    fn drop(&mut self) {
        // `Drop::drop` executes while `self.guard` (exclusive write lock) is still held.
        self.dirty.store(true, Ordering::Release);
    }
}

impl StateStore {
    pub fn new(initial: SharedAppState) -> Self {
        let snap = Arc::new(initial.clone());
        Self {
            inner: RwLock::new(initial),
            cached: RwLock::new(snap),
            dirty: AtomicBool::new(false),
        }
    }

    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, SharedAppState>> {
        self.inner.read()
    }

    pub fn write(&self) -> Result<StateWriteGuard<'_>, ()> {
        self.inner
            .write()
            .map(|guard| StateWriteGuard {
                dirty: &self.dirty,
                guard,
            })
            .map_err(|_| ())
    }

    pub fn snapshot(&self) -> Arc<SharedAppState> {
        if !self.dirty.load(Ordering::Acquire) {
            if let Ok(cached) = self.cached.read() {
                return Arc::clone(&*cached);
            }
        }
        if let Ok(guard) = self.inner.read() {
            self.dirty.store(false, Ordering::Release);
            let fresh = Arc::new(guard.clone());
            if let Ok(mut cached) = self.cached.write() {
                *cached = Arc::clone(&fresh);
            }
            return fresh;
        }
        self.cached
            .read()
            .map(|c| Arc::clone(&*c))
            .unwrap_or_else(|e| Arc::clone(&*e.into_inner()))
    }
}
