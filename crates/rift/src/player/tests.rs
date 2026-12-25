//! Unit tests for the pure navigation and queue-mutation logic.

use rift_types::{PlaybackState, QueueSnapshot, RepeatMode, Track};

use super::events::{audio_event_applies, AudioEventKind};
use super::nav::{
    cancel_playback, cycle_repeat, handle_ended, pick_next, pick_prev, release_pending_pick,
    reserve_next, seed_shuffle_anchor, seek_position, toggle_shuffle, transport_step, EndedOutcome,
    SeekTo, TransportIntent, TransportStep,
};
use super::playback::{
    byline, claim_play, commit_crossfade, crossfade_fade, crossfade_hold, crossfade_play_id,
    is_current_generation, prefetch_hold, prepare_play_index, preseed_duration,
    should_arm_crossfade, should_skip_after_failure, CrossfadeHold, MAX_CONSECUTIVE_FAILURES,
};
use super::queue::{
    append_tracks, insert_next, move_in_queue, remove_from_queue, AddOutcome, RemoveOutcome,
};
use super::state::{load_snapshot, session_changed, PlayerCore, PrefetchSlot};

/// The bytes a deferred crossfade kept are handed to the start of that same
/// track and to nothing else, and never outlive the next start.
#[test]
fn kept_prefetch_bytes_go_to_the_next_start_of_that_track_only() {
    let mut slot = PrefetchSlot::default();
    assert_eq!(slot.take_for("a"), None, "nothing kept, nothing to use");

    slot.keep("a", vec![1, 2, 3], 180.0);
    assert_eq!(slot.take_for("a"), Some((vec![1, 2, 3], 180.0)));
    assert_eq!(slot.take_for("a"), None, "used once");

    // A start of another track drops the kept bytes: they are no longer next.
    slot.keep("a", vec![1], 1.0);
    assert_eq!(slot.take_for("b"), None);
    assert_eq!(slot.take_for("a"), None, "and they are gone, not waiting");

    // A newer prefetch replaces an older one.
    slot.keep("a", vec![1], 1.0);
    slot.keep("b", vec![2], 2.0);
    assert_eq!(slot.take_for("b"), Some((vec![2], 2.0)));

    // Stopping drops them.
    slot.keep("a", vec![1], 1.0);
    slot.clear();
    assert_eq!(slot.take_for("a"), None);
}

/// A NaN seek is ignored and everything else lands inside the track, whether
/// the target is absolute (the seek bar, an OS "set position") or relative to
/// the current position (an OS "seek by", fast-forward, rewind).
#[test]
fn a_seek_lands_inside_the_track_or_not_at_all() {
    let abs = |target: f64, duration: f64| seek_position(SeekTo::Absolute(target), 50.0, duration);
    assert_eq!(abs(f64::NAN, 100.0), None);
    assert_eq!(abs(-5.0, 100.0), Some(0.0));
    assert_eq!(abs(500.0, 100.0), Some(100.0));
    assert_eq!(abs(f64::INFINITY, 100.0), Some(100.0));
    assert_eq!(abs(f64::NEG_INFINITY, 100.0), Some(0.0));
    assert_eq!(abs(42.5, 100.0), Some(42.5));
    // A not-yet-known (or nonsensical) duration still yields a finite position.
    assert_eq!(abs(3.0, 0.0), Some(0.0));
    assert_eq!(abs(3.0, -1.0), Some(0.0));

    let rel = |offset: f64, position: f64| seek_position(SeekTo::Relative(offset), position, 100.0);
    assert_eq!(rel(10.0, 50.0), Some(60.0));
    assert_eq!(rel(-10.0, 50.0), Some(40.0));
    assert_eq!(
        rel(-10.0, 4.0),
        Some(0.0),
        "rewinding past the start stops at 0"
    );
    assert_eq!(rel(10.0, 95.0), Some(100.0), "and past the end at the end");
    assert_eq!(rel(f64::NAN, 50.0), None);
}

/// The reported bug: a crossfade prefetch reserves its pick in the shuffle
/// history, and a pin dropped without playing (here: the repeat mode changed in
/// the last seconds of the song) left that reservation behind. The cycle then
/// counted a track that never played and skipped it until the next cycle.
#[test]
fn a_dropped_crossfade_pick_goes_back_into_the_shuffle_cycle() {
    let mut core = shuffled_core(4, 0);
    core.state = PlaybackState::Playing;
    let pick = reserve_next(&mut core).expect("a pick");
    assert_eq!(
        core.shuffle_history,
        [0, pick],
        "reserved as if it had played"
    );
    assert_eq!(core.shuffle_cursor, 1);

    cycle_repeat(&mut core); // Off -> All: drops the pin
    assert_eq!(core.pending_next, None);
    assert_eq!(core.shuffle_history, [0], "the reservation is undone");
    assert_eq!(
        core.shuffle_cursor, 0,
        "the cursor is back on the playing track"
    );

    // Every other track — the released pick included — still plays this cycle.
    let mut rest = skip_forward(&mut core, 3);
    rest.sort();
    assert_eq!(rest, ["1", "2", "3"]);
}

/// A reservation that only stepped the cursor forward onto an older entry
/// (Next after Previous) must not remove that entry when it is released: the
/// track did play this cycle, and Next still has to replay forward into it.
#[test]
fn releasing_a_replayed_reservation_keeps_the_entry_it_stepped_onto() {
    let mut core = shuffled_core(4, 0);
    core.state = PlaybackState::Playing;
    // 0 then 2 played; Previous walked back to 0.
    core.shuffle_history = vec![0, 2];
    core.shuffle_cursor = 0;

    assert_eq!(reserve_next(&mut core), Some(2), "replays forward");
    assert!(!core.pending_next_appended);
    release_pending_pick(&mut core);

    assert_eq!(core.shuffle_history, [0, 2], "2 really played; it stays");
    assert_eq!(core.shuffle_cursor, 0);
    assert_eq!(
        pick_next(&mut core, true),
        Some(2),
        "Next still returns to it"
    );
}

/// Previous while a crossfade pick is reserved steps back from the track that
/// is *playing*. The cursor sat on the reservation, so it used to step "back"
/// onto the current track and restart it.
#[test]
fn previous_with_a_reserved_pick_goes_to_the_track_before_the_playing_one() {
    let mut core = shuffled_core(5, 3);
    core.state = PlaybackState::Playing;
    core.shuffle_history = vec![3, 1];
    core.shuffle_cursor = 1;
    core.current = Some(1);
    core.position = 1.0; // near the start: Previous means "the one before"
    let pick = reserve_next(&mut core).expect("a pick");
    assert_eq!(core.shuffle_history, [3, 1, pick]);

    assert_eq!(pick_prev(&mut core), Some(3));
    assert_eq!(core.pending_next, None, "the reservation is released");
    assert_eq!(
        core.shuffle_history,
        [3, 1],
        "and its pick is back in the pool"
    );
    assert_eq!(core.shuffle_cursor, 0);
}

/// A direct jump while a pick is reserved appends the jump target after the
/// playing track. The reserved pick must not be sealed into the played set
/// behind it.
#[test]
fn a_jump_with_a_reserved_pick_does_not_mark_the_pick_as_played() {
    let mut core = shuffled_core(5, 0);
    core.state = PlaybackState::Playing;
    let pick = reserve_next(&mut core).expect("a pick");
    let target = (1..5).find(|i| *i != pick).expect("another track");

    prepare_play_index(&mut core, target, None).expect("a valid jump");

    assert_eq!(core.shuffle_history, [0, target]);
    assert_eq!(core.shuffle_cursor, 1);
    assert!(
        !core.shuffle_history.contains(&pick),
        "the pick can still be drawn"
    );

    // Jumping to the reserved pick itself simply plays it.
    let mut core = shuffled_core(5, 0);
    core.state = PlaybackState::Playing;
    let pick = reserve_next(&mut core).expect("a pick");
    prepare_play_index(&mut core, pick, None).expect("a valid jump");
    assert_eq!(core.shuffle_history, [0, pick]);
    assert_eq!(core.shuffle_cursor, 1);
    assert_eq!(core.current, Some(pick));
}

/// Queue edits drop the pin because indices move; the pick is released first,
/// while its history entry still carries the index it was reserved under.
#[test]
fn a_queue_edit_hands_the_reserved_pick_back_before_renumbering() {
    // Remove a track that is neither playing nor reserved.
    let mut core = shuffled_core(5, 0);
    core.state = PlaybackState::Playing;
    let pick = reserve_next(&mut core).expect("a pick");
    let pick_id = core.queue[pick].id.clone();
    let victim = (1..5).find(|i| *i != pick).expect("another track");
    remove_from_queue(&mut core, victim);
    assert_eq!(core.pending_next, None);
    assert_eq!(
        core.shuffle_history,
        [0],
        "only the playing track has played"
    );
    assert_eq!(core.shuffle_cursor, 0);
    assert!(
        core.queue.iter().any(|t| t.id == pick_id),
        "the pick is still queued"
    );

    // "Play next" puts something else after the playing track.
    let mut core = shuffled_core(4, 0);
    core.state = PlaybackState::Playing;
    reserve_next(&mut core).expect("a pick");
    insert_next(&mut core, vec![dummy_track(99)]);
    assert_eq!(core.pending_next, None);
    assert_eq!(core.shuffle_history, [0]);

    // A move renumbers everything it steps over.
    let mut core = shuffled_core(4, 0);
    core.state = PlaybackState::Playing;
    reserve_next(&mut core).expect("a pick");
    assert!(move_in_queue(&mut core, 3, 1));
    assert_eq!(core.pending_next, None);
    assert_eq!(core.shuffle_history, [0]);
    assert_eq!(core.shuffle_cursor, 0);
}

/// Stop releases the reservation too, and a release is a no-op when there is
/// nothing to undo: shuffle off, no pin, or a history that was rewritten since.
#[test]
fn releasing_only_undoes_a_reservation_that_is_still_in_place() {
    let mut core = shuffled_core(4, 0);
    core.state = PlaybackState::Playing;
    reserve_next(&mut core).expect("a pick");
    cancel_playback(&mut core);
    assert_eq!(core.shuffle_history, [0]);
    assert_eq!(core.shuffle_cursor, 0);

    // No pin: nothing changes.
    let mut core = shuffled_core(4, 0);
    core.shuffle_history = vec![0, 2];
    core.shuffle_cursor = 1;
    core.current = Some(2);
    release_pending_pick(&mut core);
    assert_eq!(
        (core.shuffle_history.clone(), core.shuffle_cursor),
        (vec![0, 2], 1)
    );

    // Shuffle off: the pin is dropped and there is no cycle to touch.
    let mut core = queue_core(4, Some(0));
    core.state = PlaybackState::Playing;
    assert_eq!(reserve_next(&mut core), Some(1));
    release_pending_pick(&mut core);
    assert_eq!(core.pending_next, None);
    assert!(core.shuffle_history.is_empty());

    // A pin whose reservation is no longer where it was left is only cleared.
    let mut core = shuffled_core(4, 0);
    core.shuffle_history = vec![0, 2, 3];
    core.shuffle_cursor = 2;
    core.current = Some(0); // not the entry before the cursor
    core.pending_next = Some(3);
    core.pending_next_appended = true;
    release_pending_pick(&mut core);
    assert_eq!(core.pending_next, None);
    assert_eq!(
        (core.shuffle_history.clone(), core.shuffle_cursor),
        (vec![0, 2, 3], 2)
    );
}

/// Removing the current track while paused selects the replacement silently —
/// nothing runs `play_index` for it — so the removal itself must put it in the
/// played set, or Next could draw the track that is already current.
#[test]
fn a_silently_selected_replacement_joins_the_shuffle_cycle() {
    let mut core = shuffled_core(4, 1);
    core.state = PlaybackState::Paused;
    let outcome = remove_from_queue(&mut core, 1);
    assert!(matches!(outcome, RemoveOutcome::SelectIndex(1)));
    assert_eq!(core.current, Some(1));
    assert_eq!(core.shuffle_history, [1], "the replacement is anchored");
    assert_eq!(core.shuffle_cursor, 0);
    // The draw pool is everything outside the history, so with the replacement
    // in it Next can only pick one of the other two tracks.
    let next = pick_next(&mut core, true).expect("a next track");
    assert_ne!(
        next, 1,
        "Next never redraws the track that is already current"
    );
}

