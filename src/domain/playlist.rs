//! User playlists and the store that owns them.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::now_epoch_secs;
use super::track::TrackId;

/// Unique identifier of a playlist.
#[derive(Serialize, Deserialize, Hash, Eq, PartialEq, Copy, Clone, Debug)]
#[serde(transparent)]
pub struct PlaylistId(pub Uuid);

impl PlaylistId {
	/// Generates a new random (v4) identifier.
	pub fn random() -> Self {
		Self(Uuid::new_v4())
	}
}

/// An ordered, user-curated list of tracks.
///
/// A playlist never contains the same track twice.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Playlist {
	pub id: PlaylistId,
	pub name: String,
	pub description: String,
	pub track_ids: Vec<TrackId>,
	/// Creation time in seconds since the Unix epoch.
	pub created_at: u64,
	/// Last modification time in seconds since the Unix epoch.
	pub updated_at: u64,
}

impl Playlist {
	fn touch(&mut self) {
		self.updated_at = now_epoch_secs().max(self.created_at);
	}
}

/// Errors returned by [`PlaylistStore`] operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaylistError {
	/// The playlist name was empty or whitespace only.
	EmptyName,
	/// No playlist with the given id exists.
	NotFound(PlaylistId),
	/// An index was outside of the playlist's track list.
	IndexOutOfBounds { index: usize, len: usize },
}

impl fmt::Display for PlaylistError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::EmptyName => f.write_str("playlist name must not be empty"),
			Self::NotFound(id) => write!(f, "playlist {} was not found", id.0),
			Self::IndexOutOfBounds { index, len } => {
				write!(f, "index {index} is out of bounds for a playlist of {len} tracks")
			}
		}
	}
}

impl std::error::Error for PlaylistError {}

/// Owns every playlist, in creation order.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(transparent)]
pub struct PlaylistStore {
	playlists: Vec<Playlist>,
}

/// Trims a user-provided name, rejecting empty results.
fn normalize_name(name: &str) -> Result<String, PlaylistError> {
	let trimmed = name.trim();
	if trimmed.is_empty() {
		Err(PlaylistError::EmptyName)
	} else {
		Ok(trimmed.to_owned())
	}
}

impl PlaylistStore {
	/// Creates a store from previously persisted playlists.
	///
	/// Duplicate track entries inside a playlist are collapsed to keep the uniqueness invariant.
	pub fn from_playlists(mut playlists: Vec<Playlist>) -> Self {
		for playlist in &mut playlists {
			let mut seen = HashSet::new();
			playlist.track_ids.retain(|id| seen.insert(*id));
		}
		Self { playlists }
	}

	/// Creates a playlist. The name is trimmed and must not be empty.
	pub fn create(&mut self, name: &str, description: &str) -> Result<&Playlist, PlaylistError> {
		let name = normalize_name(name)?;
		let now = now_epoch_secs();
		let index = self.playlists.len();
		self.playlists.push(Playlist {
			id: PlaylistId::random(),
			name,
			description: description.trim().to_owned(),
			track_ids: Vec::new(),
			created_at: now,
			updated_at: now,
		});
		Ok(&self.playlists[index])
	}

	/// Returns the playlist with the given id.
	pub fn get(&self, id: PlaylistId) -> Option<&Playlist> {
		self.playlists.iter().find(|p| p.id == id)
	}

	/// Returns the playlist with the given id for modification.
	///
	/// Callers are responsible for keeping track ids unique.
	pub fn get_mut(&mut self, id: PlaylistId) -> Option<&mut Playlist> {
		self.playlists.iter_mut().find(|p| p.id == id)
	}

	fn require_mut(&mut self, id: PlaylistId) -> Result<&mut Playlist, PlaylistError> {
		self.get_mut(id).ok_or(PlaylistError::NotFound(id))
	}

	/// Returns every playlist in creation order.
	pub fn all(&self) -> &[Playlist] {
		&self.playlists
	}

	/// Number of playlists.
	pub fn len(&self) -> usize {
		self.playlists.len()
	}

	/// Returns `true` when there are no playlists.
	pub fn is_empty(&self) -> bool {
		self.playlists.is_empty()
	}

	/// Renames a playlist and replaces its description. The name follows the same rules as [`Self::create`].
	pub fn update(&mut self, id: PlaylistId, name: &str, description: &str) -> Result<(), PlaylistError> {
		let name = normalize_name(name)?;
		let playlist = self.require_mut(id)?;
		playlist.name = name;
		playlist.description = description.trim().to_owned();
		playlist.touch();
		Ok(())
	}

	/// Deletes a playlist. Returns `true` if it existed.
	pub fn delete(&mut self, id: PlaylistId) -> bool {
		let before = self.playlists.len();
		self.playlists.retain(|p| p.id != id);
		self.playlists.len() != before
	}

