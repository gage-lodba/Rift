//! Application and UI state for the native Rift UI.
//!
//! This is a direct port of the state the legacy web app owned: everything
//! the old frontend kept in `use_state`, plus the small amount of extra state a
//! native immediate-mode UI needs (cover-art textures, toast expiry, sidebar
//! width). Screens read `&State` and push [`Action`]s; they never call the
//! backend and never mutate state themselves.
//!
//! Action application lives in `app.rs` + `controller/**`; the backend bridge
//! turns [`Action`]s into backend commands and backend events back into state
//! updates.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use rift_types::{
    AlbumPage, AlbumSummary, ArtistPage, ArtistSummary, DownloadState, Library, PlaybackState,
    Playlist, Progress, QueueSnapshot, RepeatMode, SongIndex, Track, UpdateStatus,
};

use crate::gfx::paint::TextureId;

/// The main view routed to by the sidebar and search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum View {
    Home,
    Search,
    Liked,
    Settings,
    Playlist(String),
    Artist(String),
    /// All songs by an artist; the inner value is the artist ID.
    ArtistSongs(String),
    Album(String),
}

/// Search result tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchTab {
    #[default]
    Songs,
    Artists,
    Albums,
}

/// State of the search box and its three result lists.
#[derive(Clone, Debug, Default)]
pub struct SearchState {
    /// Text currently in the titlebar search box.
    pub query: String,
    /// The query the displayed results belong to (so the header says
    /// `Results for "…"` rather than the live box contents).
    pub shown_query: String,
    pub songs: Vec<Track>,
    pub artists: Option<Vec<ArtistSummary>>,
    pub albums: Option<Vec<AlbumSummary>>,
    /// A search command is in flight; screens show a spinner / "Searching…".
    pub busy: bool,
    pub tab: SearchTab,
    /// Bumped on every submitted search so a stale response can be dropped.
    ///
    /// The controller owns the authoritative request generations (it is the half
    /// that issues the requests and receives the replies, and it drops a reply
    /// for an older generation before it ever reaches the app). This counter is
    /// bumped by `App::dispatch_ui` on every submitted search so screens can key
    /// "Searching…" on the query too.
    pub generation: u64,
}

/// One cached cover art thumbnail.
#[derive(Clone, Debug, Default)]
pub struct CoverEntry {
    pub texture: Option<TextureId>,
    /// A fetch/decode is in flight or queued.
    pub requested: bool,
    /// The URL failed to load; render the fallback tile and stop retrying.
    pub failed: bool,
    /// [`CoverCache::frame_serial`] of the last frame that asked for this
    /// cover. The texture trimmer evicts the least recently shown covers first.
    pub last_used: u64,
}

/// Crossfade length the Settings switch turns on when no other length is
/// remembered (the old UI's fixed value).
pub const DEFAULT_CROSSFADE_SECS: f32 = 6.0;

/// Upper bound on cached cover *textures*.
///
/// A 256 px RGBA8 cover is 256 KiB of VRAM, and a long browsing session can
/// visit thousands of distinct URLs (every album/artist card and every track
/// row has one). `app.rs` therefore evicts the least recently shown decoded
/// covers once this many are cached; a later frame that shows an evicted cover
/// again simply re-requests it.
pub const MAX_CACHED_COVERS: usize = 256;

/// Upper bound on [`CoverCache`] entries, including the failed/in-flight
/// URLs that own no texture.
///
/// [`MAX_CACHED_COVERS`] bounds the GPU memory, but only entries with a texture
/// are evicted by the texture trimmer. Offline sessions can visit many URLs
/// that never decode (and every distinct failure is remembered so it is not
/// retried every frame), so this second, larger cap bounds the map itself.
pub const MAX_CACHED_COVER_ENTRIES: usize = MAX_CACHED_COVERS * 2;

/// The cover-art cache: which URLs the screens want, which are decoded, and
/// which the controller still has to fetch.
///
/// It lives in [`State`] behind a `RefCell` ([`State::covers`]) because it is
/// the one thing drawing *writes* while it reads everything else: a screen
/// asking for a cover records the request and stamps the entry. With the cache
/// as a plain field, every drawing function needed `&mut State`, and a view
/// could not iterate a list owned by the state while calling them — so the
/// views moved their lists out of the state for the frame and put them back
/// afterwards, and any helper called in between saw a hollowed-out model (the
/// pinned-download check inside a playlist was the one that bit). Requests are
/// short, non-reentrant borrows; nothing holds a borrow across a call back into
/// the screens.
///
/// Bounded twice. `app.rs` evicts the least recently shown decoded textures
/// once [`MAX_CACHED_COVERS`] is reached (each 256 px RGBA8 cover is 256 KiB of
/// VRAM), and [`CoverCache::request`] evicts failed/in-flight entries once the
/// map exceeds [`MAX_CACHED_COVER_ENTRIES`], so URLs that never decode
/// (offline/failed fetches) cannot accumulate for the session. Entry-cap
/// eviction never picks an entry that owns a live texture; the texture trimmer
/// removes those entries together with their texture.
#[derive(Clone, Debug, Default)]
pub struct CoverCache {
    entries: HashMap<String, CoverEntry>,
    /// Insertion order of the entry keys, oldest first.
    ///
    /// Drives the eviction of never-decoded entries and is kept in sync by
    /// [`CoverCache::remove`]. Entries that own a texture are rotated to the
    /// back, never dropped, so the order stays usable while the texture
    /// trimmer catches up.
    order: VecDeque<String>,
    /// URLs the controller should fetch (deduplicated; drained each tick).
    requests: Vec<String>,
    /// Counts frames (advanced by `App::frame`). Stamped onto every cover a
    /// frame asks for, so the cache knows which covers are on screen now and
    /// which have not been shown for a while.
    frame_serial: u64,
}

impl CoverCache {
    /// Number of cached entries (decoded, in flight and failed).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds no entry at all.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether `url` has an entry.
    pub fn contains_key(&self, url: &str) -> bool {
        self.entries.contains_key(url)
    }

    /// The entry for `url`, if any.
    pub fn get(&self, url: &str) -> Option<&CoverEntry> {
        self.entries.get(url)
    }

    /// The entry for `url`, mutably (the app fills in textures and failures).
    pub fn get_mut(&mut self, url: &str) -> Option<&mut CoverEntry> {
        self.entries.get_mut(url)
    }

