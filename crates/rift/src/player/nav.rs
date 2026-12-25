//! Queue navigation: choosing the next/previous index (shuffle-aware) and the
//! play/pause, next, previous, and stop controls that act on those picks.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use rift_types::{PlaybackState, Progress, RepeatMode};
use tracing::debug;

use super::playback::{play_index, start_playback};
use super::state::{emit_state, PlayerCore};
use crate::audio::AudioCmd;
use crate::backend::BackendInner;
use crate::event::BackendEvent;
use crate::util::LockExt;

fn rand_index(len: usize) -> usize {
    (rand::random::<u64>() as usize) % len
}

/// Step the repeat mode Off → All → One → Off, applying it to `core`. Pure so
/// the transition and the crossfade bookkeeping it invalidates are testable.
pub(crate) fn cycle_repeat(core: &mut PlayerCore) -> RepeatMode {
    use RepeatMode::*;
    let next = match core.repeat {
        Off => All,
        All => One,
        One => Off,
    };
    core.repeat = next;
    // A crossfade draws its target shortly before the track's end and pins it in
    // `pending_next`, which the end-of-track path reuses without consulting the
    // repeat mode. Changing modes therefore invalidates the
    // prefetch: under repeat-one it would drag playback onto another track and
    // skip the repeat the user just asked for. Dropping the pick costs a hard cut
    // instead of a crossfade (the same trade the other stale-pick paths make) and
    // un-arms so a fresh one can be drawn under the new mode. The pick itself
    // goes back to the shuffle cycle: it was reserved, not played.
    release_pending_pick(core);
    core.crossfade_armed_for = None;
    next
}

/// Toggle shuffle, re-anchoring the cycle on the current track. Pure so the
/// transition and the crossfade bookkeeping it invalidates are testable; the
/// `toggle_shuffle` command is a lock, this call and a broadcast.
pub(crate) fn toggle_shuffle(core: &mut PlayerCore) {
    core.shuffle = !core.shuffle;
    // Anchor on the playing track either way: it has just played, so it must not
    // be drawn again straight away, and Previous needs a starting point.
    core.shuffle_history = core.current.into_iter().collect();
    core.shuffle_cursor = 0;
    // The same invalidation `cycle_repeat` documents above: a pick drawn under
    // the old mode is pinned in `pending_next`, and the end-of-track path reuses
    // it without consulting the mode — so a shuffled pick would still play after
    // shuffle was switched off, and a queue-order pick after it was switched on.
    // Dropping it costs a hard cut instead of a crossfade (the trade every
    // stale-pick path makes) and un-arms so a fresh target is drawn under the
    // new mode. It also stops the pin outliving the history rewrite above,
    // because a pin the cursor no longer names would put the track that then
    // plays back in the draw pool.
    core.pending_next = None;
    core.crossfade_armed_for = None;
}

/// Re-anchor the shuffle bookkeeping on a direct jump to `index` (a click, a
/// collection start, a resume). The jumped-to track becomes the cursor, but the
/// tracks already played this cycle stay in the history: dropping them would let
/// a track heard a moment ago be drawn again before the cycle is out, and would
/// leave Previous with nothing to walk back through. A track that already played
/// is replayed by moving the cursor rather than appending a duplicate (which
/// would otherwise strand the cursor on a repeat of the same index).
pub(crate) fn seed_shuffle_anchor(core: &mut PlayerCore, index: usize) {
    if let Some(pos) = core.shuffle_history.iter().position(|i| *i == index) {
        core.shuffle_cursor = pos
    } else {
        core.shuffle_history.push(index);
        core.shuffle_cursor = core.shuffle_history.len() - 1;
    }
}

/// Anchor the shuffle cycle on the track playback is about to move to. Every
/// path that makes a new track current — a direct jump, a replayed or drawn
/// pick, a committed crossfade — goes through here, because `pick_next` replays
/// forward from `history[shuffle_cursor]` and `pick_prev` steps back from it: a
/// cursor left naming the *previous* track would put the one that just started
/// back in the draw pool (so Next can redraw it) and make Previous walk back
/// from the wrong place. Normally the entry already exists — the pick was drawn
/// through [`pick_next`], and every command that resets the history also drops
/// any pinned pick — and this only moves the cursor onto it. It is kept as the
/// consumers' own guarantee: whatever rewrites the history underneath a track
/// that is becoming current, that track ends up in the played set. With shuffle
/// off there is no cycle to anchor.
pub(crate) fn anchor_playing(core: &mut PlayerCore, index: usize) {
    if core.shuffle {
        seed_shuffle_anchor(core, index);
    }
}

