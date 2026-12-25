//! Discord Rich Presence: advertises the current track as a "Listening to
//! Rift" status on the user's Discord profile.
//!
//! Mirrors the [`crate::media`] design. The [`rift_discord::Client`] blocks on a
//! local socket and is cheapest to own from a single place, so it lives entirely
//! on a dedicated thread; the player talks to that thread through the cheap,
//! `Send + Sync` [`DiscordHandle`] stored in `AppState`. The thread keeps the
//! last-known track/state and rebuilds the activity on every update, so progress
//! is carried by start/end timestamps rather than per-second ticks.
//!
//! A restarted track (repeat-one, replay) is a special case: its title, artist
//! and artwork are unchanged, so an activity that differs only in `timestamps`
//! may not be treated as new by Discord's client and the displayed timer keeps
//! counting. The thread marks such a restart for a forced refresh and clears the
//! activity before re-posting it, which makes Discord start a fresh activity
//! (and therefore a fresh timer).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rift_discord::{Activity, Assets, Button, Client, Timestamps};
use rift_types::{PlaybackState, Track};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{debug, warn};

/// Shortest spacing between pushes to Discord. Discord only re-renders the
/// displayed activity on an internal ~15s cadence: an update sent *inside* that
/// window is accepted (`evt:null`) but never shown, and — because it becomes the
/// "last received" payload — identical re-sends afterward are deduped, so the
/// presence sticks on the previous song until a genuinely different activity
/// arrives. So we never send inside the window: a rapid switch is held and only
/// the latest snapshot is sent once the window has passed, guaranteeing Discord's
/// first receipt of the new song lands past the cadence and actually renders.
/// The cost is up to this much lag on back-to-back switches — unavoidable, it's
/// Discord's own refresh rate. An isolated switch after a quiet spell still goes
/// out immediately.
const MIN_INTERVAL: Duration = Duration::from_secs(15);

/// Wait before trying again when Discord is closed or closed the connection.
///
/// [`MIN_INTERVAL`] protects updates Discord *received*; here it received
/// nothing, and looking for its socket is cheap, so the presence can come back
/// soon after Discord does.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(5);

/// Poll/coalesce granularity: how often the loop wakes with no new command, to
/// flush a change that was waiting on the interval and to check the heartbeat.
const POLL: Duration = Duration::from_secs(1);

/// Idle re-assert: with nothing changing we still re-send occasionally so a
/// Discord that restarted after the last successful push shows the presence
/// again. (A push that *failed* is retried sooner; see [`Attempt::spacing`].)
/// Kept well above [`MIN_INTERVAL`] so it rarely delays a real change, and long
/// because the re-send is otherwise a no-op (Discord dedups an unchanged
/// activity).
const HEARTBEAT: Duration = Duration::from_secs(60);

/// Gap between clearing and re-posting the presence when the same track starts
/// over.
///
/// Discord's client collapses a clear and a re-set that arrive in the same
/// processing tick: the presence is never actually observed as absent, the new
/// activity looks like a timestamp-only update of the old one, and the displayed
/// elapsed timer keeps counting. A short gap makes the clear a distinct presence
/// update, so the re-set creates a genuinely new activity (and a new timer).
/// The cost is that the presence is briefly absent — well under one Discord
/// render tick — only on a repeat/replay.
const PRESENCE_REFRESH_GAP: Duration = Duration::from_millis(500);

/// Ceiling on a single IPC exchange with Discord.
///
/// Every socket operation runs on a dedicated worker thread that applies this
/// deadline itself; the event loop only ever waits on a channel. The worker's
/// client is not `Send` on every platform (it holds a `File` on Windows), so it
/// cannot be moved into `spawn_blocking`, and an async timeout cannot interrupt
/// a blocking read from the loop's thread.
///
/// On Unix the transport additionally sets its own 1 s read/write timeout
/// (`rift_discord`'s `SOCKET_IO_TIMEOUT`), so a peer that accepts the socket
/// and then goes silent fails as an I/O error and the
/// worker retires normally well before this deadline. This outer deadline still
/// matters for the Windows named pipe — a `std::fs::File` read has no std
/// timeout, and interrupting it needs unsafe Win32 calls this crate forbids —
/// and for a peer that trickles just enough bytes to keep each individual read
/// under its deadline. A request that reaches this deadline abandons its worker
/// (see [`IpcWorker`]), bounded per session by [`MAX_ABANDONED_WORKERS`].
///
/// One request can connect, wait for the handshake's reply and then for the
/// command's (100-200 ms each on a healthy client), so this has to cover two
/// socket deadlines. Waiting this long costs only this thread's own loop:
/// commands queue meanwhile and collapse into one push, and it is still far
/// below [`MIN_INTERVAL`], so no send slot is lost. Quitting does not wait for it.
const IPC_TIMEOUT: Duration = Duration::from_millis(2500);

/// How many abandoned IPC workers may be parked at the same time before the
/// loop stops replacing them.
///
/// Abandoning a worker is the only way out of a blocking read that cannot be
/// interrupted, and each abandonment leaks that worker's thread and socket until
/// its read eventually fails — which a genuinely hung peer never allows. On
/// Windows that is the only defence: the transport is a `std::fs::File` named
/// pipe with no std read timeout, and making the read interruptible would need
/// unsafe Win32 calls, which this crate forbids. Three parked workers — the
/// initial worker and two replacements — absorb a Discord restart or a transient
/// wedge without letting a hung or forged `discord-ipc-N` peer leak one thread +
/// socket per attempt. On Unix the transport's own read/write timeout normally
/// retires the worker with an I/O error instead, so the cap is a backstop there.
///
/// The cap is on workers that are *still parked*, not on stalls ever seen: a
/// parked worker whose read finally ends (Discord quit or restarted, the pipe
/// closed) exits, and its slot comes back. Counting stalls for the whole
/// session turned three unrelated hiccups over a week of uptime into "presence
/// is off until Rift restarts", long after nothing was leaked any more.
const MAX_ABANDONED_WORKERS: u32 = 3;

/// Bookkeeping for the bounded worker-abandonment fallback.
///
/// Split out of the event loop as a small counter so the policy is testable
/// without real sockets. A slot is taken only when a worker is abandoned after
/// [`IPC_TIMEOUT`]; a call that returned normally (a reply, or a clean "socket
/// unusable" error) leaves the budget untouched because that worker exits on
/// its own and holds no socket open. The slot is given back by the abandoned
/// worker's own thread when it ends ([`ParkedSlot`]).
#[derive(Debug, Default)]
struct Abandonments {
    /// Abandoned workers whose thread has not ended yet. Shared with those
    /// threads, which decrement it on their way out.
    parked: Arc<AtomicU32>,
}

impl Abandonments {
    /// How many abandoned workers are still parked.
    fn parked(&self) -> u32 {
        self.parked.load(Ordering::SeqCst)
    }

