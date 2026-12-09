//! Central application state: library, playlists, queue, settings, and playback control.
//!
//! [`AppState`] keeps the domain model consistent and translates user actions into
//! [`AudioCommand`]s for an [`AudioBackend`]. It never blocks on audio, so it can live inside a
//! UI signal. Tests drive it with a recording backend instead of real audio hardware.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::audio::{AudioBackend, AudioCommand, AudioSnapshot, NullAudioBackend, normalize_path};
use crate::domain::{
	AlbumSummary, ArtistSummary, ArtworkAsset, ArtworkId, PlaybackQueue, PlaylistStore, PreviousAction, RepeatMode,
	SortField, SortOrder, ThemeMode, Track, TrackId, album_summaries, artist_summaries, sorted_tracks,
};
use crate::storage::{PersistedState, prune_unused_artworks};

/// Outcome of [`AppState::import_tracks`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
	/// Ids of the newly added tracks, in import order.
	pub added: Vec<TrackId>,
	/// Number of files skipped because they were already in the library (or repeated in the batch).
	pub duplicates: usize,
}

/// Key used to detect the same file imported twice. Windows paths are compared case-insensitively.
fn path_key(path: &Path) -> Cow<'_, str> {
	let text = path.to_string_lossy();
	if cfg!(windows) {
		Cow::Owned(text.replace('/', "\\").to_lowercase())
	} else {
		text
	}
}

/// Returns `true` when `path` must go through [`normalize_path`] before it can identify a file:
/// it is relative, carries a Windows verbatim prefix, or contains `.` or `..` segments.
///
/// Skipping canonicalization for paths that are already clean avoids one file system call per
/// imported track ([`crate::audio::scan_paths`] already returns normalized paths).
fn needs_normalization(path: &Path) -> bool {
	if !path.is_absolute() {
		return true;
	}
	let text = path.to_string_lossy();
	if cfg!(windows) && text.starts_with(r"\\?\") {
		return true;
	}
	let is_separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
	text.split(is_separator)
		.any(|segment| segment == "." || segment == "..")
}

/// Library duration of a track as a [`Duration`], or `None` when it is unknown.
fn known_duration(track: &Track) -> Option<Duration> {
	Duration::try_from_secs_f64(track.duration_secs)
		.ok()
		.filter(|d| !d.is_zero())
}

/// The whole application state.
pub struct AppState {
	pub tracks: HashMap<TrackId, Track>,
	/// Library order (import order).
	pub track_order: Vec<TrackId>,
	pub artworks: HashMap<ArtworkId, ArtworkAsset>,
	pub playlists: PlaylistStore,
	pub queue: PlaybackQueue,
	pub theme: ThemeMode,
	/// Volume in `0.0..=1.0`, remembered while muted.
	pub volume: f32,
	pub muted: bool,
	pub sort_field: SortField,
	pub sort_order: SortOrder,
	/// Whether the user expects audio to be playing (the play/pause button state).
	pub is_playing: bool,
	/// Playback position of the current track, refreshed by [`Self::handle_audio_tick`].
	pub position_secs: f64,
	/// Most recent error reported by the audio engine.
	pub last_error: Option<String>,
	audio: Arc<dyn AudioBackend>,
	/// Track most recently sent to the backend with `LoadAndPlay`.
	loaded_track: Option<TrackId>,
	/// Highest `TrackFinished::playback_id` already handled.
	last_finished_playback_id: u64,
	/// Tracks that failed to load in a row, without a successful load or a user action in between.
	load_failures: usize,
	/// Set when `artworks` changed since the last [`Self::take_artworks_dirty`].
	artworks_dirty: bool,
	/// Revision of the track library, increased whenever tracks are added or removed.
	library_rev: u64,
}

impl std::fmt::Debug for AppState {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("AppState")
			.field("tracks", &self.tracks.len())
			.field("playlists", &self.playlists.len())
			.field("queue", &self.queue)
			.field("is_playing", &self.is_playing)
			.finish_non_exhaustive()
	}
}

impl AppState {
	/// Creates an empty state that drives `audio`.
	pub fn new(audio: Arc<dyn AudioBackend>) -> Self {
		Self::from_persisted(PersistedState::default(), HashMap::new(), audio)
	}

	/// Creates an empty state without audio output.
	pub fn headless() -> Self {
		Self::new(Arc::new(NullAudioBackend))
	}

	/// Restores state saved with [`Self::to_persisted`]. Volume and mute are pushed to `audio`.
	///
	/// Artwork that no track uses is dropped; [`Self::artworks_dirty`] then reports `true` so the
	/// cleaned cache gets saved. Nothing starts playing: the restored current track is loaded on
	/// the next play request.
	pub fn from_persisted(
		state: PersistedState,
		artworks: HashMap<ArtworkId, ArtworkAsset>,
		audio: Arc<dyn AudioBackend>,
	) -> Self {
		let mut state = state;
		let mut artworks = artworks;
		state.prune_dangling_references();
		let artworks_dirty = prune_unused_artworks(&mut artworks, &state.tracks) > 0;
		let track_order: Vec<TrackId> = state.tracks.iter().map(|t| t.id).collect();
		let tracks = state.tracks.into_iter().map(|t| (t.id, t)).collect();
		let volume = if state.volume.is_finite() {
			state.volume.clamp(0.0, 1.0)
		} else {
			1.0
		};
		audio.send(AudioCommand::SetVolume(volume));
		audio.send(AudioCommand::SetMuted(state.muted));
		Self {
			tracks,
			track_order,
			artworks,
			playlists: PlaylistStore::from_playlists(state.playlists),
			queue: state.queue,
			theme: state.theme,
			volume,
			muted: state.muted,
			sort_field: state.sort_field,
			sort_order: state.sort_order,
			is_playing: false,
			position_secs: 0.0,
			last_error: None,
			audio,
			loaded_track: None,
			last_finished_playback_id: 0,
			load_failures: 0,
			artworks_dirty,
			library_rev: 1,
		}
	}

