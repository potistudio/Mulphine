//! JSON persistence of the library, playlists, queue, and settings.
//!
//! State and artwork are stored in two files so that frequent state saves (volume, queue, ...)
//! do not rewrite the comparatively large artwork data. Every write is atomic: data goes to a
//! sibling `.tmp` file which then replaces the destination.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::domain::{
	ArtworkAsset, ArtworkId, PlaybackQueue, Playlist, SortField, SortOrder, ThemeMode, Track, TrackId,
};

/// Version of the [`PersistedState`] layout written by this build.
pub const SCHEMA_VERSION: u32 = 1;

/// File name of the main state file.
pub const STATE_FILE_NAME: &str = "library.json";
/// File name of the artwork cache.
pub const ARTWORK_FILE_NAME: &str = "artwork.json";

/// Everything that survives a restart, except artwork.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PersistedState {
	pub schema_version: u32,
	pub tracks: Vec<Track>,
	pub playlists: Vec<Playlist>,
	pub queue: PlaybackQueue,
	pub theme: ThemeMode,
	pub volume: f32,
	pub muted: bool,
	pub sort_field: SortField,
	pub sort_order: SortOrder,
}

impl Default for PersistedState {
	fn default() -> Self {
		Self {
			schema_version: SCHEMA_VERSION,
			tracks: Vec::new(),
			playlists: Vec::new(),
			queue: PlaybackQueue::default(),
			theme: ThemeMode::default(),
			volume: 1.0,
			muted: false,
			sort_field: SortField::default(),
			sort_order: SortOrder::default(),
		}
	}
}

impl PersistedState {
	/// Removes playlist and queue references to tracks that are not in `tracks`.
	pub fn prune_dangling_references(&mut self) {
		let known: HashSet<TrackId> = self.tracks.iter().map(|t| t.id).collect();
		for playlist in &mut self.playlists {
			playlist.track_ids.retain(|id| known.contains(id));
		}
		self.queue.retain_tracks(|id| known.contains(&id));
	}
}

/// Result of a load that never fails: either the stored value or a default plus a warning.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadOutcome<T> {
	pub value: T,
	/// Set when the file existed but could not be read or parsed.
	pub warning: Option<String>,
}

/// Locations of the persisted files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoragePaths {
	pub state_file: PathBuf,
	pub artwork_file: PathBuf,
}

impl StoragePaths {
	/// Paths inside an arbitrary directory (used by tests and portable setups).
	pub fn in_dir(dir: &Path) -> Self {
		Self {
			state_file: dir.join(STATE_FILE_NAME),
			artwork_file: dir.join(ARTWORK_FILE_NAME),
		}
	}

	/// The platform's local data directory for Mulphine, if the home directory can be determined.
	pub fn default_location() -> Option<Self> {
		ProjectDirs::from("com", "potistudio", "Mulphine").map(|dirs| Self::in_dir(dirs.data_local_dir()))
	}
}

/// Writes `bytes` to `path` atomically, creating parent directories as needed.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
	if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
		fs::create_dir_all(parent)?;
	}
	let mut tmp_name = path
		.file_name()
		.ok_or_else(|| io::Error::other("path has no file name"))?
		.to_os_string();
	tmp_name.push(".tmp");
	let tmp_path = path.with_file_name(tmp_name);

	let result = (|| {
		let mut file = File::create(&tmp_path)?;
		file.write_all(bytes)?;
		file.flush()?;
		file.sync_all()?;
		drop(file);
		fs::rename(&tmp_path, path)
	})();
	if result.is_err() {
		// Best effort: do not leave a partial temp file behind.
		let _ = fs::remove_file(&tmp_path);
	}
	result
}

fn save_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
	let json = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
	write_atomic(path, &json)
}

/// Reads JSON, falling back to `T::default()` when the file is missing or unusable.
///
/// A file that exists but cannot be parsed is copied to `<name>.corrupt` before the default is
/// returned, so that the next save does not destroy the only copy of the user's data.
fn load_json<T: DeserializeOwned + Default>(path: &Path) -> LoadOutcome<T> {
	let bytes = match fs::read(path) {
		Ok(bytes) => bytes,
		Err(err) if err.kind() == io::ErrorKind::NotFound => {
			return LoadOutcome {
				value: T::default(),
				warning: None,
			};
		}
		Err(err) => {
			return LoadOutcome {
				value: T::default(),
				warning: Some(format!("{} を読み込めませんでした: {err}", path.display())),
			};
		}
	};
	match serde_json::from_slice(&bytes) {
		Ok(value) => LoadOutcome { value, warning: None },
		Err(err) => {
			let mut backup_name = path.file_name().unwrap_or_default().to_os_string();
			backup_name.push(".corrupt");
			let backup = path.with_file_name(backup_name);
			let backup_note = match fs::copy(path, &backup) {
				Ok(_) => format!("（元のファイルは {} に退避しました）", backup.display()),
				Err(_) => String::new(),
			};
			LoadOutcome {
				value: T::default(),
				warning: Some(format!(
					"{} が壊れているため初期状態で起動します: {err}{backup_note}",
					path.display()
				)),
			}
		}
	}
}

