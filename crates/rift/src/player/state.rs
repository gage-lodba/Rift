//! Shared player state (`PlayerCore` / `PlayerShared`) and the broadcast +
//! persistence helpers that operate on it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use rift_types::{PlaybackState, QueueSnapshot, RepeatMode, Track};
use rift_ytmusic::Client;
use tokio::sync::{oneshot, Notify};
use tracing::warn;

use crate::audio::AudioCmd;
use crate::backend::BackendInner;
use crate::event::BackendEvent;
use crate::util::{LockExt, Persister};

pub struct PlayerCore {
    pub queue: Vec<Track>,
    pub current: Option<usize>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub state: PlaybackState,
    pub volume: f32,
    pub position: f64,
    pub duration: f64,
    /// Where the queue came from (e.g. "liked", "playlist:<id>").
    pub source: Option<String>,
    /// Ordered queue indices visited in the current shuffle cycle. Doubles as
    /// the "already played" set (so a cycle covers every track once) and as the
    /// back/forward history for Previous/Next under shuffle. Every entry names a
    /// live queue index: each queue edit carries the list through the same
    /// renumbering the edit applied to the queue (see `queue::remap_history`).
    pub shuffle_history: Vec<usize>,
    /// Position of the current track within `shuffle_history`. Stepping back
    /// with Previous moves it left; Next moves it right, replaying the existing
    /// order before drawing a new random track.
    pub shuffle_cursor: usize,
    /// Bumped on every play request; stale downloads check it and bail.
    pub generation: u64,
    /// Consecutive auto-play failures. Lets a queue of unplayable tracks stop
    /// instead of skipping forever; reset on any successful playback or a fresh
    /// user-initiated jump.
    pub failures: u32,
    /// Crossfade overlap in seconds; 0 disables it (a hard cut between tracks).
    pub crossfade: f64,
    /// Generation a crossfade has already been triggered for, so the position
    /// watcher fires at most once per track.
    pub crossfade_armed_for: Option<u64>,
    /// Generation whose crossfade target turned out not to decode. Adding a track
    /// to the queue re-arms the watcher, but not for this one: it would draw the
    /// same broken target, download it again and repeat the error.
    pub crossfade_failed_for: Option<u64>,
    /// Next index drawn ahead of time by a crossfade. Consumed exactly once by
    /// whichever advance happens first — the crossfade commit or a natural
    /// end-of-track — so the (possibly random, under shuffle) pick isn't drawn
    /// twice.
    pub pending_next: Option<usize>,
    /// Whether the pinned pick was *appended* to the shuffle history by the
    /// draw that reserved it (a track not yet played this cycle) rather than
    /// being an older entry the cursor stepped forward onto. Meaningful only
    /// while `pending_next` is set by `nav::reserve_next`;
    /// `nav::release_pending_pick` reads it to undo exactly what the
    /// reservation did when the pin is dropped without playing.
    pub pending_next_appended: bool,
    /// Number of the newest reservation, bumped by `nav::reserve_next`. A
    /// prefetch keeps the number it was started for: a queue edit can drop its
    /// pick and a later tick reserve the *same index* for another track, and
    /// index and generation alone would let the old prefetch act on the new pin.
    pub reservation: u64,
    /// Bumped by every seek. A crossfade commit that sees a newer value knows a
    /// seek landed while the audio thread was decoding the target, so the bar
    /// must show the seek target rather than being reset to zero.
    pub seek_epoch: u64,
    /// Absolute position (seconds) of the newest seek. Written only by
    /// [`crate::commands::playback`]'s seek; read by the crossfade commit only
    /// when `seek_epoch` changed during its acknowledgement wait.
    pub seek_target: f64,
}

impl Default for PlayerCore {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            current: None,
            shuffle: false,
            repeat: RepeatMode::Off,
            state: PlaybackState::Stopped,
            volume: 1.0,
            position: 0.0,
            duration: 0.0,
            source: None,
            shuffle_history: Vec::new(),
            shuffle_cursor: 0,
            generation: 0,
            failures: 0,
            crossfade: 0.0,
            crossfade_armed_for: None,
            crossfade_failed_for: None,
            pending_next: None,
            pending_next_appended: false,
            reservation: 0,
            seek_epoch: 0,
            seek_target: 0.0,
        }
    }
}

/// A track a crossfade prefetch downloaded in full, kept until the overlap
/// window opens. Whichever start comes first takes it from here: the crossfade,
/// or a hard cut (Next, a natural end the window never opened for).
///
/// One slot, because there is only ever one "next" track. Without it the bytes
/// were dropped and the same track was downloaded again a few seconds later,
/// at the very moment the listener is waiting for it to start. A download that is
/// still running is listed too, so that such a start waits for the rest of it
/// instead of beginning again.
#[derive(Default)]
pub struct PrefetchSlot(Prefetch);