/// Decide the next queue index and advance the shuffle history. `manual` marks
/// a user-initiated Next (wraps at the end and overrides repeat-one); automatic
/// advancement respects repeat mode.
///
/// Under shuffle: if Previous stepped the cursor back into the history, Next
/// walks forward through that existing order; otherwise a track not yet played
/// this cycle is drawn at random and appended, so every track plays once before
/// any repeats.
pub(crate) fn pick_next(core: &mut PlayerCore, manual: bool) -> Option<usize> {
    draw_next(core, manual).map(|(index, _)| index)
}

/// What a draw did to the shuffle history, so a reservation that is dropped
/// without playing can be undone exactly ([`release_pending_pick`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drawn {
    /// The pinned pick was consumed; its bookkeeping was done when it was
    /// reserved.
    Pinned,
    /// No shuffle bookkeeping changed (queue order, repeat-one).
    Plain,
    /// The cursor stepped forward onto an entry already in the history (Next
    /// after Previous).
    Replayed,
    /// A track not yet played this cycle was appended and the cursor moved
    /// onto it.
    Appended,
}

/// Draw the next track for a crossfade prefetch and pin it in `pending_next`.
///
/// The draw advances the shuffle bookkeeping as if the pick had played — that
/// is what lets the crossfade commit or the natural end reuse it instead of
/// drawing again. Whether it *appended* the pick is recorded, because a pin
/// that is later dropped unplayed has to take an appended entry back out.
pub(crate) fn reserve_next(core: &mut PlayerCore) -> Option<usize> {
    let (next, drawn) = draw_next(core, false)?;
    core.pending_next = Some(next);
    core.reservation = core.reservation.wrapping_add(1);
    // A consumed pin (only if one was already set) keeps the flag its own
    // reservation recorded.
    if drawn != Drawn::Pinned {
        core.pending_next_appended = drawn == Drawn::Appended;
    }
    Some(next)
}

/// Drop the crossfade pin **without playing it**, handing the pick back to the
/// shuffle cycle.
///
/// [`reserve_next`] left the pick in the history with the cursor on it, as if
/// it had played. Merely clearing the pin left that in place: the cycle counted
/// a track that never played (it was not drawn again until the next cycle — a
/// queue edit or a mode change in the last seconds of a song silently dropped a
/// track from the shuffle), and the cursor named a track other than the one
/// playing, so Previous stepped "back" onto the current track.
///
/// The reservation is undone only while it is still exactly in place — the
/// cursor on the pick, the playing track right before it. Then the cursor
/// returns to the playing track, and an entry the reservation appended leaves
/// the history (back into the draw pool); an older entry it merely stepped onto
/// stays, so Next still replays forward into it.
///
/// The watcher is un-armed as well. The pick is reserved well before the overlap
/// starts ([`super::playback::PREFETCH_LEAD`]), so a queue edit in that time has
/// to leave room for a new reservation or the transition would lose its
/// crossfade.
pub(crate) fn release_pending_pick(core: &mut PlayerCore) {
    let Some(pick) = core.pending_next.take() else {
        return;
    };
    core.crossfade_armed_for = None;
    let appended = std::mem::take(&mut core.pending_next_appended);
    if !core.shuffle {
        return;
    }
    let cursor = core.shuffle_cursor;
    let in_place = cursor > 0
        && core.shuffle_history.get(cursor) == Some(&pick)
        && core.shuffle_history.get(cursor - 1).copied() == core.current;
    if !in_place {
        return;
    }
    if appended && cursor + 1 == core.shuffle_history.len() {
        core.shuffle_history.pop();
    }
    core.shuffle_cursor = cursor - 1;
}