    /// Whether the loop may spawn a worker for the next request.
    fn may_spawn(&self) -> bool {
        self.parked() < MAX_ABANDONED_WORKERS
    }

    /// Fold one dispatch outcome into the budget; returns whether a replacement
    /// worker may be spawned afterwards.
    ///
    /// `abandoned` must be true only for a worker that missed [`IPC_TIMEOUT`],
    /// and `fate` is that worker's: it is marked so the worker's thread knows to
    /// hand the slot back when it ends. Counting a normal answer would make
    /// ordinary Discord hiccups (it is not running, the pipe broke) spend the
    /// allowance and pause presence for a reason that leaks nothing.
    fn record(&mut self, abandoned: bool, fate: &WorkerFate) -> bool {
        // Marked at most once, so a worker can never give back more than the
        // one slot it took.
        if abandoned && !fate.abandoned.swap(true, Ordering::SeqCst) {
            self.parked.fetch_add(1, Ordering::SeqCst);
        }
        self.may_spawn()
    }

    /// The exit guard for a new worker's thread.
    fn slot_for(&self, fate: &Arc<WorkerFate>) -> ParkedSlot {
        ParkedSlot {
            fate: Arc::clone(fate),
            parked: Arc::clone(&self.parked),
        }
    }
}

/// What the loop decided about one worker, shared with that worker's thread.
#[derive(Debug, Default)]
struct WorkerFate {
    /// Set when the loop abandons the worker after a missed deadline.
    abandoned: AtomicBool,
}

/// Held by a worker thread for its whole life. When the thread ends — its
/// blocking read finally returned and it found its request channel closed — an
/// abandoned worker's slot goes back to [`Abandonments`].
///
/// The loop marks the fate *before* it drops the worker's sender, and the
/// thread only ends once that sender is gone, so the mark is always visible
/// here.
struct ParkedSlot {
    fate: Arc<WorkerFate>,
    parked: Arc<AtomicU32>,
}

impl Drop for ParkedSlot {
    fn drop(&mut self) {
        if self.fate.abandoned.load(Ordering::SeqCst) {
            // Never below zero, whatever happens.
            let _ = self
                .parked
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        }
    }
}

/// Rift's Discord application ID (Developer Portal → General Information). It
/// sets the app name shown as "Listening to Rift" and hosts uploaded art.
///
/// **Forks:** you need your own Discord application for Rich Presence to work.
/// Create one at <https://discord.com/developers/applications>, copy its
/// Application ID here, and upload a logo under Rich Presence → Art Assets
/// (keyed as [`LOGO_ASSET`]) if you want the badge.
const APP_ID: &str = "1504731045847634042";

/// Asset key of a logo uploaded under the app's Rich Presence → Art Assets,
/// shown as a small badge over the cover. Leave empty to show only the cover.
const LOGO_ASSET: &str = "rift_logo";

/// Rich Presence button linking viewers to the project.
const GITHUB_LABEL: &str = "View on GitHub";
const GITHUB_URL: &str = "https://github.com/gage-lodba/Rift";

enum DiscordCmd {
    Track {
        title: String,
        artist: String,
        cover: String,
        duration: f64,
    },
    State {
        state: PlaybackState,
        position: f64,
    },
    /// The authoritative length read from the decoder, which can arrive after
    /// playback started (metadata duration was missing or wrong). Carries the
    /// current position so the elapsed bar anchors correctly.
    Duration {
        duration: f64,
        position: f64,
    },
    Enabled(bool),
    /// Backend shutdown: leave the event loop and close the IPC socket.
    Shutdown,
}

/// Cloneable handle the player uses to update the Discord presence.
#[derive(Clone)]
pub struct DiscordHandle(Option<UnboundedSender<DiscordCmd>>);

impl DiscordHandle {
    pub fn set_track(&self, track: &Track, duration: f64) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(DiscordCmd::Track {
                title: track.title.clone(),
                artist: track.artist.clone(),
                cover: track.cover.clone(),
                duration,
            });
        }
    }

    pub fn set_state(&self, state: PlaybackState, position: f64) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(DiscordCmd::State { state, position });
        }
    }

    pub fn set_duration(&self, duration: f64, position: f64) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(DiscordCmd::Duration { duration, position });
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(DiscordCmd::Enabled(enabled));
        }
    }

    /// Ask the Discord thread to shut down cleanly (closing the IPC socket).
    /// Used by the backend's [`Drop`](crate::RiftBackend) implementation.
    pub(crate) fn shutdown(&self) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(DiscordCmd::Shutdown);
        }
    }
}

pub fn spawn(enabled: bool) -> DiscordHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    match std::thread::Builder::new()
        .name("rift-discord".into())
        .spawn(move || run(rx, enabled))
    {
        Ok(_) => DiscordHandle(Some(tx)),
        Err(e) => {
            warn!("could not spawn discord thread: {e}");
            DiscordHandle(None)
        }
    }
}

/// The last-known now-playing snapshot the thread rebuilds the activity from.
struct Now {
    title: String,
    artist: String,
    cover: String,
    duration: f64,
    state: PlaybackState,
    /// Absolute `(start_ms, end_ms)` for Discord's elapsed/remaining bar, in
    /// Unix time. Computed once when playback (re)anchors — a track change, a
    /// resume, or a seek — and then left alone: Discord animates the bar itself
    /// from these fixed endpoints, so re-asserting the same activity on the
    /// heartbeat must reuse them rather than recompute from a stale position
    /// (which would jerk the bar back a step every [`HEARTBEAT`]). `None`
    /// whenever no bar should show (loading, paused, or unknown duration).
    anchor: Option<(i64, i64)>,
    /// `true` when this snapshot is the *same* track starting over (repeat-one
    /// or a replay), not a new track.
    ///
    /// The presence payload would otherwise be identical to the previous play
    /// except for `timestamps`, which Discord's client does not reliably treat
    /// as a new activity — the displayed timer keeps counting. The next push
    /// clears the activity first so Discord starts a fresh one and re-anchors the
    /// timer at 0:00. Cleared once that push has been accepted.
    forced_refresh: bool,
}

fn run(rx: UnboundedReceiver<DiscordCmd>, enabled: bool) {
    // The IPC client blocks, but the loop needs timers (coalescing + heartbeat),
    // so drive it on a tiny current-thread runtime rather than `blocking_recv`.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            warn!("could not start discord runtime, presence disabled: {e}");
            return;
        }
    };
    rt.block_on(event_loop(rx, enabled));
}

/// Absolute `(start_ms, end_ms)` for Discord's elapsed/remaining bar, or `None`
/// when no bar should show (not playing, or unknown length). Anchored to wall
/// time from the current position so Discord animates the rest itself.
///
/// Rejects non-finite lengths/positions and saturates the arithmetic: this runs
/// on the Discord thread, where a panic would kill Rich Presence for the rest of
/// the session, and the inputs come from decoder/metadata probes that a corrupt
/// stream can make absurd.
fn anchor(state: PlaybackState, duration: f64, position: f64) -> Option<(i64, i64)> {
    if !matches!(state, PlaybackState::Playing) || !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    let position = if position.is_finite() {
        position.max(0.0)
    } else {
        0.0
    };
    let start = unix_millis().saturating_sub((position * 1000.0) as i64);
    Some((start, start.saturating_add((duration * 1000.0) as i64)))
}