/// Saves the state to `path` atomically.
pub fn save_state_to(path: &Path, state: &PersistedState) -> io::Result<()> {
	save_json(path, state)
}

/// Loads the state from `path`. Missing or corrupt files yield the default state.
///
/// References to unknown tracks are pruned. Use [`reconcile_missing_tracks`] to also drop tracks
/// whose audio files were deleted.
pub fn load_state_from(path: &Path) -> LoadOutcome<PersistedState> {
	let mut outcome: LoadOutcome<PersistedState> = load_json(path);
	outcome.value.volume = sanitize_volume(outcome.value.volume);
	outcome.value.prune_dangling_references();
	outcome
}

/// Saves the artwork cache to `path` atomically, with keys in sorted order.
pub fn save_artworks_to(path: &Path, artworks: &HashMap<ArtworkId, ArtworkAsset>) -> io::Result<()> {
	let sorted: BTreeMap<&ArtworkId, &ArtworkAsset> = artworks.iter().collect();
	save_json(path, &sorted)
}

/// Loads the artwork cache from `path`. Missing or corrupt files yield an empty cache.
pub fn load_artworks_from(path: &Path) -> LoadOutcome<HashMap<ArtworkId, ArtworkAsset>> {
	load_json(path)
}

/// Removes tracks whose audio file no longer exists, together with every reference to them.
///
/// Returns the ids of the removed tracks. Paths whose existence cannot be determined (for
/// example due to permissions) are kept.
pub fn reconcile_missing_tracks(state: &mut PersistedState) -> Vec<TrackId> {
	let mut removed = Vec::new();
	state.tracks.retain(|track| {
		let exists = track.path.try_exists().unwrap_or(true);
		if !exists {
			removed.push(track.id);
		}
		exists
	});
	if !removed.is_empty() {
		state.prune_dangling_references();
	}
	removed
}

/// Drops artwork that no track refers to.
pub fn prune_unused_artworks(artworks: &mut HashMap<ArtworkId, ArtworkAsset>, tracks: &[Track]) {
	let used: HashSet<&ArtworkId> = tracks.iter().filter_map(|t| t.artwork_id.as_ref()).collect();
	artworks.retain(|id, _| used.contains(id));
}