/// A crossfade target that failed to decode stays marked as played (so the
/// cycle does not draw the broken track again a moment later), which leaves
/// the cursor ahead of the playing track. Previous must still step back from
/// the track that is playing.
#[test]
fn previous_steps_back_from_the_playing_track_even_when_the_cursor_is_ahead() {
    let mut core = shuffled_core(5, 0);
    core.state = PlaybackState::Playing;
    core.shuffle_history = vec![4, 2, 3]; // 3 = the failed, still-reserved pick
    core.shuffle_cursor = 2;
    core.current = Some(2);
    core.position = 0.5;
    assert_eq!(pick_prev(&mut core), Some(4));
    assert_eq!(core.shuffle_cursor, 0);
}

/// An end that raced a pause must stop at the end: advancing would play the
/// next track while the user asked for silence, and ignoring it leaves a silent
/// `Playing` bar that `Resume` cannot revive (the audio thread unloaded).
#[test]
fn an_end_that_raced_a_pause_stops_at_the_end() {
    let mut core = PlayerCore {
        queue: vec![dummy_track(0), dummy_track(1)],
        current: Some(0),
        state: PlaybackState::Paused,
        position: 199.5,
        duration: 200.0,
        generation: 3,
        ..PlayerCore::default()
    };
    let outcome = handle_ended(&mut core, 3);
    assert_eq!(outcome, EndedOutcome::PauseAtEnd(200.0));
    assert_eq!(core.state, PlaybackState::Stopped);
    assert_eq!(
        core.current,
        Some(0),
        "a paused end must not advance the queue behind the user's back"
    );
    assert_eq!(core.position, 200.0, "the stopped bar shows the end");
}

/// A stale end (a newer play/stop owns the transport) is still dropped.
#[test]
fn an_end_from_a_stale_play_is_ignored() {
    let mut core = PlayerCore {
        state: PlaybackState::Playing,
        generation: 5,
        ..PlayerCore::default()
    };
    assert_eq!(handle_ended(&mut core, 4), EndedOutcome::Ignore);
    assert_eq!(core.state, PlaybackState::Playing);
}

/// The normal path is unchanged: a playing end picks and advances.
#[test]
fn a_playing_end_advances_the_queue() {
    let mut core = PlayerCore {
        queue: vec![dummy_track(0), dummy_track(1)],
        current: Some(0),
        state: PlaybackState::Playing,
        generation: 1,
        ..PlayerCore::default()
    };
    assert_eq!(handle_ended(&mut core, 1), EndedOutcome::Advance(Some(1)));
}

/// The OS's discrete Play/Pause commands are idempotent: a `Pause` while
/// already paused (or stopped) must not resume, and a `Play` while playing must
/// not pause. Only `Toggle` flips.
#[test]
fn discrete_play_and_pause_never_flip_the_transport() {
    use PlaybackState::{Loading, Paused, Playing, Stopped};
    use TransportIntent::{Pause, Play, Toggle};
    for (state, intent, step) in [
        (Playing, Toggle, TransportStep::Pause),
        (Paused, Toggle, TransportStep::Resume),
        (Stopped, Toggle, TransportStep::Replay),
        (Loading, Toggle, TransportStep::CancelLoad),
        (Playing, Pause, TransportStep::Pause),
        (Paused, Pause, TransportStep::None),
        (Stopped, Pause, TransportStep::None),
        (Loading, Pause, TransportStep::CancelLoad),
        (Playing, Play, TransportStep::None),
        (Paused, Play, TransportStep::Resume),
        (Stopped, Play, TransportStep::Replay),
        (Loading, Play, TransportStep::None),
    ] {
        assert_eq!(
            transport_step(state, intent),
            step,
            "{state:?} + {intent:?}"
        );
    }
}

/// A long queue must not turn one outage into a skip storm: the automatic
/// skips stop after a small fixed number of consecutive failures.
#[test]
fn consecutive_failures_stop_after_a_small_budget_on_a_long_queue() {
    let mut core = queue_core(1000, Some(0));
    let mut skips = 0;
    while should_skip_after_failure(&mut core) {
        skips += 1;
        assert!(skips < 1000, "the budget must not be the queue length");
    }
    assert_eq!(skips, MAX_CONSECUTIVE_FAILURES - 1);
}

/// A short queue keeps its own length as the budget (never more skips than
/// there are other tracks), and a single-track queue stops at once.
#[test]
fn a_short_queue_still_stops_after_one_pass() {
    let mut core = queue_core(3, Some(0));
    assert!(should_skip_after_failure(&mut core));
    assert!(should_skip_after_failure(&mut core));
    assert!(!should_skip_after_failure(&mut core));
    let mut single = queue_core(1, Some(0));
    assert!(!should_skip_after_failure(&mut single));
}

/// Under repeat-one the automatic "next" is the same track, so a failure stops
/// instead of refetching the broken track over and over.
#[test]
fn a_failure_under_repeat_one_stops_instead_of_retrying_the_same_track() {
    let mut core = queue_core(50, Some(7));
    core.repeat = RepeatMode::One;
    assert!(!should_skip_after_failure(&mut core));
}

fn dummy_track(i: usize) -> Track {
    Track {
        id: i.to_string(),
        title: String::new(),
        artist: String::new(),
        album: None,
        duration: None,
        cover: String::new(),
        artists: Vec::new(),
        album_id: None,
    }
}

/// A core with `n` tracks, shuffle on, anchored on `start` as `play_index`
/// would leave it.
fn shuffled_core(n: usize, start: usize) -> PlayerCore {
    PlayerCore {
        queue: (0..n).map(dummy_track).collect(),
        current: Some(start),
        shuffle: true,
        shuffle_history: vec![start],
        shuffle_cursor: 0,
        ..PlayerCore::default()
    }
}

/// Apply a chosen index the way `start_playback` would (sets `current`).
fn advance(core: &mut PlayerCore, idx: usize) {
    core.current = Some(idx);
}

#[test]
fn shuffle_covers_every_track_once_before_repeating() {
    let mut core = shuffled_core(4, 2);
    let mut seen = vec![2];
    for _ in 0..3 {
        let n = pick_next(&mut core, true).expect("a next track");
        advance(&mut core, n);
        seen.push(n);
    }
    seen.sort_unstable();
    assert_eq!(seen, vec![0, 1, 2, 3], "every track plays exactly once");

    // Cycle complete: auto-advance with repeat off stops.
    assert_eq!(pick_next(&mut core, false), None);
}

#[test]
fn shuffle_auto_advance_stops_at_the_end_of_the_cycle_when_repeat_is_off() {
    let mut core = shuffled_core(3, 0);
    // Play out the rest of the cycle.
    for _ in 0..2 {
        let n = pick_next(&mut core, true).expect("a next track");
        advance(&mut core, n);
    }
    // Every track has played, repeat is off: auto-advance must stop here rather
    // than looping the queue forever.
    assert_eq!(pick_next(&mut core, false), None);
}

#[test]
fn shuffle_repeat_one_auto_advance_replays_the_current_track() {
    let mut core = shuffled_core(4, 1);
    core.repeat = RepeatMode::One;
    assert_eq!(pick_next(&mut core, false), Some(1));
}

#[test]
fn shuffle_repeat_all_auto_advance_starts_a_fresh_cycle() {
    let mut core = shuffled_core(3, 0);
    core.repeat = RepeatMode::All;
    for _ in 0..2 {
        let n = pick_next(&mut core, false).expect("a next track");
        advance(&mut core, n);
    }
    let n = pick_next(&mut core, false).expect("a fresh cycle");
    assert_ne!(n, core.current.unwrap(), "doesn't replay the current track");
}

#[test]
fn shuffle_manual_next_wraps_at_the_end_of_the_cycle_when_repeat_is_off() {
    let mut core = shuffled_core(3, 0);
    core.shuffle_history = vec![0, 2, 1];
    core.shuffle_cursor = 2;
    // A user-initiated Next still responds, mirroring queue-order mode.
    let n = pick_next(&mut core, true).expect("manual next wraps");
    assert_ne!(n, core.current.unwrap(), "doesn't replay the current track");
}

/// The shuffle bookkeeping `play_index` applies to a direct jump: the anchor
/// moves the cursor to the jumped-to track, but the tracks already played this
/// cycle stay in the history (so they aren't drawn again, and Previous can walk
/// back through them).
fn jump(core: &mut PlayerCore, index: usize) {
    seed_shuffle_anchor(core, index);
    core.current = Some(index);
}

#[test]
fn a_jump_keeps_already_played_tracks_out_of_the_running() {
    let mut core = shuffled_core(4, 0);
    core.shuffle_history = vec![0, 2];
    core.shuffle_cursor = 1;
    // Jump back to a track already played this cycle: it must not be redrawn as
    // an upcoming track.
    jump(&mut core, 2);
    let n = pick_next(&mut core, false).expect("a next track");
    assert_ne!(n, 0, "a track already played this cycle");
    assert_ne!(n, 2, "the current track");
}

#[test]
fn a_jump_to_a_new_track_enters_the_cycle_but_keeps_the_history() {
    let mut core = shuffled_core(4, 0);
    core.shuffle_history = vec![0];
    core.shuffle_cursor = 0;
    jump(&mut core, 3);
    // A few seconds in, Previous restarts the jumped-to track…
    core.position = 5.0;
    assert_eq!(
        pick_prev(&mut core),
        Some(3),
        "restarts the jumped-to track"
    );
    // …and stepping back right after the jump walks into the pre-jump history.
    core.position = 0.0;
    assert_eq!(pick_prev(&mut core), Some(0), "back to the pre-jump track");
    // Next then replays the existing order instead of redrawing.
    core.position = 0.0;
    assert_eq!(
        pick_next(&mut core, true),
        Some(3),
        "replays the jump target"
    );
}

/// Simulate a queue playing to completion: returns the played order and whether
/// playback stopped on its own, or `None` if it was still finding next tracks
/// after 50 advances (i.e. it never stops).
fn play_out(
    core: &mut PlayerCore,
    shuffle: bool,
    repeat: RepeatMode,
) -> Option<(Vec<usize>, bool)> {
    core.shuffle = shuffle;
    core.repeat = repeat;
    let mut played = vec![core.current.unwrap()];
    for _ in 0..50 {
        match pick_next(core, false) {
            Some(i) => {
                advance(core, i);
                played.push(i);
            }
            None => return Some((played, true)),
        }
    }
    None
}

#[test]
fn a_finished_queue_stops_unless_repeat_asks_for_more() {
    // Queue order.
    let (played, stopped) = {
        let mut core = queue_core(3, Some(0));
        play_out(&mut core, false, RepeatMode::Off).unwrap()
    };
    assert_eq!(played, vec![0, 1, 2]);
    assert!(stopped);

    // Shuffle, repeat off: exactly one pass over the queue, then stop.
    let mut core = queue_core(4, Some(0));
    core.shuffle_history = vec![0];
    let (played, stopped) = play_out(&mut core, true, RepeatMode::Off).unwrap();
    assert_eq!(played.len(), 4, "one pass: {played:?}");
    let mut sorted = played.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![0, 1, 2, 3], "every track once: {played:?}");
    assert!(stopped);

    // Shuffle with repeat all keeps going indefinitely.
    let mut core = queue_core(4, Some(0));
    core.shuffle_history = vec![0];
    assert_eq!(play_out(&mut core, true, RepeatMode::All), None);

    // Shuffle with repeat one never leaves the current track.
    let mut core = queue_core(4, Some(2));
    assert_eq!(play_out(&mut core, true, RepeatMode::One), None);
    assert_eq!(core.current, Some(2));
}