	/// Appends a track. Adding a track that is already present is a successful no-op.
	pub fn add_track(&mut self, id: PlaylistId, track_id: TrackId) -> Result<(), PlaylistError> {
		self.add_tracks(id, &[track_id]).map(|_| ())
	}

	/// Appends tracks in order, skipping those already present. Returns how many were added.
	pub fn add_tracks(&mut self, id: PlaylistId, track_ids: &[TrackId]) -> Result<usize, PlaylistError> {
		let playlist = self.require_mut(id)?;
		let mut present: HashSet<TrackId> = HashSet::with_capacity(playlist.track_ids.len() + track_ids.len());
		present.extend(playlist.track_ids.iter().copied());
		let mut added = 0;
		for &track_id in track_ids {
			if present.insert(track_id) {
				playlist.track_ids.push(track_id);
				added += 1;
			}
		}
		if added > 0 {
			playlist.touch();
		}
		Ok(added)
	}

	/// Removes the track at `index` and returns it.
	pub fn remove_track_at(&mut self, id: PlaylistId, index: usize) -> Result<TrackId, PlaylistError> {
		let playlist = self.require_mut(id)?;
		let len = playlist.track_ids.len();
		if index >= len {
			return Err(PlaylistError::IndexOutOfBounds { index, len });
		}
		let removed = playlist.track_ids.remove(index);
		playlist.touch();
		Ok(removed)
	}

	/// Removes the first occurrence of `track_id`. Returns `false` when the track was not present.
	///
	/// Unlike [`PlaylistStore::remove_track_at`], this stays correct when the playlist changed
	/// after the caller captured a position (e.g. while a context menu was open).
	pub fn remove_track(&mut self, id: PlaylistId, track_id: TrackId) -> Result<bool, PlaylistError> {
		let playlist = self.require_mut(id)?;
		let Some(pos) = playlist.track_ids.iter().position(|&t| t == track_id) else {
			return Ok(false);
		};
		playlist.track_ids.remove(pos);
		playlist.touch();
		Ok(true)
	}

	/// Removes a track from every playlist (used when it leaves the library).
	pub fn remove_track_everywhere(&mut self, track_id: TrackId) {
		for playlist in &mut self.playlists {
			let before = playlist.track_ids.len();
			playlist.track_ids.retain(|&t| t != track_id);
			if playlist.track_ids.len() != before {
				playlist.touch();
			}
		}
	}

	/// Moves the track at `from_index` so that it ends up at `to_index`.
	pub fn reorder_track(&mut self, id: PlaylistId, from_index: usize, to_index: usize) -> Result<(), PlaylistError> {
		let playlist = self.require_mut(id)?;
		let len = playlist.track_ids.len();
		for index in [from_index, to_index] {
			if index >= len {
				return Err(PlaylistError::IndexOutOfBounds { index, len });
			}
		}
		if from_index != to_index {
			let track = playlist.track_ids.remove(from_index);
			playlist.track_ids.insert(to_index, track);
			playlist.touch();
		}
		Ok(())
	}

	/// Returns `true` if the playlist exists and contains the track.
	pub fn contains_track(&self, id: PlaylistId, track_id: TrackId) -> bool {
		self.get(id).is_some_and(|p| p.track_ids.contains(&track_id))
	}