	/// Captures everything that should survive a restart (artwork is saved separately).
	pub fn to_persisted(&self) -> PersistedState {
		PersistedState {
			tracks: self
				.track_order
				.iter()
				.filter_map(|id| self.tracks.get(id))
				.cloned()
				.collect(),
			playlists: self.playlists.all().to_vec(),
			queue: self.queue.clone(),
			theme: self.theme,
			volume: self.volume,
			muted: self.muted,
			sort_field: self.sort_field,
			sort_order: self.sort_order,
			..PersistedState::default()
		}
	}

	/// Revision of the track library: increases every time tracks are added or removed.
	///
	/// Views derived from the whole library (sorted lists, albums, artists) only need to be rebuilt
	/// when this value changes, not on every playback or queue change.
	pub fn library_rev(&self) -> u64 {
		self.library_rev
	}

	/// Returns `true` when `artworks` changed and has not been saved yet (see [`Self::take_artworks_dirty`]).
	pub fn artworks_dirty(&self) -> bool {
		self.artworks_dirty
	}

	/// Returns `true` once after `artworks` changed, so callers only rewrite the artwork file when needed.
	pub fn take_artworks_dirty(&mut self) -> bool {
		std::mem::take(&mut self.artworks_dirty)
	}

	// ----- Library -----

	/// Adds imported tracks and their artwork, skipping files that are already in the library.
	///
	/// Files are identified by their normalized path, so importing the same file again (even via
	/// a different relative path) does not create a second entry.
	pub fn import_tracks(&mut self, imported: Vec<(Track, Option<(ArtworkId, ArtworkAsset)>)>) -> ImportReport {
		let mut known: HashSet<String> = HashSet::with_capacity(self.tracks.len() + imported.len());
		known.extend(self.tracks.values().map(|t| path_key(&t.path).into_owned()));
		let mut report = ImportReport::default();
		for (mut track, artwork) in imported {
			if needs_normalization(&track.path) {
				track.path = normalize_path(&track.path);
			}
			if !known.insert(path_key(&track.path).into_owned()) || self.tracks.contains_key(&track.id) {
				report.duplicates += 1;
				continue;
			}
			if let Some((artwork_id, asset)) = artwork {
				if !self.artworks.contains_key(&artwork_id) {
					self.artworks.insert(artwork_id.clone(), asset);
					self.artworks_dirty = true;
				}
				track.artwork_id = Some(artwork_id);
			}
			report.added.push(track.id);
			self.track_order.push(track.id);
			self.tracks.insert(track.id, track);
		}
		if !report.added.is_empty() {
			self.library_rev = self.library_rev.wrapping_add(1);
		}
		report
	}

	/// Removes a track from the library, every playlist, and the queue. Returns `true` if it existed.
	///
	/// If it was the current track, playback moves on to the next queued track (or stops).
	pub fn remove_track(&mut self, track_id: TrackId) -> bool {
		let Some(track) = self.tracks.remove(&track_id) else {
			return false;
		};
		self.library_rev = self.library_rev.wrapping_add(1);
		self.track_order.retain(|&id| id != track_id);
		self.playlists.remove_track_everywhere(track_id);
		if let Some(artwork_id) = track.artwork_id {
			let still_used = self.tracks.values().any(|t| t.artwork_id.as_ref() == Some(&artwork_id));
			if !still_used && self.artworks.remove(&artwork_id).is_some() {
				self.artworks_dirty = true;
			}
		}
		if self.queue.remove_track_references(track_id) {
			if self.queue.current.is_some() && self.is_playing {
				self.start_current();
			} else {
				self.stop_playback();
			}
		}
		true
	}

	/// Library tracks ordered by the current sort settings.
	pub fn sorted_library(&self) -> Vec<&Track> {
		sorted_tracks(self.tracks.values(), self.sort_field, self.sort_order)
	}

	/// Sets the sort field. Choosing the active field again reverses the order.
	pub fn set_sort(&mut self, field: SortField) {
		if self.sort_field == field {
			self.sort_order = self.sort_order.toggle();
		} else {
			self.sort_field = field;
			self.sort_order = SortOrder::Asc;
		}
	}

	/// Albums in the library.
	pub fn albums(&self) -> Vec<AlbumSummary> {
		album_summaries(self.tracks.values())
	}

	/// Artists in the library.
	pub fn artists(&self) -> Vec<ArtistSummary> {
		artist_summaries(self.tracks.values())
	}

	/// The track that is currently loaded in the queue.
	pub fn current_track(&self) -> Option<&Track> {
		self.queue.current.and_then(|id| self.tracks.get(&id))
	}

	/// Artwork of a track, if any.
	pub fn artwork_for(&self, track_id: TrackId) -> Option<&ArtworkAsset> {
		let artwork_id = self.tracks.get(&track_id)?.artwork_id.as_ref()?;
		self.artworks.get(artwork_id)
	}

	// ----- Playback -----