/// Apply one command to the retained snapshot. Kept separate so a burst can be
/// drained and folded in before a single push.
///
/// Returns `false` for [`DiscordCmd::Shutdown`]: the caller leaves the loop and
/// closes the IPC socket. Every other command returns `true`.
fn fold(cmd: DiscordCmd, now: &mut Option<Now>, enabled: &mut bool) -> bool {
    match cmd {
        DiscordCmd::Track {
            title,
            artist,
            cover,
            duration,
        } => {
            // Starting the same track again is a replay, not a new track: the
            // activity would be identical except for its timestamps. Mark it so
            // the next Playing push can clear the presence first and make Discord
            // re-create the activity (which is what resets its displayed timer).
            //
            // The Loading state is preserved across the second `Track` command of
            // the same start (the playback code announces the track once before
            // the fetch and again with the decoded duration); only a command that
            // arrives while a *playable* track is shown can be a replay, and a
            // different identity abandons an in-progress restart.
            let same_identity = now.as_ref().is_some_and(|previous| {
                previous.title == title && previous.artist == artist && previous.cover == cover
            });
            let forced_refresh = match now.as_ref() {
                Some(previous) if previous.state == PlaybackState::Loading => {
                    previous.forced_refresh && same_identity
                }
                Some(_) => same_identity,
                None => false,
            };
            *now = Some(Now {
                title,
                artist,
                cover,
                duration,
                // A fresh track starts loading from the top (no bar yet); the
                // following State update flips it to Playing and anchors the bar.
                state: PlaybackState::Loading,
                anchor: None,
                forced_refresh,
            });
        }
        DiscordCmd::State { state, position } => {
            if let Some(n) = now {
                n.state = state;
                // Recomputed on every state change so a resume or seek re-syncs
                // the bar, while heartbeats leave it fixed.
                n.anchor = anchor(state, n.duration, position);
            }
        }
        DiscordCmd::Duration { duration, position } => {
            if let Some(n) = now {
                n.duration = duration;
                // The true length can land after the Playing transition, when
                // the bar was anchored with a zero/placeholder duration (so it
                // didn't show). Re-anchor now that the length is known.
                n.anchor = anchor(n.state, duration, position);
            }
        }
        DiscordCmd::Enabled(on) => *enabled = on,
        DiscordCmd::Shutdown => return false,
    }
    true
}

/// Whether a pending change is due to be pushed, given how long ago the last
/// push went out (`None` = nothing pushed yet), whether anything changed, and the
/// `spacing` the last push asked for ([`Attempt::spacing`]).
///
/// Pure, so the pacing rule — never inside Discord's refresh window, a change is
/// due immediately before the first push, and an idle re-assert on the slower
/// heartbeat — is testable without driving the event loop. Taking the elapsed
/// time (rather than an `Instant`) also means this rule does no `Instant`
/// subtraction of its own, so it cannot underflow on a machine that booted less
/// than [`HEARTBEAT`] ago.
fn push_due(elapsed_since_last_push: Option<Duration>, dirty: bool, spacing: Duration) -> bool {
    match elapsed_since_last_push {
        // Nothing has been sent yet: a change goes out immediately.
        None => dirty,
        Some(elapsed) => (dirty && elapsed >= spacing) || elapsed >= HEARTBEAT,
    }
}

/// What [`apply`] did with the current snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    /// Nothing was sent, so nothing is paced either (a skipped Loading frame must
    /// not consume the send slot).
    Skipped,
    /// Discord took the request.
    Delivered,
    /// Discord did not confirm the request: the snapshot is still pending.
    Failed,
    /// Discord is closed, or closed the connection: still pending too, but
    /// nothing was received, so the retry need not be paced like an update.
    Unreachable,
    /// The request ran into [`IPC_TIMEOUT`] and its worker was abandoned. Left to
    /// the heartbeat, because each such retry can park another thread
    /// ([`MAX_ABANDONED_WORKERS`]).
    Abandoned,
}

impl Attempt {
    /// Whether the pacing clock restarts now.
    fn paces(self) -> bool {
        self != Self::Skipped
    }

    /// Whether the snapshot still has to be sent. A failed one used to count as
    /// sent, which left the profile without a presence until the next heartbeat.
    fn still_pending(self) -> bool {
        matches!(self, Self::Failed | Self::Unreachable)
    }

    /// How long a pending snapshot waits after this attempt.
    fn spacing(self) -> Duration {
        match self {
            Self::Unreachable => RECONNECT_INTERVAL,
            Self::Skipped | Self::Delivered | Self::Failed | Self::Abandoned => MIN_INTERVAL,
        }
    }
}

async fn event_loop(mut rx: UnboundedReceiver<DiscordCmd>, mut enabled: bool) {
    // Every socket operation goes through this worker; see [`IpcWorker`]. Held as
    // an `Option` so a stalled worker can be abandoned and — while the session's
    // budget allows — replaced.
    let mut ipc = None;
    // Budget for abandoned workers. A peer that stalls every replacement must not
    // leak one thread + socket per attempt; while the budget is spent the loop
    // attempts no IPC at all, and it resumes once a parked worker ends (see
    // [`MAX_ABANDONED_WORKERS`]).
    let mut stalls = Abandonments::default();
    // Whether the IPC socket is currently connected. Discord may be closed when
    // Rift starts (or restarted later), so we connect lazily and reconnect on
    // the next push if one fails.
    let mut connected = false;
    let mut now: Option<Now> = None;

    // A change is pending a push; `last_send` gates how soon it can go out.
    let mut dirty = false;
    // `None` means "nothing pushed yet": the first change goes out immediately
    // instead of being held for MIN_INTERVAL. It is not seeded with
    // `Instant::now() - HEARTBEAT`: an `Instant` is a count since boot, so that
    // subtraction underflows (and panics) on a machine that started Rift less
    // than HEARTBEAT after booting.
    let mut last_send: Option<Instant> = None;
    // How long after `last_send` a pending change may go out.
    let mut spacing = MIN_INTERVAL;

    let mut ticker = tokio::time::interval(POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break }; // handle dropped: shut down
                if !fold(cmd, &mut now, &mut enabled) {
                    break; // backend shutdown: close the socket cleanly
                }
                // Fold any commands already queued behind it, so a burst (rapid
                // skips, track+state for one song) collapses into one push of
                // the final state instead of several.
                let mut shutdown = false;
                while let Ok(cmd) = rx.try_recv() {
                    shutdown |= !fold(cmd, &mut now, &mut enabled);
                }
                if shutdown {
                    break;
                }
                dirty = true;
            }
            _ = ticker.tick() => {}
        }

        // Send a pending change once MIN_INTERVAL has passed since the last push
        // (so it never lands inside Discord's refresh window), or re-assert on
        // the slower heartbeat. A push that failed counts as a pending change, so
        // it is retried after the same interval, or after RECONNECT_INTERVAL when
        // Discord was not there to receive it. A change arriving during
        // the window waits here and coalesces to the latest, so back-to-back
        // switches send only the final song, once the window clears. Before the
        // first push (`None`) a change is due immediately.
        let elapsed = last_send.map(|last| last.elapsed());
        if push_due(elapsed, dirty, spacing) {
            // Only advance the interval clock when a push actually went out. A
            // Loading snapshot is skipped (the previous track stays up), so if it
            // reset `last_send` the real Playing push moments later would be held
            // for a whole MIN_INTERVAL — the new song wouldn't show for ~15s.
            let attempt = apply(&mut ipc, &mut connected, &mut stalls, enabled, now.as_mut()).await;
            if attempt.paces() {
                last_send = Some(Instant::now());
                spacing = attempt.spacing();
            }
            dirty = attempt.still_pending();
        }
    }
}