	/// Adds the track if absent, removes it otherwise. Returns `true` when the track is now present.
	pub fn toggle_track(&mut self, id: PlaylistId, track_id: TrackId) -> Result<bool, PlaylistError> {
		let playlist = self.require_mut(id)?;
		let present = if let Some(pos) = playlist.track_ids.iter().position(|&t| t == track_id) {
			playlist.track_ids.remove(pos);
			false
		} else {
			playlist.track_ids.push(track_id);
			true
		};
		playlist.touch();
		Ok(present)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn store_with_playlist() -> (PlaylistStore, PlaylistId) {
		let mut store = PlaylistStore::default();
		let id = store.create("Mix", "").unwrap().id;
		(store, id)
	}

	#[test]
	fn create_trims_and_rejects_empty_names() {
		let mut store = PlaylistStore::default();
		let playlist = store.create("  Road Trip  ", "  songs  ").unwrap();
		assert_eq!(playlist.name, "Road Trip");
		assert_eq!(playlist.description, "songs");
		assert_eq!(store.create("", "x"), Err(PlaylistError::EmptyName));
		assert_eq!(store.create(" \t\n ", "x"), Err(PlaylistError::EmptyName));
		assert_eq!(store.len(), 1);
	}

	#[test]
	fn update_and_delete() {
		let (mut store, id) = store_with_playlist();
		store.update(id, " Renamed ", "desc").unwrap();
		assert_eq!(store.get(id).unwrap().name, "Renamed");
		assert_eq!(store.get(id).unwrap().description, "desc");
		assert_eq!(store.update(id, "  ", ""), Err(PlaylistError::EmptyName));
		let missing = PlaylistId::random();
		assert_eq!(store.update(missing, "x", ""), Err(PlaylistError::NotFound(missing)));

		assert!(store.delete(id));
		assert!(!store.delete(id));
		assert!(store.is_empty());
	}

	#[test]
	fn add_single_and_multiple_tracks_without_duplicates() {
		let (mut store, id) = store_with_playlist();
		let (a, b, c) = (TrackId::random(), TrackId::random(), TrackId::random());
		store.add_track(id, a).unwrap();
		store.add_track(id, a).unwrap();
		assert_eq!(store.add_tracks(id, &[a, b, c, b]).unwrap(), 2);
		assert_eq!(store.get(id).unwrap().track_ids, vec![a, b, c]);
		assert!(store.contains_track(id, b));
		assert!(!store.contains_track(PlaylistId::random(), b));
		assert!(store.add_track(PlaylistId::random(), a).is_err());
	}

	#[test]
	fn remove_track_by_id_ignores_stale_positions() {
		let (mut store, id) = store_with_playlist();
		let (a, b, c) = (TrackId::random(), TrackId::random(), TrackId::random());
		store.add_tracks(id, &[a, b, c]).unwrap();
		// The playlist was reordered after a menu captured `b` at index 1.
		store.reorder_track(id, 2, 0).unwrap();
		assert_eq!(store.remove_track(id, b), Ok(true));
		assert_eq!(store.get(id).unwrap().track_ids, vec![c, a]);
		assert_eq!(store.remove_track(id, b), Ok(false));
		let missing = PlaylistId::random();
		assert_eq!(store.remove_track(missing, a), Err(PlaylistError::NotFound(missing)));
	}

	#[test]
	fn toggle_track_adds_then_removes() {
		let (mut store, id) = store_with_playlist();
		let a = TrackId::random();
		assert_eq!(store.toggle_track(id, a), Ok(true));
		assert!(store.contains_track(id, a));
		assert_eq!(store.toggle_track(id, a), Ok(false));
		assert!(!store.contains_track(id, a));
	}

	#[test]
	fn remove_track_at_index() {
		let (mut store, id) = store_with_playlist();
		let (a, b) = (TrackId::random(), TrackId::random());
		store.add_tracks(id, &[a, b]).unwrap();
		assert_eq!(store.remove_track_at(id, 0), Ok(a));
		assert_eq!(
			store.remove_track_at(id, 5),
			Err(PlaylistError::IndexOutOfBounds { index: 5, len: 1 })
		);
		assert_eq!(store.get(id).unwrap().track_ids, vec![b]);
	}

	#[test]
	fn reorder_up_down_and_out_of_bounds() {
		let (mut store, id) = store_with_playlist();
		let ids: Vec<TrackId> = (0..4).map(|_| TrackId::random()).collect();
		store.add_tracks(id, &ids).unwrap();

		store.reorder_track(id, 0, 2).unwrap();
		assert_eq!(store.get(id).unwrap().track_ids, vec![ids[1], ids[2], ids[0], ids[3]]);
		store.reorder_track(id, 3, 0).unwrap();
		assert_eq!(store.get(id).unwrap().track_ids, vec![ids[3], ids[1], ids[2], ids[0]]);
		store.reorder_track(id, 1, 1).unwrap();
		assert_eq!(
			store.reorder_track(id, 4, 0),
			Err(PlaylistError::IndexOutOfBounds { index: 4, len: 4 })
		);
		assert_eq!(
			store.reorder_track(id, 0, 9),
			Err(PlaylistError::IndexOutOfBounds { index: 9, len: 4 })
		);
		assert_eq!(store.get(id).unwrap().track_ids, vec![ids[3], ids[1], ids[2], ids[0]]);
	}

	#[test]
	fn remove_track_everywhere_cleans_all_playlists() {
		let mut store = PlaylistStore::default();
		let p1 = store.create("One", "").unwrap().id;
		let p2 = store.create("Two", "").unwrap().id;
		let (a, b) = (TrackId::random(), TrackId::random());
		store.add_tracks(p1, &[a, b]).unwrap();
		store.add_tracks(p2, &[b]).unwrap();
		store.remove_track_everywhere(b);
		assert_eq!(store.get(p1).unwrap().track_ids, vec![a]);
		assert!(store.get(p2).unwrap().track_ids.is_empty());
	}

	#[test]
	fn from_playlists_collapses_duplicates() {
		let a = TrackId::random();
		let playlist = Playlist {
			id: PlaylistId::random(),
			name: "Dup".to_owned(),
			description: String::new(),
			track_ids: vec![a, a],
			created_at: 0,
			updated_at: 0,
		};
		let store = PlaylistStore::from_playlists(vec![playlist]);
		assert_eq!(store.all()[0].track_ids, vec![a]);
	}
}
