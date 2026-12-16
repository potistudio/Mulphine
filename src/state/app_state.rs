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

use crate::audio::{AudioBackend, AudioCommand, AudioSnapshot, AudioSource, NullAudioBackend, normalize_path};
use crate::domain::{
	AlbumSummary, ArtistSummary, ArtworkAsset, ArtworkId, PlaybackQueue, PlaylistStore, PreviousAction, RemoteId,
	RepeatMode, SortField, SortOrder, SoundCloudAccount, ThemeMode, Track, TrackId, TrackSource, YouTubeChannel,
	album_summaries, artist_summaries, now_epoch_secs, sorted_tracks,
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

/// Where the audio engine finds the audio of `track`.
fn audio_source(track: &Track) -> AudioSource {
	match &track.source {
		TrackSource::File => AudioSource::File(track.path.clone()),
		TrackSource::SoundCloud { id, .. } => AudioSource::SoundCloud(*id),
		TrackSource::YouTube { id, .. } => AudioSource::YouTube(id.clone()),
	}
}

/// Library duration of a track as a [`Duration`], or `None` when it is unknown.
fn known_duration(track: &Track) -> Option<Duration> {
	Duration::try_from_secs_f64(track.duration_secs)
		.ok()
		.filter(|d| !d.is_zero())
}

/// The whole application state.
pub struct AppState {
	/// The library.
	pub tracks: HashMap<TrackId, Track>,
	/// Streamed tracks that are played without being in the library, such as SoundCloud search
	/// results. The queue may refer to them like to library tracks; see [`Self::track`].
	pub streams: HashMap<TrackId, Track>,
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
	/// SoundCloud accounts whose likes and playlists can be shown, in the order they were added.
	pub soundcloud_accounts: Vec<SoundCloudAccount>,
	/// SoundCloud's id of the account shown; see [`Self::soundcloud_account`].
	soundcloud_selected: Option<u64>,
	/// YouTube channels whose playlists can be shown, in the order they were added.
	pub youtube_channels: Vec<YouTubeChannel>,
	/// YouTube's id of the channel shown; see [`Self::youtube_channel`].
	youtube_selected: Option<String>,
	/// Whether the user expects audio to be playing (the play/pause button state).
	pub is_playing: bool,
	/// The loaded track is a stream that is still being downloaded.
	pub buffering: bool,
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
		let artworks_dirty = prune_unused_artworks(&mut artworks, state.tracks.iter().chain(&state.stream_tracks)) > 0;
		let track_order: Vec<TrackId> = state.tracks.iter().map(|t| t.id).collect();
		let tracks: HashMap<TrackId, Track> = state.tracks.into_iter().map(|t| (t.id, t)).collect();
		let streams = state
			.stream_tracks
			.into_iter()
			.filter(|t| !tracks.contains_key(&t.id))
			.map(|t| (t.id, t))
			.collect();
		let volume = if state.volume.is_finite() {
			state.volume.clamp(0.0, 1.0)
		} else {
			1.0
		};
		audio.send(AudioCommand::SetVolume(volume));
		audio.send(AudioCommand::SetMuted(state.muted));
		Self {
			tracks,
			streams,
			track_order,
			artworks,
			playlists: PlaylistStore::from_playlists(state.playlists),
			queue: state.queue,
			theme: state.theme,
			volume,
			muted: state.muted,
			sort_field: state.sort_field,
			sort_order: state.sort_order,
			soundcloud_accounts: if state.soundcloud_accounts.is_empty() {
				state.soundcloud_account.into_iter().collect()
			} else {
				state.soundcloud_accounts
			},
			soundcloud_selected: state.soundcloud_selected,
			youtube_channels: state.youtube_channels,
			youtube_selected: state.youtube_selected,
			is_playing: false,
			buffering: false,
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
	///
	/// Of the [`Self::streams`], only those the queue refers to are kept.
	pub fn to_persisted(&self) -> PersistedState {
		let mut stream_tracks: Vec<Track> = Vec::new();
		if !self.streams.is_empty() {
			let mut queued = HashSet::new();
			let mut queue = self.queue.clone();
			queue.retain_tracks(|id| {
				queued.insert(id);
				true
			});
			stream_tracks = self
				.streams
				.values()
				.filter(|t| queued.contains(&t.id))
				.cloned()
				.collect();
			stream_tracks.sort_by_key(|t| (t.added_at, t.id.0));
		}
		PersistedState {
			tracks: self
				.track_order
				.iter()
				.filter_map(|id| self.tracks.get(id))
				.cloned()
				.collect(),
			stream_tracks,
			playlists: self.playlists.all().to_vec(),
			queue: self.queue.clone(),
			theme: self.theme,
			volume: self.volume,
			muted: self.muted,
			sort_field: self.sort_field,
			sort_order: self.sort_order,
			soundcloud_accounts: self.soundcloud_accounts.clone(),
			soundcloud_selected: self.soundcloud_selected,
			youtube_channels: self.youtube_channels.clone(),
			youtube_selected: self.youtube_selected.clone(),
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
		known.extend(
			self.tracks
				.values()
				.filter(|t| t.source.is_file())
				.map(|t| path_key(&t.path).into_owned()),
		);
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

	/// A track of the library or of the [`Self::streams`].
	pub fn track(&self, track_id: TrackId) -> Option<&Track> {
		self.tracks.get(&track_id).or_else(|| self.streams.get(&track_id))
	}

	/// The track that is currently loaded in the queue.
	pub fn current_track(&self) -> Option<&Track> {
		self.queue.current.and_then(|id| self.track(id))
	}

	/// Artwork of a track, if any.
	pub fn artwork_for(&self, track_id: TrackId) -> Option<&ArtworkAsset> {
		let artwork_id = self.track(track_id)?.artwork_id.as_ref()?;
		self.artworks.get(artwork_id)
	}

	// ----- Streamed tracks -----

	/// The streamed tracks without artwork among the current track and the `ahead` tracks after
	/// it, in play order (shuffled or not, manually queued ones first).
	pub fn streams_missing_artwork(&self, ahead: usize) -> Vec<TrackId> {
		let queue = &self.queue;
		queue
			.current
			.iter()
			.chain(&queue.up_next)
			.chain(&queue.upcoming)
			.take(ahead.saturating_add(1))
			.copied()
			.filter(|id| {
				self.track(*id)
					.is_some_and(|t| !t.source.is_file() && t.artwork_id.is_none())
			})
			.collect()
	}

	/// Ids of the library and stream tracks, by their id on their streaming service.
	fn remote_ids(&self) -> HashMap<RemoteId, TrackId> {
		self.streams
			.values()
			.chain(self.tracks.values())
			.filter_map(|t| Some((t.remote_id()?, t.id)))
			.collect()
	}

	/// Makes streamed tracks (from SoundCloud or YouTube) playable and returns their ids, in order.
	///
	/// A track that is already in the library or among the [`Self::streams`] keeps its id (and,
	/// in the library, its place); the others are added to the streams, not to the library.
	/// Tracks that are not streamed are left out.
	pub fn add_stream_tracks(&mut self, tracks: Vec<Track>) -> Vec<TrackId> {
		let mut known = self.remote_ids();
		tracks
			.into_iter()
			.filter_map(|track| {
				let remote_id = track.remote_id()?;
				Some(*known.entry(remote_id).or_insert_with(|| {
					let id = track.id;
					self.streams.insert(id, track);
					id
				}))
			})
			.collect()
	}

	/// Adds a streamed track to the library and returns its id, or `None` when it was already
	/// there (or is not streamed). A stream track keeps its id, so the queue still finds it.
	pub fn add_stream_to_library(&mut self, track: Track) -> Option<TrackId> {
		let remote_id = track.remote_id()?;
		let mut track = match self.remote_ids().get(&remote_id) {
			Some(id) if self.tracks.contains_key(id) => return None,
			Some(id) => self.streams.remove(id)?,
			None => track,
		};
		track.added_at = now_epoch_secs();
		let id = track.id;
		self.track_order.push(id);
		self.tracks.insert(id, track);
		self.library_rev = self.library_rev.wrapping_add(1);
		Some(id)
	}

	/// Returns `true` when the streamed track `remote_id` is in the library.
	pub fn has_stream_track(&self, remote_id: &RemoteId) -> bool {
		self.tracks.values().any(|t| t.remote_id().as_ref() == Some(remote_id))
	}

	/// Gives a track artwork that was downloaded after the track was added. Returns `false` when
	/// the track is gone or already has artwork.
	pub fn attach_artwork(&mut self, track_id: TrackId, artwork_id: ArtworkId, asset: ArtworkAsset) -> bool {
		let in_library = self.tracks.contains_key(&track_id);
		let Some(track) = self
			.tracks
			.get_mut(&track_id)
			.or_else(|| self.streams.get_mut(&track_id))
		else {
			return false;
		};
		if track.artwork_id.is_some() {
			return false;
		}
		track.artwork_id = Some(artwork_id.clone());
		if let std::collections::hash_map::Entry::Vacant(entry) = self.artworks.entry(artwork_id) {
			entry.insert(asset);
			self.artworks_dirty = true;
		}
		if in_library {
			// Album and artist views show the artwork.
			self.library_rev = self.library_rev.wrapping_add(1);
		}
		true
	}

	// ----- Playback -----

	/// Loads `queue.current` (paused at `start` when `paused`), or stops if there is none (or it
	/// is not in the library).
	fn load_current(&mut self, paused: bool, start: Option<Duration>) {
		match self.current_track() {
			Some(track) => {
				let command = AudioCommand::LoadAndPlay {
					source: audio_source(track),
					track_id: track.id,
					paused,
					start_pos: start,
					duration: known_duration(track),
				};
				let streamed = !track.source.is_file();
				self.loaded_track = Some(track.id);
				self.buffering = streamed;
				self.audio.send(command);
				self.is_playing = !paused;
				self.position_secs = start.map_or(0.0, |d| d.as_secs_f64());
				if !streamed {
					self.prefetch_next();
				}
			}
			None => self.stop_playback(),
		}
	}

	/// Has the engine download the next queued track ahead when it is a stream, so that it starts
	/// at once. Streams are prefetched only once the current track no longer downloads.
	fn prefetch_next(&self) {
		let next = self.queue.up_next.first().or(self.queue.upcoming.first()).copied();
		if let Some(track) = next.and_then(|id| self.track(id))
			&& !track.source.is_file()
			&& self.queue.current != Some(track.id)
		{
			self.audio.send(AudioCommand::Prefetch(audio_source(track)));
		}
	}

	/// Loads and plays `queue.current` from the beginning, or stops if there is none.
	fn start_current(&mut self) {
		self.load_current(false, None);
	}

	fn stop_playback(&mut self) {
		self.audio.send(AudioCommand::Stop);
		self.loaded_track = None;
		self.buffering = false;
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
		let playable: Vec<TrackId> = list.iter().copied().filter(|&id| self.track(id).is_some()).collect();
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
		if self.track(track_id).is_some() && self.queue.play_next(track_id).is_some() {
			self.load_failures = 0;
			self.start_current();
		}
	}

	/// Appends a track to the manual queue (starts it if nothing is playing).
	pub fn add_to_queue(&mut self, track_id: TrackId) {
		if self.track(track_id).is_some() && self.queue.add_to_queue(track_id).is_some() {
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

	/// The SoundCloud account whose likes and playlists are shown: the selected one, or else the
	/// first.
	pub fn soundcloud_account(&self) -> Option<&SoundCloudAccount> {
		let selected = self.soundcloud_selected;
		self.soundcloud_accounts
			.iter()
			.find(|a| Some(a.id) == selected)
			.or_else(|| self.soundcloud_accounts.first())
	}

	/// Adds `account` and shows it. An account added before keeps its place and gets the fresh
	/// name and picture.
	pub fn add_soundcloud_account(&mut self, account: SoundCloudAccount) {
		self.soundcloud_selected = Some(account.id);
		match self.soundcloud_accounts.iter_mut().find(|a| a.id == account.id) {
			Some(known) => *known = account,
			None => self.soundcloud_accounts.push(account),
		}
	}

	/// Shows the added account `id`. Returns `false` when there is no such account.
	pub fn select_soundcloud_account(&mut self, id: u64) -> bool {
		let known = self.soundcloud_accounts.iter().any(|a| a.id == id);
		if known {
			self.soundcloud_selected = Some(id);
		}
		known
	}

	/// Removes the account `id`. When it was shown, the next one (or else the previous one) is shown.
	pub fn remove_soundcloud_account(&mut self, id: u64) {
		let Some(index) = self.soundcloud_accounts.iter().position(|a| a.id == id) else {
			return;
		};
		let shown = self.soundcloud_account().is_some_and(|a| a.id == id);
		self.soundcloud_accounts.remove(index);
		if shown {
			let next = self
				.soundcloud_accounts
				.get(index)
				.or_else(|| self.soundcloud_accounts.last());
			self.soundcloud_selected = next.map(|a| a.id);
		}
	}

	/// The YouTube channel whose playlists are shown: the selected one, or else the first.
	pub fn youtube_channel(&self) -> Option<&YouTubeChannel> {
		let selected = self.youtube_selected.as_deref();
		self.youtube_channels
			.iter()
			.find(|c| Some(c.id.as_str()) == selected)
			.or_else(|| self.youtube_channels.first())
	}

	/// Adds `channel` and shows it. A channel added before keeps its place and gets the fresh name
	/// and picture.
	pub fn add_youtube_channel(&mut self, channel: YouTubeChannel) {
		self.youtube_selected = Some(channel.id.clone());
		match self.youtube_channels.iter_mut().find(|c| c.id == channel.id) {
			Some(known) => *known = channel,
			None => self.youtube_channels.push(channel),
		}
	}

	/// Shows the added channel `id`. Returns `false` when there is no such channel.
	pub fn select_youtube_channel(&mut self, id: &str) -> bool {
		let known = self.youtube_channels.iter().any(|c| c.id == id);
		if known {
			self.youtube_selected = Some(id.to_owned());
		}
		known
	}

	/// Removes the channel `id`. When it was shown, the next one (or else the previous one) is shown.
	pub fn remove_youtube_channel(&mut self, id: &str) {
		let Some(index) = self.youtube_channels.iter().position(|c| c.id == id) else {
			return;
		};
		let shown = self.youtube_channel().is_some_and(|c| c.id == id);
		self.youtube_channels.remove(index);
		if shown {
			let next = self
				.youtube_channels
				.get(index)
				.or_else(|| self.youtube_channels.last());
			self.youtube_selected = next.map(|c| c.id.clone());
		}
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
			|| (loaded && snapshot.is_buffering != self.buffering)
			|| (loaded && !snapshot.is_buffering && self.load_failures > 0)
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
			if self.buffering && !snapshot.is_buffering {
				self.prefetch_next();
			}
			self.buffering = snapshot.is_buffering;
			// The worker only reports a track as current after loading it successfully, but a
			// stream may still fail while it downloads.
			if !snapshot.is_buffering {
				self.load_failures = 0;
			}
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
			self.buffering = false;
			self.position_secs = 0.0;
			if !self.is_playing {
				return false;
			}
			self.load_failures += 1;
			// Every track the queue can still reach may be tried once; a failure streak longer than
			// that means the queue would only cycle through broken files.
			let reachable = (self.queue.context.len() + self.queue.up_next.len() + 1)
				.min(self.tracks.len() + self.streams.len())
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
		let account = soundcloud_account(183, "Forss");
		state.add_soundcloud_account(soundcloud_account(7, "Other"));
		state.add_soundcloud_account(account.clone());

		let persisted = state.to_persisted();
		let backend = Arc::new(RecordingBackend::default());
		let restored = AppState::from_persisted(persisted.clone(), HashMap::new(), backend.clone());
		assert_eq!(restored.to_persisted(), persisted);
		assert_eq!(restored.soundcloud_account(), Some(&account));
		assert_eq!(restored.soundcloud_accounts.len(), 2);
		assert_eq!(restored.track_order, ids);
		assert_eq!(restored.sort_order, SortOrder::Desc);
		assert!(!restored.is_playing);
		assert_eq!(
			backend.take(),
			vec![AudioCommand::SetVolume(0.25), AudioCommand::SetMuted(false)]
		);
	}

	fn soundcloud_account(id: u64, username: &str) -> SoundCloudAccount {
		SoundCloudAccount {
			id,
			username: username.to_owned(),
			url: format!("https://soundcloud.com/{username}"),
			avatar_url: None,
		}
	}

	#[test]
	fn soundcloud_accounts_are_added_switched_and_removed() {
		let mut state = AppState::headless();
		assert_eq!(state.soundcloud_account(), None);
		state.add_soundcloud_account(soundcloud_account(1, "a"));
		state.add_soundcloud_account(soundcloud_account(2, "b"));
		state.add_soundcloud_account(soundcloud_account(3, "c"));
		assert_eq!(
			state.soundcloud_account().map(|a| a.id),
			Some(3),
			"the added account is shown"
		);

		state.add_soundcloud_account(soundcloud_account(1, "renamed"));
		let names: Vec<&str> = state.soundcloud_accounts.iter().map(|a| a.username.as_str()).collect();
		assert_eq!(names, ["renamed", "b", "c"], "adding again refreshes it in place");
		assert_eq!(state.soundcloud_account().map(|a| a.id), Some(1));

		assert!(state.select_soundcloud_account(2));
		assert!(!state.select_soundcloud_account(99));
		assert_eq!(state.soundcloud_account().map(|a| a.id), Some(2));
		state.remove_soundcloud_account(1);
		assert_eq!(
			state.soundcloud_account().map(|a| a.id),
			Some(2),
			"removing another keeps the shown one"
		);
		state.remove_soundcloud_account(2);
		assert_eq!(
			state.soundcloud_account().map(|a| a.id),
			Some(3),
			"the next one is shown"
		);
		state.remove_soundcloud_account(3);
		assert_eq!(state.soundcloud_account(), None);
	}

	#[test]
	fn the_single_account_of_earlier_builds_is_carried_over() {
		let persisted: PersistedState = serde_json::from_str(
			r#"{"schema_version":1,"soundcloud_account":{"id":183,"username":"Forss","url":"https://soundcloud.com/forss"}}"#,
		)
		.unwrap();
		let state = AppState::from_persisted(persisted, HashMap::new(), Arc::new(NullAudioBackend));
		assert_eq!(state.soundcloud_account().map(|a| a.id), Some(183));
		let saved = serde_json::to_string(&state.to_persisted()).unwrap();
		assert!(
			saved.contains("\"soundcloud_accounts\"") && !saved.contains("\"soundcloud_account\""),
			"{saved}"
		);
	}

	/// A track streamed from SoundCloud with SoundCloud's id `soundcloud_id`.
	fn soundcloud_track(title: &str, soundcloud_id: u64) -> Track {
		let mut t = track(title, "Uploader", title);
		t.path = std::path::PathBuf::new();
		t.source = TrackSource::SoundCloud {
			id: soundcloud_id,
			url: format!("https://soundcloud.com/uploader/{soundcloud_id}"),
			artwork_url: None,
		};
		t
	}

	#[test]
	fn soundcloud_tracks_play_as_streams_outside_the_library() {
		let (mut state, backend, _) = setup(1);
		let ids = state.add_stream_tracks(vec![soundcloud_track("One", 1), soundcloud_track("Two", 2)]);
		assert_eq!(ids.len(), 2);
		assert_eq!(state.tracks.len(), 1, "streams stay out of the library");
		assert_eq!(state.streams.len(), 2);
		assert_eq!(state.sorted_library().len(), 1);

		state.play_tracks(&ids, 1);
		assert_eq!(state.current_track().map(|t| t.title.as_str()), Some("Two"));
		assert!(state.buffering, "a stream downloads first");
		let commands = backend.take();
		assert!(commands.iter().any(|c| matches!(
			c,
			AudioCommand::LoadAndPlay { source: AudioSource::SoundCloud(2), track_id, .. } if *track_id == ids[1]
		)));

		// Finding the same tracks again keeps their ids, and the queue still plays them.
		let again = state.add_stream_tracks(vec![soundcloud_track("Two", 2), soundcloud_track("Three", 3)]);
		assert_eq!(again[0], ids[1]);
		assert_eq!(state.streams.len(), 3);
		state.play_next(again[1]);
		assert_eq!(state.queue.up_next, [again[1]]);
		assert!(
			state.add_stream_tracks(vec![track("Local", "A", "B")]).is_empty(),
			"files are imported, not streamed"
		);
	}

	#[test]
	fn buffering_follows_the_engine_and_failed_downloads_count_as_failures() {
		let (mut state, backend, _) = setup(0);
		let ids = state.add_stream_tracks(vec![soundcloud_track("One", 1), soundcloud_track("Two", 2)]);
		state.play_tracks(&ids, 0);
		let buffering = AudioSnapshot {
			current_track_id: Some(ids[0]),
			is_buffering: true,
			..AudioSnapshot::default()
		};
		state.load_failures = 1;
		assert!(
			!state.wants_audio_tick(&buffering),
			"nothing changes while it downloads"
		);
		backend.take();
		state.handle_audio_tick(&buffering);
		assert!(state.buffering);
		assert_eq!(state.load_failures, 1, "a stream may still fail while it downloads");
		assert!(
			backend.take().is_empty(),
			"the next stream waits for the current download"
		);

		let ready = AudioSnapshot {
			is_buffering: false,
			..buffering.clone()
		};
		assert!(state.wants_audio_tick(&ready));
		state.handle_audio_tick(&ready);
		assert!(!state.buffering);
		assert_eq!(state.load_failures, 0);
		assert_eq!(
			backend.take(),
			[AudioCommand::Prefetch(AudioSource::SoundCloud(2))],
			"then the next stream is downloaded ahead"
		);

		state.handle_audio_tick(&buffering);
		assert!(failed(&mut state, ids[0], 1));
		assert_eq!(state.queue.current, Some(ids[1]), "a failed download skips ahead");
		assert!(state.buffering, "the next stream downloads");
	}

	#[test]
	fn a_stream_after_a_file_is_downloaded_ahead_at_once() {
		let (mut state, backend, files) = setup(1);
		let streams = state.add_stream_tracks(vec![soundcloud_track("Next", 5)]);
		state.play_tracks(&[files[0], streams[0]], 0);
		let commands = backend.take();
		assert!(commands.iter().any(loaded(files[0])));
		assert_eq!(
			commands.last(),
			Some(&AudioCommand::Prefetch(AudioSource::SoundCloud(5)))
		);

		state.play_tracks(&[streams[0], files[0]], 1);
		assert!(
			!backend.take().iter().any(|c| matches!(c, AudioCommand::Prefetch(_))),
			"the stream played before is not prefetched"
		);
	}

	#[test]
	fn artwork_is_wanted_for_the_streams_about_to_play_in_play_order() {
		let (mut state, _backend, files) = setup(1);
		let streams = state.add_stream_tracks((0..30).map(|i| soundcloud_track(&format!("S{i}"), i)).collect());
		let mut list = files.clone();
		list.extend(&streams);
		state.play_tracks(&list, 0);
		state.toggle_shuffle();
		let wanted = state.streams_missing_artwork(5);
		let order: Vec<TrackId> = state.queue.upcoming.iter().take(5).copied().collect();
		assert_eq!(wanted.len(), 5, "the current track is a file, so all five are streams");
		assert_eq!(wanted, order, "follows the shuffled queue, not the list");

		let asset = ArtworkAsset {
			data_uri: "".into(),
			accent_rgb: [0; 3],
		};
		state.attach_artwork(order[0], ArtworkId("a".to_owned()), asset);
		// Any stream but the one that got artwork, wherever the shuffle put it.
		let queued = *streams.iter().rev().find(|&&id| id != order[0]).unwrap();
		state.play_next(queued);
		let wanted = state.streams_missing_artwork(5);
		assert_eq!(wanted[0], queued, "manually queued tracks play first");
		assert!(!wanted.contains(&order[0]), "it has artwork now");
		assert!(!wanted.contains(&files[0]), "files have artwork of their own");
	}

	#[test]
	fn soundcloud_tracks_join_the_library_with_their_queue_id() {
		let (mut state, _backend, _) = setup(0);
		let ids = state.add_stream_tracks(vec![soundcloud_track("One", 1)]);
		state.play_tracks(&ids, 0);
		let rev = state.library_rev();

		let added = state.add_stream_to_library(soundcloud_track("One", 1));
		assert_eq!(added, Some(ids[0]), "the stream moves into the library");
		assert!(state.streams.is_empty());
		assert_eq!(state.track_order, ids);
		assert!(state.has_stream_track(&RemoteId::SoundCloud(1)));
		assert_ne!(state.library_rev(), rev);
		assert_eq!(state.current_track().map(|t| t.id), Some(ids[0]));

		assert_eq!(state.add_stream_to_library(soundcloud_track("One again", 1)), None);
		let fresh = state.add_stream_to_library(soundcloud_track("Two", 2)).unwrap();
		assert_eq!(state.add_stream_tracks(vec![soundcloud_track("Two", 2)]), [fresh]);
		assert!(state.add_stream_to_library(track("Local", "A", "B")).is_none());
	}

	#[test]
	fn downloaded_artwork_is_attached_once() {
		let (mut state, _backend, _) = setup(0);
		let ids = state.add_stream_tracks(vec![soundcloud_track("One", 1)]);
		state.take_artworks_dirty();
		let asset = ArtworkAsset {
			data_uri: "data:".into(),
			accent_rgb: [1, 2, 3],
		};
		assert!(state.attach_artwork(ids[0], ArtworkId("a".into()), asset.clone()));
		assert!(state.take_artworks_dirty());
		assert_eq!(state.artwork_for(ids[0]), Some(&asset));
		assert!(!state.attach_artwork(ids[0], ArtworkId("b".into()), asset.clone()));
		assert!(!state.attach_artwork(TrackId::random(), ArtworkId("c".into()), asset));
	}

	#[test]
	fn queued_streams_survive_a_restart() {
		let (mut state, _backend, library) = setup(1);
		let streams = state.add_stream_tracks(vec![soundcloud_track("Queued", 1), soundcloud_track("Forgotten", 2)]);
		state.play_tracks(&library, 0);
		state.add_to_queue(streams[0]);

		let persisted = state.to_persisted();
		assert_eq!(
			persisted.stream_tracks.len(),
			1,
			"only streams the queue refers to are saved"
		);
		assert_eq!(persisted.stream_tracks[0].id, streams[0]);
		let restored = AppState::from_persisted(persisted.clone(), HashMap::new(), Arc::new(NullAudioBackend));
		assert_eq!(restored.queue.up_next, [streams[0]]);
		assert_eq!(restored.track(streams[0]).map(|t| t.title.as_str()), Some("Queued"));
		assert_eq!(restored.to_persisted(), persisted);
	}

	/// A video streamed from YouTube with YouTube's id `youtube_id`.
	fn youtube_track(title: &str, youtube_id: &str) -> Track {
		let mut t = track(title, "Channel", title);
		t.path = std::path::PathBuf::new();
		t.source = TrackSource::YouTube {
			id: youtube_id.to_owned(),
			url: format!("https://www.youtube.com/watch?v={youtube_id}"),
		};
		t
	}

	#[test]
	fn youtube_videos_play_as_streams_beside_soundcloud_tracks() {
		let (mut state, backend, _) = setup(0);
		let ids = state.add_stream_tracks(vec![
			youtube_track("Video", "ZRtdQ81jPUQ"),
			soundcloud_track("Track", 1),
		]);
		assert_eq!(state.streams.len(), 2);
		assert_eq!(
			state.add_stream_tracks(vec![youtube_track("Again", "ZRtdQ81jPUQ")]),
			[ids[0]],
			"the same video keeps its id"
		);
		state.play_tracks(&ids, 0);
		let loaded = backend.take().into_iter().find_map(|command| match command {
			AudioCommand::LoadAndPlay { source, .. } => Some(source),
			_ => None,
		});
		assert_eq!(loaded, Some(AudioSource::YouTube("ZRtdQ81jPUQ".to_owned())));
		assert!(state.buffering, "a video downloads first");
		assert_eq!(state.streams_missing_artwork(5), ids);

		assert_eq!(
			state.add_stream_to_library(youtube_track("Video", "ZRtdQ81jPUQ")),
			Some(ids[0])
		);
		assert!(state.has_stream_track(&RemoteId::YouTube("ZRtdQ81jPUQ".to_owned())));
		assert!(!state.has_stream_track(&RemoteId::SoundCloud(1)));
	}

	fn youtube_channel(id: &str, name: &str) -> YouTubeChannel {
		YouTubeChannel {
			id: id.to_owned(),
			name: name.to_owned(),
			url: format!("https://www.youtube.com/channel/{id}"),
			avatar_url: None,
		}
	}

	#[test]
	fn youtube_channels_are_added_switched_removed_and_saved() {
		let mut state = AppState::headless();
		assert_eq!(state.youtube_channel(), None);
		state.add_youtube_channel(youtube_channel("UC1", "a"));
		state.add_youtube_channel(youtube_channel("UC2", "b"));
		state.add_youtube_channel(youtube_channel("UC3", "c"));
		assert_eq!(state.youtube_channel().map(|c| c.id.as_str()), Some("UC3"));
		state.add_youtube_channel(youtube_channel("UC1", "renamed"));
		let names: Vec<&str> = state.youtube_channels.iter().map(|c| c.name.as_str()).collect();
		assert_eq!(names, ["renamed", "b", "c"], "adding again refreshes it in place");

		assert!(state.select_youtube_channel("UC2"));
		assert!(!state.select_youtube_channel("UC99"));
		let persisted = state.to_persisted();
		let restored = AppState::from_persisted(persisted.clone(), HashMap::new(), Arc::new(NullAudioBackend));
		assert_eq!(restored.youtube_channel().map(|c| c.id.as_str()), Some("UC2"));
		assert_eq!(restored.to_persisted(), persisted);

		state.remove_youtube_channel("UC2");
		assert_eq!(
			state.youtube_channel().map(|c| c.id.as_str()),
			Some("UC3"),
			"the next one is shown"
		);
		state.remove_youtube_channel("UC3");
		assert_eq!(
			state.youtube_channel().map(|c| c.id.as_str()),
			Some("UC1"),
			"or else the previous one"
		);
		state.remove_youtube_channel("UC1");
		assert_eq!(state.youtube_channel(), None);
	}
}
