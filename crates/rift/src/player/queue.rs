//! Pure queue mutations (remove / append / insert-next / move) plus their
//! outcome enums. Kept side-effect-free so the index bookkeeping is testable.

use rift_types::{PlaybackState, Track};

use super::state::PlayerCore;

/// What the caller should do after [`remove_from_queue`] mutates the core.
pub enum RemoveOutcome {
    /// Index was out of range; nothing changed.
    None,
    /// Queue changed but playback didn't; just re-broadcast.
    EmitOnly,
    /// The current track was removed while playing/loading; start the one that
    /// took its slot.
    PlayIndex(usize),
    /// The current track was removed while paused/stopped; the one that took
    /// its slot becomes current, silently (stop any paused audio, announce it).
    SelectIndex(usize),
    /// The playing track was the last one; stop.
    Stop,
}

/// Carry `shuffle_history`/`shuffle_cursor` through a queue edit: `map` gives an
/// old entry its new index, or `None` when the edit removed that track.
///
/// The history is the cycle's played set *and* the back/forward order, so it has
/// to be rewritten exactly the way the queue was. An entry left untouched would
/// name whichever track moved into its slot, and clearing the pair — what the
/// mutators used to do — threw the cycle away, making tracks heard minutes ago
/// immediately eligible again. The cursor is a *position* in the list rather
/// than an index, so it is recomputed: entries dropped before it shift it left,
/// and a cursor whose own track was removed lands on the entry that took its
/// slot (the caller's `play_index` re-anchors it from there).
fn remap_history(core: &mut PlayerCore, map: impl Fn(usize) -> Option<usize>) {
    let old = std::mem::take(&mut core.shuffle_history);
    let cursor_entry = core.shuffle_cursor.min(old.len().saturating_sub(1));
    let mut remapped = Vec::with_capacity(old.len());
    let mut cursor = 0;
    for (pos, index) in old.into_iter().enumerate() {
        if pos == cursor_entry {
            cursor = remapped.len();
        }
        if let Some(new) = map(index) {
            remapped.push(new);
        }
    }
    // `pick_prev` reads `history[cursor]` without a bounds check, so an empty
    // history must leave the cursor at zero and a non-empty one must keep it in
    // range. The clamp is reachable, not decoration: removing the track the
    // cursor names is an ordinary edit that drops the cursor's entry, and only
    // the path that replaces the *playing* track re-seeds it (`play_index`,
    // and only under shuffle). The cursor can name another track after a
    // crossfade target failed to decode (that pick stays reserved on purpose).
    // Without the clamp the cursor would sit one past the end — `pick_prev`
    // happens to decrement before indexing, so it does not panic today, but the
    // invariant the rest of the cycle code assumes would be false.
    core.shuffle_cursor = if remapped.is_empty() {
        0
    } else {
        cursor.min(remapped.len() - 1)
    };
    core.shuffle_history = remapped;
}