/// The draw behind [`pick_next`] and [`reserve_next`].
fn draw_next(core: &mut PlayerCore, manual: bool) -> Option<(usize, Drawn)> {
    let len = core.queue.len();
    let cur = core.current?;
    if len == 0 {
        return None;
    }
    // A crossfade may have already drawn the next track (advancing the shuffle
    // bookkeeping as it did). Honour that pick so it isn't drawn twice.
    if let Some(i) = core.pending_next.take() {
        core.pending_next_appended = false;
        if i < len {
            // Normally the cursor already names the pick — `pick_next` left it on
            // the entry it reserved when it drew it — and this only moves the
            // cursor onto that entry again. It still has to hold if a history
            // rewrite ever leaves a pin behind (every command that rewrites the
            // history drops the pin today), because the consumer owns the
            // invariant: the track handed to playback must be the cycle's current
            // point, or it is missing from the played set and still in the draw
            // pool, so the next Next can redraw it.
            anchor_playing(core, i);
            return Some((i, Drawn::Pinned));
        }
    }
    if !manual && core.repeat == RepeatMode::One {
        return Some((cur, Drawn::Plain));
    }
    if core.shuffle && len > 1 {
        // Previous left the cursor behind the front: replay forward.
        if core.shuffle_cursor + 1 < core.shuffle_history.len() {
            core.shuffle_cursor += 1;
            return Some((core.shuffle_history[core.shuffle_cursor], Drawn::Replayed));
        }
        let pool: Vec<usize> = (0..len)
            .filter(|i| !core.shuffle_history.contains(i))
            .collect();
        let pick = if pool.is_empty() {
            // Every track has played this cycle. Repeat-all rolls into a fresh
            // cycle, keeping the current track out of the running so it isn't
            // repeated back-to-back, and a user-initiated Next wraps the same
            // way (mirroring queue order). Repeat off ends the cycle here, so
            // auto-advance stops exactly as it does in queue order — checking
            // `manual` instead would loop the queue forever and make the repeat
            // setting look ignored whenever shuffle is on.
            if !manual && core.repeat != RepeatMode::All {
                return None;
            }
            // Carry the playing track into the new cycle as its first entry.
            // It has just played, so it has to stay out of the pool for the
            // whole cycle (a back-to-back repeat is what the `fresh` filter
            // below is about), and it has to stay in the history: this draw is
            // usually a crossfade prefetch, i.e. it happens *before* the track
            // ends, and the pinned pick can be dropped without playing (repeat
            // cycling, a queue edit, a skip). A playing track outside the played
            // set is back in the draw pool, so Next could restart it. It also
            // gives Previous the track it came from.
            core.shuffle_history.clear();
            core.shuffle_history.push(cur);
            let fresh: Vec<usize> = (0..len).filter(|i| *i != cur).collect();
            fresh[rand_index(fresh.len())]
        } else {
            pool[rand_index(pool.len())]
        };
        core.shuffle_history.push(pick);
        core.shuffle_cursor = core.shuffle_history.len() - 1;
        return Some((pick, Drawn::Appended));
    }
    let next = if cur + 1 < len {
        cur + 1
    } else if manual || core.repeat == RepeatMode::All {
        0
    } else {
        return None;
    };
    Some((next, Drawn::Plain))
}

/// What a transport request asks for.
///
/// The in-app button and the OS "play/pause" key are a [`Toggle`]; the OS's
/// *discrete* Play and Pause commands (MPRIS `Play`/`Pause`, the SMTC buttons,
/// a headset's ear-detect pause, `playerctl pause`) are idempotent requests for
/// a state, and must not flip a transport that is already there — a `Pause`
/// that arrives while paused would otherwise resume out loud.
///
/// [`Toggle`]: TransportIntent::Toggle
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportIntent {
    /// Flip play/pause (resume a stopped track, cancel an in-flight load).
    Toggle,
    /// Make sure audio is playing; a no-op while playing or loading.
    Play,
    /// Make sure audio is silent; a no-op while paused or stopped.
    Pause,
}

/// The single transport step an intent maps to in a given state. Pure for
/// testing; [`transport`] performs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportStep {
    /// Nothing to do: the transport is already where the intent wants it.
    None,
    /// Pause the playing track.
    Pause,
    /// Resume the paused track.
    Resume,
    /// Start the stopped current track again.
    Replay,
    /// Cancel the in-flight load.
    CancelLoad,
}