    /// Every `(url, entry)` pair, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &CoverEntry)> {
        self.entries.iter()
    }

    /// Every entry, mutably.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut CoverEntry> {
        self.entries.values_mut()
    }

    /// The frame counter stamped onto requested covers.
    pub fn frame_serial(&self) -> u64 {
        self.frame_serial
    }

    /// Start a new frame: covers requested from here on count as shown in it.
    pub fn begin_frame(&mut self) {
        self.frame_serial = self.frame_serial.wrapping_add(1);
    }

    /// URLs waiting to be handed to the controller.
    pub fn requests(&self) -> &[String] {
        &self.requests
    }

    /// Take the URLs the controller should fetch now.
    pub fn take_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut self.requests)
    }

    /// Mark a cover URL as needed; the controller fetches it if it has not been
    /// requested yet. Returns the texture if already available.
    ///
    /// Inserting a new URL can evict the oldest never-decoded entry once the
    /// map exceeds [`MAX_CACHED_COVER_ENTRIES`] (see [`Self::remove`]).
    pub fn request(&mut self, url: &str) -> Option<TextureId> {
        // The cache key is the trimmed URL, exactly what the controller fetches
        // and replies under (`Controller::request_cover` trims too). Keying by
        // the raw string made a URL with stray whitespace miss its own reply:
        // the cover was dropped as "unknown" and the entry stayed `requested`
        // with no image for the rest of the session.
        let url = url.trim();
        if url.is_empty() {
            return None;
        }
        // Looked up by `&str` first: this runs for every visible cover on
        // every frame, and the entry API would allocate the key each time just
        // to find an entry that is almost always already there.
        if !self.entries.contains_key(url) {
            self.entries.insert(url.to_string(), CoverEntry::default());
            self.order.push_back(url.to_string());
            self.evict_untextured();
        }
        let serial = self.frame_serial;
        let entry = self.entries.get_mut(url)?;
        entry.last_used = serial;
        if let Some(id) = entry.texture {
            return Some(id);
        }
        if !entry.requested && !entry.failed {
            entry.requested = true;
            self.requests.push(url.to_string());
        }
        None
    }

    /// Remove a cover entry and its insertion-order slot.
    ///
    /// Used by `app.rs` when it releases an evicted texture (the caller drops
    /// the GPU image) and by the failed/in-flight eviction fallback.
    pub fn remove(&mut self, url: &str) {
        let _ = self.entries.remove(url);
        self.order.retain(|ordered| ordered != url);
    }

    /// Evict never-decoded covers — failed or still in flight — oldest first,
    /// until the cache is back within [`MAX_CACHED_COVER_ENTRIES`].
    ///
    /// Entries that own a texture are never removed here: dropping one would
    /// orphan its GPU image. Those are `app.rs`'s responsibility (it removes the
    /// texture and the entry together via [`Self::remove`]); this cap only
    /// stops URLs that never decode from accumulating all session.
    fn evict_untextured(&mut self) {
        if self.entries.len() <= MAX_CACHED_COVER_ENTRIES {
            return;
        }
        // At most one pass over the insertion order: textured entries are
        // rotated to the back, everything else is a candidate.
        let passes = self.order.len();
        for _ in 0..=passes {
            if self.entries.len() <= MAX_CACHED_COVER_ENTRIES {
                break;
            }
            let Some(url) = self.order.pop_front() else {
                break;
            };
            let owns_texture = self
                .entries
                .get(&url)
                .is_some_and(|entry| entry.texture.is_some());
            if owns_texture {
                self.order.push_back(url);
            } else {
                let _ = self.entries.remove(&url);
            }
        }
        // Defensive fallback for entries that are absent from `order`: keep
        // the map bounded anyway, preferring failed entries over in-flight ones
        // and still never touching a textured entry.
        if self.entries.len() > MAX_CACHED_COVER_ENTRIES {
            let excess = self.entries.len() - MAX_CACHED_COVER_ENTRIES;
            let mut victims: Vec<String> = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.texture.is_none() && entry.failed)
                .map(|(url, _)| url.clone())
                .take(excess)
                .collect();
            let remaining = excess - victims.len();
            victims.extend(
                self.entries
                    .iter()
                    .filter(|(_, entry)| entry.texture.is_none() && !entry.failed)
                    .map(|(url, _)| url.clone())
                    .take(remaining),
            );
            for url in victims {
                self.remove(&url);
            }
        }
    }
}

impl std::ops::Index<&str> for CoverCache {
    type Output = CoverEntry;

    /// The entry for `url`. Panics when there is none (test convenience, like
    /// indexing the map it wraps).
    fn index(&self, url: &str) -> &CoverEntry {
        &self.entries[url]
    }
}

/// A short-lived toast. `shown_at` is `Ui` time (seconds) when it appeared, so
/// `app.rs` can expire it after [`Toast::LIFETIME`].
#[derive(Clone, Debug)]
pub struct Toast {
    pub message: String,
    pub shown_at: f64,
    pub is_error: bool,
}

impl Toast {
    pub const LIFETIME: f64 = 6.0;
    pub const LIFETIME_NOTICE: f64 = 5.0;

    pub fn error(message: impl Into<String>, now: f64) -> Self {
        Self {
            message: message.into(),
            shown_at: now,
            is_error: true,
        }
    }

    pub fn notice(message: impl Into<String>, now: f64) -> Self {
        Self {
            message: message.into(),
            shown_at: now,
            is_error: false,
        }
    }

    pub fn is_expired(&self, now: f64) -> bool {
        let lifetime = if self.is_error {
            Self::LIFETIME
        } else {
            Self::LIFETIME_NOTICE
        };
        now - self.shown_at > lifetime
    }
}

/// Identity of the liked-list allocation a [`LikedCache`] was built from.
///
/// The pointer/len pair changes whenever `library.liked` is replaced,
/// reallocated or resized through `&mut State`, which is what lets
/// [`State::liked_index`] notice a stale cache even when a caller assigns
/// `state.library` directly instead of going through [`State::set_library`]
/// (tests and preview data do exactly that). It is deliberately *not* a
/// content hash: hashing every like would reintroduce the per-frame O(likes)
/// cost the cache exists to remove.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LikedKey {
    ptr: usize,
    len: usize,
}