/// Remove the track at `index`, fixing up `current` and carrying the shuffle
/// history through the removal. Pure so the index math is testable.
pub fn remove_from_queue(core: &mut PlayerCore, index: usize) -> RemoveOutcome {
    if index >= core.queue.len() {
        return RemoveOutcome::None;
    }
    // Indices are about to shift, so a crossfade pick prefetched before the
    // removal would point at (and play as) the wrong track: drop it — the
    // crossfade commit and pick_next both treat a cleared pick as "draw
    // normally". Released *before* the edit, while its history entry still
    // carries the index it was reserved under, so the pick returns to the
    // cycle instead of counting as played.
    super::nav::release_pending_pick(core);
    core.queue.remove(index);
    // Every surviving history entry follows the queue's shift down; the removed
    // track leaves the played set with the queue (it can't come back into the
    // cycle, and keeping a hole where it was would only make the cycle end
    // early). An empty queue therefore ends with an empty history.
    remap_history(core, |i| {
        if i < index {
            Some(i)
        } else if i == index {
            None
        } else {
            Some(i - 1)
        }
    });
    match core.current {
        // A track before the current one went away: current shifts down by one,
        // and the history entry that named it — the cursor's — followed it.
        Some(cur) if index < cur => {
            core.current = Some(cur - 1);
            RemoveOutcome::EmitOnly
        }
        // The playing track was removed: move to whatever took its place, or
        // stop if it was the last one. The replacement is written into `current`
        // immediately, before the lock is released: the caller starts it through
        // `play_index`, and a snapshot taken in between (the UI's
        // `queue_snapshot` accessor runs on the app thread) must never see an
        // out-of-range `current` naming the truncated queue's old last slot.
        // Under shuffle, `play_index` then anchors the replacement in the
        // surviving order: if it has played this cycle the cursor steps back to
        // it (so Next replays where you came from, exactly as a direct jump
        // does), otherwise it joins as the newest entry.
        Some(cur) if index == cur => {
            if core.queue.is_empty() {
                core.current = None;
                RemoveOutcome::Stop
            } else {
                let replacement = cur.min(core.queue.len() - 1);
                core.current = Some(replacement);
                // Removing a row is not a request for sound. Only a transport
                // that was playing (or about to) carries on with the
                // replacement; a paused/stopped one stays silent and merely
                // points at it.
                match core.state {
                    PlaybackState::Playing | PlaybackState::Loading => {
                        RemoveOutcome::PlayIndex(replacement)
                    }
                    PlaybackState::Paused | PlaybackState::Stopped => {
                        // Nothing will run `play_index` for this one, so the
                        // anchor it would have done happens here: the track
                        // that is now current has to be in the played set, or
                        // Next could draw it — "skipping" from a track to
                        // itself.
                        super::nav::anchor_playing(core, replacement);
                        RemoveOutcome::SelectIndex(replacement)
                    }
                }
            }
        }
        // Removal was after the current track: its index is unchanged.
        Some(_) => RemoveOutcome::EmitOnly,
        None => RemoveOutcome::EmitOnly,
    }
}

/// Outcome of adding tracks to the queue.
pub enum AddOutcome {
    /// Tracks were added to a running queue; just re-broadcast.
    EmitOnly,
    /// Nothing was playing; start the track that landed at this index.
    PlayIndex(usize),
}

/// Drop ids already present in the queue: the queue never holds a track twice.
/// (For "Play next" with something playing, an already-queued track is moved
/// rather than dropped; see [`insert_next`].)
fn dedupe_new(core: &PlayerCore, tracks: Vec<Track>) -> Vec<Track> {
    tracks
        .into_iter()
        .filter(|t| !core.queue.iter().any(|q| q.id == t.id))
        .collect()
}

/// Append `tracks` to the end of the queue. Appending never shifts existing
/// indices, so the shuffle history stays valid. If nothing is playing, signals
/// to start at the first newly added track.
///
/// The crossfade watcher may have looked for a next track already and found the
/// queue at its end; it is un-armed so that it finds the one added here. Not
/// after a target that failed to decode: that one would only be drawn again.
pub fn append_tracks(core: &mut PlayerCore, tracks: Vec<Track>) -> AddOutcome {
    let start = core.queue.len();
    let new = dedupe_new(core, tracks);
    if new.is_empty() {
        return AddOutcome::EmitOnly;
    }
    core.queue.extend(new);
    if core.pending_next.is_none() && core.crossfade_failed_for != Some(core.generation) {
        core.crossfade_armed_for = None;
    }
    match core.current {
        Some(_) => AddOutcome::EmitOnly,
        None => AddOutcome::PlayIndex(start),
    }
}