/// Decide the step for `intent` in `state`.
pub(crate) fn transport_step(state: PlaybackState, intent: TransportIntent) -> TransportStep {
    use TransportIntent as I;
    match (state, intent) {
        (PlaybackState::Playing, I::Toggle | I::Pause) => TransportStep::Pause,
        (PlaybackState::Playing, I::Play) => TransportStep::None,
        (PlaybackState::Paused, I::Toggle | I::Play) => TransportStep::Resume,
        (PlaybackState::Paused, I::Pause) => TransportStep::None,
        (PlaybackState::Stopped, I::Toggle | I::Play) => TransportStep::Replay,
        (PlaybackState::Stopped, I::Pause) => TransportStep::None,
        // A load is "about to make sound": Toggle and Pause both cancel it,
        // Play lets it finish.
        (PlaybackState::Loading, I::Toggle | I::Pause) => TransportStep::CancelLoad,
        (PlaybackState::Loading, I::Play) => TransportStep::None,
    }
}

/// Toggle play/pause, resume a stopped track, or cancel an in-flight load.
/// The `toggle_play` command and the OS play/pause key.
pub(crate) fn toggle_playback(backend: &Arc<BackendInner>) {
    transport(backend, TransportIntent::Toggle);
}

/// Apply a transport request (see [`TransportIntent`]).
pub(crate) fn transport(backend: &Arc<BackendInner>, intent: TransportIntent) {
    enum Action {
        None,
        Emit(PlaybackState),
        Replay(usize),
        Cancel,
    }
    let action = {
        let mut core = backend.player.core.lock_safe();
        match transport_step(core.state, intent) {
            TransportStep::None => Action::None,
            TransportStep::Pause => {
                let _ = backend.player.audio.send(AudioCmd::Pause);
                core.state = PlaybackState::Paused;
                Action::Emit(PlaybackState::Paused)
            }
            TransportStep::Resume => {
                let _ = backend.player.audio.send(AudioCmd::Resume);
                core.state = PlaybackState::Playing;
                Action::Emit(PlaybackState::Playing)
            }
            TransportStep::Replay => match core.current {
                Some(i) => Action::Replay(i),
                None => Action::None,
            },
            // Cancel an in-flight load: the same cancellation `stop` applies —
            // bumping the generation is what makes the pending fetch discard
            // itself when it lands.
            TransportStep::CancelLoad => {
                cancel_playback(&mut core);
                // Same rule as `stop`: invalidate a queued crossfade command
                // before its `Stop` is processed.
                backend
                    .player
                    .crossfade_epoch
                    .fetch_add(1, Ordering::SeqCst);
                Action::Cancel
            }
        }
    };
    match action {
        Action::Emit(s) => emit_state(backend, s),
        Action::Replay(i) => {
            let _ = play_index(backend, i, None);
        }
        Action::Cancel => {
            let _ = backend.player.audio.send(AudioCmd::Stop);
            emit_state(backend, PlaybackState::Stopped);
        }
        Action::None => {}
    }
}

pub(crate) fn play_next(backend: &Arc<BackendInner>, manual: bool) {
    let next = {
        let mut core = backend.player.core.lock_safe();
        pick_next(&mut core, manual)
    };
    advance_to(backend, next);
}

/// Advance the queue for the audio thread's end-of-track event.
///
/// The event names the play identity of the track that ended. The gate and the
/// pick share one core lock, so a Stop/Pause/Next that landed while the event sat
/// in the channel cannot make this advance the state that replaced the track: a
/// stale `Ended` used to run `play_next` after the user's command, undoing a Stop
/// or skipping a track. The generation gate covers Stop/Next/jumps (all bump it);
/// the `Playing` gate covers Pause, which deliberately does not bump it.
pub(crate) fn play_next_after_ended(backend: &Arc<BackendInner>, play_id: u64) {
    let (outcome, current_generation) = {
        let mut core = backend.player.core.lock_safe();
        let current = core.generation;
        (handle_ended(&mut core, play_id), current)
    };
    match outcome {
        EndedOutcome::Advance(next) => advance_to(backend, next),
        EndedOutcome::PauseAtEnd(duration) => {
            // The end raced a pause: the audio thread has stopped and unloaded,
            // so `Resume` would do nothing and the UI would keep painting a
            // frozen `Playing` bar. Stop honestly at the end; Play/Next recover.
            emit_state(backend, PlaybackState::Stopped);
            backend.emit(BackendEvent::Progress(Progress {
                position: duration,
                duration,
            }));
        }
        EndedOutcome::Ignore => debug!(
            "dropping an end-of-track event from play {play_id}: the current play is \
             {current_generation} (stale generation or no longer playing)"
        ),
    }
}