impl LikedKey {
    fn of(tracks: &[Track]) -> Self {
        Self {
            ptr: tracks.as_ptr() as usize,
            len: tracks.len(),
        }
    }
}

/// Cached [`SongIndex`] over `library.liked`, rebuilt lazily when the liked
/// list changes.
///
/// `track_list` needs a liked lookup for every rendered row and the player bar
/// needs one for the current track; building a fresh index per list per frame
/// is O(likes) allocation and hashing on the UI thread every frame. This cache
/// makes the per-frame cost an `Arc` clone. `SongIndex` is immutable once
/// built, so sharing it behind `Arc` is safe and cheap.
#[derive(Clone, Debug, Default)]
pub struct LikedCache {
    /// `None` forces a rebuild; `Some` is valid only while the liked list still
    /// has this allocation identity (see [`LikedKey`]).
    key: Option<LikedKey>,
    index: Arc<SongIndex>,
    /// Number of times the index was built (test evidence only).
    #[cfg(test)]
    builds: u64,
}

/// Whether a collection with this source tag shows rows of the library itself
/// (Liked, a playlist), whose every change goes through [`State::set_library`].
/// Search results and artist and album pages are lists of their own.
fn is_library_collection(source: Option<&str>) -> bool {
    source.is_some_and(|s| s == "liked" || s.starts_with("playlist:"))
}

/// What an answer in [`CollectionCache`] was computed from.
///
/// The addresses and lengths notice a list that was replaced or resized without
/// going through [`State::set_library`]/[`State::set_downloads`], like
/// [`LikedKey`]. The hash tells apart rows that belong to no store, where a new
/// list can sit at the address of the previous one; rows of the library need
/// none (see [`is_library_collection`]), and hashing thousands of them on every
/// frame is the cost this cache exists to avoid.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CollectionKey {
    playlists: (usize, usize),
    downloaded: usize,
    downloading: usize,
    tracks: LikedKey,
    track_ids: Option<u64>,
    source: Option<String>,
}

/// The last answers a collection header asked for:
/// [`State::pinned_by_other_playlist`] and [`State::collection_totals`]. One of
/// each is enough: one header is on screen at a time.
#[derive(Clone, Debug, Default)]
pub struct CollectionCache {
    pinned: Option<(CollectionKey, bool)>,
    totals: Option<(CollectionKey, CollectionTotals)>,
    /// Number of times an answer was computed (test evidence only).
    #[cfg(test)]
    builds: u64,
}

/// What a collection header says about its rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectionTotals {
    /// Rows whose track is downloaded.
    pub downloaded: usize,
    /// Rows whose track is downloading now.
    pub downloading: usize,
    /// Length of all rows together, in seconds.
    pub seconds: u32,
}

/// Everything the UI renders.
#[derive(Clone, Debug)]
pub struct State {
    // ---------------------------------------------------- backend data
    pub library: Library,
    /// Cached looked-up index over [`Library::liked`].
    ///
    /// Internal: [`State::liked_index`] keeps it in sync with `library.liked`
    /// and callers must never read it directly. It is public only because
    /// `State` is a public field bag that tests build with struct-update
    /// syntax, and the cache self-heals if a caller assigns `library` directly.
    pub liked_cache: Arc<Mutex<LikedCache>>,
    /// Internal, like `liked_cache`: see [`State::collection_totals`].
    pub collection_cache: Arc<Mutex<CollectionCache>>,
    pub queue: QueueSnapshot,
    pub playback: PlaybackState,
    /// The currently loaded/playing track, if any.
    pub track: Option<Track>,
    /// Live playback position; refreshed by progress events at ~4 Hz.
    pub progress: Progress,
    pub volume: f32,
    pub discord_rpc: bool,
    pub crossfade: f32,
    /// The last non-zero crossfade length (seconds), so switching crossfade
    /// off and on again in Settings returns to the user's length. Session
    /// state: seeded from the saved setting, [`DEFAULT_CROSSFADE_SECS`] when
    /// crossfade was off at launch.
    pub crossfade_memory: f32,
    pub update_notifications: bool,
    pub downloads: DownloadState,
    /// Launch-time update check result (drives the dismissible banner).
    pub update_banner: Option<UpdateStatus>,
    /// Cached update check result for the Settings view.
    pub update_status: Option<UpdateStatus>,
    /// An update check is in flight (the launch check, or "Check now"). The
    /// Settings row says "Checking…" only while this is set: with launch checks
    /// turned off, or after a failed check, nothing is running and the row must
    /// not claim otherwise.
    pub update_checking: bool,
    /// Network reachability; offline greys out un-downloaded tracks.
    pub online: bool,
    /// Dev-only placeholder-data mode (`RIFT_PREVIEW=1`).
    pub preview: bool,

    // ------------------------------------------------------- navigation
    pub view: View,
    pub search: SearchState,
    /// Artist page cache for the current `View::Artist`.
    pub artist_page: Option<ArtistPage>,
    /// Full song catalog for "Show all songs": `(artist_id, tracks)`.
    pub artist_songs: Option<(String, Vec<Track>)>,
    /// Album page cache for the current `View::Album`.
    pub album_page: Option<AlbumPage>,
    /// Why the current artist/album page could not be loaded, if it could not.
    ///
    /// Set by `App` from a failed page reply ([`crate::controller::ControllerEvent::ArtistPage`]
    /// / `ArtistSongs` / `AlbumPage` with an `Err`), so the page views can render
    /// a compact error with a Retry button instead of a permanent "Loading…"
    /// state. Cleared on navigation, on a new page request (including Retry) and
    /// when a page reply succeeds.
    pub page_error: Option<String>,
    /// Generation of the newest artist/album page request the controller issued,
    /// mirrored from [`crate::controller::ControllerEvent`] page results.
    ///
    /// `app.rs` keeps it monotonic and ignores a page event older than it: the
    /// controller already drops superseded responses (it bumped the generation
    /// when it replaced the request), so this is the app-side half of the old
    /// frontend's `page_gen` rule — a late page from a previous navigation can
    /// never replace the page the user is looking at, even if a controller
    /// filter is ever bypassed. `0` means "no page has loaded yet".
    pub page_generation: u64,

