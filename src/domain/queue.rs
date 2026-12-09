//! Playback queue with history, a manual "Up Next" queue, shuffle, and repeat.
//!
//! The queue is split into three parts that are played in this order:
//!
//! 1. `up_next`: tracks the user explicitly queued ("Play Next" / "Add to Queue").
//! 2. `upcoming`: the remainder of the list playback was started from (album, playlist, ...).
//! 3. When both are exhausted and repeat is enabled, the context list starts over.

use std::collections::HashMap;

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use super::track::TrackId;

/// Maximum number of entries kept in [`PlaybackQueue::history`].
pub const HISTORY_CAP: usize = 200;

/// Repeat behavior of the queue.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RepeatMode {
	#[default]
	Off,
	/// Restart the context list after its last track.
	All,
	/// Replay the current track when it finishes on its own.
	One,
}

impl RepeatMode {
	/// Cycles `Off -> All -> One -> Off`, matching the repeat button.
	pub fn cycle(self) -> Self {
		match self {
			Self::Off => Self::All,
			Self::All => Self::One,
			Self::One => Self::Off,
		}
	}
}

/// What the "previous" button should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviousAction {
	/// Seek the current track back to its start.
	RestartCurrent,
	/// Start playing the given (previous) track.
	PlayTrack(TrackId),
	/// Nothing is playing and there is no history.
	None,
}

/// The playback queue. All indices refer to positions in the respective public lists.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PlaybackQueue {
	/// Previously played tracks, oldest first, capped at [`HISTORY_CAP`].
	pub history: Vec<TrackId>,
	/// The track that is loaded in the player.
	pub current: Option<TrackId>,
	/// Manually queued tracks, played before `upcoming`.
	pub up_next: Vec<TrackId>,
	/// Remaining tracks from the playback context, in play order (shuffled when `shuffled`).
	pub upcoming: Vec<TrackId>,
	/// `upcoming` in context (unshuffled) order, used to restore order when shuffle is turned off.
	pub original_upcoming: Vec<TrackId>,
	/// Full list that playback was started from, used to start over under repeat.
	pub context: Vec<TrackId>,
	pub shuffled: bool,
	pub repeat: RepeatMode,
}

/// Removes the first occurrence of `track` from `list`.
fn remove_first(list: &mut Vec<TrackId>, track: TrackId) {
	if let Some(pos) = list.iter().position(|&t| t == track) {
		list.remove(pos);
	}
}

/// Moves an element within a list. Returns `false` if either index is out of bounds.
fn move_item(list: &mut Vec<TrackId>, from: usize, to: usize) -> bool {
	if from >= list.len() || to >= list.len() {
		return false;
	}
	let item = list.remove(from);
	list.insert(to, item);
	true
}

impl PlaybackQueue {
	/// Returns `true` when nothing is playing and nothing is queued.
	pub fn is_idle(&self) -> bool {
		self.current.is_none() && self.up_next.is_empty() && self.upcoming.is_empty()
	}

	fn push_history(&mut self, track: TrackId) {
		self.history.push(track);
		if self.history.len() > HISTORY_CAP {
			let excess = self.history.len() - HISTORY_CAP;
			self.history.drain(..excess);
		}
	}

	/// Replaces `current`, archiving the previous track in the history.
	fn advance_to(&mut self, track: TrackId) {
		if let Some(previous) = self.current.take() {
			self.push_history(previous);
		}
		self.current = Some(track);
	}

	/// Sets `upcoming` / `original_upcoming` from a list in context order.
	fn set_upcoming(&mut self, ordered: Vec<TrackId>) {
		self.upcoming = ordered.clone();
		if self.shuffled {
			self.upcoming.shuffle(&mut rand::rng());
		}
		self.original_upcoming = ordered;
	}