	/// Loads `queue.current` (paused at `start` when `paused`), or stops if there is none (or it
	/// is not in the library).
	fn load_current(&mut self, paused: bool, start: Option<Duration>) {
		match self.current_track() {
			Some(track) => {
				let command = AudioCommand::LoadAndPlay {
					path: track.path.clone(),
					track_id: track.id,
					paused,
					start_pos: start,
					duration: known_duration(track),
				};
				self.loaded_track = Some(track.id);
				self.audio.send(command);
				self.is_playing = !paused;
				self.position_secs = start.map_or(0.0, |d| d.as_secs_f64());
			}
			None => self.stop_playback(),
		}
	}

	/// Loads and plays `queue.current` from the beginning, or stops if there is none.
	fn start_current(&mut self) {
		self.load_current(false, None);
	}

	fn stop_playback(&mut self) {
		self.audio.send(AudioCommand::Stop);
		self.loaded_track = None;
		self.is_playing = false;
		self.position_secs = 0.0;
	}

	/// Advances the queue and starts the next track, or stops at the end of the queue.
	fn advance(&mut self, auto_advance: bool) {
		match self.queue.next(auto_advance) {
			Some(_) => self.start_current(),
			None => self.stop_playback(),
		}
	}

	/// Starts playing `list` from `start_index`. Unknown track ids are ignored.
	pub fn play_tracks(&mut self, list: &[TrackId], start_index: usize) {
		let Some(selected) = list.get(start_index) else {
			return;
		};
		let playable: Vec<TrackId> = list.iter().copied().filter(|id| self.tracks.contains_key(id)).collect();
		let Some(start) = playable.iter().position(|id| id == selected) else {
			return;
		};
		if self.queue.play_from_list(&playable, start).is_some() {
			self.load_failures = 0;
			self.start_current();
		}
	}

	/// Toggles between playing and paused. Loads the current track first if needed (e.g. after a restart).
	pub fn toggle_play_pause(&mut self) {
		if self.queue.current.is_none() {
			return;
		}
		self.load_failures = 0;
		if self.is_playing {
			self.audio.send(AudioCommand::Pause);
			self.is_playing = false;
		} else if self.loaded_track.is_some() && self.loaded_track == self.queue.current {
			self.audio.send(AudioCommand::Play);
			self.is_playing = true;
		} else {
			self.start_current();
		}
	}

	/// Skips to the next track (`auto_advance == false`) or handles the end of a track (`true`).
	pub fn next_track(&mut self, auto_advance: bool) {
		self.load_failures = 0;
		self.advance(auto_advance);
	}

	/// Restarts the current track, or goes back to the previous one within the first three seconds.
	pub fn previous_track(&mut self) {
		self.load_failures = 0;
		match self.queue.previous_or_restart(self.position_secs) {
			PreviousAction::RestartCurrent => {
				if self.loaded_track.is_some() && self.loaded_track == self.queue.current {
					self.audio.send(AudioCommand::Seek(Duration::ZERO));
					self.position_secs = 0.0;
				} else {
					self.start_current();
				}
			}
			PreviousAction::PlayTrack(_) => self.start_current(),
			PreviousAction::None => {}
		}
	}

	/// Seeks within the current track. The position is clamped to the track duration.
	///
	/// A restored track that is not loaded yet is loaded paused at the requested position, so
	/// nothing is heard until the user presses play.
	pub fn seek(&mut self, secs: f64) {
		let Some(track) = self.current_track() else {
			return;
		};
		let max = if track.duration_secs > 0.0 {
			track.duration_secs
		} else {
			f64::MAX
		};
		let secs = if secs.is_finite() { secs.clamp(0.0, max) } else { 0.0 };
		let position = Duration::try_from_secs_f64(secs).unwrap_or_default();
		self.load_failures = 0;
		if self.loaded_track != self.queue.current {
			self.load_current(true, Some(position));
		} else {
			self.audio.send(AudioCommand::Seek(position));
		}
		self.position_secs = secs;
	}

	/// Queues a track right after the current one (starts it if nothing is playing).
	pub fn play_next(&mut self, track_id: TrackId) {
		if self.tracks.contains_key(&track_id) && self.queue.play_next(track_id).is_some() {
			self.load_failures = 0;
			self.start_current();
		}
	}

	/// Appends a track to the manual queue (starts it if nothing is playing).
	pub fn add_to_queue(&mut self, track_id: TrackId) {
		if self.tracks.contains_key(&track_id) && self.queue.add_to_queue(track_id).is_some() {
			self.load_failures = 0;
			self.start_current();
		}
	}

	/// Plays `queue.up_next[index]`.
	pub fn jump_to_up_next(&mut self, index: usize) {
		if self.queue.jump_to_up_next(index).is_some() {
			self.load_failures = 0;
			self.start_current();
		}
	}

	/// Plays `queue.upcoming[index]`.
	pub fn jump_to_upcoming(&mut self, index: usize) {
		if self.queue.jump_to_upcoming(index).is_some() {
			self.load_failures = 0;
			self.start_current();
		}
	}

	/// Plays `queue.history[index]`.
	pub fn jump_to_history(&mut self, index: usize) {
		if self.queue.jump_to_history(index).is_some() {
			self.load_failures = 0;
			self.start_current();
		}
	}

	/// Removes `queue.up_next[index]`.
	pub fn remove_up_next(&mut self, index: usize) -> Option<TrackId> {
		self.queue.remove_up_next(index)
	}

	/// Removes `queue.upcoming[index]`.
	pub fn remove_upcoming(&mut self, index: usize) -> Option<TrackId> {
		self.queue.remove_upcoming(index)
	}