    // ------------------------------------------------- transient UI state
    /// `(playlist id, draft name)` while a playlist is being renamed.
    pub renaming: Option<(String, String)>,
    /// Draft name while the "New playlist" input is open; `Some("")` = open.
    pub new_playlist: Option<String>,
    /// Draft text of the sidebar "import playlist from a `YouTube` Music link/ID"
    /// paste box; `Some("")` = the box is open (mirrors the old UI's
    /// `.side-new-input`). UI-local, like [`Self::new_playlist`]: the chrome
    /// screen owns opening/editing/closing it and submits the final value as
    /// [`Action::ImportYtPlaylistUrl`].
    pub import_playlist: Option<String>,
    /// The newest toast, if one is on screen.
    pub toast: Option<Toast>,
    /// Sidebar width in logical px (drag-resize handle persists it).
    pub sidebar_width: f32,
    /// Whether the OS window is currently maximized (titlebar icon).
    pub window_maximized: bool,

    // ------------------------------------------------------- cover cache
    /// Cover-art cache keyed by URL; see [`CoverCache`] for why it is the one
    /// interior-mutable part of the model.
    pub covers: RefCell<CoverCache>,
    /// Next texture id to hand out for cover art (font atlas uses low ids).
    pub next_texture_id: TextureId,
}

impl Default for State {
    fn default() -> Self {
        Self {
            library: Library::default(),
            liked_cache: Arc::new(Mutex::new(LikedCache::default())),
            collection_cache: Arc::new(Mutex::new(CollectionCache::default())),
            queue: QueueSnapshot::default(),
            playback: PlaybackState::Stopped,
            track: None,
            progress: Progress::default(),
            volume: 1.0,
            discord_rpc: true,
            crossfade: 0.0,
            crossfade_memory: DEFAULT_CROSSFADE_SECS,
            update_notifications: true,
            downloads: DownloadState::default(),
            update_banner: None,
            update_status: None,
            update_checking: false,
            online: true,
            preview: false,

            view: View::Home,
            search: SearchState::default(),
            artist_page: None,
            artist_songs: None,
            album_page: None,
            page_error: None,
            page_generation: 0,

            renaming: None,
            new_playlist: None,
            import_playlist: None,
            toast: None,
            sidebar_width: crate::theme::Theme::default().sidebar_width,
            window_maximized: false,

            covers: RefCell::new(CoverCache::default()),
            next_texture_id: 1024,
        }
    }
}

impl State {
    /// Apply a backend bootstrap snapshot.
    pub fn apply_bootstrap(&mut self, b: rift_types::Bootstrap) {
        self.set_library(b.library);
        self.queue = b.queue;
        self.playback = b.state;
        self.volume = b.volume;
        self.track = b.track;
        self.progress = b.progress;
        self.set_downloads(b.downloads);
        self.discord_rpc = b.discord_rpc;
        self.crossfade = b.crossfade;
        self.remember_crossfade(b.crossfade);
        self.update_notifications = b.update_notifications;
        self.preview = b.preview;
        // The controller starts the launch check exactly when notifications are
        // on (and there is a backend to ask).
        self.update_checking = b.update_notifications && !b.preview;
    }