/// Push the current snapshot to Discord, clearing the presence when disabled,
/// stopped, or idle. Connects on demand and drops the connection flag on
/// failure so the next try reconnects. The returned [`Attempt`] tells the caller
/// whether to pace the interval and whether the snapshot still has to go out.
///
/// While the abandonment budget is spent this skips without touching
/// the socket: spawning another worker would only park it on the same hung peer
/// (see [`MAX_ABANDONED_WORKERS`]). It works again as soon as one of the parked
/// workers ends.
async fn apply(
    ipc: &mut Option<IpcWorker>,
    connected: &mut bool,
    stalls: &mut Abandonments,
    enabled: bool,
    now: Option<&mut Now>,
) -> Attempt {
    // Every allowed worker is parked on a hung socket. Keep draining commands
    // in the event loop (so the unbounded channel cannot grow) but spawn nothing
    // until one of them ends and gives its slot back.
    if !stalls.may_spawn() {
        return Attempt::Skipped;
    }
    let state = now.as_deref().map(|n| n.state);
    // While a new track is still loading, leave the current presence untouched
    // rather than push a bar-less entry (the bar is withheld until Playing so it
    // can't run ahead during the buffer). The Playing push that follows replaces
    // it with the real time bar, so a switch reads old-track-with-bar ->
    // new-track-with-bar instead of flashing a barless name in between.
    if enabled && matches!(state, Some(PlaybackState::Loading)) {
        return Attempt::Skipped;
    }
    let show = enabled && matches!(state, Some(PlaybackState::Playing | PlaybackState::Paused));
    if !show {
        if *connected {
            return match dispatch(ipc, stalls, IpcRequest::Clear).await {
                Ok(Ok(_)) => Attempt::Delivered,
                Ok(Err(Unsent::Unanswered)) => Attempt::Failed,
                // The presence went away with the connection. Forgetting the
                // connection ends the retries: with presence off, Rift must not
                // keep knocking just to clear something that is already gone.
                Ok(Err(Unsent::Unreachable)) => {
                    *connected = false;
                    Attempt::Unreachable
                }
                Err(failure) => on_ipc_failure(ipc, connected, stalls, failure),
            };
        }
        return Attempt::Skipped;
    }
    let Some(n) = now else {
        return Attempt::Skipped;
    };

    // A restarted track produces an activity that differs only in its
    // timestamps, which Discord's client does not reliably treat as a new
    // activity: the displayed elapsed timer keeps counting from the previous
    // play. Clear first so the following push creates a genuinely new activity
    // and Discord re-anchors the timer at 0:00. The flag is only cleared once the
    // push has been accepted, so a failed attempt retries the whole refresh.
    if n.forced_refresh {
        debug!("same track restarted; clearing the Discord presence before re-posting");
        if let Err(failure) = dispatch(ipc, stalls, IpcRequest::Clear).await {
            return on_ipc_failure(ipc, connected, stalls, failure);
        }
        // Let Discord process the clear as its own presence state before the new
        // activity arrives; see [`PRESENCE_REFRESH_GAP`].
        tokio::time::sleep(PRESENCE_REFRESH_GAP).await;
    }

    match dispatch(ipc, stalls, IpcRequest::Push(Box::new(build_activity(n)))).await {
        Ok(Ok(reply)) => {
            if reply.get("evt").and_then(|e| e.as_str()) == Some("ERROR") {
                warn!("discord rejected activity: {reply}");
            } else {
                n.forced_refresh = false;
                debug!(
                    "discord push: \"{}\" state={:?} bar={}",
                    n.title,
                    n.state,
                    n.anchor.is_some()
                );
            }
            *connected = true;
            Attempt::Delivered
        }
        // The worker ran the request but the socket was unusable (Discord not
        // running, or the pipe broke). Reconnect on the next paced attempt.
        Ok(Err(unsent)) => {
            *connected = false;
            match unsent {
                Unsent::Unreachable => Attempt::Unreachable,
                Unsent::Unanswered => Attempt::Failed,
            }
        }
        // A timed-out call abandons its worker; `on_ipc_failure` takes one slot
        // of the budget (returned when that worker ends) and `dispatch` spawns
        // the replacement lazily on the next paced attempt.
        Err(failure) => on_ipc_failure(ipc, connected, stalls, failure),
    }
}

/// Fold a failed dispatch into the event loop's state and the abandonment budget.
///
/// The worker is always dropped here: a stalled one is parked on a blocking read
/// and cannot be reused, and a gone one has nothing to reuse. Only a stall takes
/// a slot (see [`Abandonments::record`]), and it is marked on the worker's fate
/// *before* the worker — and with it the thread's request channel — is dropped,
/// which is what lets the thread give the slot back when it ends. The "paused"
/// line is logged when the cap is reached; [`apply`] then stops dispatching
/// until a parked worker ends. Returns how [`apply`] reports the attempt.
fn on_ipc_failure(
    ipc: &mut Option<IpcWorker>,
    connected: &mut bool,
    stalls: &mut Abandonments,
    failure: IpcFailure,
) -> Attempt {
    let worker = ipc.take();
    *connected = false;
    let stalled = failure.is_stalled();
    let may_spawn = match &worker {
        Some(worker) => stalls.record(stalled, &worker.fate),
        None => stalls.may_spawn(),
    };
    drop(worker);
    if !may_spawn {
        warn!(
            "{} discord ipc workers are stalled; Discord presence is paused until one of \
             them ends (restarting Discord ends them)",
            MAX_ABANDONED_WORKERS
        );
    } else if stalled {
        warn!(
            "discord ipc stalled ({}); the next update starts a fresh worker",
            failure.message()
        );
    } else {
        warn!(
            "discord ipc worker unavailable ({}); retrying on a later update",
            failure.message()
        );
    }
    if stalled {
        Attempt::Abandoned
    } else {
        Attempt::Failed
    }
}