#[derive(Default)]
enum Prefetch {
    #[default]
    Empty,
    Loading(String, Arc<Handoff>),
    Ready(String, TrackBytes),
}

/// A whole track and the length its download reported.
pub(crate) type TrackBytes = (Vec<u8>, f64);

/// What [`PrefetchSlot::claim_for`] found.
pub(crate) enum Claim {
    Ready(TrackBytes),
    /// The bytes arrive here when the running prefetch has them. An error means
    /// that it ended without: the caller has to fetch the track itself.
    Loading(oneshot::Receiver<TrackBytes>),
}

/// Where a running prefetch learns that a playback start waits for its bytes.
///
/// Shared by the prefetch and the slot. Whichever lets go last drops the waiting
/// sender with it, so a claim on a prefetch that has ended fails at once.
#[derive(Default)]
pub(crate) struct Handoff(Mutex<Option<oneshot::Sender<TrackBytes>>>);

impl Handoff {
    /// Whether somebody is waiting, which keeps a prefetch running that is no
    /// longer needed for a crossfade.
    pub(crate) fn wanted(&self) -> bool {
        self.0
            .lock_safe()
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    /// Give the bytes to whoever waits for them, or back when nobody does.
    pub(crate) fn deliver(&self, track: TrackBytes) -> Option<TrackBytes> {
        match self.0.lock_safe().take() {
            Some(tx) => tx.send(track).err(),
            None => Some(track),
        }
    }
}

impl PrefetchSlot {
    /// List a download of `track_id` that is starting now.
    pub(crate) fn loading(&mut self, track_id: &str, handoff: &Arc<Handoff>) {
        self.0 = Prefetch::Loading(track_id.to_owned(), Arc::clone(handoff));
    }

    /// Keep `data` for the next start of `track_id`, replacing whatever was
    /// kept before.
    pub(crate) fn keep(&mut self, track_id: &str, data: Vec<u8>, duration: f64) {
        self.0 = Prefetch::Ready(track_id.to_owned(), (data, duration));
    }

    /// The bytes and length of `track_id`, kept or on their way, if that is the
    /// track the slot has. The slot is emptied either way: a start of some *other* track
    /// means the kept one is not what plays next, and holding a whole track in
    /// memory for a "next" that is no longer coming is the one thing this must
    /// not do.
    pub(crate) fn claim_for(&mut self, track_id: &str) -> Option<Claim> {
        match std::mem::take(&mut self.0) {
            Prefetch::Ready(id, track) if id == track_id => Some(Claim::Ready(track)),
            Prefetch::Loading(id, handoff) if id == track_id => {
                let (tx, rx) = oneshot::channel();
                *handoff.0.lock_safe() = Some(tx);
                Some(Claim::Loading(rx))
            }
            _ => None,
        }
    }

    /// [`claim_for`](Self::claim_for) for a caller that cannot wait: only bytes
    /// that are already here.
    pub(crate) fn take_for(&mut self, track_id: &str) -> Option<TrackBytes> {
        match self.claim_for(track_id)? {
            Claim::Ready(track) => Some(track),
            Claim::Loading(_) => None,
        }
    }