#[test]
fn shuffle_previous_retraces_then_next_replays_forward() {
    let mut core = shuffled_core(5, 0);

    // Build a history by skipping forward.
    let mut played = vec![0usize];
    for _ in 0..3 {
        let n = pick_next(&mut core, true).unwrap();
        advance(&mut core, n);
        played.push(n);
    }
    assert_eq!(core.shuffle_history, played);
    assert_eq!(core.shuffle_cursor, played.len() - 1);

    // Previous steps back through the *actual* play order.
    let p1 = pick_prev(&mut core).unwrap();
    advance(&mut core, p1);
    assert_eq!(p1, played[2]);
    let p2 = pick_prev(&mut core).unwrap();
    advance(&mut core, p2);
    assert_eq!(p2, played[1]);

    // Next now replays forward through the existing order — no new draws.
    let f1 = pick_next(&mut core, true).unwrap();
    advance(&mut core, f1);
    assert_eq!(f1, played[2]);
    let f2 = pick_next(&mut core, true).unwrap();
    advance(&mut core, f2);
    assert_eq!(f2, played[3]);
    assert_eq!(core.shuffle_history, played, "replaying must not redraw");
}

#[test]
fn previous_near_start_of_track_restarts_it() {
    let mut core = shuffled_core(5, 0);
    let n = pick_next(&mut core, true).unwrap();
    advance(&mut core, n);
    // More than a few seconds in: Previous restarts the current track.
    core.position = 5.0;
    assert_eq!(pick_prev(&mut core), Some(n));
}

#[test]
fn repeat_cycles_through_off_all_and_one() {
    let mut core = queue_core(3, Some(1));
    assert_eq!(cycle_repeat(&mut core), RepeatMode::All);
    assert_eq!(cycle_repeat(&mut core), RepeatMode::One);
    assert_eq!(cycle_repeat(&mut core), RepeatMode::Off);
}

/// Stop is a cancellation: a fetch/decode still in flight belongs to the
/// playback the user just stopped, and the generation bump is what makes the
/// landing task discard itself. Without it, pressing Stop (e.g. the OS media
/// key) while a track was `Loading` was followed by that track starting anyway.
#[test]
fn stopping_supersedes_an_in_flight_play_request() {
    let mut core = queue_core(3, Some(0));
    core.state = PlaybackState::Loading;
    core.pending_next = Some(2);
    core.crossfade_armed_for = Some(core.generation);
    let generation = core.generation;

    cancel_playback(&mut core);

    assert_eq!(
        core.generation,
        generation + 2,
        "work in flight for the stopped request is stale now (skipping the crossfade id)"
    );
    assert_eq!(core.state, PlaybackState::Stopped);
    assert_eq!(core.position, 0.0);
    assert_eq!(core.pending_next, None, "the prefetched pick is dropped");
    assert_eq!(
        core.crossfade_armed_for, None,
        "and a fresh track can arm a crossfade"
    );
}

/// Two rapid play requests must each claim the index from their own queue.
///
/// The command used to install a replacement queue under one core lock and then
/// call `play_index`, which validated the index under a second lock. A second
/// `play_tracks` landing in between could replace the queue first, so the first
/// request validated its `start` against the second's queue — starting a track
/// nobody asked for, or silently losing its own request. The queue replacement,
/// index check, shuffle anchor, `pending_next` invalidation and generation bump
/// now share one critical section (`prepare_play_index`), so a claim always
/// names the queue it was validated against.
#[test]
fn two_interleaved_play_requests_each_claim_their_own_queue() {
    let mut core = queue_core(3, Some(0));
    core.shuffle = true;
    core.shuffle_history = vec![0];
    core.shuffle_cursor = 0;
    core.pending_next = Some(1);

    // Request A: replace the queue with three tracks, play index 2.
    let a = prepare_play_index(
        &mut core,
        2,
        Some((
            vec![dummy_track(10), dummy_track(11), dummy_track(12)],
            Some("a".into()),
        )),
    )
    .expect("index 2 exists in A's queue");
    // Request B lands before A hands anything to the audio thread: a two-track
    // queue and index 0.
    let b = prepare_play_index(
        &mut core,
        0,
        Some((vec![dummy_track(20), dummy_track(21)], Some("b".into()))),
    )
    .expect("index 0 exists in B's queue");

    // Each claim carries the track from the queue it validated against, not a
    // slot in whatever queue happened to be installed last.
    assert_eq!(a.track.id, "12", "A must claim A's index");
    assert_eq!(a.index, 2);
    assert_eq!(b.track.id, "20", "B claims B's index");
    assert_eq!(b.index, 0);
    assert_eq!(
        b.generation,
        a.generation + 2,
        "B is the newer play request"
    );

    // The winning request's queue, source and shuffle anchor are the ones in
    // force; the prefetched crossfade pick was invalidated by the claim.
    assert_eq!(ids(&core), vec!["20", "21"], "B's queue is installed");
    assert_eq!(core.current, Some(0), "B's index is current");
    assert_eq!(core.source.as_deref(), Some("b"));
    assert_eq!(core.shuffle_history, vec![0], "anchored on B's track");
    assert_eq!(core.pending_next, None, "the prefetch was invalidated");
    assert_eq!(core.generation, b.generation);
    assert!(
        !is_current_generation(&core, a.generation),
        "A's request is stale and its launch is discarded"
    );
    assert!(is_current_generation(&core, b.generation));

    // An index that only existed in A's replacement cannot be claimed against
    // the queue that actually exists, and a rejected request changes nothing.
    assert!(prepare_play_index(
        &mut core,
        2,
        Some((vec![dummy_track(30), dummy_track(31)], None))
    )
    .is_none());
    assert_eq!(ids(&core), vec!["20", "21"], "nothing was installed");
    assert_eq!(core.current, Some(0), "the current track is untouched");
    assert!(prepare_play_index(&mut core, 2, None).is_none());
    assert_eq!(
        core.generation, b.generation,
        "a rejected request must not claim a generation"
    );
}

#[test]
fn changing_repeat_mode_drops_a_prefetched_crossfade_pick() {
    let mut core = queue_core(3, Some(1));
    // A crossfade drew the next track before the mode changed (here: while the
    // user cycles Off → All → One mid-prefetch).
    core.pending_next = Some(2);
    core.crossfade_armed_for = Some(core.generation);
    assert_eq!(cycle_repeat(&mut core), RepeatMode::All);
    assert_eq!(core.pending_next, None, "stale prefetch dropped");
    assert_eq!(core.crossfade_armed_for, None, "crossfade un-armed");
    // The end-of-track path therefore advances normally, not onto the stale pick
    // (with repeat off this is exactly the track it would have crossfaded to).
    assert_eq!(pick_next(&mut core, false), Some(2));
}

#[test]
fn sequential_next_prev_walk_queue_order() {
    let mut core = PlayerCore {
        queue: (0..3).map(dummy_track).collect(),
        current: Some(0),
        ..PlayerCore::default()
    };
    assert_eq!(pick_next(&mut core, false), Some(1));
    advance(&mut core, 1);
    assert_eq!(pick_prev(&mut core), Some(0));
    // End of queue, repeat off, auto-advance stops.
    advance(&mut core, 2);
    assert_eq!(pick_next(&mut core, false), None);
    // Manual next from the end wraps.
    assert_eq!(pick_next(&mut core, true), Some(0));
}

fn queue_core(n: usize, current: Option<usize>) -> PlayerCore {
    PlayerCore {
        queue: (0..n).map(dummy_track).collect(),
        current,
        ..PlayerCore::default()
    }
}

/// A playing two-track queue with crossfade enabled and a known length: the
/// state the position watcher sees just before it decides to arm. The position
/// (`195.0` of `200.0`) puts the track inside the overlap window, the state a
/// ready prefetch is committed from.
fn crossfade_core() -> PlayerCore {
    PlayerCore {
        queue: (0..2).map(dummy_track).collect(),
        current: Some(0),
        state: PlaybackState::Playing,
        position: 195.0,
        duration: 200.0,
        crossfade: 10.0,
        ..PlayerCore::default()
    }
}

/// Step forward `n` times the way a manual Next does, returning the ids played.
fn skip_forward(core: &mut PlayerCore, n: usize) -> Vec<String> {
    let mut played = Vec::new();
    for _ in 0..n {
        let next = pick_next(core, true).expect("a next track");
        advance(core, next);
        played.push(core.queue[next].id.clone());
    }
    played
}

/// Auto-advance through the rest of the cycle (repeat off) and return the ids
/// played, sorted. The cycle has to end: one that keeps handing out tracks after
/// every remaining track has had its turn is the defect these tests pin down.
fn play_rest(core: &mut PlayerCore) -> Vec<String> {
    let mut played = Vec::new();
    while let Some(next) = pick_next(core, false) {
        advance(core, next);
        played.push(core.queue[next].id.clone());
        assert!(played.len() < 64, "auto-advance never stopped: {played:?}");
    }
    played.sort_unstable();
    played
}