	/// Starts playing `list` at `start_index`, replacing the context queue.
	///
	/// The manual `up_next` queue is kept. When shuffle is on, the selected track still plays first
	/// and every other track of the list is shuffled behind it. Returns the new current track, or
	/// `None` (leaving the queue untouched) when `start_index` is out of bounds.
	pub fn play_from_list(&mut self, list: &[TrackId], start_index: usize) -> Option<TrackId> {
		let &start = list.get(start_index)?;
		self.advance_to(start);
		self.context = list.to_vec();
		// Context order starting right after the selected track. In shuffle mode the tracks before
		// it are also played (wrapping around), like shuffling a whole album.
		let mut rest: Vec<TrackId> = list[start_index + 1..].to_vec();
		if self.shuffled {
			rest.extend_from_slice(&list[..start_index]);
		}
		self.set_upcoming(rest);
		Some(start)
	}

	/// Queues a track to play right after the current one.
	///
	/// When nothing is playing the track becomes current immediately and is returned so the caller
	/// can start playback; otherwise `None` is returned.
	pub fn play_next(&mut self, track_id: TrackId) -> Option<TrackId> {
		if self.current.is_none() {
			self.current = Some(track_id);
			return Some(track_id);
		}
		self.up_next.insert(0, track_id);
		None
	}

	/// Appends a track to the end of the manual queue.
	///
	/// When nothing is playing the track becomes current immediately and is returned so the caller
	/// can start playback; otherwise `None` is returned.
	pub fn add_to_queue(&mut self, track_id: TrackId) -> Option<TrackId> {
		if self.current.is_none() {
			self.current = Some(track_id);
			return Some(track_id);
		}
		self.up_next.push(track_id);
		None
	}

	/// Advances to the next track and returns it.
	///
	/// `auto_advance` is `true` when the current track finished on its own. In that case
	/// [`RepeatMode::One`] replays the current track. An explicit skip (`auto_advance == false`)
	/// always moves on. When the queue is exhausted, repeat (`All`, or `One` on an explicit skip)
	/// starts the context over; otherwise playback ends, the last track moves to history and
	/// `None` is returned.
	pub fn next(&mut self, auto_advance: bool) -> Option<TrackId> {
		if auto_advance && self.repeat == RepeatMode::One && self.current.is_some() {
			return self.current;
		}
		if !self.up_next.is_empty() {
			let track = self.up_next.remove(0);
			self.advance_to(track);
			return Some(track);
		}
		if !self.upcoming.is_empty() {
			let track = self.upcoming.remove(0);
			remove_first(&mut self.original_upcoming, track);
			self.advance_to(track);
			return Some(track);
		}
		if self.repeat != RepeatMode::Off {
			return self.restart_cycle();
		}
		if let Some(last) = self.current.take() {
			self.push_history(last);
		}
		None
	}

	/// Starts the context list over for repeat. Falls back to history plus the current track
	/// when there is no context (e.g. only manually queued tracks were played).
	fn restart_cycle(&mut self) -> Option<TrackId> {
		let mut cycle = if self.context.is_empty() {
			let mut list = self.history.clone();
			list.extend(self.current);
			list
		} else {
			self.context.clone()
		};
		if cycle.is_empty() {
			return None;
		}
		let first = if self.shuffled {
			let index = rand::random_range(0..cycle.len());
			cycle.remove(index)
		} else {
			cycle.remove(0)
		};
		self.advance_to(first);
		self.set_upcoming(cycle);
		Some(first)
	}

	/// Decides what "previous" does given the playback position of the current track.
	///
	/// More than three seconds in, the current track restarts. Otherwise the most recent history
	/// entry becomes current and the old current track is put back at the front of `upcoming`.
	/// Without history, the current track restarts.
	pub fn previous_or_restart(&mut self, current_pos_secs: f64) -> PreviousAction {
		if self.current.is_some() && current_pos_secs > 3.0 {
			return PreviousAction::RestartCurrent;
		}
		if let Some(previous) = self.history.pop() {
			if let Some(current) = self.current.replace(previous) {
				self.upcoming.insert(0, current);
				self.original_upcoming.insert(0, current);
			}
			return PreviousAction::PlayTrack(previous);
		}
		if self.current.is_some() {
			PreviousAction::RestartCurrent
		} else {
			PreviousAction::None
		}
	}

