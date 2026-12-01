//! Queue-mutation commands: add, insert-next, move, remove, jump, clear.

use rift_types::Track;

use crate::backend::BackendHandle;
use crate::player;
use crate::util::LockExt;

impl BackendHandle {
    /// Append a track to the queue; starts playback if nothing was playing.
    pub fn queue_add(&self, track: Track) {
        let outcome = {
            let mut core = self.inner.player.core.lock_safe();
            player::append_tracks(&mut core, vec![track])
        };
        self.apply_add(outcome, false);
    }

    /// Insert tracks right after the current one so they play next.
    pub fn queue_play_next(&self, tracks: Vec<Track>) {
        let outcome = {
            let mut core = self.inner.player.core.lock_safe();
            player::insert_next(&mut core, tracks)
        };
        self.apply_add(outcome, true);
    }

    /// Reorder the queue, moving the track at `from` to `to`.
    pub fn queue_move(&self, from: usize, to: usize) {
        let moved = {
            let mut core = self.inner.player.core.lock_safe();
            player::move_in_queue(&mut core, from, to)
        };
        if moved {
            player::emit_queue(&self.inner, &self.inner.player);
        }
    }

    /// Remove the track at `index` from the queue. Removing the current track
    /// advances playback to the one that took its slot only while playing or
    /// loading; a paused or stopped transport stays silent and just points at it.
    pub fn queue_remove(&self, index: usize) {
        let outcome = {
            let mut core = self.inner.player.core.lock_safe();
            player::remove_from_queue(&mut core, index)
        };
        match outcome {
            player::RemoveOutcome::None => {}
            player::RemoveOutcome::EmitOnly => player::emit_queue(&self.inner, &self.inner.player),
            player::RemoveOutcome::PlayIndex(i) => {
                let _ = player::play_index(&self.inner, i, None);
            }
            player::RemoveOutcome::SelectIndex(i) => {
                // The removed track may still be loaded (paused) in the audio
                // thread; `stop` unloads it and reports `Stopped`, and the new
                // current track is announced without starting it.
                let track = {
                    let mut core = self.inner.player.core.lock_safe();
                    core.duration = 0.0;
                    core.queue.get(i).cloned()
                };
                player::stop(&self.inner);
                if let Some(track) = track {
                    self.inner.emit(crate::BackendEvent::Track(track));
                }
                player::emit_queue(&self.inner, &self.inner.player);
            }
            player::RemoveOutcome::Stop => {
                player::stop(&self.inner);
                player::emit_queue(&self.inner, &self.inner.player);
            }
        }
    }

    /// Jump playback to the track at `index`.
    pub fn queue_jump(&self, index: usize) {
        let _ = player::play_index(&self.inner, index, None);
    }

    /// Clear the queue and stop playback.
    pub fn queue_clear(&self) {
        {
            let mut core = self.inner.player.core.lock_safe();
            core.queue.clear();
            core.current = None;
            core.source = None;
            core.shuffle_history.clear();
            core.shuffle_cursor = 0;
            core.pending_next = None;
        }
        player::stop(&self.inner);
        player::emit_queue(&self.inner, &self.inner.player);
    }

    /// Apply the result of a queue add: start playback if nothing was playing,
    /// otherwise just re-broadcast the queue. `invalidate_crossfade` is false for
    /// an append, which cannot move the pinned next track (and would otherwise
    /// turn a sent crossfade into a silent hard cut).
    fn apply_add(&self, outcome: player::AddOutcome, invalidate_crossfade: bool) {
        match outcome {
            player::AddOutcome::EmitOnly => {
                if invalidate_crossfade {
                    player::emit_queue(&self.inner, &self.inner.player);
                } else {
                    player::emit_queue_quiet(&self.inner, &self.inner.player);
                }
            }
            player::AddOutcome::PlayIndex(i) => {
                let _ = player::play_index(&self.inner, i, None);
            }
        }
    }
}