/// The queue ids that have not played this cycle: neither in `played` nor the
/// track playing now.
fn unplayed_ids(core: &PlayerCore, played: &[String]) -> Vec<String> {
    let current = core.current.map(|c| core.queue[c].id.clone());
    let mut ids: Vec<String> = core
        .queue
        .iter()
        .map(|t| t.id.clone())
        .filter(|id| !played.contains(id) && Some(id) != current.as_ref())
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn pending_next_is_honoured_once_then_falls_through() {
    let mut core = PlayerCore {
        queue: (0..3).map(dummy_track).collect(),
        current: Some(0),
        pending_next: Some(2),
        ..PlayerCore::default()
    };
    // A crossfade-prefetched pick is returned and consumed.
    assert_eq!(pick_next(&mut core, false), Some(2));
    assert_eq!(core.pending_next, None);
    // The next call falls through to normal sequential order.
    advance(&mut core, 2);
    assert_eq!(pick_next(&mut core, true), Some(0));
}

#[test]
fn stale_out_of_range_pending_next_is_ignored() {
    let mut core = PlayerCore {
        queue: (0..2).map(dummy_track).collect(),
        current: Some(0),
        pending_next: Some(9),
        ..PlayerCore::default()
    };
    // An index left over from a longer queue is dropped, not played.
    assert_eq!(pick_next(&mut core, false), Some(1));
    assert_eq!(core.pending_next, None);
}

#[test]
fn remove_before_current_shifts_current_down() {
    let mut core = queue_core(5, Some(3));
    assert!(matches!(
        remove_from_queue(&mut core, 1),
        RemoveOutcome::EmitOnly
    ));
    assert_eq!(core.current, Some(2));
    assert_eq!(core.queue.len(), 4);
}

#[test]
fn remove_after_current_keeps_current() {
    let mut core = queue_core(5, Some(1));
    assert!(matches!(
        remove_from_queue(&mut core, 3),
        RemoveOutcome::EmitOnly
    ));
    assert_eq!(core.current, Some(1));
}

#[test]
fn remove_current_plays_the_one_that_took_its_slot() {
    let mut core = queue_core(5, Some(2));
    core.state = PlaybackState::Playing;
    assert!(matches!(
        remove_from_queue(&mut core, 2),
        RemoveOutcome::PlayIndex(2)
    ));
    assert_eq!(
        core.current,
        Some(2),
        "`current` names the replacement before the caller's play_index runs, so \
         a snapshot taken between the two locks cannot point past the queue"
    );
}

#[test]
fn remove_current_at_end_clamps_to_new_last() {
    let mut core = queue_core(3, Some(2));
    core.state = PlaybackState::Loading;
    assert!(matches!(
        remove_from_queue(&mut core, 2),
        RemoveOutcome::PlayIndex(1)
    ));
    assert_eq!(
        core.current,
        Some(1),
        "`current` is clamped with the queue, never left out of range"
    );
}

/// Removing a row is not a request for sound: with the transport paused or
/// stopped (a restored session, a paused track) the replacement only becomes
/// current.
#[test]
fn remove_current_while_silent_selects_without_playing() {
    for state in [PlaybackState::Paused, PlaybackState::Stopped] {
        let mut core = queue_core(5, Some(2));
        core.state = state;
        assert!(
            matches!(
                remove_from_queue(&mut core, 2),
                RemoveOutcome::SelectIndex(2)
            ),
            "{state:?} must not start playback"
        );
        assert_eq!(core.current, Some(2));
    }
}

#[test]
fn remove_last_remaining_current_stops() {
    let mut core = queue_core(1, Some(0));
    core.shuffle_history = vec![0];
    assert!(matches!(
        remove_from_queue(&mut core, 0),
        RemoveOutcome::Stop
    ));
    assert_eq!(core.current, None);
    assert!(core.queue.is_empty());
    assert!(
        core.shuffle_history.is_empty(),
        "the played set goes with the queue it indexed"
    );
}

#[test]
fn remove_clears_a_pending_crossfade_pick() {
    let mut core = queue_core(5, Some(1));
    core.pending_next = Some(3);
    // Removal shifts indices, so a prefetched pick would land on the wrong
    // track if it survived.
    assert!(matches!(
        remove_from_queue(&mut core, 2),
        RemoveOutcome::EmitOnly
    ));
    assert_eq!(core.pending_next, None);
}

#[test]
fn remove_out_of_range_is_a_noop() {
    let mut core = queue_core(2, Some(0));
    assert!(matches!(
        remove_from_queue(&mut core, 9),
        RemoveOutcome::None
    ));
    assert_eq!(core.queue.len(), 2);
}

fn ids(core: &PlayerCore) -> Vec<String> {
    core.queue.iter().map(|t| t.id.clone()).collect()
}

#[test]
fn append_adds_at_end_and_skips_duplicates() {
    let mut core = queue_core(2, Some(0)); // ids "0","1"
    let outcome = append_tracks(&mut core, vec![dummy_track(1), dummy_track(5)]);
    assert!(matches!(outcome, AddOutcome::EmitOnly));
    assert_eq!(
        ids(&core),
        vec!["0", "1", "5"],
        "dup '1' skipped, '5' appended"
    );
    assert_eq!(core.current, Some(0), "append doesn't move current");
}

#[test]
fn append_to_empty_queue_starts_playback() {
    let mut core = PlayerCore::default();
    let outcome = append_tracks(&mut core, vec![dummy_track(7), dummy_track(8)]);
    assert!(matches!(outcome, AddOutcome::PlayIndex(0)));
}

#[test]
fn insert_next_places_after_current() {
    let mut core = queue_core(3, Some(1)); // "0","1","2", playing "1"
    core.shuffle_history = vec![0, 1];
    core.shuffle_cursor = 1;
    let outcome = insert_next(&mut core, vec![dummy_track(9)]);
    assert!(matches!(outcome, AddOutcome::EmitOnly));
    assert_eq!(ids(&core), vec!["0", "1", "9", "2"]);
    assert_eq!(core.current, Some(1), "still playing the same track");
    assert_eq!(
        core.shuffle_history,
        vec![0, 1],
        "the insertion is after both played entries, so neither moved"
    );
}

/// "Play next" on a track that is already somewhere in the queue moves it to
/// right behind the playing one. It used to be dropped as a duplicate, so the
/// menu entry did nothing at all for a queued track.
#[test]
fn play_next_moves_an_already_queued_track_behind_the_playing_one() {
    // From further down the queue.
    let mut core = queue_core(5, Some(1));
    let outcome = insert_next(&mut core, vec![dummy_track(4)]);
    assert!(matches!(outcome, AddOutcome::EmitOnly));
    assert_eq!(ids(&core), vec!["0", "1", "4", "2", "3"]);
    assert_eq!(core.current, Some(1));

    // From in front of the playing track: the playing track shifts down and
    // is still the one that is current.
    let mut core = queue_core(4, Some(2));
    insert_next(&mut core, vec![dummy_track(0)]);
    assert_eq!(ids(&core), vec!["1", "2", "0", "3"]);
    assert_eq!(core.current, Some(1), "still on track \"2\"");

    // Already next: nothing moves.
    let mut core = queue_core(3, Some(0));
    insert_next(&mut core, vec![dummy_track(1)]);
    assert_eq!(ids(&core), vec!["0", "1", "2"]);

    // The playing track itself is left where it is.
    let mut core = queue_core(3, Some(1));
    insert_next(&mut core, vec![dummy_track(1)]);
    assert_eq!(ids(&core), vec!["0", "1", "2"]);
    assert_eq!(core.current, Some(1));
}

/// Several tracks keep the order they were given in, whether each one is new,
/// queued behind or queued in front — and a track named twice lands once.
#[test]
fn play_next_keeps_the_requested_order_for_new_and_queued_tracks() {
    let mut core = queue_core(5, Some(2)); // playing "2"
    insert_next(
        &mut core,
        vec![
            dummy_track(4), // queued behind
            dummy_track(9), // new
            dummy_track(0), // queued in front
            dummy_track(9), // named twice
            dummy_track(2), // the playing track
        ],
    );
    assert_eq!(ids(&core), vec!["1", "2", "4", "9", "0", "3"]);
    assert_eq!(core.queue[core.current.unwrap()].id, "2");
    let mut unique = ids(&core);
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), core.queue.len(), "no track is queued twice");
}

/// A moved track keeps its place in the shuffle cycle: one that already played
/// is not played again, one that had not is still to come, and Previous still
/// walks back to what actually played.
#[test]
fn play_next_on_a_queued_track_keeps_the_shuffle_history() {
    let mut core = queue_core(5, Some(2));
    core.shuffle = true;
    core.shuffle_history = vec![4, 0, 2]; // played "4", "0", now "2"
    core.shuffle_cursor = 2;
    let played_before: Vec<String> = core
        .shuffle_history
        .iter()
        .map(|i| core.queue[*i].id.clone())
        .collect();

    insert_next(&mut core, vec![dummy_track(4), dummy_track(3)]);

    assert_eq!(ids(&core), vec!["0", "1", "2", "4", "3"]);
    let played_after: Vec<String> = core
        .shuffle_history
        .iter()
        .map(|i| core.queue[*i].id.clone())
        .collect();
    assert_eq!(
        played_after, played_before,
        "the same tracks, in the same order"
    );
    assert_eq!(
        core.queue[core.shuffle_history[core.shuffle_cursor]].id, "2",
        "the cursor still names the playing track"
    );
}

#[test]
fn insert_next_with_nothing_playing_starts_first() {
    let mut core = PlayerCore::default();
    let outcome = insert_next(&mut core, vec![dummy_track(4)]);
    assert!(matches!(outcome, AddOutcome::PlayIndex(0)));
    assert_eq!(ids(&core), vec!["4"]);
}

/// A `current` left over from the queue a concurrent `play_tracks` has just
/// replaced must not make the insertion point exceed the queue: `Vec::splice`
/// panics on an out-of-range start, so the point is clamped instead.
#[test]
fn insert_next_clamps_a_stale_current_instead_of_panicking() {
    let mut core = queue_core(2, Some(5)); // stale index from a longer queue
    let outcome = insert_next(&mut core, vec![dummy_track(9)]);
    assert!(matches!(outcome, AddOutcome::EmitOnly));
    assert_eq!(
        ids(&core),
        vec!["0", "1", "9"],
        "appended at the end of the queue that actually exists"
    );
}

#[test]
fn move_follows_the_playing_track() {
    let mut core = queue_core(4, Some(2)); // playing "2"
    assert!(move_in_queue(&mut core, 0, 3)); // "0" to the end
    assert_eq!(ids(&core), vec!["1", "2", "3", "0"]);
    assert_eq!(core.current, Some(1), "current follows track '2'");
}

#[test]
fn move_out_of_range_or_noop_is_rejected() {
    let mut core = queue_core(3, Some(0));
    assert!(!move_in_queue(&mut core, 0, 0), "no-op move");
    assert!(!move_in_queue(&mut core, 5, 1), "out of range");
}

/// The shuffle cycle is about *tracks*, not slots: a queue edit renumbers what
/// has already played instead of forgetting it. After four of six tracks have
/// played, removing one of them must leave exactly the two that never played
/// before the cycle ends — the old code cleared the history here, so the draw
/// pool was four tracks wide again and tracks heard moments ago came straight
/// back.
#[test]
fn removing_a_played_track_leaves_the_rest_of_the_cycle_intact() {
    let mut core = shuffled_core(6, 0);
    let mut played = vec![core.queue[0].id.clone()];
    played.extend(skip_forward(&mut core, 3));
    // Index 0 always holds the anchor, which played first and is never the
    // current track, so this is a removal before `current`.
    assert!(matches!(
        remove_from_queue(&mut core, 0),
        RemoveOutcome::EmitOnly
    ));
    let expected = unplayed_ids(&core, &played);
    assert_eq!(expected.len(), 2, "four of six tracks had played");
    assert_eq!(play_rest(&mut core), expected);
}

/// A removal *after* the current track leaves its index alone but still
/// renumbers the entries that shifted, so the played set survives it.
#[test]
fn removing_after_the_current_track_keeps_the_played_set() {
    // Queue ids "0".."5" (the ids match their indices, so the history reads as
    // tracks): this cycle played "3", then "5", then jumped back to "1".
    let mut core = queue_core(6, Some(1));
    core.shuffle = true;
    core.shuffle_history = vec![3, 5, 1];
    core.shuffle_cursor = 2;
    assert!(matches!(
        remove_from_queue(&mut core, 3),
        RemoveOutcome::EmitOnly
    ));
    assert_eq!(core.current, Some(1), "current is unchanged");
    assert_eq!(ids(&core), vec!["0", "1", "2", "4", "5"]);
    let played = vec!["3".to_owned(), "5".to_owned(), "1".to_owned()];
    let expected = unplayed_ids(&core, &played);
    assert_eq!(play_rest(&mut core), expected);
}

/// Removing the playing track hands the caller the index that took its slot,
/// which `play_index` anchors. The already-played tracks stay in the cycle, so
/// only the replacement and the never-played tracks are left.
#[test]
fn removing_the_playing_track_replaces_it_without_restarting_the_cycle() {
    // Played "0", then "2", then jumped to "4".
    let mut core = queue_core(6, Some(4));
    core.shuffle = true;
    core.shuffle_history = vec![0, 2, 4];
    core.shuffle_cursor = 2;
    core.state = PlaybackState::Playing;
    let RemoveOutcome::PlayIndex(i) = remove_from_queue(&mut core, 4) else {
        panic!("removing the playing track must name a replacement");
    };
    assert_eq!(i, 4, "the track that took its slot");
    jump(&mut core, i); // what `queue_remove`'s PlayIndex arm does
    assert_eq!(core.queue[i].id, "5");
    let played = vec!["0".to_owned(), "2".to_owned(), "4".to_owned()];
    let expected = unplayed_ids(&core, &played);
    assert_eq!(play_rest(&mut core), expected);
}

/// The one case where removing the playing track can put an already-played
/// track back on: the replacement is the new last track, and that has played. It
/// re-anchors at its place in the order, so Next replays the track that followed
/// it before drawing the never-played ones — the same rule a direct jump follows
/// — and the cycle still ends after those two.
#[test]
fn removing_the_last_playing_track_replays_from_its_place_in_the_order() {
    let mut core = queue_core(6, Some(5));
    core.shuffle = true;
    core.shuffle_history = vec![0, 4, 1, 5];
    core.shuffle_cursor = 3;
    core.state = PlaybackState::Playing;
    let RemoveOutcome::PlayIndex(i) = remove_from_queue(&mut core, 5) else {
        panic!("removing the playing track must name a replacement");
    };
    assert_eq!(i, 4, "clamped to the new last track");
    jump(&mut core, i); // "4" already played, so the cursor steps back to it
    assert_eq!(play_rest(&mut core), vec!["1", "2", "3"]);
}