/// Clamps a stored volume to `0.0..=1.0`, replacing non-finite values with full volume.
fn sanitize_volume(volume: f32) -> f32 {
	if volume.is_finite() {
		volume.clamp(0.0, 1.0)
	} else {
		1.0
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::domain::track::tests::track;
	use crate::domain::{PlaylistStore, RepeatMode};

	fn sample_state(dir: &Path) -> PersistedState {
		let mut a = track("A", "Artist", "Album");
		a.path = dir.join("a.mp3");
		a.artwork_id = Some(ArtworkId("art".to_owned()));
		let mut b = track("B", "Artist", "Album");
		b.path = dir.join("b.mp3");
		fs::write(&a.path, b"a").unwrap();
		fs::write(&b.path, b"b").unwrap();

		let mut playlists = PlaylistStore::default();
		let pid = playlists.create("Favorites", "").unwrap().id;
		playlists.add_tracks(pid, &[a.id, b.id]).unwrap();

		let mut queue = PlaybackQueue {
			repeat: RepeatMode::All,
			..Default::default()
		};
		queue.play_from_list(&[a.id, b.id], 0);

		PersistedState {
			tracks: vec![a, b],
			playlists: playlists.all().to_vec(),
			queue,
			theme: ThemeMode::Dark,
			volume: 0.4,
			muted: true,
			..Default::default()
		}
	}

	#[test]
	fn state_round_trips_atomically() {
		let dir = tempfile::tempdir().unwrap();
		let paths = StoragePaths::in_dir(&dir.path().join("nested"));
		let state = sample_state(dir.path());

		save_state_to(&paths.state_file, &state).unwrap();
		assert!(!paths.state_file.with_file_name("library.json.tmp").exists());
		let loaded = load_state_from(&paths.state_file);
		assert_eq!(loaded.warning, None);
		assert_eq!(loaded.value, state);

		// Overwriting an existing file also works.
		let mut changed = state.clone();
		changed.volume = 0.9;
		save_state_to(&paths.state_file, &changed).unwrap();
		assert_eq!(load_state_from(&paths.state_file).value.volume, 0.9);
	}

	#[test]
	fn artworks_round_trip() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(ARTWORK_FILE_NAME);
		let mut artworks = HashMap::new();
		artworks.insert(
			ArtworkId("abc".to_owned()),
			ArtworkAsset {
				data_uri: "data:image/png;base64,AAAA".to_owned(),
				accent_rgb: [1, 2, 3],
			},
		);
		save_artworks_to(&path, &artworks).unwrap();
		let loaded = load_artworks_from(&path);
		assert_eq!(loaded.warning, None);
		assert_eq!(loaded.value, artworks);
	}

	#[test]
	fn missing_files_yield_defaults_without_warning() {
		let dir = tempfile::tempdir().unwrap();
		let state = load_state_from(&dir.path().join("nope.json"));
		assert_eq!(state.value, PersistedState::default());
		assert_eq!(state.warning, None);
		let artworks = load_artworks_from(&dir.path().join("nope.json"));
		assert!(artworks.value.is_empty());
		assert_eq!(artworks.warning, None);
	}

	#[test]
	fn corrupt_files_yield_defaults_with_warning_and_backup() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(STATE_FILE_NAME);
		fs::write(&path, b"{ this is not json").unwrap();
		let loaded = load_state_from(&path);
		assert_eq!(loaded.value, PersistedState::default());
		assert!(loaded.warning.is_some());
		assert_eq!(
			fs::read(dir.path().join("library.json.corrupt")).unwrap(),
			b"{ this is not json"
		);

		let art_path = dir.path().join(ARTWORK_FILE_NAME);
		fs::write(&art_path, b"[1, 2").unwrap();
		let artworks = load_artworks_from(&art_path);
		assert!(artworks.value.is_empty());
		assert!(artworks.warning.is_some());
	}

	#[test]
	fn partial_documents_use_field_defaults() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(STATE_FILE_NAME);
		fs::write(&path, br#"{ "theme": "Dark", "volume": 7.5 }"#).unwrap();
		let loaded = load_state_from(&path);
		assert_eq!(loaded.warning, None);
		assert_eq!(loaded.value.theme, ThemeMode::Dark);
		assert_eq!(loaded.value.volume, 1.0);
		assert!(loaded.value.tracks.is_empty());
	}

	#[test]
	fn missing_track_files_are_reconciled() {
		let dir = tempfile::tempdir().unwrap();
		let mut state = sample_state(dir.path());
		let (a, b) = (state.tracks[0].id, state.tracks[1].id);
		fs::remove_file(&state.tracks[1].path).unwrap();

		let removed = reconcile_missing_tracks(&mut state);
		assert_eq!(removed, vec![b]);
		assert_eq!(state.tracks.len(), 1);
		assert_eq!(state.playlists[0].track_ids, vec![a]);
		assert!(!state.queue.upcoming.contains(&b));
		assert!(!state.queue.context.contains(&b));
		assert_eq!(state.queue.current, Some(a));
	}

	#[test]
	fn unused_artworks_are_pruned() {
		let dir = tempfile::tempdir().unwrap();
		let state = sample_state(dir.path());
		let asset = ArtworkAsset {
			data_uri: String::new(),
			accent_rgb: [0, 0, 0],
		};
		let mut artworks = HashMap::from([
			(ArtworkId("art".to_owned()), asset.clone()),
			(ArtworkId("orphan".to_owned()), asset),
		]);
		prune_unused_artworks(&mut artworks, &state.tracks);
		assert_eq!(artworks.len(), 1);
		assert!(artworks.contains_key(&ArtworkId("art".to_owned())));
	}

	#[test]
	fn default_location_uses_project_dirs() {
		if let Some(paths) = StoragePaths::default_location() {
			assert!(paths.state_file.ends_with(STATE_FILE_NAME));
			assert!(paths.state_file.to_string_lossy().contains("Mulphine"));
		}
	}
}
