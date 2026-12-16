//! JSON persistence of the library, playlists, queue, settings, and images.
//!
//! State, artwork, and artist images are stored in separate files so that frequent state saves
//! (volume, queue, ...) do not rewrite the comparatively large image data. Every write is atomic:
//! data goes to a uniquely named sibling `.tmp` file which then replaces the destination.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use directories::ProjectDirs;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::domain::{
	ArtistImage, ArtworkAsset, ArtworkId, PlaybackQueue, Playlist, SortField, SortOrder, SoundCloudAccount, ThemeMode,
	Track, TrackId, YouTubeChannel, artist_key, now_epoch_secs, sanitize_duration_secs,
};

/// Version of the [`PersistedState`] layout written by this build.
pub const SCHEMA_VERSION: u32 = 1;

/// File name of the main state file.
pub const STATE_FILE_NAME: &str = "library.json";
/// File name of the artwork cache.
pub const ARTWORK_FILE_NAME: &str = "artwork.json";
/// File name of the cache of artist images looked up online.
pub const ARTIST_IMAGE_FILE_NAME: &str = "artist_images.json";
/// File name of the crash log written by the desktop entry point.
pub const CRASH_LOG_FILE_NAME: &str = "crash.log";

/// How many times a failed rename of a temporary file is retried (Windows only).
const RENAME_RETRIES: u32 = 2;
/// Pause between rename retries. Virus scanners and indexers briefly lock fresh files on Windows.
const RENAME_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Sequence number that keeps temporary file names unique within the process.
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Everything that survives a restart, except artwork.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PersistedState {
	pub schema_version: u32,
	pub tracks: Vec<Track>,
	/// Streamed tracks outside the library that the queue refers to.
	pub stream_tracks: Vec<Track>,
	pub playlists: Vec<Playlist>,
	pub queue: PlaybackQueue,
	pub theme: ThemeMode,
	pub volume: f32,
	pub muted: bool,
	pub sort_field: SortField,
	pub sort_order: SortOrder,
	/// SoundCloud accounts whose likes and playlists can be shown, in the order they were added.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub soundcloud_accounts: Vec<SoundCloudAccount>,
	/// SoundCloud's id of the account shown, one of `soundcloud_accounts`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub soundcloud_selected: Option<u64>,
	/// The only account of earlier builds, read to carry it over and never written.
	#[serde(skip_serializing)]
	pub soundcloud_account: Option<SoundCloudAccount>,
	/// YouTube channels whose playlists can be shown, in the order they were added.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub youtube_channels: Vec<YouTubeChannel>,
	/// YouTube's id of the channel shown, one of `youtube_channels`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub youtube_selected: Option<String>,
}

impl Default for PersistedState {
	fn default() -> Self {
		Self {
			schema_version: SCHEMA_VERSION,
			tracks: Vec::new(),
			stream_tracks: Vec::new(),
			playlists: Vec::new(),
			queue: PlaybackQueue::default(),
			theme: ThemeMode::default(),
			volume: 1.0,
			muted: false,
			sort_field: SortField::default(),
			sort_order: SortOrder::default(),
			soundcloud_accounts: Vec::new(),
			soundcloud_selected: None,
			soundcloud_account: None,
			youtube_channels: Vec::new(),
			youtube_selected: None,
		}
	}
}

impl PersistedState {
	/// Removes playlist references to tracks that are not in `tracks`, and queue references to
	/// tracks that are in neither `tracks` nor `stream_tracks`.
	pub fn prune_dangling_references(&mut self) {
		let library: HashSet<TrackId> = self.tracks.iter().map(|t| t.id).collect();
		for playlist in &mut self.playlists {
			playlist.track_ids.retain(|id| library.contains(id));
		}
		let streams: HashSet<TrackId> = self.stream_tracks.iter().map(|t| t.id).collect();
		self.queue
			.retain_tracks(|id| library.contains(&id) || streams.contains(&id));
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
	pub artist_image_file: PathBuf,
}

impl StoragePaths {
	/// Paths inside an arbitrary directory (used by tests and portable setups).
	pub fn in_dir(dir: &Path) -> Self {
		Self {
			state_file: dir.join(STATE_FILE_NAME),
			artwork_file: dir.join(ARTWORK_FILE_NAME),
			artist_image_file: dir.join(ARTIST_IMAGE_FILE_NAME),
		}
	}