	/// Plays `up_next[index]`, dropping the manually queued tracks before it.
	pub fn jump_to_up_next(&mut self, index: usize) -> Option<TrackId> {
		if index >= self.up_next.len() {
			return None;
		}
		let track = self.up_next.drain(..=index).next_back()?;
		self.advance_to(track);
		Some(track)
	}

	/// Plays `upcoming[index]`, skipping the tracks before it. The manual queue is kept.
	pub fn jump_to_upcoming(&mut self, index: usize) -> Option<TrackId> {
		if index >= self.upcoming.len() {
			return None;
		}
		let skipped: Vec<TrackId> = self.upcoming.drain(..=index).collect();
		for &track in &skipped {
			remove_first(&mut self.original_upcoming, track);
		}
		let track = *skipped.last()?;
		self.advance_to(track);
		Some(track)
	}

	/// Goes back to `history[index]`. Newer history entries and the current track return to the
	/// front of `upcoming` in their original order, as if "previous" was pressed repeatedly.
	pub fn jump_to_history(&mut self, index: usize) -> Option<TrackId> {
		if index >= self.history.len() {
			return None;
		}
		let mut returned: Vec<TrackId> = self.history.drain(index..).collect();
		let target = returned.remove(0);
		returned.extend(self.current.replace(target));
		self.upcoming.splice(0..0, returned.iter().copied());
		self.original_upcoming.splice(0..0, returned);
		Some(target)
	}

	/// Removes `up_next[index]`.
	pub fn remove_up_next(&mut self, index: usize) -> Option<TrackId> {
		(index < self.up_next.len()).then(|| self.up_next.remove(index))
	}

	/// Removes `upcoming[index]`.
	pub fn remove_upcoming(&mut self, index: usize) -> Option<TrackId> {
		if index >= self.upcoming.len() {
			return None;
		}
		let track = self.upcoming.remove(index);
		remove_first(&mut self.original_upcoming, track);
		Some(track)
	}

	/// Moves a track inside `up_next`. Returns `false` if an index is out of bounds.
	pub fn move_up_next(&mut self, from: usize, to: usize) -> bool {
		move_item(&mut self.up_next, from, to)
	}

	/// Moves a track inside `upcoming`. Returns `false` if an index is out of bounds.
	///
	/// While not shuffled the manual order also becomes the order restored after shuffling.
	pub fn move_upcoming(&mut self, from: usize, to: usize) -> bool {
		let moved = move_item(&mut self.upcoming, from, to);
		if moved && !self.shuffled {
			self.original_upcoming = self.upcoming.clone();
		}
		moved
	}

	/// Clears everything after the current track. `current` and `history` are kept.
	///
	/// The context is cleared as well, so repeat cannot bring the cleared tracks back.
	pub fn clear_up_next_and_upcoming(&mut self) {
		self.up_next.clear();
		self.upcoming.clear();
		self.original_upcoming.clear();
		self.context.clear();
	}

	/// Removes every reference to a track (e.g. after it was deleted from the library).
	///
	/// If it was the current track, the queue advances to the next track without recording the
	/// removed one in history (repeat is not applied). Returns `true` when `current` changed.
	pub fn remove_track_references(&mut self, track_id: TrackId) -> bool {
		for list in [
			&mut self.history,
			&mut self.up_next,
			&mut self.upcoming,
			&mut self.original_upcoming,
			&mut self.context,
		] {
			list.retain(|&t| t != track_id);
		}
		if self.current != Some(track_id) {
			return false;
		}
		self.current = None;
		if !self.up_next.is_empty() {
			self.current = Some(self.up_next.remove(0));
		} else if !self.upcoming.is_empty() {
			let track = self.upcoming.remove(0);
			remove_first(&mut self.original_upcoming, track);
			self.current = Some(track);
		}
		true
	}