/// Insert-next renumbers everything past the insertion point, so the played set
/// has to move with it; only the never-played tracks and the insert are left.
#[test]
fn inserting_next_keeps_the_rest_of_the_cycle() {
    let mut core = shuffled_core(6, 0);
    let mut played = vec![core.queue[0].id.clone()];
    played.extend(skip_forward(&mut core, 3));
    let cur = core.current.unwrap();
    assert!(matches!(
        insert_next(&mut core, vec![dummy_track(9)]),
        AddOutcome::EmitOnly
    ));
    assert_eq!(
        core.queue[cur + 1].id,
        "9",
        "lands right after the current track"
    );
    let expected = unplayed_ids(&core, &played);
    assert_eq!(expected.len(), 3, "two never played plus the insert");
    assert_eq!(play_rest(&mut core), expected);
}

/// A played track that sits *after* the insertion point is renumbered with the
/// queue, so Previous still walks back to the track that actually played.
#[test]
fn insert_next_shifts_played_entries_past_the_current_track() {
    // Played "4", then jumped back to "2"; "4" sits at index 4, past the insert.
    let mut core = queue_core(6, Some(2));
    core.shuffle = true;
    core.shuffle_history = vec![4, 2];
    core.shuffle_cursor = 1;
    assert!(matches!(
        insert_next(&mut core, vec![dummy_track(9)]),
        AddOutcome::EmitOnly
    ));
    assert_eq!(ids(&core), vec!["0", "1", "2", "9", "3", "4", "5"]);
    core.position = 0.0;
    let prev = pick_prev(&mut core).expect("a previous track");
    assert_eq!(
        core.queue[prev].id, "4",
        "the track that played before the current one"
    );
}

/// A move permutes the queue; the cycle is about tracks, so it survives every
/// reordering — the rest of the cycle is still exactly the tracks that never
/// played, whichever way the queue was reshuffled.
#[test]
fn moving_any_track_keeps_the_rest_of_the_cycle_intact() {
    for (from, to) in [(0, 5), (5, 0), (3, 1), (1, 4)] {
        let mut core = shuffled_core(6, 0);
        let mut played = vec![core.queue[0].id.clone()];
        played.extend(skip_forward(&mut core, 3));
        assert!(move_in_queue(&mut core, from, to));
        let expected = unplayed_ids(&core, &played);
        assert_eq!(expected.len(), 2, "four of six tracks had played");
        assert_eq!(play_rest(&mut core), expected, "move {from} → {to}");
    }

    // Moving the playing track itself: it stays current (by identity, wherever
    // it lands) and the cycle is still intact around it.
    let mut core = shuffled_core(6, 0);
    let mut played = vec![core.queue[0].id.clone()];
    played.extend(skip_forward(&mut core, 3));
    let cur = core.current.unwrap();
    assert!(move_in_queue(&mut core, cur, 0));
    assert_eq!(core.current, Some(0), "current follows the moved track");
    let expected = unplayed_ids(&core, &played);
    assert_eq!(play_rest(&mut core), expected, "the current track moved");
}

/// Previous walks back through the tracks that really played, in order, even
/// when the queue was reordered under it.
#[test]
fn a_move_keeps_previous_walking_the_real_play_order() {
    let mut core = shuffled_core(6, 0);
    let mut played = vec![core.queue[0].id.clone()];
    played.extend(skip_forward(&mut core, 3));
    // Reorder the queue out from under the history: last track to the front.
    assert!(move_in_queue(&mut core, 5, 0));
    let mut back = Vec::new();
    for _ in 0..3 {
        core.position = 0.0;
        let prev = pick_prev(&mut core).expect("a previous track");
        advance(&mut core, prev);
        back.push(core.queue[prev].id.clone());
    }
    assert_eq!(
        back,
        vec![played[2].clone(), played[1].clone(), played[0].clone()],
        "Previous retraces the played order in reverse"
    );
}

/// The seek bar's length while a track's stream is being fetched. `fetch_track`
/// reports 0.0 for an unknown length (the offline path always does, since it
/// hands back the file without probing it), and that zero must not become the
/// bar's range.
#[test]
fn preseed_duration_prefers_metadata_and_never_zeroes_a_known_length() {
    // The normal case: the new track's own length is shown immediately, so the
    // slider's range tracks the track actually selected.
    assert_eq!(preseed_duration(Some(200), 0.0), 200.0);
    // Offline/unknown length, but the bar already had a length to show: keep it
    // rather than collapsing to 0 for the whole fetch window.
    assert_eq!(preseed_duration(None, 180.0), 180.0);
    // Nothing known at all stays zero; the decoder's Duration is authoritative.
    assert_eq!(preseed_duration(None, 0.0), 0.0);
    // A metadata length of zero is treated as "known to be zero-length" only
    // because it is `Some`; it must not fall through to the stale previous.
    assert_eq!(preseed_duration(Some(0), 180.0), 0.0);
}

/// A row that learns its credits from playback gets the plain-text byline too.
///
/// Storing `artists` and leaving `artist` empty is the shape that used to
/// defeat the song matcher's credit check — the app's own library has eight rows
/// like it — so the enrichment that resolves the credits must fill both.
#[test]
fn a_resolved_credit_gets_a_plain_byline() {
    use rift_types::ArtistRef;
    let credits = vec![
        ArtistRef {
            id: Some("uc-daft-punk".into()),
            name: "Daft Punk".into(),
        },
        ArtistRef {
            id: None,
            name: "Pharrell Williams".into(),
        },
    ];
    assert_eq!(byline(&credits), "Daft Punk, Pharrell Williams");
    // No credits at all stays empty rather than a stray separator.
    assert_eq!(byline(&[]), "");
}

/// The redundant-write guard. A track's first play emits the queue twice (once
/// for the change, once after credit enrichment); the second carries an
/// identical snapshot and must not queue another disk write.
#[test]
fn an_unchanged_snapshot_is_not_persisted_again() {
    let snap = QueueSnapshot {
        tracks: vec![dummy_track(1), dummy_track(2)],
        current: Some(1),
        ..QueueSnapshot::default()
    };
    let mut last = None;

    assert!(
        session_changed(&mut last, &snap),
        "the first snapshot writes"
    );
    assert!(
        !session_changed(&mut last, &snap),
        "an identical snapshot must be skipped"
    );

    // Any real change writes again: current, modes, source, or the tracks.
    let moved = QueueSnapshot {
        current: Some(0),
        ..snap.clone()
    };
    assert!(session_changed(&mut last, &moved), "a new current writes");
    let reordered = QueueSnapshot {
        tracks: vec![dummy_track(2), dummy_track(1)],
        ..moved.clone()
    };
    assert!(session_changed(&mut last, &reordered), "a new order writes");
    let shuffled = QueueSnapshot {
        shuffle: true,
        ..reordered.clone()
    };
    assert!(
        session_changed(&mut last, &shuffled),
        "a mode change writes"
    );
    let resourced = QueueSnapshot {
        source: Some("liked".into()),
        ..shuffled.clone()
    };
    assert!(
        session_changed(&mut last, &resourced),
        "a source change writes"
    );

    // ...and the just-written snapshot is itself deduped.
    assert!(!session_changed(&mut last, &resourced));
}

/// Restoring the saved queue is best-effort: a missing file is the normal fresh
/// start, and a corrupt one is ignored (logged, not a panic). A valid snapshot
/// round-trips exactly, so the next launch restores tracks/modes/source.
#[test]
fn load_snapshot_tolerates_missing_corrupt_and_valid_files() {
    use crate::util::testing::TempDir;

    let dir = TempDir::new("player-snapshot-load");
    let path = dir.join("playback.json");
    assert!(
        load_snapshot(&path).is_none(),
        "a missing file is a fresh start"
    );

    std::fs::write(&path, b"{ this is not json").unwrap();
    assert!(
        load_snapshot(&path).is_none(),
        "a corrupt file must not panic the launch path"
    );

    let snapshot = QueueSnapshot {
        tracks: vec![dummy_track(1), dummy_track(2)],
        current: Some(1),
        shuffle: true,
        repeat: RepeatMode::All,
        source: Some("liked".into()),
    };
    crate::util::save_json(&path, &snapshot, "playback");
    assert_eq!(load_snapshot(&path), Some(snapshot));
}

// ---------------------------------------------------------------------------
// Seeded property test over sequences of commands
// ---------------------------------------------------------------------------
//
// Every test above drives one operation and checks the state it leaves. M10
// (the shuffle cycle forgetting what it had played across a queue edit) lived
// through two review sessions because that is all they did: the invariant is a
// property of *sequences*, so these drive the real functions the command layer
// calls, thousands of steps at a time, and assert the bookkeeping after every
// one. The seed is fixed so any failure is reproducible, and each message names
// the seed and step.

/// xorshift64. A fixed-seed generator is enough here and keeps the test free of
/// a dependency; it is never asked for cryptographic quality, only for a long,
/// reproducible walk over the state space.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// A value in `0..n` (`0` when `n` is zero).
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.next() % one_in == 0
    }
}

/// The state `start_playback` commits for a hard start: the track becomes
/// current, the prefetched crossfade pick is dropped, and the position resets.
/// The fetch/decode that follows is modelled as succeeding (`Playing`), since
/// only the queue bookkeeping is under test here.
fn start_like(core: &mut PlayerCore, index: usize) {
    // The real claim (`start_playback`'s under-lock half), so the model follows
    // the code instead of a copy of it; the fetch + decode that then commit
    // `Playing` are collapsed into the assignment.
    if claim_play(core, index).is_some() {
        core.state = PlaybackState::Playing;
    }
}

/// `play_index` as the commands run it: an out-of-range jump is ignored, a real
/// one clears the failure budget, hands a reserved crossfade pick back, anchors
/// the cycle under shuffle, and starts. The real under-lock half again.
fn jump_like(core: &mut PlayerCore, index: usize) {
    if prepare_play_index(core, index, None).is_some() {
        core.state = PlaybackState::Playing;
    }
}

/// One to three tracks, occasionally reusing an id that is already queued so the
/// real add paths' de-duplication is exercised by a rejection, not assumed.
fn random_tracks(core: &PlayerCore, rng: &mut Rng, next_id: &mut usize, max: usize) -> Vec<Track> {
    let n = 1 + rng.below(max);
    (0..n)
        .map(|_| {
            if !core.queue.is_empty() && rng.chance(4) {
                core.queue[rng.below(core.queue.len())].clone()
            } else {
                let id = *next_id;
                *next_id += 1;
                dummy_track(id)
            }
        })
        .collect()
}

/// What one random command did, for the invariants that only apply to some of
/// them.
struct Step {
    /// The command, for failure messages.
    label: String,
    /// A queue *edit*: the operations that must not lose the played set (M10).
    edit: bool,
    /// The command ended by making a specific track current through an anchored
    /// path (a jump, a Next/auto-advance, a Previous, a committed crossfade, a
    /// shuffle toggle), so the cursor must name it afterwards. A prefetch is not
    /// one of these: it deliberately runs the cycle one entry ahead of playback.
    settles: bool,
}

impl Step {
    fn new(label: String, edit: bool, settles: bool) -> Self {
        Self {
            label,
            edit,
            settles,
        }
    }
}