/// Put `tracks` immediately after the current track, in the order given, so
/// they play next.
///
/// A track that is not in the queue yet is inserted there. One that already is
/// gets **moved** there — "Play next" on a track sitting forty rows down used to
/// do nothing at all, because an already-queued id was simply dropped; the
/// queue still never holds a track twice. The playing track itself stays put.
///
/// Queue indices shift, so the shuffle history is carried through each shift:
/// the entries still name the tracks that played, an inserted track joins the
/// not-yet-played pool, and a moved one keeps whichever status it had. If
/// nothing is playing, behaves like [`append_tracks`] and starts the first new
/// track.
pub fn insert_next(core: &mut PlayerCore, tracks: Vec<Track>) -> AddOutcome {
    if core.current.is_none() {
        let new = dedupe_new(core, tracks);
        if new.is_empty() {
            return AddOutcome::EmitOnly;
        }
        let inserted = new.len();
        core.queue.splice(0..0, new);
        // Nothing was playing, so the whole queue — and the history with it
        // — shifted down by the insert.
        remap_history(core, |i| Some(i + inserted));
        return AddOutcome::PlayIndex(0);
    }
    // Indices behind the playing track are about to move, so a prefetched
    // crossfade pick would point at the wrong track. Release it first (see
    // `remove_from_queue`); "Play next" also means these tracks, not the
    // reserved one, are what should follow.
    super::nav::release_pending_pick(core);
    // How many of the requested tracks already sit right behind the playing one.
    let mut placed = 0usize;
    for track in tracks {
        // Read again every time: moving a track from in front of the playing
        // one shifts the playing one down.
        let Some(cur) = core.current else { break };
        match core.queue.iter().position(|queued| queued.id == track.id) {
            // The playing track itself, or a track this same request has
            // already placed (the request named it twice).
            Some(from) if from >= cur && from <= cur.saturating_add(placed) => {}
            Some(from) => {
                // Taking a track out from in front of the playing one moves
                // the playing one, and the block behind it, down a slot — so
                // the free slot behind the block is one lower as well.
                let to = if from < cur {
                    cur + placed
                } else {
                    cur + 1 + placed
                };
                // `from == to` (already exactly in place) is a no-op there.
                move_in_queue(core, from, to);
                placed += 1;
            }
            None => {
                // `current` is a live index in every state the command layer
                // leaves behind, but it is not re-validated against the queue
                // here: a concurrent `play_tracks` replaces the queue and bumps
                // `current` a moment later, so clamp the insertion point rather
                // than panic on an out-of-range index.
                let at = cur
                    .saturating_add(1)
                    .saturating_add(placed)
                    .min(core.queue.len());
                core.queue.insert(at, track);
                // Behind the playing track, so the cursor's own entry is
                // untouched; everything from the slot on moves with its track.
                remap_history(core, |i| Some(if i >= at { i + 1 } else { i }));
                placed += 1;
            }
        }
    }
    AddOutcome::EmitOnly
}

/// Move the track at `from` to `to`, keeping the currently-playing track under
/// the cursor. A move permutes the queue, so the same permutation is applied to
/// the shuffle history: the played order is still the same tracks in the same
/// order, only their queue indices changed. Pure for testing.
pub fn move_in_queue(core: &mut PlayerCore, from: usize, to: usize) -> bool {
    let len = core.queue.len();
    if from >= len || to >= len || from == to {
        return false;
    }
    // Follow the playing track by identity across the move.
    let playing_id = core
        .current
        .and_then(|c| core.queue.get(c))
        .map(|t| t.id.clone());
    // Indices are about to shift, so a crossfade pick prefetched before the
    // move would point at (and play as) the wrong track. Release it first (see
    // `remove_from_queue`).
    super::nav::release_pending_pick(core);
    let track = core.queue.remove(from);
    core.queue.insert(to, track);
    if let Some(id) = playing_id {
        core.current = core.queue.iter().position(|t| t.id == id);
    }
    // Nothing is dropped here, so the cursor keeps its position in the list and
    // still names the playing track.
    remap_history(core, |i| {
        if i == from {
            // The moved track, played or not, lands on `to`.
            Some(to)
        } else if from < to && i > from && i <= to {
            // Everything the move stepped over shifts back one.
            Some(i - 1)
        } else if to < from && i >= to && i < from {
            // Everything it stepped over shifts forward one.
            Some(i + 1)
        } else {
            Some(i)
        }
    });
    true
}