/// What a matching end-of-track event means.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum EndedOutcome {
    /// Advance to the picked queue index (`None` = stop; the queue ended).
    Advance(Option<usize>),
    /// The end raced a pause. Stop at the end instead of silently resuming a
    /// finished track.
    PauseAtEnd(f64),
    /// A different generation or a transport that is already stopped/loading.
    Ignore,
}

/// Decide the action for an `Ended` event, with the same core lock covering the
/// identity/state check and the pick.
///
/// A `Pause` does not bump the generation (the audio thread stays loaded and
/// paused), so an end that raced the pause arrives with the *current* id while
/// `state == Paused`. Advancing the queue would start the next track while the
/// user asked for silence; ignoring it would leave a silent `Playing` bar that
/// `Resume` cannot revive (the audio thread unloaded on end). Stopping at the
/// end is the only outcome the user can recover from with Play/Next.
pub(super) fn handle_ended(core: &mut PlayerCore, play_id: u64) -> EndedOutcome {
    if core.generation != play_id {
        return EndedOutcome::Ignore;
    }
    match core.state {
        PlaybackState::Playing => EndedOutcome::Advance(pick_next(core, false)),
        PlaybackState::Paused => {
            core.state = PlaybackState::Stopped;
            core.position = core.duration;
            EndedOutcome::PauseAtEnd(core.duration)
        }
        PlaybackState::Stopped | PlaybackState::Loading => EndedOutcome::Ignore,
    }
}

/// Start whatever `next` named, or stop when the queue has no continuation.
fn advance_to(backend: &Arc<BackendInner>, next: Option<usize>) {
    match next {
        Some(i) => start_playback(backend, i),
        None => stop(backend),
    }
}

/// Pick the previous queue index, mirroring [`pick_next`]. Near the start of a
/// track — or at the very front of the shuffle history — this returns the
/// current track to restart it. Under shuffle it steps back through the actual
/// playback history rather than queue order (mutating `shuffle_cursor`), so a
/// following Next replays the track you came from.
pub(crate) fn pick_prev(core: &mut PlayerCore) -> Option<usize> {
    let cur = core.current?;
    // Previous supersedes a prefetched crossfade: the reserved pick goes back
    // to the cycle, which also puts the cursor back on the playing track so the
    // step below starts from the right place.
    release_pending_pick(core);
    // Belt and braces for the one path that leaves the cursor ahead on purpose
    // (a crossfade target that failed to decode stays marked as played): step
    // back from the playing track, not from whatever the cursor names.
    if core.shuffle && core.shuffle_history.get(core.shuffle_cursor) != Some(&cur) {
        if let Some(at) = core.shuffle_history.iter().position(|i| *i == cur) {
            core.shuffle_cursor = at;
        }
    }
    let prev = if core.position > 3.0 {
        cur
    } else if core.shuffle && core.queue.len() > 1 {
        if core.shuffle_cursor > 0 {
            core.shuffle_cursor -= 1;
            core.shuffle_history[core.shuffle_cursor]
        } else {
            cur
        }
    } else if cur > 0 {
        cur - 1
    } else {
        cur
    };
    Some(prev)
}

pub(crate) fn play_prev(backend: &Arc<BackendInner>) {
    let prev = {
        let mut core = backend.player.core.lock_safe();
        pick_prev(&mut core)
    };
    if let Some(i) = prev {
        start_playback(backend, i);
    }
}

/// Cancel playback, superseding anything still in flight: bump the generation
/// so a download/decode request that lands later is discarded instead of
/// starting the track the user just stopped, drop a prefetched crossfade pick,
/// and reset the transport. Pure so the cancellation rule is testable.
pub(crate) fn cancel_playback(core: &mut PlayerCore) {
    // Skip the value reserved by an in-flight crossfade (`generation + 1`), for
    // the same reason `claim_play` advances by two: a cancellation must never
    // hand a new play the id a crossfade already started under.
    core.generation += 2;
    release_pending_pick(core);
    core.crossfade_armed_for = None;
    core.state = PlaybackState::Stopped;
    core.position = 0.0;
}