	/// Moves an entry inside `queue.up_next`.
	pub fn move_up_next(&mut self, from: usize, to: usize) -> bool {
		self.queue.move_up_next(from, to)
	}

	/// Moves an entry inside `queue.upcoming`.
	pub fn move_upcoming(&mut self, from: usize, to: usize) -> bool {
		self.queue.move_upcoming(from, to)
	}

	/// Clears everything queued after the current track.
	pub fn clear_queue(&mut self) {
		self.queue.clear_up_next_and_upcoming();
	}

	/// Toggles shuffle and returns the new state.
	pub fn toggle_shuffle(&mut self) -> bool {
		self.queue.toggle_shuffle()
	}

	/// Cycles the repeat mode and returns the new mode.
	pub fn cycle_repeat(&mut self) -> RepeatMode {
		self.queue.cycle_repeat()
	}

	/// Sets the volume (clamped to `0.0..=1.0`). Raising the volume while muted unmutes.
	///
	/// Non-finite values are ignored.
	pub fn set_volume(&mut self, volume: f32) {
		if !volume.is_finite() {
			return;
		}
		self.volume = volume.clamp(0.0, 1.0);
		self.audio.send(AudioCommand::SetVolume(self.volume));
		if self.muted && self.volume > 0.0 {
			self.muted = false;
			self.audio.send(AudioCommand::SetMuted(false));
		}
	}

	/// Applies a volume to the audio output only, without changing the state.
	///
	/// Used while the volume slider is dragged; call [`Self::set_volume`] with the final value
	/// when the drag ends. Non-finite values are ignored.
	pub fn preview_volume(&self, volume: f32) {
		if !volume.is_finite() {
			return;
		}
		let volume = volume.clamp(0.0, 1.0);
		self.audio.send(AudioCommand::SetVolume(volume));
		if self.muted && volume > 0.0 {
			self.audio.send(AudioCommand::SetMuted(false));
		}
	}

	/// Toggles mute and returns the new state.
	pub fn toggle_mute(&mut self) -> bool {
		self.muted = !self.muted;
		self.audio.send(AudioCommand::SetMuted(self.muted));
		self.muted
	}

	/// Sets the color scheme.
	pub fn set_theme(&mut self, mode: ThemeMode) {
		self.theme = mode;
	}

	/// Switches between light and dark and returns the new mode.
	pub fn toggle_theme(&mut self) -> ThemeMode {
		self.theme = self.theme.toggle();
		self.theme
	}

	/// Returns `true` when [`Self::handle_audio_tick`] would change something for `snapshot`.
	///
	/// Cheap enough to call on every poll, so callers can avoid taking a write lock otherwise.
	pub fn wants_audio_tick(&self, snapshot: &AudioSnapshot) -> bool {
		let loaded = self.loaded_track.is_some() && snapshot.current_track_id == self.loaded_track;
		snapshot.last_error != self.last_error
			|| (loaded && self.load_failures > 0)
			|| snapshot.finished_track_event.is_some_and(|event| {
				event.playback_id > self.last_finished_playback_id
					&& (event.failed || self.is_playing || Some(event.track_id) != self.loaded_track)
			})
	}