	/// Toggles shuffle and returns the new state.
	///
	/// Turning shuffle on shuffles `upcoming` (the current track is unaffected). Turning it off
	/// restores the context order of the tracks that have not been played yet.
	pub fn toggle_shuffle(&mut self) -> bool {
		self.shuffled = !self.shuffled;
		if self.shuffled {
			self.original_upcoming = self.upcoming.clone();
			self.upcoming.shuffle(&mut rand::rng());
		} else {
			// Multiset filter so that duplicates in the context survive the restore.
			let mut remaining: HashMap<TrackId, usize> = HashMap::new();
			for &track in &self.upcoming {
				*remaining.entry(track).or_default() += 1;
			}
			let restored: Vec<TrackId> = std::mem::take(&mut self.original_upcoming)
				.into_iter()
				.filter(|track| match remaining.get_mut(track) {
					Some(count) if *count > 0 => {
						*count -= 1;
						true
					}
					_ => false,
				})
				.collect();
			self.upcoming = restored.clone();
			self.original_upcoming = restored;
		}
		self.shuffled
	}

	/// Advances the repeat mode and returns the new mode.
	pub fn cycle_repeat(&mut self) -> RepeatMode {
		self.repeat = self.repeat.cycle();
		self.repeat
	}

	/// Drops references to tracks for which `keep` returns `false` (used when loading saved state).
	pub fn retain_tracks(&mut self, mut keep: impl FnMut(TrackId) -> bool) {
		for list in [
			&mut self.history,
			&mut self.up_next,
			&mut self.upcoming,
			&mut self.original_upcoming,
			&mut self.context,
		] {
			list.retain(|&t| keep(t));
		}
		if self.current.is_some_and(|t| !keep(t)) {
			self.current = None;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::collections::HashSet;

	use super::*;

	fn ids(n: usize) -> Vec<TrackId> {
		(0..n).map(|_| TrackId::random()).collect()
	}

	fn as_set(list: &[TrackId]) -> HashSet<TrackId> {
		list.iter().copied().collect()
	}

	#[test]
	fn repeat_mode_cycles() {
		assert_eq!(RepeatMode::default(), RepeatMode::Off);
		assert_eq!(RepeatMode::Off.cycle(), RepeatMode::All);
		assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
		assert_eq!(RepeatMode::One.cycle(), RepeatMode::Off);
		let mut q = PlaybackQueue::default();
		assert_eq!(q.cycle_repeat(), RepeatMode::All);
	}

	#[test]
	fn play_from_list_sets_current_and_upcoming() {
		let t = ids(4);
		let mut q = PlaybackQueue::default();
		assert_eq!(q.play_from_list(&t, 1), Some(t[1]));
		assert_eq!(q.current, Some(t[1]));
		assert_eq!(q.upcoming, vec![t[2], t[3]]);
		assert_eq!(q.original_upcoming, q.upcoming);
		assert!(q.history.is_empty());

		assert_eq!(q.play_from_list(&t, 0), Some(t[0]));
		assert_eq!(q.history, vec![t[1]]);
		assert_eq!(q.play_from_list(&t, 9), None);
		assert_eq!(q.play_from_list(&[], 0), None);
		assert_eq!(q.current, Some(t[0]));
	}

	#[test]
	fn play_from_list_shuffled_keeps_selected_track_first() {
		let t = ids(10);
		let mut q = PlaybackQueue {
			shuffled: true,
			..Default::default()
		};
		assert_eq!(q.play_from_list(&t, 3), Some(t[3]));
		assert_eq!(q.current, Some(t[3]));
		assert_eq!(q.upcoming.len(), 9);
		assert!(!q.upcoming.contains(&t[3]));
		let expected: Vec<TrackId> = t[4..].iter().chain(&t[..3]).copied().collect();
		assert_eq!(q.original_upcoming, expected);
		assert_eq!(as_set(&q.upcoming), as_set(&expected));
	}

	#[test]
	fn play_next_and_add_to_queue() {
		let t = ids(5);
		let mut q = PlaybackQueue::default();
		// Idle: the track starts immediately.
		assert_eq!(q.add_to_queue(t[0]), Some(t[0]));
		assert_eq!(q.current, Some(t[0]));
		assert_eq!(q.add_to_queue(t[1]), None);
		assert_eq!(q.add_to_queue(t[2]), None);
		assert_eq!(q.play_next(t[3]), None);
		assert_eq!(q.up_next, vec![t[3], t[1], t[2]]);

		let mut idle = PlaybackQueue::default();
		assert_eq!(idle.play_next(t[4]), Some(t[4]));
		assert!(idle.up_next.is_empty());
	}

	#[test]
	fn next_prefers_up_next_over_upcoming() {
		let t = ids(4);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t[..3], 0);
		q.add_to_queue(t[3]);
		assert_eq!(q.next(false), Some(t[3]));
		assert_eq!(q.next(false), Some(t[1]));
		assert_eq!(q.history, vec![t[0], t[3]]);
		assert_eq!(q.original_upcoming, vec![t[2]]);
	}

	#[test]
	fn next_with_repeat_off_ends_playback() {
		let t = ids(2);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t, 0);
		assert_eq!(q.next(true), Some(t[1]));
		assert_eq!(q.next(true), None);
		assert_eq!(q.current, None);
		assert_eq!(q.history, vec![t[0], t[1]]);
		assert_eq!(q.next(false), None);
	}