/// Apply one random command the way the command layer does: call the real pure
/// function, then perform the state updates its caller performs (`play_index`,
/// `play_next`, `queue_remove`, `queue_clear`, `play_tracks`, …).
fn apply_random_step(core: &mut PlayerCore, rng: &mut Rng, next_id: &mut usize) -> Step {
    match rng.below(14) {
        0 => {
            let index = rng.below(core.queue.len() + 2);
            jump_like(core, index);
            Step::new(
                format!("play_index({index})"),
                false,
                index < core.queue.len(),
            )
        }
        1 => {
            let manual = rng.chance(2);
            // An automatic advance under repeat-one hands back the track that is
            // already playing without touching the cycle, so it settles nothing.
            let replaying = !manual && core.repeat == RepeatMode::One;
            let advanced = match pick_next(core, manual) {
                Some(i) => {
                    start_like(core, i);
                    true
                }
                // `play_next` stops when the cycle ends; `stop` leaves the
                // current track in place.
                None => {
                    core.position = 0.0;
                    false
                }
            };
            Step::new(
                format!("play_next(manual={manual})"),
                false,
                advanced && !replaying,
            )
        }
        2 => {
            // A Previous pressed part-way through restarts the track instead of
            // stepping back (`pick_prev` reads `position`). Either way it hands
            // a reserved crossfade pick back first, so the cursor ends on the
            // track it returns.
            core.position = if rng.chance(3) { 5.0 } else { 0.0 };
            let picked = pick_prev(core);
            if let Some(i) = picked {
                start_like(core, i);
            }
            Step::new("play_prev".to_owned(), false, picked.is_some())
        }
        3 => {
            let index = rng.below(core.queue.len() + 2);
            let mut settles = false;
            match remove_from_queue(core, index) {
                RemoveOutcome::PlayIndex(i) => {
                    jump_like(core, i);
                    settles = true;
                }
                RemoveOutcome::Stop => {
                    core.state = PlaybackState::Stopped;
                    core.position = 0.0;
                }
                // The silent replacement: the command stops the transport and
                // leaves `current` on the track that took the slot.
                RemoveOutcome::SelectIndex(_) => cancel_playback(core),
                RemoveOutcome::None | RemoveOutcome::EmitOnly => {}
            }
            Step::new(format!("remove({index})"), true, settles)
        }
        4 => {
            let tracks = random_tracks(core, rng, next_id, 3);
            let started = matches!(insert_next(core, tracks), AddOutcome::PlayIndex(_));
            if started {
                // The only insert that starts playback is the empty-queue one,
                // which always starts index 0.
                jump_like(core, 0);
            }
            Step::new("insert_next".to_owned(), true, started)
        }
        5 => {
            let tracks = random_tracks(core, rng, next_id, 3);
            let start = match append_tracks(core, tracks) {
                AddOutcome::PlayIndex(i) => Some(i),
                AddOutcome::EmitOnly => None,
            };
            if let Some(i) = start {
                jump_like(core, i);
            }
            Step::new("append_tracks".to_owned(), true, start.is_some())
        }
        6 => {
            let from = rng.below(core.queue.len() + 1);
            let to = rng.below(core.queue.len() + 1);
            move_in_queue(core, from, to);
            Step::new(format!("move({from},{to})"), true, false)
        }
        7 => {
            // `toggle_shuffle`: the command now delegates straight to the pure
            // transition, so this is the real behaviour — mode flip, history
            // re-anchor, and the stale-pick invalidation included.
            toggle_shuffle(core);
            Step::new("toggle_shuffle".to_owned(), false, core.current.is_some())
        }
        8 => {
            cycle_repeat(core);
            Step::new("cycle_repeat".to_owned(), false, false)
        }
        9 => {
            // The pure step of `begin_crossfade`: draw ahead of time and pin the
            // pick. The position/state gates that decide *when* it arms don't
            // change this transition. This is the one command that legitimately
            // leaves the cursor ahead of the playing track.
            if core.pending_next.is_none() && core.repeat != RepeatMode::One {
                reserve_next(core);
            }
            Step::new("prefetch_crossfade".to_owned(), false, false)
        }
        10 => {
            // The pure step of the commit once the fetch lands and nothing has
            // advanced: the real function, so a missing anchor is caught here.
            let committed = core.pending_next.is_some_and(|i| i < core.queue.len());
            if committed {
                let index = core.pending_next.expect("checked above");
                commit_crossfade(core, index);
            }
            Step::new("commit_crossfade".to_owned(), false, committed)
        }
        11 => {
            // `queue_clear`: the queue and the bookkeeping go together.
            core.queue.clear();
            core.current = None;
            core.source = None;
            core.shuffle_history.clear();
            core.shuffle_cursor = 0;
            core.pending_next = None;
            core.state = PlaybackState::Stopped;
            core.position = 0.0;
            Step::new("queue_clear".to_owned(), false, false)
        }
        12 => {
            // Pause / resume: no bookkeeping of its own, but it is what makes a
            // removal of the current track take the silent `SelectIndex` path
            // instead of starting the replacement.
            core.state = match core.state {
                PlaybackState::Playing => PlaybackState::Paused,
                PlaybackState::Paused => PlaybackState::Playing,
                other => other,
            };
            Step::new("toggle_pause".to_owned(), false, false)
        }
        _ => {
            // `play_tracks`: a new queue starts a fresh cycle, then plays the
            // requested index (`start >= len` is rejected before anything).
            let n = 1 + rng.below(6);
            let start = rng.below(n + 1);
            let tracks: Vec<Track> = (0..n)
                .map(|_| {
                    let id = *next_id;
                    *next_id += 1;
                    dummy_track(id)
                })
                .collect();
            if start < n {
                core.queue = tracks;
                core.source = Some("random-queue".into());
                core.shuffle_history.clear();
                core.shuffle_cursor = 0;
                jump_like(core, start);
                Step::new("play_tracks".to_owned(), false, true)
            } else {
                Step::new("play_tracks(rejected)".to_owned(), false, false)
            }
        }
    }
}

/// The ids the history names, in order: the cycle's played set. A pick a
/// crossfade prefetch appended and still holds is left out — it is reserved,
/// not played, and an edit hands it back to the draw pool on purpose.
fn played_ids(core: &PlayerCore) -> Vec<String> {
    let reserved = core
        .pending_next
        .filter(|_| core.pending_next_appended)
        .filter(|pick| core.shuffle_history.last() == Some(pick));
    core.shuffle_history
        .iter()
        .filter(|i| Some(**i) != reserved)
        .map(|i| core.queue[*i].id.clone())
        .collect()
}

/// The id of the queue index the cursor names.
fn cursor_id(core: &PlayerCore) -> String {
    core.queue[core.shuffle_history[core.shuffle_cursor]]
        .id
        .clone()
}

/// Structural invariants after every command. Each is asserted, not
/// re-established: the property is that the functions maintain them.
fn assert_bookkeeping(core: &PlayerCore, seed: u64, step: usize, what: &str) {
    let at = format!("seed {seed:#x} step {step} after {what}");
    let len = core.queue.len();
    for (pos, index) in core.shuffle_history.iter().enumerate() {
        assert!(
            *index < len,
            "{at}: shuffle_history[{pos}] = {index} is not a live index (queue has {len})"
        );
        // Entries are unique by design: `pick_next` only draws from the pool
        // (and `seed_shuffle_anchor` moves the cursor onto an entry that already
        // exists), so a duplicate would mean a track repeated before its cycle
        // was out.
        assert!(
            !core.shuffle_history[..pos].contains(index),
            "{at}: shuffle_history lists {index} twice: {:?}",
            core.shuffle_history
        );
    }
    if core.shuffle_history.is_empty() {
        assert_eq!(
            core.shuffle_cursor, 0,
            "{at}: an empty history leaves no cursor"
        );
    } else {
        // `pick_prev` reads `history[cursor]` without a bounds check.
        assert!(
            core.shuffle_cursor < core.shuffle_history.len(),
            "{at}: cursor {} is out of range for history {:?}",
            core.shuffle_cursor,
            core.shuffle_history
        );
    }
    if let Some(cur) = core.current {
        assert!(
            cur < len,
            "{at}: current {cur} is not a live index (queue has {len})"
        );
    }
    if let Some(pending) = core.pending_next {
        // A pinned pick is only ever read as `pick_next`'s next track, and that
        // read re-checks the bound, but the command layer only ever pins a live
        // index in the first place.
        assert!(
            pending < len,
            "{at}: pending_next {pending} is not a live index (queue has {len})"
        );
    }
    if core.shuffle {
        match core.current {
            // The playing track must be in the played set. The draw pool is
            // "every index not in the history", so a current track missing from
            // it can be drawn again — Next would restart the track already
            // playing.
            Some(cur) => {
                assert!(
                    core.shuffle_history.contains(&cur),
                    "{at}: the playing track {cur} is not in the played set {:?}, so Next can redraw it",
                    core.shuffle_history
                );
                // And the cursor names it, with exactly one exception: while a
                // prefetch holds a pick, the cursor is on that reservation (that
                // is what makes the pick reusable) and the playing track is the
                // entry right before it. A pick dropped without playing is
                // handed back — the cursor returns to the playing track — so
                // nothing leaves the cursor ahead once the pin is gone.
                match core.pending_next {
                    None => assert_eq!(
                        core.shuffle_history.get(core.shuffle_cursor),
                        Some(&cur),
                        "{at}: no pick is reserved, so the cursor must name the current track {cur} (history {:?}, cursor {})",
                        core.shuffle_history,
                        core.shuffle_cursor
                    ),
                    Some(pending) if pending != cur => assert_eq!(
                        core.shuffle_cursor
                            .checked_sub(1)
                            .and_then(|before| core.shuffle_history.get(before)),
                        Some(&cur),
                        "{at}: the reserved pick {pending} must directly follow the current track {cur} (history {:?}, cursor {})",
                        core.shuffle_history,
                        core.shuffle_cursor
                    ),
                    // A one-track queue under repeat-all "reserves" the track
                    // that is already playing; the cursor names it either way.
                    Some(_) => {}
                }
            }
            None => assert!(
                core.shuffle_history.is_empty(),
                "{at}: nothing is playing but the history still holds {:?}",
                core.shuffle_history
            ),
        }
        // A live pin is always the entry the cursor names: `pick_next` leaves the
        // cursor on the track it reserves, and every command that rewrites the
        // history drops the pin (`toggle_shuffle` included, since the fix). This
        // is the assertion that catches a reset reintroducing the old
        // keep-the-pick behaviour at the step that resets it.
        if let Some(pending) = core.pending_next {
            assert_eq!(
                core.shuffle_history.get(core.shuffle_cursor),
                Some(&pending),
                "{at}: the pinned pick {pending} is not the entry the cursor names (history {:?}, cursor {})",
                core.shuffle_history,
                core.shuffle_cursor
            );
        }
    }
}

/// The strong form of the cursor invariant, asserted where it *must* hold: a
/// command that makes a new track current through an anchored path — a jump, a
/// Next/auto-advance, a Previous, a committed crossfade, a shuffle toggle — has
/// to leave the cursor naming that track, with no pick reserved. It does not
/// hold between a prefetch and the command that plays or releases the reserved
/// pick; see the note in `assert_bookkeeping` for exactly what is permitted
/// then.
fn assert_cursor_names_current(core: &PlayerCore, seed: u64, step: usize, what: &str) {
    if !core.shuffle {
        return;
    }
    if let Some(cur) = core.current {
        assert_eq!(
            core.shuffle_history.get(core.shuffle_cursor),
            Some(&cur),
            "seed {seed:#x} step {step} after {what}: the cursor must name the track playback settled on (history {:?}, cursor {}, current {cur})",
            core.shuffle_history,
            core.shuffle_cursor
        );
    }
}

/// M10 as a property: an edit may renumber the played set, but a track that has
/// played this cycle and is still in the queue must not fall out of it — that
/// is exactly what "the edit forgot what it played" looked like.
fn assert_no_played_track_was_lost(
    core: &PlayerCore,
    before: &[String],
    seed: u64,
    step: usize,
    what: &str,
) {
    let after = played_ids(core);
    let lost: Vec<String> = before
        .iter()
        .filter(|id| !after.contains(*id) && core.queue.iter().any(|t| &t.id == *id))
        .cloned()
        .collect();
    assert!(
        lost.is_empty(),
        "seed {seed:#x} step {step} after {what}: the edit dropped played tracks {lost:?} from the cycle (was {before:?}, now {after:?})"
    );
}