    /// The playing collection's source tag (`"liked"`, `"playlist:<id>"`, …),
    /// only while a track is actually loaded.
    pub fn playing_source(&self) -> Option<&str> {
        match self.playback {
            PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Loading => {
                self.queue.source.as_deref()
            }
            PlaybackState::Stopped => None,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playback == PlaybackState::Playing
    }

    /// Replace the library mirror and invalidate the liked index.
    ///
    /// Prefer this over assigning [`Self::library`] directly: an explicit
    /// invalidation is correct even for an in-place edit that leaves the
    /// liked-list allocation unchanged. The rebuild itself is deferred to the
    /// next [`Self::liked_index`] call, so a library event that only changes
    /// playlists costs nothing until a screen actually needs the index.
    pub fn set_library(&mut self, library: Library) {
        self.library = library;
        // Poison recovery: a library event must still invalidate the cache; the
        // index holds no user-code state, so the poisoned guard is safe to use.
        let mut cache = self
            .liked_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.key = None;
        drop(cache);
        self.forget_collection();
    }

    /// Replace the download state after a backend event. Prefer this over
    /// assigning [`Self::downloads`]: a swap of one track for another leaves the
    /// number of downloaded tracks unchanged.
    pub fn set_downloads(&mut self, downloads: DownloadState) {
        self.downloads = downloads;
        self.forget_collection();
    }

    fn collection_cache(&self) -> std::sync::MutexGuard<'_, CollectionCache> {
        self.collection_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn forget_collection(&self) {
        let mut cache = self.collection_cache();
        cache.pinned = None;
        cache.totals = None;
    }

    fn collection_key(&self, tracks: &[Track], source: Option<&str>) -> CollectionKey {
        use std::hash::{Hash, Hasher};
        let track_ids = (!is_library_collection(source)).then(|| {
            let mut ids = std::collections::hash_map::DefaultHasher::new();
            for track in tracks {
                track.id.hash(&mut ids);
            }
            ids.finish()
        });
        let playlists = &self.library.playlists;
        CollectionKey {
            playlists: (playlists.as_ptr() as usize, playlists.len()),
            downloaded: self.downloads.downloaded.len(),
            downloading: self.downloads.downloading.len(),
            tracks: LikedKey::of(tracks),
            track_ids,
            source: source.map(str::to_owned),
        }
    }

    /// The totals a collection header shows for `tracks`, the rows of `source`.
    ///
    /// Headers ask on every frame, so for the lists that can be long (Liked and
    /// playlists) the answer is remembered until the library or the downloads
    /// change. The others are short, and as quick to count as to recognise.
    #[must_use]
    pub fn collection_totals(&self, tracks: &[Track], source: Option<&str>) -> CollectionTotals {
        let count = || {
            let mut totals = CollectionTotals::default();
            for track in tracks {
                totals.downloaded += usize::from(self.downloads.downloaded.contains(&track.id));
                totals.downloading += usize::from(self.downloads.downloading.contains(&track.id));
                totals.seconds = totals.seconds.saturating_add(track.duration.unwrap_or(0));
            }
            totals
        };
        if !is_library_collection(source) {
            return count();
        }
        let key = self.collection_key(tracks, source);
        let mut cache = self.collection_cache();
        if let Some((last, totals)) = &cache.totals {
            if *last == key {
                return *totals;
            }
        }
        let totals = count();
        cache.totals = Some((key, totals));
        #[cfg(test)]
        {
            cache.builds += 1;
        }
        totals
    }

    /// Whether any of `tracks`, the rows of `source`, is pinned offline by a
    /// fully-downloaded playlist other than the one being viewed.
    ///
    /// Collection headers ask on every frame, so the answer is remembered until
    /// the library, the downloads or the viewed rows change, and computing it is
    /// one index lookup per pinned track rather than a comparison of every
    /// viewed row with every one of them.
    #[must_use]
    pub fn pinned_by_other_playlist(&self, tracks: &[Track], source: Option<&str>) -> bool {
        let own_playlist = source.and_then(|s| s.strip_prefix("playlist:"));
        let key = self.collection_key(tracks, source);
        let mut cache = self.collection_cache();
        if let Some((last, answer)) = &cache.pinned {
            if *last == key {
                return *answer;
            }
        }
        let mut pinning = self
            .library
            .playlists
            .iter()
            .filter(|p| {
                Some(p.id.as_str()) != own_playlist
                    && playlist_fully_downloaded(p, &self.downloads.downloaded)
            })
            .peekable();
        let answer = pinning.peek().is_some() && {
            let viewed = SongIndex::new(tracks);
            pinning.any(|p| p.tracks.iter().any(|t| viewed.contains(t)))
        };
        cache.pinned = Some((key, answer));
        #[cfg(test)]
        {
            cache.builds += 1;
        }
        answer
    }

    /// A cached lookup for whether a song is liked, by song identity rather
    /// than video id (the old UI matched `Track::same_song`, and so must this).
    ///
    /// Rebuilds only when `library.liked` changed, then returns a cheap `Arc`
    /// clone: screen rendering calls this once per list per frame. The key check
    /// also self-heals after a direct `state.library = ...` assignment (tests,
    /// preview data), which must never leave hearts empty because a cache went
    /// stale.
    #[must_use]
    pub fn liked_index(&self) -> Arc<SongIndex> {
        let key = LikedKey::of(&self.library.liked);
        // Poison recovery: the UI thread must keep rendering even if another
        // thread panicked while holding this lock (nothing here runs user code).
        let mut cache = self
            .liked_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.key != Some(key) {
            cache.index = Arc::new(SongIndex::new(&self.library.liked));
            cache.key = Some(key);
            #[cfg(test)]
            {
                cache.builds += 1;
            }
        }
        Arc::clone(&cache.index)
    }

    /// How many times [`Self::liked_index`] actually built an index (tests).
    #[cfg(test)]
    pub(crate) fn liked_index_builds(&self) -> u64 {
        self.liked_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .builds
    }

    pub fn is_liked(&self, liked: &SongIndex, track: &Track) -> bool {
        liked.contains(track)
    }

    pub fn playlist(&self, id: &str) -> Option<&Playlist> {
        self.library.playlists.iter().find(|p| p.id == id)
    }

    /// `(id, name, track count)` for the sidebar playlist rows.
    pub fn sidebar_playlists(&self) -> Vec<(String, String, usize)> {
        self.library
            .playlists
            .iter()
            .map(|p| (p.id.clone(), p.name.clone(), p.tracks.len()))
            .collect()
    }

    /// `(id, name)` options for the "add to playlist" submenu.
    pub fn playlist_options(&self) -> Vec<(String, String)> {
        self.library
            .playlists
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect()
    }

    /// Tracks whose offline copy is pinned by a fully downloaded playlist; the
    /// backend refuses to remove those individually.
    pub fn pinned_ids(&self) -> HashSet<String> {
        self.library
            .playlists
            .iter()
            .filter(|p| playlist_fully_downloaded(p, &self.downloads.downloaded))
            .flat_map(|p| p.tracks.iter().map(|t| t.id.clone()))
            .collect()
    }

    /// The downloaded-state of a track for row rendering.
    pub fn download_status(&self, track: &Track) -> DownloadStatus {
        if self.downloads.downloaded.contains(&track.id) {
            DownloadStatus::Downloaded
        } else if self.downloads.downloading.contains(&track.id) {
            DownloadStatus::Downloading
        } else if self.downloads.failed.contains(&track.id) {
            DownloadStatus::Failed
        } else {
            DownloadStatus::None
        }
    }

    /// Known byte-level fraction (`0.0..=1.0`) of a track's in-flight download.
    ///
    /// `None` means the fraction is unknown: the track is queued behind the one
    /// actively transferring (the native downloader reports progress only for the
    /// active track). Rows keep their indeterminate spinner in that case. The
    /// backend reports permille (`0..=1000`); it is clamped here so a malformed
    /// snapshot can never paint a determinate bar past the end of its track.
    pub fn download_fraction(&self, track_id: &str) -> Option<f32> {
        self.downloads
            .progress
            .get(track_id)
            .map(|permille| f32::from(*permille).clamp(0.0, 1000.0) / 1000.0)
    }

    /// Cover texture for a URL, if it has finished loading.
    pub fn cover_texture(&self, url: &str) -> Option<TextureId> {
        self.covers
            .borrow()
            .get(url.trim())
            .and_then(|entry| entry.texture)
    }

    /// Mark a cover URL as needed; the controller fetches it if it has not been
    /// requested yet. Returns the texture if already available.
    ///
    /// Takes `&self`: asking for a cover is the one write drawing code makes,
    /// and it goes to the interior-mutable [`CoverCache`] so the screens can
    /// hold shared borrows of the rest of the state while they draw.
    pub fn request_cover(&self, url: &str) -> Option<TextureId> {
        self.covers.borrow_mut().request(url)
    }

    /// Record `secs` as the length to return to when crossfade is switched back
    /// on. Zero (off) and nonsense values leave the memory alone.
    pub fn remember_crossfade(&mut self, secs: f32) {
        if secs.is_finite() && secs > 0.0 {
            self.crossfade_memory = secs;
        }
    }

    /// Remove a cover entry (see [`CoverCache::remove`]).
    pub fn remove_cover(&self, url: &str) {
        self.covers.borrow_mut().remove(url);
    }
}

/// Per-row download indicator state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadStatus {
    None,
    Downloading,
    Downloaded,
    Failed,
}

/// Every track of `p` is downloaded (and it has any): the playlist pins its
/// tracks' offline copies, which then can't be removed individually.
pub fn playlist_fully_downloaded(p: &Playlist, downloaded: &HashSet<String>) -> bool {
    !p.tracks.is_empty() && p.tracks.iter().all(|t| downloaded.contains(&t.id))
}