	#[test]
	fn next_with_repeat_all_restarts_context() {
		let t = ids(3);
		let mut q = PlaybackQueue {
			repeat: RepeatMode::All,
			..Default::default()
		};
		q.play_from_list(&t, 1);
		assert_eq!(q.next(true), Some(t[2]));
		// The context restarts from its first track, including the tracks before the start index.
		assert_eq!(q.next(true), Some(t[0]));
		assert_eq!(q.upcoming, vec![t[1], t[2]]);
		assert_eq!(q.next(false), Some(t[1]));
	}

	#[test]
	fn next_with_repeat_all_without_context_uses_history() {
		let t = ids(2);
		let mut q = PlaybackQueue {
			repeat: RepeatMode::All,
			..Default::default()
		};
		q.add_to_queue(t[0]);
		q.add_to_queue(t[1]);
		assert_eq!(q.next(true), Some(t[1]));
		assert_eq!(q.next(true), Some(t[0]));
		assert_eq!(q.upcoming, vec![t[1]]);
	}

	#[test]
	fn next_with_repeat_one_depends_on_auto_advance() {
		let t = ids(3);
		let mut q = PlaybackQueue {
			repeat: RepeatMode::One,
			..Default::default()
		};
		q.play_from_list(&t, 0);
		// Natural end of the track: replay it.
		assert_eq!(q.next(true), Some(t[0]));
		assert_eq!(q.current, Some(t[0]));
		assert!(q.history.is_empty());
		// Explicit skip: move on.
		assert_eq!(q.next(false), Some(t[1]));
		assert_eq!(q.next(false), Some(t[2]));
		// Explicit skip at the end wraps around.
		assert_eq!(q.next(false), Some(t[0]));
	}

	#[test]
	fn previous_restarts_after_three_seconds() {
		let t = ids(3);
		let mut q = PlaybackQueue::default();
		assert_eq!(q.previous_or_restart(0.0), PreviousAction::None);
		q.play_from_list(&t, 0);
		assert_eq!(q.previous_or_restart(1.0), PreviousAction::RestartCurrent);
		q.next(false);
		assert_eq!(q.previous_or_restart(3.5), PreviousAction::RestartCurrent);
		assert_eq!(q.current, Some(t[1]));
		assert_eq!(q.previous_or_restart(3.0), PreviousAction::PlayTrack(t[0]));
		assert_eq!(q.current, Some(t[0]));
		assert_eq!(q.upcoming, vec![t[1], t[2]]);
		assert_eq!(q.original_upcoming, vec![t[1], t[2]]);
		assert!(q.history.is_empty());
		assert!(q.up_next.is_empty());
	}