/// Play the rest of the cycle out on the bookkeeping alone (state saved and
/// restored, so the surrounding sequence is unaffected): auto-advance must never
/// replay a track, and with repeat off it must stop exactly when every track in
/// the queue has played. That is the invariant the hand-written cycle tests
/// assert, checked here from whatever state the sequence reached.
fn assert_cycle_is_sound(core: &mut PlayerCore, seed: u64, step: usize, what: &str) {
    if !core.shuffle || core.queue.len() < 2 || core.current.is_none() {
        return;
    }
    let at = format!(
        "seed {seed:#x} step {step} after {what} ({} tracks, history {:?}, cursor {}, current {:?}, pending {:?})",
        core.queue.len(),
        core.shuffle_history,
        core.shuffle_cursor,
        core.current,
        core.pending_next
    );
    let saved = (
        core.current,
        core.repeat,
        core.shuffle_history.clone(),
        core.shuffle_cursor,
        core.pending_next,
        core.pending_next_appended,
    );
    core.repeat = RepeatMode::Off;
    let entered_on = core.current;
    let mut played: Vec<String> = Vec::new();
    while let Some(next) = pick_next(core, false) {
        assert!(
            next < core.queue.len(),
            "{at}: pick_next returned {next} for a {}-track queue",
            core.queue.len()
        );
        if played.is_empty() {
            // Auto-advance must never restart the track that just ended: the
            // pool excludes it precisely so a cycle doesn't repeat back-to-back,
            // and the fresh-cycle branch filters it out too.
            assert_ne!(
                Some(next),
                entered_on,
                "{at}: auto-advance restarted the track that was already playing"
            );
        }
        let id = core.queue[next].id.clone();
        assert!(
            !played.contains(&id),
            "{at}: the cycle replayed \"{id}\" before every track had played: {played:?}"
        );
        played.push(id);
        core.current = Some(next);
        assert!(
            played.len() <= core.queue.len(),
            "{at}: auto-advance never stopped after {played:?}"
        );
    }
    assert_eq!(
        core.shuffle_history.len(),
        core.queue.len(),
        "{at}: a completed cycle must have played every track once"
    );
    let (current, repeat, history, cursor, pending, appended) = saved;
    core.current = current;
    core.repeat = repeat;
    core.shuffle_history = history;
    core.shuffle_cursor = cursor;
    core.pending_next = pending;
    core.pending_next_appended = appended;
}

/// The sequence test. Seeds are fixed; each failure message names the seed, the
/// step and the command, so a run is reproducible by rerunning this test.
#[test]
fn random_command_sequences_keep_the_shuffle_bookkeeping_sound() {
    const SEEDS: [u64; 4] = [
        0x9E37_79B9_7F4A_7C15,
        0xDEAD_BEEF_CAFE_BABE,
        0x0123_4567_89AB_CDEF,
        0x0BAD_F00D_DEAD_BEEF,
    ];
    const STEPS: usize = 2_000;

    for seed in SEEDS {
        let mut rng = Rng::new(seed);
        // Vary the starting shape so the four walks don't all leave the same
        // state: 2–8 tracks, shuffle on or off, anchored on a real track.
        let n = 2 + rng.below(7);
        let start = rng.below(n);
        let mut core = PlayerCore {
            queue: (0..n).map(dummy_track).collect(),
            current: Some(start),
            shuffle: rng.chance(2),
            shuffle_history: vec![start],
            shuffle_cursor: 0,
            crossfade: 10.0,
            duration: 180.0,
            ..PlayerCore::default()
        };
        let mut next_id = 1_000;
        for step in 0..STEPS {
            let before = played_ids(&core);
            let applied = apply_random_step(&mut core, &mut rng, &mut next_id);
            assert_bookkeeping(&core, seed, step, &applied.label);
            if applied.settles {
                assert_cursor_names_current(&core, seed, step, &applied.label);
            }
            if applied.edit {
                assert_no_played_track_was_lost(&core, &before, seed, step, &applied.label);
            }
            assert_cycle_is_sound(&mut core, seed, step, &applied.label);
        }
    }
}

// ---------------------------------------------------------------------------
// The prefetch/cursor states the property test settled
// ---------------------------------------------------------------------------

/// The prefetch deliberately runs the cycle ahead of playback: `pick_next`
/// advances the cursor onto the track it draws, and `begin_crossfade` pins that
/// pick so the crossfade commit or the end-of-track advance can reuse it. So
/// between the draw and that advance the cursor names the *reserved* track while
/// `current` is still the previous one. That is the state seed 0x9e3779b97f4a7c15
/// step 15 reached (`history [4, 5, 0], cursor 2, current 5`), and it is by
/// design, not a lost cursor: the playing track stays in the played set
/// throughout, and the advance that plays the pick leaves the cursor naming it.
/// Asserting "the cursor always names the playing track" would be wrong here;
/// `random_command_sequences_keep_the_shuffle_bookkeeping_sound` instead asserts
/// the strong form on the commands that must settle it (a jump, a Next, a
/// committed crossfade, a toggle) and this pins the permitted intermediate state.
#[test]
fn a_prefetched_pick_leads_the_cursor_until_it_is_played() {
    // Played "2", then "0", then stepped back: "0" is playing and "3" is the
    // entry Next would replay.
    let mut core = queue_core(4, Some(0));
    core.shuffle = true;
    core.shuffle_history = vec![2, 0, 3];
    core.shuffle_cursor = 1;
    // The prefetch draws it: the cursor moves onto "3" — the pick it pins —
    // while "0" is still playing.
    let next = pick_next(&mut core, false).expect("a next track");
    core.pending_next = Some(next);
    assert_eq!(next, 3, "the replay the cursor stepped onto");
    assert_eq!(
        cursor_id(&core),
        "3",
        "the cursor leads onto the reserved track"
    );
    assert_eq!(core.current, Some(0), "playback has not moved yet");
    assert!(
        core.shuffle_history.contains(&0),
        "the playing track stays in the played set while the pick waits"
    );

    // The end-of-track advance consumes the pin, and now the cursor must name
    // the track that is playing.
    let played = pick_next(&mut core, false).expect("the pinned pick");
    advance(&mut core, played);
    assert_eq!(core.current, Some(3));
    assert_eq!(
        cursor_id(&core),
        "3",
        "once the pick plays, the cursor names it"
    );
}

/// The property test's other finding (seed 0x9e3779b97f4a7c15 step 686): at the
/// end of a complete cycle a prefetch draws the *next* cycle's first track, and
/// that draw happens while the last track is still playing. If the pick never
/// plays — here the user presses Previous, and a hard start drops the pin — the
/// track that is still playing has to stay in the played set, or the draw pool
/// hands it straight back to the next advance.
#[test]
fn a_cycle_rollover_keeps_the_playing_track_in_the_played_set() {
    // A five-track cycle has played out completely, ending on "4".
    let mut core = queue_core(5, Some(4));
    core.shuffle = true;
    core.repeat = RepeatMode::All;
    core.shuffle_history = vec![1, 3, 0, 2, 4];
    core.shuffle_cursor = 4;
    // The prefetch's draw rolls into a fresh cycle there and then, pinning the
    // first track of the new cycle.
    let pick = pick_next(&mut core, false).expect("a fresh cycle");
    core.pending_next = Some(pick);
    assert_ne!(
        pick, 4,
        "a fresh cycle doesn't start on the track just played"
    );

    // The user presses Previous before it plays; `start_playback` drops the pin.
    core.position = 0.0;
    let prev = pick_prev(&mut core).expect("a previous track");
    advance(&mut core, prev);
    core.pending_next = None;
    assert_eq!(prev, 4, "Previous replays the track that just played");
    assert!(
        core.shuffle_history.contains(&core.current.unwrap()),
        "the playing track stays in the played set even though the pick was dropped"
    );
    // …and the next advance cannot restart it.
    let next = pick_next(&mut core, false).expect("a next track");
    assert_ne!(next, 4, "auto-advance must not restart the playing track");
}

/// The consumers' anchors are defence-in-depth, and this is the state they
/// protect: a pin the history does not name. No command leaves one any more —
/// every history reset drops the pin, `toggle_shuffle` included — so the
/// property harness cannot reach it (it models the fixed command) and the state
/// is built directly here. It is pinned because an invariant belongs with the
/// consumer that relies on it, and because a guard only the removed path could
/// reach would otherwise be a mutation survivor. This is the scenario the
/// property test found at seed 0x9e3779b97f4a7c15 step 241, when `toggle_shuffle`
/// still kept the pick: the track that then played was missing from the played
/// set, so the cycle check replayed it.
#[test]
fn a_pin_the_history_does_not_name_is_anchored_when_it_plays() {
    // "1" is playing and has played this cycle; the pin names "2", which has no
    // entry of its own.
    let mut core = queue_core(4, Some(1));
    core.shuffle = true;
    core.shuffle_history = vec![1];
    core.shuffle_cursor = 0;
    core.pending_next = Some(2);

    let played = pick_next(&mut core, false).expect("the pinned pick");
    advance(&mut core, played);
    assert_eq!(played, 2);
    assert_eq!(
        cursor_id(&core),
        "2",
        "the pin becomes the cycle's current point"
    );
    // …so the track that just started is out of the draw pool: the rest of the
    // cycle is exactly the tracks that have never played.
    assert_eq!(play_rest(&mut core), vec!["0", "3"]);
}

/// The same guarantee through the commit consumer, which is why the crossfade
/// commit's pure half is a function of its own: it makes a pin current, and a
/// current track missing from the played set is a track Next can redraw. (Found
/// at seed 0xdeadbeefcafebabe step 1459, while the command still kept the pin.)
#[test]
fn a_pin_the_history_does_not_name_is_anchored_when_the_crossfade_commits() {
    let mut core = queue_core(4, Some(1));
    core.shuffle = true;
    core.shuffle_history = vec![1];
    core.shuffle_cursor = 0;
    core.pending_next = Some(2);

    commit_crossfade(&mut core, 2);
    assert_eq!(core.current, Some(2));
    assert_eq!(
        cursor_id(&core),
        "2",
        "committing the pin anchors the cursor on it"
    );
    assert_eq!(play_rest(&mut core), vec!["0", "3"]);
}

/// The clamp in `remap_history` is reachable, and this is the path: a prefetch
/// has reserved "0" and left the cursor naming it while "1" is still playing, so
/// the user removing that reserved track is an ordinary edit (`EmitOnly` — not
/// the playing track), and nothing re-seeds the cursor afterwards. Without the
/// clamp it would point one past the end of the remapped history. (Property test
/// seed 0x9e3779b97f4a7c15 step 709, which reports `cursor 1 is out of range for
/// history [0]` when the clamp is removed.)
#[test]
fn removing_the_track_a_prefetch_reserved_keeps_the_cursor_in_range() {
    // Played "2", then a prefetch reserved "0"; "1" is still playing.
    let mut core = queue_core(4, Some(1));
    core.shuffle = true;
    core.shuffle_history = vec![2, 0];
    core.shuffle_cursor = 1;
    core.pending_next = Some(0);

    assert!(matches!(
        remove_from_queue(&mut core, 0),
        RemoveOutcome::EmitOnly
    ));
    assert_eq!(ids(&core), vec!["1", "2", "3"]);
    assert_eq!(core.shuffle_history, vec![1]);
    assert!(
        core.shuffle_cursor < core.shuffle_history.len(),
        "the cursor stays in range for pick_prev's unchecked history[cursor]"
    );

    // The consequence: Previous restarts the playing track rather than stepping
    // back from a position the cursor no longer has an entry for.
    core.position = 0.0;
    let prev = pick_prev(&mut core).expect("a previous track");
    assert_eq!(core.queue[prev].id, "1", "the playing track is restarted");
}

/// `toggle_shuffle`'s transition, and the reason it is a function of its own:
/// the command used to re-anchor the history while leaving a prefetched pick
/// alive, so a pick drawn under the old mode could still play after the user
/// changed modes — and, with the history rewritten under it, without being
/// anchored when it did. The pin is now dropped and the crossfade un-armed,
/// exactly as `cycle_repeat` documents for the same reason.
#[test]
fn toggle_shuffle_flips_the_mode_and_invalidates_a_prefetched_pick() {
    let mut core = queue_core(3, Some(1));
    core.shuffle_history = vec![0, 2, 1];
    core.shuffle_cursor = 2;
    core.pending_next = Some(0);
    core.crossfade_armed_for = Some(core.generation);

    toggle_shuffle(&mut core);
    assert!(core.shuffle, "off → on");
    assert_eq!(
        core.shuffle_history,
        vec![1],
        "the cycle re-anchors on the playing track"
    );
    assert_eq!(core.shuffle_cursor, 0);
    assert_eq!(core.pending_next, None, "the stale prefetch is dropped");
    assert_eq!(
        core.crossfade_armed_for, None,
        "and un-armed so a fresh target is drawn under the new mode"
    );

    // …and back the other way, with another prefetch in flight.
    core.pending_next = Some(2);
    core.crossfade_armed_for = Some(core.generation);
    toggle_shuffle(&mut core);
    assert!(!core.shuffle, "on → off");
    assert_eq!(core.shuffle_history, vec![1]);
    assert_eq!(core.shuffle_cursor, 0);
    assert_eq!(core.pending_next, None);
    assert_eq!(core.crossfade_armed_for, None);
}