/// How a seek names its target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SeekTo {
    /// An absolute position in seconds (the in-app seek bar, an OS
    /// "set position").
    Absolute(f64),
    /// An offset in seconds from the current position; negative is backwards
    /// (an OS "seek by" / fast-forward / rewind).
    Relative(f64),
}

/// The position a seek lands on: `to` resolved against the current `position`
/// and clamped into `0.0..=duration`. `None` for NaN means "no seek".
///
/// NaN is ignored rather than mapped to 0.0: jumping to the start on a bad
/// command is worse than not seeking at all, and (unlike volume) there is no
/// persisted value to keep consistent. Infinity clamps into the track's range.
pub(super) fn seek_position(to: SeekTo, position: f64, duration: f64) -> Option<f64> {
    let target = match to {
        SeekTo::Absolute(target) => target,
        SeekTo::Relative(offset) => position + offset,
    };
    (!target.is_nan()).then(|| target.clamp(0.0, duration.max(0.0)))
}

/// Seek the current track.
///
/// No-op unless playback is playing or paused, and a non-finite (`NaN`) target
/// is ignored rather than stored. Emits a [`BackendEvent::Progress`] so the
/// seek bar lands immediately rather than waiting for the next audio-thread
/// tick, and re-syncs the OS media session and Discord, which both extrapolate
/// the position from the last value they were given.
///
/// Shared by the application's `seek` command and the OS media session (a seek
/// bar dragged in the desktop's media widget, `playerctl position`): the
/// session advertises seeking, so the request has to do something.
pub(crate) fn seek(backend: &BackendInner, to: SeekTo) {
    let (progress, pstate, seek_epoch) = {
        let mut core = backend.player.core.lock_safe();
        if core.state != PlaybackState::Playing && core.state != PlaybackState::Paused {
            return;
        }
        // Resolved under the lock, so a relative seek is relative to the
        // position this same critical section replaces.
        let Some(position) = seek_position(to, core.position, core.duration) else {
            // A NaN position would wedge the seek bar and the crossfade arm
            // permanently (every comparison with it is false, so nothing can
            // ever reset it). Do nothing rather than jumping to the start.
            tracing::warn!("ignoring a non-finite seek position");
            return;
        };
        core.position = position;
        // Record the seek for a crossfade that is mid-acknowledgement: the
        // audio thread may apply this seek to the *incoming* track after the
        // crossfade command, so the commit must not reset the bar to zero.
        core.seek_epoch = core.seek_epoch.wrapping_add(1);
        core.seek_target = position;
        // Any seek un-arms the crossfade watcher so the arm is re-evaluated from
        // the new position: a backward seek out of the overlap window has to be
        // able to arm again later. A pick that is already pinned stays pinned
        // (the watcher will not arm a second one while it is), so a seek inside
        // the window does not start a second prefetch.
        core.crossfade_armed_for = None;
        (
            Progress {
                position: core.position,
                duration: core.duration,
            },
            core.state,
            core.seek_epoch,
        )
    };
    // The epoch travels with the seek: position ticks the audio thread measured
    // before it applied this one carry the old epoch and are dropped by the
    // event loop instead of putting the old position back.
    let _ = backend
        .player
        .audio
        .send(AudioCmd::Seek(progress.position, seek_epoch));
    backend.emit(BackendEvent::Progress(progress));
    // Both mirrors show a clock that runs from the last position they were
    // given, so a seek has to be told to them or they keep the old time.
    backend.media.set_state(pstate, progress.position);
    backend.discord.set_state(pstate, progress.position);
}

pub(crate) fn stop(backend: &Arc<BackendInner>) {
    {
        let mut core = backend.player.core.lock_safe();
        cancel_playback(&mut core);
    }
    // A stopped player has no "next" to keep a whole track in memory for.
    backend.player.prefetched.lock_safe().clear();
    // Drop a crossfade command that may already be queued ahead of this Stop;
    // otherwise the audio thread could start it before it gets to the Stop.
    backend
        .player
        .crossfade_epoch
        .fetch_add(1, Ordering::SeqCst);
    let _ = backend.player.audio.send(AudioCmd::Stop);
    emit_state(backend, PlaybackState::Stopped);
}