	#[test]
	fn toggle_shuffle_preserves_current_and_restores_order() {
		let t = ids(20);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t, 0);
		assert!(q.toggle_shuffle());
		assert_eq!(q.current, Some(t[0]));
		assert_eq!(as_set(&q.upcoming), as_set(&t[1..]));
		assert_eq!(q.original_upcoming, t[1..].to_vec());

		// Play two tracks in shuffled order, then unshuffle.
		let played = [q.next(false).unwrap(), q.next(false).unwrap()];
		assert!(!q.toggle_shuffle());
		let expected: Vec<TrackId> = t[1..].iter().copied().filter(|id| !played.contains(id)).collect();
		assert_eq!(q.upcoming, expected);
		assert_eq!(q.original_upcoming, expected);
		assert_eq!(q.current, Some(played[1]));
	}

	#[test]
	fn jump_to_queues() {
		let t = ids(6);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t[..4], 0);
		q.add_to_queue(t[4]);
		q.add_to_queue(t[5]);

		assert_eq!(q.jump_to_up_next(1), Some(t[5]));
		assert!(q.up_next.is_empty());
		assert_eq!(q.history, vec![t[0]]);

		assert_eq!(q.jump_to_upcoming(1), Some(t[2]));
		assert_eq!(q.upcoming, vec![t[3]]);
		assert_eq!(q.original_upcoming, vec![t[3]]);
		assert_eq!(q.history, vec![t[0], t[5]]);

		assert_eq!(q.jump_to_history(0), Some(t[0]));
		assert!(q.history.is_empty());
		assert_eq!(q.upcoming, vec![t[5], t[2], t[3]]);

		assert_eq!(q.jump_to_up_next(0), None);
		assert_eq!(q.jump_to_upcoming(10), None);
		assert_eq!(q.jump_to_history(0), None);
	}

	#[test]
	fn move_and_remove_entries() {
		let t = ids(6);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t[..4], 0);
		q.add_to_queue(t[4]);
		q.add_to_queue(t[5]);

		assert!(q.move_up_next(1, 0));
		assert_eq!(q.up_next, vec![t[5], t[4]]);
		assert!(!q.move_up_next(0, 2));

		assert!(q.move_upcoming(2, 0));
		assert_eq!(q.upcoming, vec![t[3], t[1], t[2]]);
		assert_eq!(q.original_upcoming, q.upcoming);
		assert!(!q.move_upcoming(3, 0));

		assert_eq!(q.remove_up_next(0), Some(t[5]));
		assert_eq!(q.remove_up_next(5), None);
		assert_eq!(q.remove_upcoming(1), Some(t[1]));
		assert_eq!(q.remove_upcoming(7), None);
		assert_eq!(q.upcoming, vec![t[3], t[2]]);
		assert_eq!(q.original_upcoming, vec![t[3], t[2]]);
	}

	#[test]
	fn clear_keeps_current_and_history() {
		let t = ids(4);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t, 0);
		q.next(false);
		q.add_to_queue(t[0]);
		q.clear_up_next_and_upcoming();
		assert_eq!(q.current, Some(t[1]));
		assert_eq!(q.history, vec![t[0]]);
		assert!(q.up_next.is_empty() && q.upcoming.is_empty() && q.original_upcoming.is_empty());
		assert!(q.context.is_empty());
	}

	#[test]
	fn repeat_all_after_clear_does_not_resurrect_cleared_tracks() {
		let t = ids(4);
		let mut q = PlaybackQueue {
			repeat: RepeatMode::All,
			..Default::default()
		};
		q.play_from_list(&t, 0);
		q.clear_up_next_and_upcoming();
		// Without a context, repeat falls back to what was actually played.
		assert_eq!(q.next(true), Some(t[0]));
		assert!(q.upcoming.is_empty());
		assert!(!q.context.iter().any(|id| t[1..].contains(id)));
	}

	#[test]
	fn remove_track_references_everywhere() {
		let t = ids(4);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t, 0);
		q.next(false);
		q.add_to_queue(t[0]);

		// Removing a non-current track.
		assert!(!q.remove_track_references(t[0]));
		assert!(q.history.is_empty() && q.up_next.is_empty());
		assert!(!q.context.contains(&t[0]));

		// Removing the current track advances without recording it.
		assert!(q.remove_track_references(t[1]));
		assert_eq!(q.current, Some(t[2]));
		assert!(q.history.is_empty());
		assert_eq!(q.upcoming, vec![t[3]]);

		assert!(q.remove_track_references(t[2]));
		assert!(q.remove_track_references(t[3]));
		assert_eq!(q.current, None);
		assert!(q.is_idle());
	}

	#[test]
	fn shuffle_with_repeat_all_restarts_the_context_in_random_order() {
		let t = ids(5);
		let mut q = PlaybackQueue {
			shuffled: true,
			repeat: RepeatMode::All,
			..Default::default()
		};
		q.play_from_list(&t, 0);
		while !q.upcoming.is_empty() {
			assert!(q.next(true).is_some());
		}

		let first = q.next(true).expect("repeat all starts the context over");
		assert!(t.contains(&first));
		assert_eq!(q.current, Some(first));
		// The rest of the context is queued behind the new first track, in shuffled order.
		let mut expected = t.clone();
		expected.remove(expected.iter().position(|&id| id == first).unwrap());
		assert_eq!(q.upcoming.len(), t.len() - 1);
		assert_eq!(as_set(&q.upcoming), as_set(&expected));
		// Restoring the order later still yields the context order without the new first track.
		assert_eq!(q.original_upcoming, expected);
		assert!(!q.upcoming.contains(&first));
	}

	#[test]
	fn unshuffle_restores_duplicate_tracks_with_their_multiplicity() {
		let t = ids(2);
		let (a, b) = (t[0], t[1]);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&[a, a, a, b], 0);
		assert_eq!(q.upcoming, vec![a, a, b]);

		assert!(q.toggle_shuffle());
		let played = q.next(false).expect("a shuffled track is queued");
		assert!(!q.toggle_shuffle());

		// Only the played occurrence is dropped: the duplicates of `a` survive the restore.
		let mut expected = vec![a, a, b];
		expected.remove(expected.iter().position(|&id| id == played).unwrap());
		assert_eq!(q.upcoming, expected);
		assert_eq!(q.original_upcoming, expected);
		assert_eq!(q.current, Some(played));
	}

	#[test]
	fn previous_with_non_finite_positions_does_not_panic() {
		let t = ids(2);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t, 0);
		// NaN is not greater than three seconds, so the idle queue restarts the current track.
		assert_eq!(q.previous_or_restart(f64::NAN), PreviousAction::RestartCurrent);

		q.next(false);
		assert_eq!(q.previous_or_restart(f64::NAN), PreviousAction::PlayTrack(t[0]));
		assert_eq!(q.current, Some(t[0]));
		assert_eq!(q.previous_or_restart(f64::INFINITY), PreviousAction::RestartCurrent);
		assert_eq!(q.previous_or_restart(f64::NEG_INFINITY), PreviousAction::RestartCurrent);
		assert_eq!(q.current, Some(t[0]));
	}

	#[test]
	fn history_is_capped() {
		let t = ids(HISTORY_CAP + 10);
		let mut q = PlaybackQueue::default();
		q.play_from_list(&t, 0);
		while q.next(false).is_some() {}
		assert_eq!(q.history.len(), HISTORY_CAP);
		assert_eq!(q.history.last(), t.last());
	}
}