/// The observable consequence of dropping the pick: a track drawn under the old
/// mode must not play once the user has changed modes. Shuffle is on and a
/// crossfade has drawn shuffled pick "3"; the user turns shuffle off
/// mid-prefetch, so the end-of-track advance follows queue order (0 → 1) instead
/// of the stale shuffled pick.
#[test]
fn a_toggle_off_mid_prefetch_draws_under_the_new_mode_not_the_stale_pick() {
    let mut core = queue_core(5, Some(0));
    core.shuffle = true;
    core.shuffle_history = vec![0];
    core.shuffle_cursor = 0;
    core.pending_next = Some(3); // drawn under shuffle
    core.crossfade_armed_for = Some(core.generation);

    toggle_shuffle(&mut core);

    assert!(!core.shuffle);
    assert_eq!(core.pending_next, None, "the shuffled pick is not reused");
    assert_eq!(
        pick_next(&mut core, false),
        Some(1),
        "the next track follows the queue order of the mode now in force"
    );
}

// ---------------------------------------------------------------------------
// The crossfade window: arming, and exactly-once commit
// ---------------------------------------------------------------------------
//
// The arming rule used to live inline in the position watcher and the commit
// rule inside an async fetch task, where neither could be tested. They are pure
// functions now (`should_arm_crossfade`, `crossfade_hold`), and these tests pin
// the behaviour that used to be only implied by the comments.

/// The crossfade play-identity contract: the id sent with
/// `AudioCmd::Crossfade` must be exactly the generation `commit_crossfade`
/// assigns when the acknowledgement lands. The audio thread starts the incoming
/// track before the manager commits it, so until the commit makes that generation
/// current every event it emits is dropped; if the two drifted apart, the
/// committed track's own ticks and natural end would be dropped forever.
#[test]
fn a_crossfade_commits_the_play_id_it_handed_the_audio_thread() {
    let mut core = crossfade_core();
    core.generation = 7;
    core.pending_next = Some(1);
    let anchor = core.generation;
    let play_id = crossfade_play_id(anchor);
    assert_eq!(play_id, anchor + 1, "the committed generation");

    // The target starts (and may tick) before the acknowledgement commits it:
    // that audio is not the manager's current play yet, so its events are
    // dropped rather than overwriting the outgoing track.
    assert!(!audio_event_applies(
        &core,
        play_id,
        AudioEventKind::Position
    ));

    commit_crossfade(&mut core, 1);
    assert_eq!(core.generation, play_id, "the commit assigns the sent id");
    assert!(
        audio_event_applies(&core, play_id, AudioEventKind::Position),
        "after the commit the new track's own events apply"
    );
}

/// The crossfade arming rule: arm once, inside the overlap window, and re-arm
/// only for a new track.
#[test]
fn crossfade_arms_once_inside_the_overlap_window() {
    let mut core = crossfade_core();
    // Outside the window an early tick must not draw the next track.
    assert!(!should_arm_crossfade(&mut core, 100.0));
    assert_eq!(core.crossfade_armed_for, None, "not armed yet");
    // Inside the window it arms…
    assert!(should_arm_crossfade(&mut core, 191.0));
    assert_eq!(core.crossfade_armed_for, Some(core.generation));
    // …and only once for this track.
    assert!(!should_arm_crossfade(&mut core, 192.0));
    // A new play request (generation) can arm again.
    core.generation += 2;
    assert!(should_arm_crossfade(&mut core, 195.0));
}

/// The next track starts downloading before the overlap window opens, and the
/// fade itself waits for the window. Fetching only once it was open cut the
/// outgoing track off mid-fade.
#[test]
fn the_next_track_is_fetched_before_the_fade_is_due() {
    let mut core = crossfade_core(); // 200 s long, 10 s crossfade
    core.position = 176.0;
    assert!(should_arm_crossfade(&mut core, 176.0), "24 s left: fetch");
    core.pending_next = Some(1);
    assert_eq!(
        crossfade_hold(&core, core.generation, 1),
        CrossfadeHold::OutsideWindow,
        "but do not fade yet"
    );
    core.position = 190.0;
    assert_eq!(
        crossfade_hold(&core, core.generation, 1),
        CrossfadeHold::None
    );
    assert_eq!(crossfade_fade(&core).as_secs_f64(), 10.0);

    // A download that only finished with 4 s left fades over those 4 s.
    core.position = 196.0;
    assert_eq!(crossfade_fade(&core).as_secs_f64(), 4.0);

    // Crossfade switched off meanwhile: the window never opens.
    core.crossfade = 0.0;
    assert_eq!(
        crossfade_hold(&core, core.generation, 1),
        CrossfadeHold::OutsideWindow
    );
}

/// The reported bug: with a 12 s crossfade a 10 s interlude was faded out from
/// its first moment, while still fading in. The overlap is at most half a track.
#[test]
fn a_short_track_is_not_crossfaded_away() {
    let mut core = crossfade_core();
    core.crossfade = 12.0;
    core.duration = 10.0;
    core.pending_next = Some(1);
    for (position, hold) in [
        (0.2, CrossfadeHold::OutsideWindow),
        (4.9, CrossfadeHold::OutsideWindow),
        (5.0, CrossfadeHold::None),
    ] {
        core.position = position;
        assert_eq!(
            crossfade_hold(&core, core.generation, 1),
            hold,
            "{position}"
        );
    }
    assert_eq!(crossfade_fade(&core).as_secs_f64(), 5.0);
}

/// A queue edit after the pick was reserved must not cost the transition its
/// crossfade, nor let the prefetch it dropped act on the pick that replaces it —
/// even when both sit at the same index.
#[test]
fn an_edit_after_the_reservation_makes_room_for_a_new_one() {
    let mut core = crossfade_core();
    core.queue.push(dummy_track(2));
    assert!(should_arm_crossfade(&mut core, 180.0));
    let first = reserve_next(&mut core).expect("a pick");
    let first_reservation = core.reservation;
    assert_eq!(first, 1);

    remove_from_queue(&mut core, 1);
    assert_eq!(core.pending_next, None);
    assert!(should_arm_crossfade(&mut core, 180.2), "armed again");
    let second = reserve_next(&mut core).expect("a pick");
    assert_eq!(second, first, "the same index, another track");

    core.position = 195.0;
    let generation = core.generation;
    assert_eq!(
        prefetch_hold(&core, generation, first, first_reservation),
        CrossfadeHold::Stale
    );
    assert_eq!(
        prefetch_hold(&core, generation, second, core.reservation),
        CrossfadeHold::None
    );
}

/// The last track found nothing to fade into; a track added after that is found.
#[test]
fn a_track_added_near_the_end_of_the_queue_still_gets_a_crossfade() {
    let mut core = crossfade_core();
    core.queue.truncate(1);
    assert!(should_arm_crossfade(&mut core, 180.0));
    assert_eq!(reserve_next(&mut core), None);
    append_tracks(&mut core, vec![dummy_track(1)]);
    assert!(should_arm_crossfade(&mut core, 180.2));
    assert_eq!(reserve_next(&mut core), Some(1));
}

/// Every reason the watcher must *not* start a crossfade.
#[test]
fn crossfade_does_not_arm_when_it_cannot_apply() {
    // Disabled.
    let mut core = crossfade_core();
    core.crossfade = 0.0;
    assert!(!should_arm_crossfade(&mut core, 199.0));

    // Only while actually playing.
    for state in [
        PlaybackState::Loading,
        PlaybackState::Paused,
        PlaybackState::Stopped,
    ] {
        let mut core = crossfade_core();
        core.state = state;
        assert!(
            !should_arm_crossfade(&mut core, 199.0),
            "must not arm while {state:?}"
        );
    }

    // Repeat-one replays the track, it does not overlap it with another.
    let mut core = crossfade_core();
    core.repeat = RepeatMode::One;
    assert!(!should_arm_crossfade(&mut core, 199.0));

    // A prefetched target is already in flight: don't draw a second.
    let mut core = crossfade_core();
    core.pending_next = Some(1);
    assert!(!should_arm_crossfade(&mut core, 199.0));

    // An unknown or non-finite length cannot be judged.
    let mut core = crossfade_core();
    core.duration = 0.0;
    assert!(!should_arm_crossfade(&mut core, 199.0));
    let mut core = crossfade_core();
    core.duration = f64::NAN;
    assert!(!should_arm_crossfade(&mut core, 199.0));
}

/// A fetched target becomes current only while its prefetch is still the current
/// one; anything that advanced playback in the meantime is stale and must be
/// dropped (otherwise the crossfade commit would play a track twice or skip one).
#[test]
fn a_crossfade_commits_only_while_its_prefetch_is_current() {
    let mut core = crossfade_core();
    core.pending_next = Some(1);
    let generation = core.generation;
    assert_eq!(crossfade_hold(&core, generation, 1), CrossfadeHold::None);
    // A skip (or a natural end) bumped the generation: stale.
    assert_eq!(
        crossfade_hold(&core, generation + 1, 1),
        CrossfadeHold::Stale
    );
    // The pin names another track: stale.
    assert_eq!(crossfade_hold(&core, generation, 0), CrossfadeHold::Stale);
    // The pin was consumed: stale.
    core.pending_next = None;
    assert_eq!(crossfade_hold(&core, generation, 1), CrossfadeHold::Stale);
}

/// A ready target defers while playback is paused (committing would resume
/// against the user's wish) or after a backward seek left the window; an unknown
/// length is "cannot tell" and does not block the commit.
#[test]
fn a_crossfade_defers_while_paused_or_outside_the_overlap_window() {
    let mut core = crossfade_core();
    core.pending_next = Some(1);
    let generation = core.generation;

    for state in [
        PlaybackState::Paused,
        PlaybackState::Loading,
        PlaybackState::Stopped,
    ] {
        core.state = state;
        assert_eq!(
            crossfade_hold(&core, generation, 1),
            CrossfadeHold::Paused,
            "must defer while {state:?}"
        );
    }

    core.state = PlaybackState::Playing;
    core.position = 50.0;
    assert_eq!(
        crossfade_hold(&core, generation, 1),
        CrossfadeHold::OutsideWindow
    );

    core.position = 195.0;
    assert_eq!(crossfade_hold(&core, generation, 1), CrossfadeHold::None);
    core.duration = 0.0;
    assert_eq!(
        crossfade_hold(&core, generation, 1),
        CrossfadeHold::None,
        "an unknown length must not block a commit"
    );
}

/// The gate `announce_track` re-checks after every await before publishing
/// now-playing state. A skip bumps the generation, so a credit/duration update
/// that lands after it must not emit a stale `Track` event — the UI (and the OS
/// media session) would otherwise show the track the user already skipped past
/// as now playing. This is the rule the fix for that bug depends on.
#[test]
fn a_superseded_request_must_not_publish_now_playing() {
    let mut core = queue_core(3, Some(0));
    let request = core.generation;
    assert!(
        is_current_generation(&core, request),
        "the playing request is current"
    );

    // The user skips while the track's credit enrichment is still in flight.
    start_like(&mut core, 1);
    assert!(
        !is_current_generation(&core, request),
        "the superseded announcement must not publish"
    );
    assert!(
        is_current_generation(&core, core.generation),
        "and the new request's own announcement still may"
    );
}