    /// Drop whatever is kept (playback stopped: nothing is "next").
    pub(crate) fn clear(&mut self) {
        self.0 = Prefetch::Empty;
    }
}

pub struct PlayerShared {
    pub core: Mutex<PlayerCore>,
    pub audio: Sender<AudioCmd>,
    pub yt: Client,
    pub http: reqwest::Client,
    /// Where the queue snapshot is persisted so the session is restored on the
    /// next launch.
    pub playback_path: std::path::PathBuf,
    /// Background writer for the playback snapshot (keeps disk I/O off the
    /// command/playback threads).
    pub persist: Persister,
    /// Cancellation token for a crossfade that has been handed to the audio
    /// thread but not started yet. The audio thread carries the token it was
    /// sent with and drops the target if this counter moved: a newer command,
    /// queue edit, stop, or an acknowledgement timeout supersedes it. Lock-free
    /// because the audio thread must never take the player lock.
    pub crossfade_epoch: Arc<AtomicU64>,
    /// The snapshot last handed to [`Persister`]. `emit_queue` is a broadcast
    /// that runs after almost every queue mutation *and* from inside the
    /// playback task, so several calls in a row carry an identical snapshot
    /// (notably a track's first play, which emits once for the change and again
    /// after credit enrichment). Comparing against this makes the repeats free
    /// instead of a fresh write burst.
    pub last_session: Mutex<Option<QueueSnapshot>>,
    /// The next track's bytes, from the end of its crossfade prefetch until it
    /// starts; see [`PrefetchSlot`]. Never locked while `core` is wanted
    /// afterwards: it is taken on its own, or as the last thing under `core`.
    pub prefetched: Mutex<PrefetchSlot>,
    /// Signalled by every position tick that applied, which means that something
    /// is playing. A crossfade that waits through a pause sleeps on this.
    pub ticked: Notify,
}

pub fn snapshot(core: &PlayerCore) -> QueueSnapshot {
    QueueSnapshot {
        tracks: core.queue.clone(),
        current: core.current,
        shuffle: core.shuffle,
        repeat: core.repeat,
        source: core.source.clone(),
    }
}

/// Broadcast the current queue/current/mode to the app and persist the session.
///
/// `emit_queue` is the universal "queue/current/mode changed" broadcast, so it's
/// the natural place to persist the session for the next launch. Position isn't
/// part of the snapshot, so progress ticks don't write. Preview mode never
/// persists, so a placeholder queue can't overwrite the user's real restored
/// session.
///
/// Serialization is deferred to the persister's own thread: `snapshot` above
/// clones every track (up to `MAX_FETCH_TRACKS`), and doing the JSON walk on
/// this thread too would put both a large clone and a disk write in the path
/// of every queue mutation.
pub(crate) fn emit_queue(backend: &BackendInner, shared: &PlayerShared) {
    emit_queue_impl(backend, shared, true);
}

/// [`emit_queue`] for broadcasts that cannot move the pinned crossfade target
/// (metadata re-announcement, an append at the end). It persists/broadcasts the
/// same snapshot but leaves `crossfade_epoch` alone, so a crossfade command
/// already handed to the audio thread is not turned into a silent hard cut by an
/// unrelated row update.
pub(crate) fn emit_queue_quiet(backend: &BackendInner, shared: &PlayerShared) {
    emit_queue_impl(backend, shared, false);
}

fn emit_queue_impl(backend: &BackendInner, shared: &PlayerShared, invalidate_crossfade: bool) {
    // A queue/current/mode change that can change which track is next bumps the
    // token so a command already queued on the audio thread drops the target it
    // can no longer justify. Broadcasts that leave the pick alone use the quiet
    // path above.
    if invalidate_crossfade {
        shared.crossfade_epoch.fetch_add(1, Ordering::SeqCst);
    }
    // `last_session` doubles as the ordering lock for this broadcast: it is
    // taken *before* the snapshot and held until the snapshot has been queued
    // for persistence and emitted. Snapshotting under the core lock alone and
    // emitting after releasing it let two threads interleave — A snapshots,
    // B (a queue move on the UI thread) snapshots and emits, A then persists
    // and emits its older snapshot last — leaving the UI and `playback.json` on
    // the pre-move order until the next queue event, with index-based commands
    // hitting the wrong rows in between. Both the persister hand-off and the
    // event send are non-blocking, and nothing takes these two locks in the
    // other order (callers never hold the core lock here: this function takes
    // it itself).
    let mut last_session = shared.last_session.lock_safe();
    let snap = {
        let core = shared.core.lock_safe();
        snapshot(&core)
    };
    if !crate::settings::preview_mode() && session_changed(&mut last_session, &snap) {
        if let Err(e) = shared
            .persist
            .write(shared.playback_path.clone(), snap.clone(), |s| {
                serde_json::to_vec(s).map_err(|e| e.to_string())
            })
        {
            warn!("could not queue the playback snapshot: {e}");
        }
    }
    backend.emit(BackendEvent::Queue(snap));
}

/// Record `snap` as the session to persist, reporting whether it differs from
/// the last one recorded. Pure, so the "skip the redundant write" rule that
/// keeps a track's first play from writing twice is testable on its own.
pub(crate) fn session_changed(last: &mut Option<QueueSnapshot>, snap: &QueueSnapshot) -> bool {
    if last.as_ref() == Some(snap) {
        return false;
    }
    *last = Some(snap.clone());
    true
}

/// Load a queue snapshot persisted by a previous session, if any.
///
/// Best effort by design: the snapshot only restores a stopped queue, so an
/// unreadable or corrupt file means a fresh start rather than an error. The
/// failure is still logged — a silently discarded restored queue is not
/// diagnosable from the field — and the file is left in place (unlike
/// `library.json`/`settings.json`, nothing here is user data worth preserving).
pub fn load_snapshot(path: &std::path::Path) -> Option<QueueSnapshot> {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        // A missing file is the normal first-launch case, not worth a log line.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!("could not read {}: {e}", path.display());
            return None;
        }
    };
    match serde_json::from_str(&data) {
        Ok(snapshot) => Some(snapshot),
        Err(e) => {
            warn!("could not parse {}: {e}", path.display());
            None
        }
    }
}

/// Broadcast a playback-state change and mirror it to the OS media session and
/// Discord Rich Presence.
pub(crate) fn emit_state(backend: &BackendInner, state: PlaybackState) {
    backend.emit(BackendEvent::State(state));
    // Mirror playback state to the OS media session and the Discord Rich
    // Presence. Both handles are no-ops when their integration is unavailable.
    let position = backend.player.core.lock_safe().position;
    backend.media.set_state(state, position);
    backend.discord.set_state(state, position);
}