	/// Applies a player snapshot: refreshes the position and error, and advances the queue
	/// (or repeats) when the loaded track finished. Returns `true` when the queue or the playback
	/// state changed and should be saved.
	///
	/// - Each event is handled at most once, and events from an earlier load are ignored.
	/// - An end-of-track event that arrives while paused is left pending instead of being
	///   dropped, so it is not lost to a race with the user's pause.
	/// - When the loaded track fails to load, playback skips ahead. After as many failures in a
	///   row as there are tracks the queue can still reach (capped by the library size), or at the
	///   end of the queue, playback stops cleanly instead of claiming to play.
	///
	/// Callers poll [`AudioBackend::snapshot`] and check [`Self::wants_audio_tick`] first, so that
	/// the state is only written when something changed.
	pub fn handle_audio_tick(&mut self, snapshot: &AudioSnapshot) -> bool {
		self.last_error.clone_from(&snapshot.last_error);
		if self.loaded_track.is_some() && snapshot.current_track_id == self.loaded_track {
			self.position_secs = snapshot.position_secs;
			// The worker only reports a track as current after loading it successfully.
			self.load_failures = 0;
		}
		let Some(event) = snapshot.finished_track_event else {
			return false;
		};
		if event.playback_id <= self.last_finished_playback_id {
			return false;
		}
		if Some(event.track_id) != self.loaded_track {
			// The event belongs to a track that was replaced since; it can never apply again.
			self.last_finished_playback_id = event.playback_id;
			return false;
		}
		if event.failed {
			self.last_finished_playback_id = event.playback_id;
			self.loaded_track = None;
			self.position_secs = 0.0;
			if !self.is_playing {
				return false;
			}
			self.load_failures += 1;
			// Every track the queue can still reach may be tried once; a failure streak longer than
			// that means the queue would only cycle through broken files.
			let reachable = (self.queue.context.len() + self.queue.up_next.len() + 1)
				.min(self.tracks.len())
				.max(1);
			if self.load_failures >= reachable {
				self.stop_playback();
			} else {
				// Repeat one would reload the same unreadable file, so a failure always moves on.
				self.advance(self.queue.repeat != RepeatMode::One);
			}
			return true;
		}
		if !self.is_playing {
			return false;
		}
		self.last_finished_playback_id = event.playback_id;
		self.advance(true);
		true
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Mutex;

	use super::*;
	use crate::audio::TrackFinished;
	use crate::domain::track::tests::track;

	/// Backend that records commands and returns a scripted snapshot.
	#[derive(Default)]
	struct RecordingBackend {
		commands: Mutex<Vec<AudioCommand>>,
	}

	impl RecordingBackend {
		fn take(&self) -> Vec<AudioCommand> {
			std::mem::take(&mut *self.commands.lock().unwrap())
		}
	}

	impl AudioBackend for RecordingBackend {
		fn send(&self, command: AudioCommand) {
			self.commands.lock().unwrap().push(command);
		}

		fn snapshot(&self) -> AudioSnapshot {
			AudioSnapshot::default()
		}
	}

	fn loaded(id: TrackId) -> impl Fn(&AudioCommand) -> bool {
		move |c| matches!(c, AudioCommand::LoadAndPlay { track_id, .. } if *track_id == id)
	}

	/// State with `n` tracks whose paths live in a temp dir (they need not exist).
	fn setup(n: usize) -> (AppState, Arc<RecordingBackend>, Vec<TrackId>) {
		let backend = Arc::new(RecordingBackend::default());
		let mut state = AppState::new(backend.clone());
		let imported = (0..n)
			.map(|i| {
				let mut t = track(&format!("Song {i}"), "Artist", "Album");
				t.path = std::env::temp_dir().join(format!("mulphine-test-{}.mp3", t.id.0));
				(t, None)
			})
			.collect();
		let ids = state.import_tracks(imported).added;
		backend.take();
		(state, backend, ids)
	}

	fn finished(state: &mut AppState, track_id: TrackId, playback_id: u64) -> bool {
		let snapshot = AudioSnapshot {
			current_track_id: Some(track_id),
			finished_track_event: Some(TrackFinished {
				track_id,
				playback_id,
				failed: false,
			}),
			..AudioSnapshot::default()
		};
		state.handle_audio_tick(&snapshot)
	}

	fn failed(state: &mut AppState, track_id: TrackId, playback_id: u64) -> bool {
		let snapshot = AudioSnapshot {
			last_error: Some("broken".to_owned()),
			finished_track_event: Some(TrackFinished {
				track_id,
				playback_id,
				failed: true,
			}),
			..AudioSnapshot::default()
		};
		state.handle_audio_tick(&snapshot)
	}

	#[test]
	fn import_deduplicates_by_normalized_path() {
		let dir = tempfile::tempdir().unwrap();
		// Imports from `scan_paths` are already canonical. The temp dir itself may not be (`/var` is a
		// symlink to `/private/var` on macOS, and Windows may use 8.3 short names), so resolve it first.
		let root = normalize_path(dir.path());
		let file = root.join("song.wav");
		std::fs::write(&file, b"x").unwrap();
		let asset = ArtworkAsset {
			data_uri: "data:".into(),
			accent_rgb: [1, 2, 3],
		};

		let mut state = AppState::headless();
		let mut first = track("Song", "A", "B");
		first.path = file.clone();
		let report = state.import_tracks(vec![(first, Some((ArtworkId("art".to_owned()), asset.clone())))]);
		assert_eq!(report.added.len(), 1);
		assert!(state.take_artworks_dirty());
		assert!(!state.take_artworks_dirty());

		// Same file through a non-canonical path, plus a duplicate inside the same batch.
		let mut again = track("Song", "A", "B");
		again.path = root.join(".").join("song.wav");
		let mut other = track("Other", "A", "B");
		other.path = root.join("other.wav");
		let mut other_again = other.clone();
		other_again.id = TrackId::random();
		let report = state.import_tracks(vec![(again, None), (other, None), (other_again, None)]);
		assert_eq!(report.added.len(), 1);
		assert_eq!(report.duplicates, 2);
		assert_eq!(state.tracks.len(), 2);
		assert_eq!(state.track_order.len(), 2);
		assert!(state.artwork_for(state.track_order[0]).is_some());
	}

	#[test]
	fn needs_normalization_skips_clean_absolute_paths() {
		let dir = tempfile::tempdir().unwrap();
		let clean = dir.path().join("music").join("song.mp3");
		assert!(clean.is_absolute());
		assert!(
			!needs_normalization(&clean),
			"a clean absolute path must not cost a file system call"
		);
	}

	#[test]
	fn needs_normalization_detects_relative_and_dotted_paths() {
		let dir = tempfile::tempdir().unwrap();
		assert!(
			needs_normalization(Path::new("song.mp3")),
			"relative paths are resolved"
		);
		assert!(needs_normalization(&dir.path().join(".").join("song.mp3")));
		assert!(needs_normalization(&dir.path().join("sub").join("..").join("song.mp3")));
	}

	#[cfg(windows)]
	#[test]
	fn needs_normalization_detects_a_verbatim_prefix() {
		assert!(needs_normalization(Path::new(r"\\?\C:\music\song.mp3")));
	}

	#[test]
	fn remove_track_cleans_playlists_queue_and_artwork() {
		let (mut state, backend, ids) = setup(3);
		let artwork_id = ArtworkId("art".to_owned());
		state.artworks.insert(
			artwork_id.clone(),
			ArtworkAsset {
				data_uri: "".into(),
				accent_rgb: [0; 3],
			},
		);
		state.tracks.get_mut(&ids[0]).unwrap().artwork_id = Some(artwork_id.clone());
		let pid = state.playlists.create("List", "").unwrap().id;
		state.playlists.add_tracks(pid, &ids).unwrap();
		state.play_tracks(&ids, 0);
		backend.take();

		assert!(state.remove_track(ids[0]));
		assert!(!state.remove_track(ids[0]));
		assert!(!state.artworks.contains_key(&artwork_id));
		assert_eq!(state.playlists.get(pid).unwrap().track_ids, vec![ids[1], ids[2]]);
		assert_eq!(state.queue.current, Some(ids[1]));
		assert!(backend.take().iter().any(loaded(ids[1])));
		assert!(state.is_playing);
	}

	#[test]
	fn play_pause_and_skip_controls() {
		let (mut state, backend, ids) = setup(3);
		state.toggle_play_pause();
		assert!(backend.take().is_empty(), "nothing to play yet");

		state.play_tracks(&ids, 1);
		assert_eq!(state.queue.current, Some(ids[1]));
		assert!(backend.take().iter().any(loaded(ids[1])));
		assert!(state.is_playing);

		state.toggle_play_pause();
		assert_eq!(backend.take(), vec![AudioCommand::Pause]);
		state.toggle_play_pause();
		assert_eq!(backend.take(), vec![AudioCommand::Play]);

		state.next_track(false);
		assert!(backend.take().iter().any(loaded(ids[2])));
		state.next_track(false);
		assert_eq!(backend.take(), vec![AudioCommand::Stop]);
		assert!(!state.is_playing);
		assert_eq!(state.queue.current, None);
	}

	#[test]
	fn previous_restarts_or_goes_back() {
		let (mut state, backend, ids) = setup(2);
		state.play_tracks(&ids, 0);
		state.next_track(false);
		backend.take();

		state.position_secs = 10.0;
		state.previous_track();
		assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::ZERO)]);
		assert_eq!(state.position_secs, 0.0);

		state.previous_track();
		assert!(backend.take().iter().any(loaded(ids[0])));
		assert_eq!(state.queue.upcoming, vec![ids[1]]);
	}

	#[test]
	fn finished_events_advance_once_and_respect_repeat_one() {
		let (mut state, backend, ids) = setup(2);
		state.play_tracks(&ids, 0);
		backend.take();

		assert!(finished(&mut state, ids[0], 1));
		assert_eq!(state.queue.current, Some(ids[1]));
		assert!(backend.take().iter().any(loaded(ids[1])));
		// The same event delivered again is ignored.
		assert!(!finished(&mut state, ids[0], 1));
		assert!(backend.take().is_empty());

		assert_eq!(state.cycle_repeat(), RepeatMode::All);
		assert_eq!(state.cycle_repeat(), RepeatMode::One);
		finished(&mut state, ids[1], 2);
		assert_eq!(state.queue.current, Some(ids[1]), "repeat one replays the track");
		assert!(backend.take().iter().any(loaded(ids[1])));

		// An explicit skip still moves on under repeat one (wrapping around).
		state.next_track(false);
		assert_eq!(state.queue.current, Some(ids[0]));

		// A stale event for a track that is no longer loaded is ignored.
		backend.take();
		finished(&mut state, ids[1], 3);
		assert_eq!(state.queue.current, Some(ids[0]));
		assert!(backend.take().is_empty());
	}

	#[test]
	fn end_of_queue_with_repeat_off_stops() {
		let (mut state, backend, ids) = setup(1);
		state.play_tracks(&ids, 0);
		backend.take();
		finished(&mut state, ids[0], 1);
		assert_eq!(backend.take(), vec![AudioCommand::Stop]);
		assert!(!state.is_playing);
	}

	#[test]
	fn queue_management_through_state() {
		let (mut state, backend, ids) = setup(5);
		state.add_to_queue(ids[0]);
		assert!(
			backend.take().iter().any(loaded(ids[0])),
			"idle queue starts immediately"
		);
		state.add_to_queue(ids[1]);
		state.play_next(ids[2]);
		assert_eq!(state.queue.up_next, vec![ids[2], ids[1]]);
		assert!(state.move_up_next(0, 1));
		assert_eq!(state.remove_up_next(0), Some(ids[1]));
		state.add_to_queue(TrackId::random());
		assert_eq!(state.queue.up_next, vec![ids[2]], "unknown tracks are ignored");

		state.jump_to_up_next(0);
		assert_eq!(state.queue.current, Some(ids[2]));
		state.jump_to_history(0);
		assert_eq!(state.queue.current, Some(ids[0]));
		assert_eq!(state.queue.upcoming, vec![ids[2]]);
		state.jump_to_upcoming(0);
		assert_eq!(state.queue.current, Some(ids[2]));
		state.clear_queue();
		assert!(state.queue.up_next.is_empty() && state.queue.upcoming.is_empty());
		assert!(state.toggle_shuffle());
		assert!(!state.toggle_shuffle());
	}

	#[test]
	fn playlists_through_state() {
		let (mut state, _backend, ids) = setup(2);
		let pid = state.playlists.create("Mine", "").unwrap().id;
		assert_eq!(state.playlists.toggle_track(pid, ids[0]), Ok(true));
		state.playlists.add_track(pid, ids[1]).unwrap();
		let list = state.playlists.get(pid).unwrap().track_ids.clone();
		state.play_tracks(&list, 1);
		assert_eq!(state.queue.current, Some(ids[1]));
	}

	#[test]
	fn volume_mute_and_theme() {
		let (mut state, backend, _) = setup(0);
		state.set_volume(1.5);
		assert_eq!(state.volume, 1.0);
		assert!(state.toggle_mute());
		assert_eq!(
			backend.take(),
			vec![AudioCommand::SetVolume(1.0), AudioCommand::SetMuted(true)]
		);
		state.set_volume(0.3);
		assert!(!state.muted, "changing the volume unmutes");
		backend.take();
		state.set_volume(f32::NAN);
		assert_eq!(state.volume, 0.3);
		assert!(backend.take().is_empty(), "non-finite volumes are ignored");

		state.set_theme(ThemeMode::Dark);
		assert_eq!(state.toggle_theme(), ThemeMode::Light);
	}

	#[test]
	fn seek_clamps_and_loads_restored_track() {
		let (mut state, backend, ids) = setup(1);
		state.tracks.get_mut(&ids[0]).unwrap().duration_secs = 100.0;
		state.queue.current = Some(ids[0]);

		state.seek(500.0);
		let commands = backend.take();
		assert_eq!(commands.len(), 1, "a single paused load, no audible blip: {commands:?}");
		assert!(matches!(
			&commands[0],
			AudioCommand::LoadAndPlay { track_id, paused: true, start_pos: Some(start), duration: Some(duration), .. }
				if *track_id == ids[0] && *start == Duration::from_secs(100) && *duration == Duration::from_secs(100)
		));
		assert!(!state.is_playing);
		assert_eq!(state.position_secs, 100.0);

		state.toggle_play_pause();
		assert_eq!(backend.take(), vec![AudioCommand::Play]);

		// Once loaded, seeking is a plain seek; non-finite input goes to the start.
		state.seek(f64::NAN);
		assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::ZERO)]);
		state.seek(f64::INFINITY);
		assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::ZERO)]);
	}

	#[test]
	fn seek_without_known_duration_never_panics() {
		let (mut state, backend, ids) = setup(1);
		state.tracks.get_mut(&ids[0]).unwrap().duration_secs = 0.0;
		state.play_tracks(&ids, 0);
		backend.take();
		state.seek(1e300);
		assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::ZERO)]);
	}

	#[test]
	fn seek_sanitizes_negative_and_huge_positions() {
		let (mut state, backend, ids) = setup(1);
		state.tracks.get_mut(&ids[0]).unwrap().duration_secs = 100.0;
		state.queue.current = Some(ids[0]);

		// A negative position loads the restored track paused at its start.
		state.seek(-10.0);
		assert_eq!(backend.take().len(), 1);
		assert_eq!(state.position_secs, 0.0);
		assert!(!state.is_playing);

		// Huge values clamp to the known duration instead of overflowing a `Duration`.
		state.seek(1e300);
		assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::from_secs(100))]);
		assert_eq!(state.position_secs, 100.0);

		state.seek(f64::NAN);
		assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::ZERO)]);
		assert_eq!(state.position_secs, 0.0);
	}

	#[test]
	fn play_tracks_ignores_unknown_ids() {
		let (mut state, backend, ids) = setup(2);
		let unknown = TrackId::random();

		// An unknown track cannot be the starting point, so nothing changes.
		state.play_tracks(&[unknown, ids[0], ids[1]], 0);
		assert_eq!(state.queue.current, None);
		assert!(!state.is_playing);
		assert!(backend.take().is_empty());

		// Known ids mixed with unknown ones make up the context, in order.
		state.play_tracks(&[unknown, ids[0], unknown, ids[1]], 1);
		assert_eq!(state.queue.current, Some(ids[0]));
		assert_eq!(state.queue.context, ids.clone());
		assert_eq!(state.queue.upcoming, vec![ids[1]]);
		assert_eq!(state.queue.original_upcoming, vec![ids[1]]);
		assert!(state.is_playing);
		assert!(backend.take().iter().any(loaded(ids[0])));
	}

	#[test]
	fn load_failures_skip_ahead_and_stop_at_the_cap() {
		let (mut state, backend, ids) = setup(3);
		state.play_tracks(&ids, 0);
		backend.take();

		let event = AudioSnapshot {
			last_error: Some("broken".to_owned()),
			finished_track_event: Some(TrackFinished {
				track_id: ids[0],
				playback_id: 1,
				failed: true,
			}),
			..AudioSnapshot::default()
		};
		assert!(state.wants_audio_tick(&event));
		assert!(failed(&mut state, ids[0], 1));
		assert!(!state.wants_audio_tick(&event), "the failure was consumed");
		assert_eq!(state.queue.current, Some(ids[1]));
		assert!(backend.take().iter().any(loaded(ids[1])));
		assert!(state.is_playing);
		assert_eq!(state.last_error.as_deref(), Some("broken"));

		// Repeat one does not retry the broken file.
		state.cycle_repeat();
		state.cycle_repeat();
		assert!(failed(&mut state, ids[1], 2));
		assert_eq!(state.queue.current, Some(ids[2]));

		// The third failure in a row reaches the cap (three tracks) and stops cleanly.
		assert!(failed(&mut state, ids[2], 3));
		assert!(!state.is_playing);
		assert_eq!(backend.take().last(), Some(&AudioCommand::Stop));
		assert!(!failed(&mut state, ids[2], 3), "the same event is handled once");
	}

	#[test]
	fn load_failure_cap_counts_reachable_queue_tracks_not_the_library() {
		// Five library tracks, but the queue holds a single entry: playback must stop after that
		// entry failed instead of walking through the rest of the library.
		let (mut state, backend, ids) = setup(5);
		state.add_to_queue(ids[0]);
		backend.take();
		assert!(state.is_playing);

		assert!(failed(&mut state, ids[0], 1));
		assert!(!state.is_playing, "the only reachable track failed, so playback stops");
		assert_eq!(backend.take(), vec![AudioCommand::Stop]);

		// Nothing is loaded any more, so the same event is ignored rather than retried.
		assert!(!failed(&mut state, ids[0], 1));
		assert!(backend.take().is_empty());
	}

	#[test]
	fn load_failure_cap_bounds_repeat_all_loops_over_one_broken_track() {
		let (mut state, backend, ids) = setup(5);
		assert_eq!(state.cycle_repeat(), RepeatMode::All);
		state.play_tracks(&ids[..1], 0);
		backend.take();

		// Repeat all restarts the one-track context once; the cap stops the loop long before it
		// could try every track of the five-track library.
		assert!(failed(&mut state, ids[0], 1));
		assert!(state.is_playing, "the context restarts once");
		assert!(backend.take().iter().any(loaded(ids[0])));

		assert!(failed(&mut state, ids[0], 2));
		assert!(!state.is_playing);
		assert_eq!(backend.take(), vec![AudioCommand::Stop]);
	}

	#[test]
	fn a_successful_load_resets_the_failure_counter() {
		let (mut state, backend, ids) = setup(2);
		state.play_tracks(&ids, 0);
		assert!(failed(&mut state, ids[0], 1));
		assert_eq!(state.queue.current, Some(ids[1]));
		let playing = AudioSnapshot {
			current_track_id: Some(ids[1]),
			is_playing: true,
			position_secs: 0.5,
			last_error: Some("broken".to_owned()),
			..AudioSnapshot::default()
		};
		assert!(state.wants_audio_tick(&playing));
		assert!(!state.handle_audio_tick(&playing));
		assert!(!state.wants_audio_tick(&playing));
		assert_eq!(state.position_secs, 0.5);

		// With the counter reset, a later failure skips ahead again instead of stopping.
		state.cycle_repeat();
		backend.take();
		assert!(failed(&mut state, ids[1], 2));
		assert!(state.is_playing);
		assert!(backend.take().iter().any(loaded(ids[0])));
	}

	#[test]
	fn failure_at_the_end_of_the_queue_stops() {
		let (mut state, backend, ids) = setup(2);
		state.play_tracks(&ids, 1);
		backend.take();
		assert!(failed(&mut state, ids[1], 1));
		assert!(!state.is_playing);
		assert_eq!(backend.take(), vec![AudioCommand::Stop]);
	}

	#[test]
	fn end_of_track_while_paused_stays_pending() {
		let (mut state, backend, ids) = setup(2);
		state.play_tracks(&ids, 0);
		state.toggle_play_pause();
		backend.take();

		let snapshot = AudioSnapshot {
			current_track_id: Some(ids[0]),
			finished_track_event: Some(TrackFinished {
				track_id: ids[0],
				playback_id: 1,
				failed: false,
			}),
			..AudioSnapshot::default()
		};
		assert!(!state.wants_audio_tick(&snapshot));
		assert!(!state.handle_audio_tick(&snapshot));
		assert_eq!(state.queue.current, Some(ids[0]), "a paused track does not advance");

		// Resuming consumes the pending end and moves on.
		state.toggle_play_pause();
		assert!(state.wants_audio_tick(&snapshot));
		assert!(state.handle_audio_tick(&snapshot));
		assert_eq!(state.queue.current, Some(ids[1]));
	}

	#[test]
	fn preview_volume_only_talks_to_the_backend() {
		let (mut state, backend, _) = setup(0);
		state.toggle_mute();
		backend.take();
		state.preview_volume(0.6);
		assert_eq!(
			backend.take(),
			vec![AudioCommand::SetVolume(0.6), AudioCommand::SetMuted(false)]
		);
		assert_eq!(state.volume, 1.0);
		assert!(state.muted);
		state.preview_volume(f32::INFINITY);
		assert!(backend.take().is_empty());
	}

	#[test]
	fn unused_artwork_is_pruned_on_restore() {
		let (state, _backend, ids) = setup(1);
		let mut persisted = state.to_persisted();
		persisted.tracks[0].artwork_id = Some(ArtworkId("used".to_owned()));
		let asset = ArtworkAsset {
			data_uri: "".into(),
			accent_rgb: [0; 3],
		};
		let artworks = HashMap::from([
			(ArtworkId("used".to_owned()), asset.clone()),
			(ArtworkId("orphan".to_owned()), asset),
		]);
		let mut restored = AppState::from_persisted(persisted, artworks, Arc::new(NullAudioBackend));
		assert!(restored.artworks_dirty());
		assert!(restored.take_artworks_dirty());
		assert_eq!(restored.artworks.len(), 1);
		assert!(restored.artwork_for(ids[0]).is_some());
	}

	#[test]
	fn persistence_round_trip_preserves_state() {
		let (mut state, _backend, ids) = setup(3);
		state.play_tracks(&ids, 0);
		state.cycle_repeat();
		state.set_volume(0.25);
		state.toggle_theme();
		state.set_sort(SortField::Title);
		state.set_sort(SortField::Title);
		state.playlists.create("Saved", "").unwrap();

		let persisted = state.to_persisted();
		let backend = Arc::new(RecordingBackend::default());
		let restored = AppState::from_persisted(persisted.clone(), HashMap::new(), backend.clone());
		assert_eq!(restored.to_persisted(), persisted);
		assert_eq!(restored.track_order, ids);
		assert_eq!(restored.sort_order, SortOrder::Desc);
		assert!(!restored.is_playing);
		assert_eq!(
			backend.take(),
			vec![AudioCommand::SetVolume(0.25), AudioCommand::SetMuted(false)]
		);
	}
}