/// Run one request on the worker, spawning a replacement first if the previous
/// one was abandoned. Spawning is lazy because a replacement is only needed once
/// there is a request to run (and the loop paces those).
async fn dispatch(
    ipc: &mut Option<IpcWorker>,
    stalls: &Abandonments,
    req: IpcRequest,
) -> Result<Reply, IpcFailure> {
    let worker = ipc.get_or_insert_with(|| IpcWorker::spawn(stalls));
    worker.call(req).await
}

/// Why a dispatch produced no reply from its worker.
///
/// The distinction decides whether the session's abandonment budget is spent: a
/// timed-out call leaves its worker parked on a blocking socket read (one leaked
/// thread + socket), while a worker that is already gone leaked nothing and can
/// simply be respawned on a later update.
enum IpcFailure {
    /// The call reached a worker that did not answer within [`IPC_TIMEOUT`]; the
    /// worker must be abandoned.
    Stalled(String),
    /// The worker thread was never spawned, has exited, or dropped the request.
    Gone(String),
}

impl IpcFailure {
    /// Whether this failure abandons a worker that is still parked on a read.
    fn is_stalled(&self) -> bool {
        matches!(self, Self::Stalled(_))
    }

    /// The human-readable cause, for the worker log line.
    fn message(&self) -> &str {
        match self {
            Self::Stalled(message) | Self::Gone(message) => message,
        }
    }
}

/// What the worker sends back: Discord's reply frame, or why there is none.
type Reply = Result<serde_json::Value, Unsent>;

/// Why a request that ran on the worker got no reply. The client has closed its
/// socket either way, so the next request reconnects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unsent {
    /// Discord is not running, or it closed the connection.
    Unreachable,
    /// Anything else, such as a missed deadline: Discord may have received the
    /// request.
    Unanswered,
}

impl From<&rift_discord::Error> for Unsent {
    fn from(error: &rift_discord::Error) -> Self {
        if error.is_disconnected() {
            Self::Unreachable
        } else {
            Self::Unanswered
        }
    }
}

/// One socket operation for the IPC worker. Carries its own reply channel so the
/// worker never needs a second queue.
enum IpcRequest {
    /// Post `activity`, then read Discord's reply frame. The reply is that
    /// frame, or an [`Unsent`] when Discord sent nothing.
    ///
    /// The activity is owned rather than borrowed so it can cross to the
    /// worker's `'static` thread; boxed because the other variant is tiny.
    Push(Box<Activity>),
    /// Clear the presence, then read and discard the reply frame.
    Clear,
}

/// Owns the IPC socket on its own thread and answers requests.
///
/// The IPC client is not `Send` on every platform (it holds a `File` on Windows)
/// and its reads can outlive any caller-side deadline, so it cannot live in
/// `spawn_blocking` and an async timeout cannot interrupt it from the loop's
/// thread. Isolating it here is what keeps the event loop responsive: a wedged
/// socket stalls only this worker, not command coalescing, the heartbeat, or the
/// command channel.
///
/// Each request is answered or hits [`IPC_TIMEOUT`]. A worker that misses that
/// deadline is **abandoned** rather than awaited — its thread may stay parked on
/// the blocking read (there is no safe way to interrupt it: closing the handle
/// underneath a read is the one thing that would be worse than a leak), so
/// `IpcWorker::call` drops it and the next call spawns a fresh worker with a
/// fresh socket. On Unix the transport's own 1 s socket timeout normally makes
/// a stalled read return as an I/O error first, so the worker closes its socket
/// and keeps serving requests instead of being abandoned; abandonment is the
/// Windows-pipe and slow-drip backstop. Because a peer that stalls every
/// replacement would otherwise leak one parked thread + socket per attempt,
/// abandonment is capped by [`MAX_ABANDONED_WORKERS`] parked workers at a time:
/// at the cap the loop stops spawning replacements, and it resumes when one of
/// the parked threads ends and returns its slot.
struct IpcWorker {
    tx: UnboundedSender<(IpcRequest, tokio::sync::oneshot::Sender<Reply>)>,
    /// Marked by the loop if it abandons this worker; read by the worker's
    /// thread when it ends.
    fate: Arc<WorkerFate>,
}

impl IpcWorker {
    /// Spawn a worker with a fresh, unconnected client.
    ///
    /// A failed thread spawn is logged rather than panicked: the worker's request
    /// channel is then already disconnected, so the next push takes the ordinary
    /// "IPC unavailable" path (warn + retry later) — the same degradation as
    /// Discord not running.
    fn spawn(stalls: &Abandonments) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let fate = Arc::new(WorkerFate::default());
        // Moved into the thread and dropped when it ends, however it ends. If
        // the thread never starts the closure is dropped right here, with the
        // fate unmarked, so nothing is given back that was never taken.
        let slot = stalls.slot_for(&fate);
        if let Err(e) = std::thread::Builder::new()
            .name("rift-discord-ipc".into())
            .spawn(move || {
                let _slot = slot;
                serve(rx);
            })
        {
            warn!("could not spawn the discord ipc thread; presence unavailable: {e}");
        }
        Self { tx, fate }
    }

    /// Run one request, bounded by [`IPC_TIMEOUT`].
    async fn call(&self, req: IpcRequest) -> Result<Reply, IpcFailure> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send((req, reply_tx))
            .map_err(|_| IpcFailure::Gone("the worker thread is gone".to_owned()))?;
        match tokio::time::timeout(IPC_TIMEOUT, reply_rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(IpcFailure::Gone(
                "the worker dropped the request".to_owned(),
            )),
            Err(_) => Err(IpcFailure::Stalled(format!(
                "timed out after {}ms",
                IPC_TIMEOUT.as_millis()
            ))),
        }
    }
}

/// The worker's thread body: connect lazily, run requests until the loop drops
/// its sender (app shutdown), then close the socket.
fn serve(mut rx: UnboundedReceiver<(IpcRequest, tokio::sync::oneshot::Sender<Reply>)>) {
    let mut client = Client::new(APP_ID);
    let mut connected = false;
    while let Some((req, reply)) = rx.blocking_recv() {
        // A dropped receiver means `call` already timed out and abandoned us.
        let _ = reply.send(run_request(&mut client, &mut connected, req));
    }
    if connected {
        client.close();
    }
}