	/// The platform's local data directory for Mulphine, if the home directory can be determined.
	pub fn default_location() -> Option<Self> {
		ProjectDirs::from("com", "potistudio", "Mulphine").map(|dirs| Self::in_dir(dirs.data_local_dir()))
	}

	/// The platform's cache directory for Mulphine, such as `~/Library/Caches/com.potistudio.Mulphine`
	/// on macOS. Holds files that can be downloaded again, like streamed tracks.
	pub fn default_cache_dir() -> Option<PathBuf> {
		ProjectDirs::from("com", "potistudio", "Mulphine").map(|dirs| dirs.cache_dir().to_owned())
	}

	/// Location of the crash log, e.g. `%LOCALAPPDATA%\potistudio\Mulphine\crash.log` on Windows.
	///
	/// On Windows the data directory ends in a `data` folder; the log is placed next to it.
	pub fn default_crash_log() -> Option<PathBuf> {
		let dirs = ProjectDirs::from("com", "potistudio", "Mulphine")?;
		let data = dirs.data_local_dir();
		let base = if data.ends_with("data") {
			data.parent().unwrap_or(data)
		} else {
			data
		};
		Some(base.join(CRASH_LOG_FILE_NAME))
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
	let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
	tmp_name.push(format!(".{}.{sequence}.tmp", std::process::id()));
	let tmp_path = path.with_file_name(tmp_name);

	let result = (|| {
		let mut file = File::create(&tmp_path)?;
		file.write_all(bytes)?;
		file.flush()?;
		file.sync_all()?;
		drop(file);
		rename_with_retry(&tmp_path, path)
	})();
	if result.is_err() {
		// Best effort: do not leave a partial temp file behind.
		let _ = fs::remove_file(&tmp_path);
	}
	result
}

/// Renames `from` to `to`, retrying briefly on Windows where another process may hold the file.
fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
	let mut attempt = 0;
	loop {
		match fs::rename(from, to) {
			Ok(()) => return Ok(()),
			Err(_) if cfg!(windows) && attempt < RENAME_RETRIES => {
				attempt += 1;
				std::thread::sleep(RENAME_RETRY_DELAY);
			}
			Err(err) => return Err(err),
		}
	}
}

/// Copies `path` to a sibling backup named `<name>.<label>-<epoch>` (plus `-<n>` on collision).
///
/// Existing backups are never overwritten. Returns the backup path on success.
fn backup_file(path: &Path, label: &str) -> Option<PathBuf> {
	let name = path.file_name()?.to_string_lossy().into_owned();
	let stamp = now_epoch_secs();
	let backup = (0..1000).map(|n| {
		let suffix = if n == 0 { String::new() } else { format!("-{n}") };
		path.with_file_name(format!("{name}.{label}-{stamp}{suffix}"))
	});
	for candidate in backup {
		// `create_new` makes the collision check and the creation one atomic step.
		let mut file = match File::create_new(&candidate) {
			Ok(file) => file,
			Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
			Err(_) => return None,
		};
		let copied = fs::read(path).and_then(|bytes| file.write_all(&bytes));
		drop(file);
		if copied.is_ok() {
			return Some(candidate);
		}
		let _ = fs::remove_file(&candidate);
		return None;
	}
	None
}

/// Describes where a backup went, for a warning message.
fn backup_note(backup: Option<PathBuf>) -> String {
	backup.map_or_else(String::new, |backup| {
		format!("（元のファイルは {} に退避しました）", backup.display())
	})
}

fn save_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
	let json = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
	write_atomic(path, &json)
}