/// "1 song" / "12 songs": a track count with the right plural.
pub fn songs_label(n: usize) -> String {
    if n == 1 {
        "1 song".to_owned()
    } else {
        format!("{n} songs")
    }
}

/// Human-readable total duration for a collection subtitle, e.g. "1 hr 23 min".
pub fn fmt_total_duration(secs: u32) -> String {
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    if h > 0 {
        format!("{h} hr {m} min")
    } else if m > 0 {
        format!("{m} min")
    } else {
        format!("{secs} sec")
    }
}

/// Format seconds as `m:ss` (or `h:mm:ss`).
pub fn fmt_time(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Displayed name for the current view (used by the titlebar/sidebar).
pub fn view_title(state: &State) -> String {
    match &state.view {
        View::Home => "Home".into(),
        View::Search => "Search".into(),
        View::Liked => "Liked Songs".into(),
        View::Settings => "Settings".into(),
        View::Playlist(id) => state
            .playlist(id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Playlist".into()),
        View::Artist(id) => state
            .artist_page
            .as_ref()
            .filter(|p| &p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Artist".into()),
        View::ArtistSongs(id) => state
            .artist_page
            .as_ref()
            .filter(|p| &p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Artist".into()),
        View::Album(id) => state
            .album_page
            .as_ref()
            .filter(|p| &p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Album".into()),
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

/// Something the user did that needs the controller or backend. Screens return
/// these instead of touching state or IPC directly, so the UI stays testable and
/// the backend boundary stays in one place.
#[derive(Clone, Debug)]
pub enum Action {
    // --------------------------------------------------------- navigation
    Navigate(View),
    OpenArtist(String),
    OpenArtistSongs(String),
    OpenAlbum(String),
    SetSearchTab(SearchTab),
    /// Submit the current search query (immediately: Enter / the Search button,
    /// or the app's debounced live search once the box text has been stable).
    Search(String),
    /// Update the search box text; `App` schedules the debounced live search
    /// (ui-spec §6.1) and updates [`SearchState::query`] immediately.
    SearchQueryChanged(String),
    /// The search box lost keyboard focus. `App` cancels a pending debounced
    /// live search so it cannot switch the view after the user moved on.
    SearchBlur,
    ToggleQueuePanel,
    ToggleQueueCollapsed,

    // ---------------------------------------------------------- playback
    /// Replace the queue with `tracks`, starting at `start`, tagged `source`.
    PlayTracks {
        tracks: Vec<Track>,
        start: usize,
        source: Option<String>,
    },
    /// Replace the queue with a single track (radio-style play).
    PlayTrack(Track),
    TogglePlay,
    NextTrack,
    PrevTrack,
    Seek(f64),
    SetVolume(f32),
    SaveVolume,
    ToggleShuffle,
    CycleRepeat,
    ToggleLike(Track),
    OpenCurrentArtist,

    // ------------------------------------------------------------- queue
    QueueAdd(Track),
    QueuePlayNext(Track),
    QueueMove {
        from: usize,
        to: usize,
    },
    QueueRemove(usize),
    QueueJump(usize),
    QueueClear,

    // ----------------------------------------------------------- library
    ToggleLikeId(String),
    CreatePlaylist(String),
    RenamePlaylist {
        id: String,
        name: String,
    },
    DeletePlaylist(String),
    /// Move a sidebar playlist row (`from` -> `to`).
    MovePlaylist {
        from: usize,
        to: usize,
    },
    AddToPlaylist {
        playlist_id: String,
        track: Track,
    },
    RemoveFromPlaylist {
        playlist_id: String,
        track_id: String,
    },
    ImportYtPlaylist,
    /// Import a `YouTube` Music playlist from a pasted link/ID.
    ///
    /// The old UI had an inline paste box in the sidebar and invoked
    /// `import_yt_playlist` with its value; this variant is the native
    /// equivalent, while bare [`Action::ImportYtPlaylist`] stays UI-local ("open
    /// the paste box"). The controller spawns the network import and reports the
    /// result through `ControllerEvent::OpenPlaylist` + `Notice` / `Error`.
    ImportYtPlaylistUrl(String),
    ImportPlaylistFile,
    ExportPlaylist(String),
    /// Open the rename input for a playlist (local state only).
    BeginRenamePlaylist {
        id: String,
        name: String,
    },
    /// Open the "new playlist" input (local state only).
    BeginNewPlaylist,
    /// Update the draft name of the open rename/new-playlist input (local).
    PlaylistDraftChanged {
        id: Option<String>,
        name: String,
    },
    /// Close the open playlist name input (local).
    ClosePlaylistEditor,

    // ---------------------------------------------------------- settings
    SetDiscordRpc(bool),
    SetCrossfade(f32),
    SetUpdateNotifications(bool),
    CheckUpdate,

    // --------------------------------------------------------- downloads
    DownloadTracks(Vec<String>),
    RemoveDownloads(Vec<String>),

    // ------------------------------------------------------------ update
    DismissUpdateBanner,
    OpenUrl(String),

    // ------------------------------------------------------------- window
    WindowDrag,
    WindowMinimize,
    WindowToggleMaximize,
    WindowClose,
    WindowBeginResize(ResizeEdge),

    // -------------------------------------------------------------- misc
    /// Show a temporary toast (used for local validation messages).
    Toast(String),
    ToastError(String),
    /// Retry loading the currently open page.
    RetryPage,
    /// Toggle the "offline" indicator (dev/test hook).
    SetOnline(bool),
}

/// Which window edge/corner is being dragged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeEdge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// The action for a "play this collection" button, mirroring the old UI: if the
/// collection is already loaded, toggle playback instead of restarting it; with
/// shuffle on, start at a random track. `random` is passed in so this is
/// deterministic and testable.
pub fn play_collection_action(
    state: &State,
    tracks: Vec<Track>,
    source: Option<String>,
    random: f64,
) -> Action {
    let is_current = source.is_some()
        && source == state.queue.source
        && matches!(
            state.playback,
            PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Loading
        );
    if is_current {
        return Action::TogglePlay;
    }
    let start = if state.queue.shuffle && tracks.len() > 1 {
        shuffled_start(random, tracks.len())
    } else {
        0
    };
    Action::PlayTracks {
        tracks,
        start,
        source,
    }
}

/// Where a shuffled "play this collection" click starts. Never returns `len`:
/// the backend rejects `start >= tracks.len()` with "nothing to play".
pub fn shuffled_start(random: f64, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let scaled = random * len as f64;
    if scaled >= len as f64 {
        return len - 1;
    }
    (scaled.floor().max(0.0) as usize).min(len - 1)
}

/// The repeat-mode button cycles Off -> All -> One -> Off.
pub fn next_repeat(mode: RepeatMode) -> RepeatMode {
    match mode {
        RepeatMode::Off => RepeatMode::All,
        RepeatMode::All => RepeatMode::One,
        RepeatMode::One => RepeatMode::Off,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuffled_start_never_returns_len() {
        assert_eq!(shuffled_start(0.0, 0), 0);
        assert_eq!(shuffled_start(0.999_999, 10), 9);
        assert_eq!(shuffled_start(1.0, 10), 9);
        assert_eq!(shuffled_start(-0.5, 10), 0);
    }

    #[test]
    fn repeat_cycles() {
        assert_eq!(next_repeat(RepeatMode::Off), RepeatMode::All);
        assert_eq!(next_repeat(RepeatMode::All), RepeatMode::One);
        assert_eq!(next_repeat(RepeatMode::One), RepeatMode::Off);
    }

    #[test]
    fn fmt_time_formats() {
        assert_eq!(fmt_time(0.0), "0:00");
        assert_eq!(fmt_time(83.2), "1:23");
        assert_eq!(fmt_time(214.0), "3:34");
        assert_eq!(fmt_time(3661.0), "1:01:01");
    }

    #[test]
    fn toast_expiry() {
        let t = Toast::notice("hi", 10.0);
        assert!(!t.is_expired(11.0));
        assert!(t.is_expired(16.0));
    }

    fn liked_track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            artist: "Artist".into(),
            album: None,
            duration: Some(180),
            cover: String::new(),
            artists: Vec::new(),
            album_id: None,
        }
    }

    /// The per-frame win: an unchanged library must be indexed exactly once, no
    /// matter how many lists/rows ask for it, and every reply must share the
    /// same `Arc` (copying a whole `SongIndex` per list would undo the cache).
    #[test]
    fn liked_index_is_built_once_for_an_unchanged_library() {
        let mut state = State::default();
        state.set_library(Library {
            liked: vec![liked_track("a"), liked_track("b")],
            ..Library::default()
        });

        let first = state.liked_index();
        assert!(first.contains(&liked_track("a")));
        let builds = state.liked_index_builds();
        assert_eq!(builds, 1, "the first lookup builds the index");

        for _ in 0..20 {
            let again = state.liked_index();
            assert!(
                Arc::ptr_eq(&first, &again),
                "an unchanged library must reuse the cached index"
            );
        }
        assert_eq!(
            state.liked_index_builds(),
            builds,
            "no rebuild while unchanged"
        );
    }

    /// A like/unlike arriving as a library event must invalidate the cache; a
    /// stale index would keep the old heart filled (or hide the new one).
    #[test]
    fn a_library_event_invalidates_the_liked_index() {
        let mut state = State::default();
        state.set_library(Library {
            liked: vec![liked_track("a")],
            ..Library::default()
        });
        let before = state.liked_index();
        assert!(before.contains(&liked_track("a")));

        // Like a second song (the backend broadcasts a whole Library snapshot).
        state.set_library(Library {
            liked: vec![liked_track("a"), liked_track("b")],
            ..Library::default()
        });
        let after_like = state.liked_index();
        assert!(!Arc::ptr_eq(&before, &after_like));
        assert!(after_like.contains(&liked_track("b")));
        assert_eq!(state.liked_index_builds(), 2);

        // Unlike everything.
        state.set_library(Library::default());
        let after_unlike = state.liked_index();
        assert!(!Arc::ptr_eq(&after_like, &after_unlike));
        assert!(!after_unlike.contains(&liked_track("a")));
    }

    /// The Download button asks this on every frame: an unchanged screen must not
    /// compare the library again, and every change must be seen at once.
    #[test]
    fn the_pinned_answer_is_computed_once_per_change() {
        let mut state = State::default();
        state.set_library(Library {
            playlists: vec![Playlist {
                id: "p".into(),
                name: "P".into(),
                tracks: vec![liked_track("a"), liked_track("b")],
            }],
            ..Library::default()
        });
        let builds = |state: &State| state.collection_cache.lock().expect("cache").builds;
        let downloaded = |ids: &[&str]| DownloadState {
            downloaded: ids.iter().map(|id| (*id).to_owned()).collect(),
            ..DownloadState::default()
        };
        let viewed = vec![liked_track("b"), liked_track("c")];

        state.set_downloads(downloaded(&["a", "c"]));
        assert!(!state.pinned_by_other_playlist(&viewed, None));
        let before = builds(&state);
        for _ in 0..100 {
            assert!(!state.pinned_by_other_playlist(&viewed, None));
        }
        assert_eq!(builds(&state), before, "nothing changed, nothing computed");

        // The same number of downloads, but now the playlist is complete.
        state.set_downloads(downloaded(&["a", "b"]));
        assert!(state.pinned_by_other_playlist(&viewed, None));
        // Its own playlist does not count, and other rows are other rows.
        assert!(!state.pinned_by_other_playlist(&viewed, Some("playlist:p")));
        assert!(!state.pinned_by_other_playlist(&[liked_track("c")], None));
        // Emptying the playlist unpins them.
        state.set_library(Library::default());
        assert!(!state.pinned_by_other_playlist(&viewed, None));
    }

    /// The same for the counts and the total length, on the screens whose lists
    /// can be thousands of rows long.
    #[test]
    fn collection_totals_are_counted_once_per_change() {
        let mut state = State::default();
        let library = |ids: &[&str]| Library {
            liked: ids.iter().map(|id| liked_track(id)).collect(),
            ..Library::default()
        };
        let downloads = |done: &[&str], active: &[&str]| DownloadState {
            downloaded: done.iter().map(|id| (*id).to_owned()).collect(),
            downloading: active.iter().map(|id| (*id).to_owned()).collect(),
            ..DownloadState::default()
        };
        let totals = |state: &State| {
            let t = state.collection_totals(&state.library.liked, Some("liked"));
            (t.downloaded, t.downloading)
        };
        let builds = |state: &State| state.collection_cache.lock().expect("cache").builds;

        state.set_library(library(&["a", "b", "c"]));
        state.set_downloads(downloads(&["a", "x"], &["b"]));
        assert_eq!(totals(&state), (1, 1));
        let before = builds(&state);
        for _ in 0..100 {
            assert_eq!(totals(&state), (1, 1));
        }
        assert_eq!(builds(&state), before, "nothing changed, nothing counted");

        // As many downloads as before, but other ones.
        state.set_downloads(downloads(&["a", "b"], &["c"]));
        assert_eq!(totals(&state), (2, 1));
        // As many likes as before, but other ones, even in the same memory.
        let mut liked = std::mem::take(&mut state.library.liked);
        liked[0].id = "z".into();
        state.set_library(Library {
            liked,
            ..Library::default()
        });
        assert_eq!(totals(&state), (1, 1));

        // A page that is not part of the library is counted each time: a new
        // page may sit exactly where the previous one was.
        let mut page = vec![liked_track("a")];
        page[0].duration = Some(90);
        let shown = state.collection_totals(&page, Some("album:1"));
        assert_eq!((shown.downloaded, shown.seconds), (1, 90));
        page[0].id = "q".into();
        assert_eq!(
            state.collection_totals(&page, Some("album:1")).downloaded,
            0
        );
    }

    /// `set_library` must invalidate even when the caller reuses the same liked
    /// allocation (move out, edit in place, put back — what the Liked screen's
    /// `mem::take`/restore does). The allocation key alone would miss that, so
    /// the explicit invalidation is load-bearing, not just belt-and-braces.
    #[test]
    fn set_library_invalidates_even_when_the_liked_allocation_is_reused() {
        let mut state = State::default();
        state.set_library(Library {
            liked: vec![liked_track("a"), liked_track("b")],
            ..Library::default()
        });
        assert!(state.liked_index().contains(&liked_track("a")));

        let mut library = std::mem::take(&mut state.library);
        library.liked[0] = liked_track("z");
        state.set_library(library);

        let index = state.liked_index();
        assert!(
            !index.contains(&liked_track("a")),
            "the replaced element must not still be liked"
        );
        assert!(index.contains(&liked_track("z")));
        assert!(index.contains(&liked_track("b")));
    }

    /// Tests and preview code often write `state.library` directly instead of
    /// calling `set_library`; the cache key must notice that and rebuild, or a
    /// liked row would render with an empty heart after data was injected.
    #[test]
    fn a_direct_library_assignment_self_heals_the_cache() {
        let mut state = State::default();
        // Prime the cache with an empty library first: this is the stale state
        // that would hide every heart if the key check were missing.
        assert!(!state.liked_index().contains(&liked_track("x")));

        state.library.liked = vec![liked_track("x")];
        assert!(
            state.liked_index().contains(&liked_track("x")),
            "direct assignment must not leave the old empty index cached"
        );

        // And the reverse: replace it with something smaller again.
        state.library.liked = Vec::new();
        assert!(!state.liked_index().contains(&liked_track("x")));
        assert_eq!(state.liked_index_builds(), 3);
    }

    #[test]
    fn download_fraction_maps_permille_to_a_clamped_unit_interval() {
        let mut state = State::default();
        assert_eq!(state.download_fraction("t1"), None, "absent = unknown");

        state.downloads.progress.insert("t1".into(), 0);
        assert_eq!(state.download_fraction("t1"), Some(0.0));
        state.downloads.progress.insert("t1".into(), 250);
        assert_eq!(state.download_fraction("t1"), Some(0.25));
        state.downloads.progress.insert("t1".into(), 1000);
        assert_eq!(state.download_fraction("t1"), Some(1.0));

        // Defensive clamp: the contract is 0..=1000, but a bad snapshot must
        // not paint a bar wider than the row.
        state.downloads.progress.insert("t1".into(), u16::MAX);
        assert_eq!(state.download_fraction("t1"), Some(1.0));

        // Another track's fraction is not ours.
        state.downloads.progress.insert("t2".into(), 500);
        assert_eq!(state.download_fraction("t1"), Some(1.0));
        assert_eq!(state.download_fraction("t2"), Some(0.5));
    }

    #[test]
    fn cover_entry_cache_evicts_untextured_urls_but_keeps_live_textures() {
        let state = State::default();
        // The oldest entry owns a live texture: later eviction must skip it.
        let live = "https://img.example/live";
        assert_eq!(state.request_cover(live), None);
        if let Some(entry) = state.covers.borrow_mut().get_mut(live) {
            entry.texture = Some(1024);
        }

        // A long offline session: every URL fails and is remembered so it is
        // not retried every frame. The entry cap must still bound the map.
        for index in 0..(MAX_CACHED_COVER_ENTRIES * 3) {
            let url = format!("https://img.example/failed/{index}");
            assert_eq!(state.request_cover(&url), None);
            if let Some(entry) = state.covers.borrow_mut().get_mut(&url) {
                entry.failed = true;
                entry.requested = false;
            }
        }
        assert!(
            state.covers.borrow().len() <= MAX_CACHED_COVER_ENTRIES,
            "failed cover urls must stay bounded, got {}",
            state.covers.borrow().len()
        );
        assert_eq!(
            state.cover_texture(live),
            Some(1024),
            "the entry cap must never evict an entry that owns a live texture"
        );
        assert_eq!(
            state.covers.borrow().order.len(),
            state.covers.borrow().len(),
            "eviction keeps the insertion order in sync"
        );

        // A cover that loads after all those failures still works.
        let fresh = "https://img.example/fresh";
        assert_eq!(state.request_cover(fresh), None);
        if let Some(entry) = state.covers.borrow_mut().get_mut(fresh) {
            entry.texture = Some(1025);
        }
        assert_eq!(state.cover_texture(fresh), Some(1025));
        assert!(state.covers.borrow().len() <= MAX_CACHED_COVER_ENTRIES);
    }

    #[test]
    fn play_collection_toggles_the_current_collection() {
        let mut state = State::default();
        state.queue.source = Some("liked".into());
        state.playback = PlaybackState::Playing;
        let action = play_collection_action(&state, vec![], Some("liked".into()), 0.5);
        assert!(matches!(action, Action::TogglePlay));
    }
}