/// Execute one request against the socket. An `Err` means the socket is not
/// usable, which the loop treats as "retry later". The error itself is logged
/// here and only its kind is returned ([`Unsent`]), because all the loop needs
/// to know is how soon it may retry.
fn run_request(client: &mut Client, connected: &mut bool, req: IpcRequest) -> Reply {
    if !*connected {
        if let Err(e) = client.connect() {
            debug!("discord not available: {e}");
            return Err(Unsent::from(&e));
        }
        debug!("discord connected");
        *connected = true;
    }

    // Both requests send the `SET_ACTIVITY` command and read Discord's reply
    // inside the client. The reply is read (rather than left in the pipe) so a
    // backed-up buffer cannot stall Discord's processing of our updates; an
    // `evt: "ERROR"` reply is returned as-is for the caller to log, while an I/O
    // error means the socket should be considered dead.
    let reply = match &req {
        IpcRequest::Push(activity) => client.set_activity(activity),
        IpcRequest::Clear => client.clear_activity(),
    };
    match reply {
        Ok(value) => Ok(value),
        Err(e) => {
            warn!("discord request failed, reconnecting on the next try: {e}");
            *connected = false;
            client.close();
            Err(Unsent::from(&e))
        }
    }
}

/// Discord's bounds for an activity's `details`/`state` lines, in characters.
const PRESENCE_LINE_MIN: usize = 2;
const PRESENCE_LINE_MAX: usize = 128;

/// Fit one presence text line into Discord's accepted length.
///
/// `None` for a blank line (the field is then left out, which Discord accepts).
/// A single character — a track really titled "7" — is padded to the minimum
/// rather than dropped, and an over-long line is cut on a character boundary
/// with an ellipsis.
fn presence_line(text: &str) -> Option<String> {
    let text = text.trim();
    let count = text.chars().count();
    if count == 0 {
        return None;
    }
    if count < PRESENCE_LINE_MIN {
        return Some(format!("{text:<PRESENCE_LINE_MIN$}"));
    }
    if count <= PRESENCE_LINE_MAX {
        return Some(text.to_owned());
    }
    let mut cut: String = text.chars().take(PRESENCE_LINE_MAX - 1).collect();
    cut.push('\u{2026}');
    Some(cut)
}