/// Reads JSON, falling back to `T::default()` when the file is missing or unusable.
///
/// A file that exists but cannot be parsed is copied to `<name>.corrupt-<epoch>` before the
/// default is returned, so that the next save does not destroy the only copy of the user's data.
/// Earlier backups are never overwritten.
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
			let backup_note = backup_note(backup_file(path, "corrupt"));
			LoadOutcome {
				value: T::default(),
				warning: Some(format!(
					"{} が破損しているため、初期状態で起動します: {err}{backup_note}",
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
///
/// A file written by a newer version of Mulphine (a higher [`SCHEMA_VERSION`]) is backed up and
/// the default state is returned, because this build cannot know what the newer fields mean.
pub fn load_state_from(path: &Path) -> LoadOutcome<PersistedState> {
	let mut outcome: LoadOutcome<PersistedState> = load_json(path);
	let version = outcome.value.schema_version;
	if version > SCHEMA_VERSION {
		let backup_note = backup_note(backup_file(path, &format!("schema-v{version}")));
		return LoadOutcome {
			value: PersistedState::default(),
			warning: Some(format!(
				"{} は新しいバージョンの Mulphine で保存されたため、初期状態で起動します{backup_note}",
				path.display()
			)),
		};
	}
	outcome.value.volume = sanitize_volume(outcome.value.volume);
	let state = &mut outcome.value;
	for track in state.tracks.iter_mut().chain(&mut state.stream_tracks) {
		track.duration_secs = sanitize_duration_secs(track.duration_secs);
	}
	outcome.value.prune_dangling_references();
	outcome
}

/// Reads only the saved color scheme, without building the library. Used before the window opens.
///
/// Returns `None` when the file is missing, unreadable, or written by a newer schema.
pub fn load_theme_from(path: &Path) -> Option<ThemeMode> {
	#[derive(Deserialize)]
	struct ThemeOnly {
		#[serde(default)]
		schema_version: u32,
		#[serde(default)]
		theme: ThemeMode,
	}
	let bytes = fs::read(path).ok()?;
	let parsed: ThemeOnly = serde_json::from_slice(&bytes).ok()?;
	(parsed.schema_version <= SCHEMA_VERSION).then_some(parsed.theme)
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

/// Saves the artist images, keyed by [`artist_key`], to `path` atomically, with keys in sorted order.
pub fn save_artist_images_to(path: &Path, images: &HashMap<String, ArtistImage>) -> io::Result<()> {
	let sorted: BTreeMap<&String, &ArtistImage> = images.iter().collect();
	save_json(path, &sorted)
}

/// Loads the artist images from `path`. Missing or corrupt files yield an empty cache.
pub fn load_artist_images_from(path: &Path) -> LoadOutcome<HashMap<String, ArtistImage>> {
	load_json(path)
}

/// Removes tracks whose audio file no longer exists, together with every reference to them.
///
/// Returns the ids of the removed tracks. Paths whose existence cannot be determined (for
/// example due to permissions) are kept, and so are streamed tracks, which have no file.
pub fn reconcile_missing_tracks(state: &mut PersistedState) -> Vec<TrackId> {
	let mut removed = Vec::new();
	state.tracks.retain(|track| {
		let exists = !track.source.is_file() || track.path.try_exists().unwrap_or(true);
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

/// Drops artwork that no track refers to. Returns how many entries were removed.
pub fn prune_unused_artworks<'a, I>(artworks: &mut HashMap<ArtworkId, ArtworkAsset>, tracks: I) -> usize
where
	I: IntoIterator<Item = &'a Track>,
{
	let used: HashSet<&ArtworkId> = tracks.into_iter().filter_map(|t| t.artwork_id.as_ref()).collect();
	let before = artworks.len();
	artworks.retain(|id, _| used.contains(id));
	before - artworks.len()
}

/// Drops the images of artists that no track credits. Returns how many entries were removed.
pub fn prune_unused_artist_images<'a, I>(images: &mut HashMap<String, ArtistImage>, tracks: I) -> usize
where
	I: IntoIterator<Item = &'a Track>,
{
	let used: HashSet<String> = tracks.into_iter().map(|t| artist_key(&t.artist)).collect();
	let before = images.len();
	images.retain(|key, _| used.contains(key));
	before - images.len()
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

	/// Number of leftover temporary files in `dir`.
	fn temp_files(dir: &Path) -> usize {
		fs::read_dir(dir)
			.unwrap()
			.filter_map(Result::ok)
			.filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
			.count()
	}

	/// Backups of `name` inside `dir` whose suffix starts with `label`.
	fn backups(dir: &Path, name: &str, label: &str) -> Vec<PathBuf> {
		let prefix = format!("{name}.{label}-");
		let mut found: Vec<PathBuf> = fs::read_dir(dir)
			.unwrap()
			.filter_map(Result::ok)
			.filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
			.map(|entry| entry.path())
			.collect();
		found.sort();
		found
	}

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
		assert_eq!(temp_files(paths.state_file.parent().unwrap()), 0);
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
				data_uri: "data:image/png;base64,AAAA".into(),
				accent_rgb: [1, 2, 3],
			},
		);
		save_artworks_to(&path, &artworks).unwrap();
		let loaded = load_artworks_from(&path);
		assert_eq!(loaded.warning, None);
		assert_eq!(loaded.value, artworks);
	}

	#[test]
	fn artist_images_round_trip() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(ARTIST_IMAGE_FILE_NAME);
		let images = HashMap::from([
			(
				"yoasobi".to_owned(),
				ArtistImage::new(
					Some(ArtworkAsset {
						data_uri: "data:image/jpeg;base64,AAAA".into(),
						accent_rgb: [4, 5, 6],
					}),
					10,
				),
			),
			("米津玄師".to_owned(), ArtistImage::new(None, 20)),
		]);
		save_artist_images_to(&path, &images).unwrap();
		let loaded = load_artist_images_from(&path);
		assert_eq!(loaded.warning, None);
		assert_eq!(loaded.value, images);

		assert!(load_artist_images_from(&dir.path().join("nope.json")).value.is_empty());
		fs::write(&path, b"{ broken").unwrap();
		let corrupt = load_artist_images_from(&path);
		assert!(corrupt.value.is_empty());
		assert!(corrupt.warning.is_some());
	}

	#[test]
	fn images_of_artists_without_tracks_are_pruned() {
		let dir = tempfile::tempdir().unwrap();
		// Both sample tracks credit "Artist"; the key ignores case.
		let state = sample_state(dir.path());
		let image = ArtistImage::new(None, 0);
		let mut images = HashMap::from([("artist".to_owned(), image.clone()), ("gone".to_owned(), image)]);
		assert_eq!(prune_unused_artist_images(&mut images, &state.tracks), 1);
		assert!(images.contains_key("artist"));
		assert_eq!(prune_unused_artist_images(&mut images, std::iter::empty()), 1);
		assert!(images.is_empty());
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
		let first = backups(dir.path(), STATE_FILE_NAME, "corrupt");
		assert_eq!(first.len(), 1);
		assert_eq!(fs::read(&first[0]).unwrap(), b"{ this is not json");

		// A second corruption gets its own backup instead of overwriting the first one.
		fs::write(&path, b"still broken").unwrap();
		assert!(load_state_from(&path).warning.is_some());
		let both = backups(dir.path(), STATE_FILE_NAME, "corrupt");
		assert_eq!(both.len(), 2);
		assert_eq!(fs::read(&first[0]).unwrap(), b"{ this is not json");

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
	fn newer_schema_is_backed_up_and_ignored() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(STATE_FILE_NAME);
		let newer = format!(r#"{{ "schema_version": {}, "theme": "Dark" }}"#, SCHEMA_VERSION + 1);
		fs::write(&path, &newer).unwrap();
		let loaded = load_state_from(&path);
		assert_eq!(loaded.value, PersistedState::default());
		assert!(loaded.warning.unwrap().contains("新しいバージョン"));
		let saved = backups(dir.path(), STATE_FILE_NAME, &format!("schema-v{}", SCHEMA_VERSION + 1));
		assert_eq!(saved.len(), 1);
		assert_eq!(fs::read_to_string(&saved[0]).unwrap(), newer);
		assert_eq!(load_theme_from(&path), None);
	}

	#[test]
	fn theme_is_read_without_the_library() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(STATE_FILE_NAME);
		assert_eq!(load_theme_from(&path), None);
		save_state_to(&path, &sample_state(dir.path())).unwrap();
		assert_eq!(load_theme_from(&path), Some(ThemeMode::Dark));
		fs::write(&path, b"{ broken").unwrap();
		assert_eq!(load_theme_from(&path), None);
	}

	#[test]
	fn stored_durations_are_sanitized() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(STATE_FILE_NAME);
		let mut state = sample_state(dir.path());
		state.tracks[0].duration_secs = -5.0;
		state.tracks[1].duration_secs = 1e9;
		save_state_to(&path, &state).unwrap();
		let loaded = load_state_from(&path).value;
		assert_eq!(loaded.tracks[0].duration_secs, 0.0);
		assert_eq!(loaded.tracks[1].duration_secs, crate::domain::MAX_DURATION_SECS);
	}

	#[test]
	fn streamed_tracks_have_no_file_to_reconcile_and_old_saves_are_files() {
		let dir = tempfile::tempdir().unwrap();
		let mut state = sample_state(dir.path());
		let mut streamed = track("Streamed", "Uploader", "Streamed");
		streamed.path = PathBuf::new();
		streamed.source = crate::domain::TrackSource::SoundCloud {
			id: 293,
			url: "https://soundcloud.com/forss/flickermood".to_owned(),
			artwork_url: None,
		};
		state.tracks.push(streamed.clone());
		assert!(reconcile_missing_tracks(&mut state).is_empty());

		let mut queued = streamed.clone();
		queued.id = TrackId::random();
		state.stream_tracks.push(queued.clone());
		state.queue.add_to_queue(queued.id);
		let path = dir.path().join(STATE_FILE_NAME);
		save_state_to(&path, &state).unwrap();
		let loaded = load_state_from(&path).value;
		assert_eq!(loaded.tracks.last(), Some(&streamed));
		assert_eq!(loaded.stream_tracks, [queued.clone()]);
		assert!(
			loaded.queue.up_next.contains(&queued.id),
			"streams in the queue are kept"
		);

		let json = fs::read_to_string(&path).unwrap();
		assert_eq!(
			json.matches("\"source\"").count(),
			2,
			"files are saved without a source"
		);
		let old: Track = serde_json::from_str(
			r#"{"id":"00000000-0000-4000-8000-000000000000","path":"/a.mp3","title":"T","artist":"A",
			"album":"B","album_artist":null,"track_number":null,"disc_number":null,"duration_secs":1.0,
			"artwork_id":null,"added_at":0}"#,
		)
		.unwrap();
		assert!(old.source.is_file());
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
			data_uri: "".into(),
			accent_rgb: [0, 0, 0],
		};
		let mut artworks = HashMap::from([
			(ArtworkId("art".to_owned()), asset.clone()),
			(ArtworkId("orphan".to_owned()), asset),
		]);
		assert_eq!(prune_unused_artworks(&mut artworks, &state.tracks), 1);
		assert_eq!(artworks.len(), 1);
		assert!(artworks.contains_key(&ArtworkId("art".to_owned())));
	}

	#[test]
	fn pruning_handles_empty_and_fully_used_maps() {
		let dir = tempfile::tempdir().unwrap();
		let state = sample_state(dir.path());
		let asset = ArtworkAsset {
			data_uri: "".into(),
			accent_rgb: [1, 2, 3],
		};

		let mut empty = HashMap::new();
		assert_eq!(prune_unused_artworks(&mut empty, &state.tracks), 0);
		assert!(empty.is_empty());

		let mut used = HashMap::from([(ArtworkId("art".to_owned()), asset)]);
		assert_eq!(
			prune_unused_artworks(&mut used, &state.tracks),
			0,
			"every entry is used"
		);
		assert_eq!(used.len(), 1);

		// Without a single track there is nothing that keeps an entry alive.
		let mut unused = used.clone();
		assert_eq!(prune_unused_artworks(&mut unused, std::iter::empty()), 1);
		assert!(unused.is_empty());
	}

	#[test]
	fn default_location_uses_project_dirs() {
		// ProjectDirs lowercases the application name on Linux (~/.local/share/mulphine).
		let mentions_app = |path: &Path| path.to_string_lossy().to_lowercase().contains("mulphine");
		if let Some(paths) = StoragePaths::default_location() {
			assert!(paths.state_file.ends_with(STATE_FILE_NAME));
			assert!(mentions_app(&paths.state_file));
		}
		if let Some(log) = StoragePaths::default_crash_log() {
			assert!(log.ends_with(CRASH_LOG_FILE_NAME));
			assert!(mentions_app(&log));
		}
	}
}