/// Build the Rich Presence activity for the current snapshot.
///
/// Field choices mirror the old third-party model exactly: the cover is the
/// large image, Rift's uploaded logo is the small image, and a `(start, end)`
/// pair drives Discord's elapsed/remaining bar.
fn build_activity(n: &Now) -> Activity {
    let mut assets = Assets::new();
    let mut has_assets = false;
    if !n.cover.is_empty() {
        assets = assets.large_image(n.cover.as_str());
        has_assets = true;
    }
    // `const_is_empty` is right that this is always true as the constant stands,
    // and the check stays anyway: `LOGO_ASSET` is the documented hook for a fork
    // with no uploaded badge (see its declaration), so clearing it must drop the
    // small image rather than request an asset that does not exist. Allowing the
    // lint here is more honest than deleting the branch that makes that work.
    #[allow(clippy::const_is_empty)]
    if !LOGO_ASSET.is_empty() {
        assets = assets.small_image(LOGO_ASSET).small_text("Rift");
        has_assets = true;
    }

    // Discord validates both text lines (2..=128 characters) and rejects the
    // whole activity when either is out of range, leaving the previous song on
    // the profile. Fit them instead; a line with nothing to say is omitted.
    let mut activity = Activity::listening().buttons(vec![Button::new(GITHUB_LABEL, GITHUB_URL)]);
    if let Some(details) = presence_line(&n.title) {
        activity = activity.details(details);
    }
    if let Some(state) = presence_line(&n.artist) {
        activity = activity.state(state);
    }
    if has_assets {
        activity = activity.assets(assets);
    }

    // A start+end pair renders Discord's elapsed/remaining time bar. The
    // endpoints are anchored once per state change (see [`Now::anchor`]) so
    // heartbeat re-asserts keep the exact same bar.
    if let Some((start, end)) = n.anchor {
        activity = activity.timestamps(Timestamps::start_end(start, end));
    }
    activity
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        anchor, apply, build_activity, fold, presence_line, push_due, unix_millis, Abandonments,
        Attempt, DiscordCmd, IpcRequest, IpcWorker, Now, Reply, Unsent, WorkerFate, HEARTBEAT,
        MAX_ABANDONED_WORKERS, MIN_INTERVAL, PRESENCE_LINE_MAX,
    };
    use rift_types::PlaybackState;
    use std::sync::Arc;

    /// A `Track` command with just the identity fields the presence cares about.
    fn track_command(title: &str, artist: &str, cover: &str) -> DiscordCmd {
        DiscordCmd::Track {
            title: title.to_owned(),
            artist: artist.to_owned(),
            cover: cover.to_owned(),
            duration: 200.0,
        }
    }

    /// The state command the player sends once a track is actually decoding.
    fn playing() -> DiscordCmd {
        DiscordCmd::State {
            state: PlaybackState::Playing,
            position: 0.0,
        }
    }

    /// The Discord pacing rule: a change after a quiet spell goes out at once, a
    /// change inside Discord's refresh window is held, and an idle period
    /// re-asserts on the heartbeat. `None` (nothing pushed yet) sends the first
    /// change immediately instead of subtracting a heartbeat from
    /// `Instant::now()`, which would panic on a machine that booted less than a
    /// minute ago.
    #[test]
    fn changes_are_paced_outside_the_discord_refresh_window() {
        use std::time::Duration;

        assert!(
            push_due(None, true, MIN_INTERVAL),
            "the first change is due immediately"
        );
        assert!(
            !push_due(None, false, MIN_INTERVAL),
            "nothing to push without a change"
        );
        assert!(
            !push_due(Some(Duration::ZERO), true, MIN_INTERVAL),
            "inside the window"
        );
        assert!(
            !push_due(
                Some(MIN_INTERVAL - Duration::from_secs(1)),
                true,
                MIN_INTERVAL
            ),
            "still inside the window"
        );
        assert!(
            push_due(Some(MIN_INTERVAL), true, MIN_INTERVAL),
            "the window has passed"
        );
        assert!(
            !push_due(Some(MIN_INTERVAL), false, MIN_INTERVAL),
            "no change, no push"
        );
        assert!(
            push_due(Some(HEARTBEAT), false, MIN_INTERVAL),
            "an idle heartbeat re-asserts the presence"
        );
    }

    /// A worker without a socket that gives every request the same reply.
    fn scripted_worker(reply: Reply) -> IpcWorker {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            while let Some((_request, answer)) = rx.blocking_recv() {
                let answer: tokio::sync::oneshot::Sender<_> = answer;
                let _ = answer.send(reply.clone());
            }
        });
        IpcWorker {
            tx,
            fate: Arc::new(WorkerFate::default()),
        }
    }

    /// A first push connects, shakes hands and posts, so it legitimately takes
    /// several replies' worth of time. A worker that is merely slow must not be
    /// abandoned.
    #[tokio::test]
    async fn a_slow_worker_is_waited_for() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            while let Some((_request, answer)) = rx.blocking_recv() {
                let answer: tokio::sync::oneshot::Sender<_> = answer;
                std::thread::sleep(std::time::Duration::from_millis(800));
                let _ = answer.send(Ok(serde_json::json!({ "evt": null })));
            }
        });
        let worker = IpcWorker {
            tx,
            fate: Arc::new(WorkerFate::default()),
        };
        assert!(matches!(worker.call(IpcRequest::Clear).await, Ok(Ok(_))));
    }

    /// The reported warning: Discord did not answer one update, and the presence
    /// stayed away for a whole heartbeat. A failed update stays pending and goes
    /// out again: soon if Discord was not there to receive it, and only after the
    /// refresh window if it may have been. A delivered one does not.
    #[tokio::test]
    async fn a_failed_push_is_retried_without_waiting_for_the_heartbeat() {
        use std::time::Duration;

        let mut now = None;
        let mut enabled = true;
        fold(track_command("Song", "Artist", ""), &mut now, &mut enabled);
        fold(playing(), &mut now, &mut enabled);

        // The reply, how it counts, and whether it is retried after 5 s / 15 s.
        for (reply, expected, soon, later) in [
            (Err(Unsent::Unreachable), Attempt::Unreachable, true, true),
            (Err(Unsent::Unanswered), Attempt::Failed, false, true),
            (
                Ok(serde_json::json!({ "evt": null })),
                Attempt::Delivered,
                false,
                false,
            ),
        ] {
            // Showing the presence, then clearing it.
            for enabled in [true, false] {
                let mut ipc = Some(scripted_worker(reply.clone()));
                let mut connected = true;
                let mut stalls = Abandonments::default();
                let attempt =
                    apply(&mut ipc, &mut connected, &mut stalls, enabled, now.as_mut()).await;
                assert_eq!(attempt, expected, "enabled: {enabled}");
                assert!(attempt.paces(), "never two sends inside the interval");
                for (seconds, due) in [(4, false), (5, soon), (14, soon), (15, later)] {
                    assert_eq!(
                        push_due(
                            Some(Duration::from_secs(seconds)),
                            attempt.still_pending(),
                            attempt.spacing()
                        ),
                        due,
                        "{attempt:?} after {seconds} s"
                    );
                }
            }
        }

        // With presence off, a dropped connection leaves nothing to clear: one
        // attempt finds that out, and the next does not reconnect.
        let mut ipc = Some(scripted_worker(Err(Unsent::Unreachable)));
        let mut connected = true;
        let mut stalls = Abandonments::default();
        for expected in [Attempt::Unreachable, Attempt::Skipped] {
            let attempt = apply(&mut ipc, &mut connected, &mut stalls, false, now.as_mut()).await;
            assert_eq!(attempt, expected);
        }

        // An abandoned worker may still be parked: that retry waits.
        assert!(!push_due(
            Some(MIN_INTERVAL),
            Attempt::Abandoned.still_pending(),
            Attempt::Abandoned.spacing()
        ));
        assert!(push_due(
            Some(HEARTBEAT),
            Attempt::Abandoned.still_pending(),
            Attempt::Abandoned.spacing()
        ));
    }

    /// The bounded fallback for a socket read that cannot be interrupted: only an
    /// abandoned worker spends one of the session's replacements, a call that
    /// returned normally spends nothing, and once the cap is reached no
    /// replacement is spawned (so a hung or forged `discord-ipc-N` peer cannot
    /// leak one parked thread + socket per attempt for the rest of the session).
    #[test]
    fn stalled_ipc_workers_are_abandoned_only_up_to_the_cap() {
        let mut stalls = Abandonments::default();
        let fate = || Arc::new(WorkerFate::default());

        // A reply — or a clean "socket unusable" error — lets the worker retire
        // on its own, so neither may consume the abandonment budget.
        for _ in 0..16 {
            assert!(
                stalls.record(false, &fate()),
                "an answered call must never exhaust the budget"
            );
        }
        assert_eq!(stalls.parked(), 0, "successes must not spend the budget");
        assert!(stalls.may_spawn());

        // Each abandoned worker is counted, and replacements stay allowed while
        // under the cap. Guard the loop against a cap that was removed or raised
        // to a huge value so the test fails fast instead of iterating forever.
        assert!(
            (1..=16).contains(&MAX_ABANDONED_WORKERS),
            "the abandonment cap must stay small, not {MAX_ABANDONED_WORKERS}"
        );
        let mut parked_workers = Vec::new();
        for expected in 1..MAX_ABANDONED_WORKERS {
            let worker = fate();
            assert!(
                stalls.record(true, &worker),
                "replacement {expected} is allowed while under the cap"
            );
            assert_eq!(stalls.parked(), expected, "each abandonment is counted");
            parked_workers.push(stalls.slot_for(&worker));
        }
        // The cap-th abandonment is the last one: that worker had already been
        // spawned, but no replacement may follow it.
        let last = fate();
        assert!(
            !stalls.record(true, &last),
            "the cap must stop replacements after {MAX_ABANDONED_WORKERS} abandoned workers"
        );
        parked_workers.push(stalls.slot_for(&last));
        assert_eq!(stalls.parked(), MAX_ABANDONED_WORKERS);
        assert!(!stalls.may_spawn(), "no worker may be spawned at the cap");
        assert!(
            !stalls.record(false, &fate()),
            "a spent budget is not refunded by a later answered call"
        );
        // Marking the same worker twice still takes only its one slot.
        assert!(!stalls.record(true, &last));
        assert_eq!(stalls.parked(), MAX_ABANDONED_WORKERS);

        // What does refund it: a parked worker's thread ending. (Discord quit or
        // restarted, so the read it was stuck on finally failed.)
        drop(parked_workers.pop());
        assert_eq!(stalls.parked(), MAX_ABANDONED_WORKERS - 1);
        assert!(
            stalls.may_spawn(),
            "presence resumes once a parked worker has ended"
        );
        drop(parked_workers);
        assert_eq!(stalls.parked(), 0);
    }

    /// A worker that was never abandoned gives nothing back when its thread
    /// ends, and the count cannot go below zero.
    #[test]
    fn an_ordinary_worker_exit_does_not_touch_the_stall_budget() {
        let mut stalls = Abandonments::default();
        let stalled = Arc::new(WorkerFate::default());
        assert!(stalls.record(true, &stalled));
        assert_eq!(stalls.parked(), 1);

        // A healthy worker's thread ends (app shutdown, or it was replaced
        // after a clean failure): the stalled worker's slot is still taken.
        let healthy = Arc::new(WorkerFate::default());
        drop(stalls.slot_for(&healthy));
        assert_eq!(stalls.parked(), 1);

        // The exit runs on the worker's own thread in production.
        let slot = stalls.slot_for(&stalled);
        std::thread::spawn(move || drop(slot))
            .join()
            .expect("the worker thread");
        assert_eq!(stalls.parked(), 0);

        // A second guard for the same fate cannot take the count negative.
        drop(stalls.slot_for(&stalled));
        assert_eq!(stalls.parked(), 0);
    }

    /// The elapsed/remaining bar: it is shown only while playing a known length
    /// and anchored from the current position. A corrupt probe (non-finite
    /// length) must hide the bar rather than panic the Discord thread.
    #[test]
    fn the_time_bar_is_anchored_only_for_a_playing_known_length() {
        let before = unix_millis();
        let (start, end) = anchor(PlaybackState::Playing, 200.0, 50.0).expect("a bar is shown");
        assert_eq!(end - start, 200_000, "the bar spans the track length");
        let anchored_at = before - 50_000;
        assert!(
            (start - anchored_at).abs() < 5_000,
            "start {start} must be anchored 50s in the past (expected ~{anchored_at})"
        );

        for state in [
            PlaybackState::Paused,
            PlaybackState::Loading,
            PlaybackState::Stopped,
        ] {
            assert_eq!(anchor(state, 200.0, 50.0), None, "no bar while {state:?}");
        }
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                anchor(PlaybackState::Playing, bad, 0.0),
                None,
                "no bar for length {bad}"
            );
        }
    }

    /// An absurd position/length (a broken container can report them) must
    /// saturate instead of overflowing i64 — the arithmetic runs on the Discord
    /// thread, where a panic would end Rich Presence for the session.
    #[test]
    fn an_absurd_position_or_length_cannot_overflow_the_bar() {
        // A huge length saturates the end timestamp rather than panicking.
        assert!(anchor(PlaybackState::Playing, f64::MAX, 0.0).is_some());
        // A huge position saturates the start timestamp rather than panicking.
        assert!(anchor(PlaybackState::Playing, 100.0, f64::MAX).is_some());
        // A non-finite position is sanitized to "at the start".
        let before = unix_millis();
        let (start, end) = anchor(PlaybackState::Playing, 100.0, f64::NAN).expect("a bar is shown");
        assert!((start - before).abs() < 5_000);
        assert_eq!(end - start, 100_000);
    }

    /// A replay has the same title/artist/artwork as the play that just ended,
    /// so it must be flagged for a forced refresh: an activity that differs only
    /// in timestamps leaves Discord's displayed timer counting from the previous
    /// play instead of restarting at 0:00.
    #[test]
    fn a_restarted_track_forces_a_fresh_presence() {
        let mut now = None;
        let mut enabled = true;

        fold(
            track_command("Song", "Artist", "cover"),
            &mut now,
            &mut enabled,
        );
        fold(playing(), &mut now, &mut enabled);
        assert!(
            !now.as_ref().expect("a track").forced_refresh,
            "the first play is not a restart"
        );

        // The player announces a track twice: once before fetching and once
        // with the decoded duration. Both belong to the same (restarting) play.
        fold(
            track_command("Song", "Artist", "cover"),
            &mut now,
            &mut enabled,
        );
        assert!(
            now.as_ref().expect("a track").forced_refresh,
            "the restart is detected on the first announcement"
        );
        fold(
            DiscordCmd::State {
                state: PlaybackState::Loading,
                position: 0.0,
            },
            &mut now,
            &mut enabled,
        );
        fold(
            track_command("Song", "Artist", "cover"),
            &mut now,
            &mut enabled,
        );
        assert!(
            now.as_ref().expect("a track").forced_refresh,
            "the second announcement of the same play keeps the refresh flag"
        );
        fold(playing(), &mut now, &mut enabled);
        assert!(
            now.as_ref().expect("a track").forced_refresh,
            "the flag survives until the Playing push has been accepted"
        );
    }

    /// A different track is a genuinely different activity (details/state/art
    /// change), so it needs no forced refresh.
    #[test]
    fn a_different_track_does_not_force_a_presence_refresh() {
        let mut now = None;
        let mut enabled = true;

        fold(
            track_command("Song", "Artist", "cover"),
            &mut now,
            &mut enabled,
        );
        fold(playing(), &mut now, &mut enabled);
        fold(
            track_command("Song", "Artist", "cover"),
            &mut now,
            &mut enabled,
        );
        fold(
            DiscordCmd::State {
                state: PlaybackState::Loading,
                position: 0.0,
            },
            &mut now,
            &mut enabled,
        );
        fold(
            track_command("Another Song", "Artist", "cover"),
            &mut now,
            &mut enabled,
        );
        assert!(
            !now.as_ref().expect("a track").forced_refresh,
            "a changed identity is a new activity, not a restart"
        );
    }

    /// Discord rejects an activity whose text lines are outside 2..=128
    /// characters, so every line is fitted and a blank one is left out.
    #[test]
    fn presence_lines_are_fitted_to_discords_limits() {
        assert_eq!(presence_line(""), None);
        assert_eq!(presence_line("   "), None);
        assert_eq!(presence_line("7").as_deref(), Some("7 "));
        assert_eq!(presence_line("OK").as_deref(), Some("OK"));
        let exact = "é".repeat(PRESENCE_LINE_MAX);
        assert_eq!(presence_line(&exact).as_deref(), Some(exact.as_str()));
        let long = "é".repeat(PRESENCE_LINE_MAX + 40);
        let cut = presence_line(&long).expect("a long line is kept, shortened");
        assert_eq!(cut.chars().count(), PRESENCE_LINE_MAX);
        assert!(cut.ends_with('\u{2026}'));

        // A row with no artist omits `state` instead of sending "".
        let now = Now {
            title: "7".into(),
            artist: String::new(),
            cover: String::new(),
            duration: 0.0,
            state: PlaybackState::Playing,
            anchor: None,
            forced_refresh: false,
        };
        let value = serde_json::to_value(build_activity(&now)).expect("activity serializes");
        assert_eq!(value["details"], "7 ");
        assert!(value.get("state").is_none(), "{value}");
    }

    /// The activity maps the snapshot fields exactly as before: title to
    /// `details`, artist to `state`, cover to the large image, and the anchored
    /// pair to the time-bar timestamps.
    #[test]
    fn the_presence_payload_matches_the_track_and_anchor() {
        let now = Now {
            title: "Song".into(),
            artist: "Artist".into(),
            cover: "https://example.test/cover.jpg".into(),
            duration: 200.0,
            state: PlaybackState::Playing,
            anchor: Some((1_700_000_000_000, 1_700_000_200_000)),
            forced_refresh: false,
        };
        let value = serde_json::to_value(build_activity(&now)).expect("activity serializes");
        assert_eq!(value["type"], 2, "Listening is activity type 2");
        assert_eq!(value["details"], "Song");
        assert_eq!(value["state"], "Artist");
        assert_eq!(
            value["assets"]["large_image"],
            "https://example.test/cover.jpg"
        );
        assert_eq!(
            value["timestamps"],
            serde_json::json!({ "start": 1_700_000_000_000_i64, "end": 1_700_000_200_000_i64 })
        );

        let paused = Now {
            state: PlaybackState::Paused,
            anchor: None,
            ..now
        };
        let paused = serde_json::to_value(build_activity(&paused)).expect("serializes");
        assert!(
            paused.get("timestamps").is_none(),
            "no bar without an anchor: {paused}"
        );
    }
}
