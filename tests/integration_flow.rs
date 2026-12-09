//! End-to-end tests covering the complete workflow of Mulphine.
//!
//! Every test works on real files inside a [`tempfile::TempDir`]: synthetic PCM WAV files are
//! generated on disk, read back through the production metadata reader, imported into the real
//! [`AppState`], and persisted through the real storage layer. Playback is driven by a recording
//! [`AudioBackend`], so no audio hardware is required.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mulphine::audio::metadata::{SUPPORTED_EXTENSIONS, UNKNOWN_ALBUM, UNKNOWN_ARTIST};
use mulphine::audio::{
	AudioBackend, AudioCommand, AudioSnapshot, is_supported_audio_file, normalize_path, read_track_metadata, scan_paths,
};
use mulphine::domain::{
	ArtworkAsset, ArtworkId, PlaylistError, PlaylistId, RepeatMode, SortField, SortOrder, ThemeMode, Track, TrackId,
};
use mulphine::state::AppState;
use mulphine::storage::{
	PersistedState, SCHEMA_VERSION, StoragePaths, load_artworks_from, load_state_from, prune_unused_artworks,
	reconcile_missing_tracks, save_artworks_to, save_state_to,
};

/// Sample rate of every synthetic file, in Hz.
const SAMPLE_RATE: u32 = 8_000;

// ----- Fixtures -----

/// Audio backend that records commands instead of touching audio hardware.
#[derive(Default)]
struct RecordingBackend {
	commands: Mutex<Vec<AudioCommand>>,
}

impl RecordingBackend {
	/// Removes and returns every command recorded so far.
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

/// Matches `LoadAndPlay` commands for `track_id`.
fn loaded(track_id: TrackId) -> impl Fn(&AudioCommand) -> bool {
	move |command| matches!(command, AudioCommand::LoadAndPlay { track_id: id, .. } if *id == track_id)
}

/// Appends a RIFF chunk, including the word-alignment padding byte.
fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) {
	out.extend_from_slice(id);
	out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
	out.extend_from_slice(payload);
	if payload.len() % 2 == 1 {
		out.push(0);
	}
}

/// Builds a mono 16-bit PCM WAV file in memory, optionally carrying a RIFF `INFO` tag block.
///
/// `tags` holds four-letter uppercase RIFF INFO keys (`INAM`, `IART`, `IPRD`, `IPRT`, ...).
fn wav_bytes(seconds: f64, tags: &[(&str, &str)]) -> Vec<u8> {
	let samples = (f64::from(SAMPLE_RATE) * seconds) as u32;
	let data_len = samples * 2;

	let mut fmt = Vec::with_capacity(16);
	fmt.extend_from_slice(&1u16.to_le_bytes()); // PCM
	fmt.extend_from_slice(&1u16.to_le_bytes()); // mono
	fmt.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
	fmt.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
	fmt.extend_from_slice(&2u16.to_le_bytes()); // block align
	fmt.extend_from_slice(&16u16.to_le_bytes()); // bits per sample

	let silence = vec![0u8; data_len as usize];
	let mut body = Vec::new();
	push_chunk(&mut body, b"fmt ", &fmt);
	push_chunk(&mut body, b"data", &silence);

	if !tags.is_empty() {
		let mut info = b"INFO".to_vec();
		for &(key, value) in tags {
			assert_eq!(key.len(), 4, "RIFF INFO keys are exactly four characters");
			let mut text = value.as_bytes().to_vec();
			text.push(0); // NUL-terminated value
			info.extend_from_slice(key.as_bytes());
			info.extend_from_slice(&(text.len() as u32).to_le_bytes());
			info.extend_from_slice(&text);
			if text.len() % 2 == 1 {
				info.push(0);
			}
		}
		push_chunk(&mut body, b"LIST", &info);
	}

	let mut file = Vec::with_capacity(8 + body.len());
	file.extend_from_slice(b"RIFF");
	file.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
	file.extend_from_slice(b"WAVE");
	file.extend_from_slice(&body);
	file
}

/// Description of one synthetic library file.
struct Spec<'a> {
	/// Path relative to the library root; parent directories are created as needed.
	file: &'a str,
	title: &'a str,
	artist: &'a str,
	album: &'a str,
	number: u32,
	seconds: f64,
}

/// Writes a tagged PCM WAV file and returns its absolute path.
fn write_track(root: &Path, spec: &Spec<'_>) -> PathBuf {
	let path = root.join(spec.file);
	fs::create_dir_all(path.parent().unwrap()).unwrap();
	let number = spec.number.to_string();
	let tags = [
		("INAM", spec.title),
		("IART", spec.artist),
		("IPRD", spec.album),
		("IPRT", number.as_str()),
	];
	fs::write(&path, wav_bytes(spec.seconds, &tags)).unwrap();
	path
}

/// A successfully read track together with its embedded artwork, if any.
type ImportEntry = (Track, Option<(ArtworkId, ArtworkAsset)>);

/// Reads metadata for every scanned file, separating successes from unreadable files.
fn read_all(scanned: &[PathBuf]) -> (Vec<ImportEntry>, usize) {
	let mut imported = Vec::with_capacity(scanned.len());
	let mut failed = 0;
	for path in scanned {
		match read_track_metadata(path) {
			Ok(entry) => imported.push(entry),
			Err(_) => failed += 1,
		}
	}
	(imported, failed)
}

/// An artwork asset whose payload does not need to be a decodable image.
fn artwork_asset(tag: &str) -> ArtworkAsset {
	ArtworkAsset {
		data_uri: format!("data:image/png;base64,{tag}").into(),
		accent_rgb: [12, 34, 56],
	}
}

/// Builds a state with `count` tagged tracks stored in `root` under `Album/`.
fn library_fixture(root: &Path, count: usize) -> (AppState, Arc<RecordingBackend>, Vec<TrackId>) {
	let backend = Arc::new(RecordingBackend::default());
	let mut state = AppState::new(backend.clone());
	let mut imported = Vec::with_capacity(count);
	for index in 0..count {
		let file = format!("Album/{:02}.wav", index + 1);
		let title = format!("Song {index}");
		let spec = Spec {
			file: &file,
			title: &title,
			artist: "Album Artist",
			album: "The Album",
			number: index as u32 + 1,
			seconds: 1.0,
		};
		let path = write_track(root, &spec);
		imported.push(read_track_metadata(&path).unwrap());
	}
	let ids = state.import_tracks(imported).added;
	assert_eq!(ids.len(), count, "every fixture file is imported");
	backend.take();
	(state, backend, ids)
}

/// Titles of `ids` in the given order.
fn titles_of<'a>(state: &'a AppState, ids: &[TrackId]) -> Vec<&'a str> {
	ids.iter()
		.filter_map(|id| state.tracks.get(id))
		.map(|track| track.title.as_str())
		.collect()
}

/// Titles of the library after applying the given sort settings.
fn sorted_titles(state: &mut AppState, field: SortField, order: SortOrder) -> Vec<String> {
	state.sort_field = field;
	state.sort_order = order;
	state
		.sorted_library()
		.into_iter()
		.map(|track| track.title.clone())
		.collect()
}

/// Paths of the files in `dir` whose name satisfies `predicate`.
fn files_with(dir: &Path, predicate: impl Fn(&str) -> bool) -> Vec<PathBuf> {
	fs::read_dir(dir)
		.unwrap()
		.filter_map(|entry| entry.ok())
		.filter(|entry| predicate(&entry.file_name().to_string_lossy()))
		.map(|entry| entry.path())
		.collect()
}

/// Asserts that two durations match within one frame of the 8 kHz test files.
fn approx(actual: f64, expected: f64) {
	assert!(
		(actual - expected).abs() < 0.05,
		"expected about {expected}, got {actual}"
	);
}

// ----- Scanning, metadata, and import -----

#[test]
fn scans_nested_folders_reads_tags_and_imports_once() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path();

	let first = write_track(
		root,
		&Spec {
			file: "Library/Dawn/01 First Light.wav",
			title: "First Light",
			artist: "Aurora",
			album: "Dawn",
			number: 1,
			seconds: 2.0,
		},
	);
	// Uppercase extensions are supported.
	let second = write_track(
		root,
		&Spec {
			file: "Library/Dawn/Disc 2/02 Second Wind.WAV",
			title: "Second Wind",
			artist: "Aurora",
			album: "Dawn",
			number: 2,
			seconds: 1.5,
		},
	);
	// A file without tags falls back to its file stem and the placeholder values.
	let untagged = root.join("Library/Notes/Untitled.wav");
	fs::create_dir_all(untagged.parent().unwrap()).unwrap();
	fs::write(&untagged, wav_bytes(0.5, &[])).unwrap();
	// A file with an audio extension but broken contents is found by the scan and rejected on read.
	let damaged = root.join("Library/Notes/damaged.wav");
	fs::write(&damaged, b"this is not a wave file").unwrap();
	// Non-audio files are filtered out.
	let notes = root.join("Library/Notes/readme.txt");
	fs::write(&notes, b"notes").unwrap();

	let library = root.join("Library");
	let found = scan_paths(&[
		library.clone(),
		first.clone(),                       // an explicit duplicate
		root.join("Library/Missing Folder"), // does not exist
	]);
	assert_eq!(
		found.len(),
		4,
		"two tagged tracks, one untagged track, one damaged file"
	);
	let mut expected_order = found.clone();
	expected_order.sort();
	assert_eq!(found, expected_order, "scan results are sorted");
	assert!(found.iter().all(|path| path.is_absolute() && path.exists()));
	assert!(!found.iter().any(|path| path.ends_with("readme.txt")));
	assert!(found.iter().any(|path| path.ends_with("Disc 2/02 Second Wind.WAV")));
	assert!(found.iter().any(|path| path.ends_with("Notes/Untitled.wav")));

	for extension in SUPPORTED_EXTENSIONS {
		assert!(is_supported_audio_file(Path::new(&format!("song.{extension}"))));
		assert!(is_supported_audio_file(Path::new(&format!(
			"song.{}",
			extension.to_uppercase()
		))));
	}
	assert!(!is_supported_audio_file(&notes));
	assert!(!is_supported_audio_file(Path::new("cover.jpg")));
	assert!(!is_supported_audio_file(Path::new("no_extension")));

	let (tagged, artwork) = read_track_metadata(&first).unwrap();
	assert_eq!(tagged.title, "First Light");
	assert_eq!(tagged.artist, "Aurora");
	assert_eq!(tagged.album, "Dawn");
	assert_eq!(tagged.album_artist, None);
	assert_eq!(tagged.track_number, Some(1));
	assert_eq!(tagged.disc_number, None);
	assert_eq!(tagged.path, normalize_path(&first));
	assert!(tagged.added_at > 0);
	assert!(artwork.is_none(), "RIFF INFO tags carry no artwork");

	let (uppercase_extension, _) = read_track_metadata(&second).unwrap();
	assert_eq!(uppercase_extension.title, "Second Wind");
	assert_eq!(uppercase_extension.track_number, Some(2));
	approx(uppercase_extension.duration_secs, 1.5);

	let (fallback, _) = read_track_metadata(&untagged).unwrap();
	assert_eq!(fallback.title, "Untitled");
	assert_eq!(fallback.artist, UNKNOWN_ARTIST);
	assert_eq!(fallback.album, UNKNOWN_ALBUM);
	assert_eq!(fallback.track_number, None);
	approx(fallback.duration_secs, 0.5);

	assert!(read_track_metadata(&damaged).is_err());
	assert!(read_track_metadata(&root.join("Library/Notes/missing.wav")).is_err());

	// Import everything the scanner found, mirroring the UI import path.
	let scanned = scan_paths(std::slice::from_ref(&library));
	let (imported, failed) = read_all(&scanned);
	assert_eq!(imported.len(), 3);
	assert_eq!(failed, 1);

	let backend = Arc::new(RecordingBackend::default());
	let mut state = AppState::new(backend);
	let report = state.import_tracks(imported);
	assert_eq!(report.added.len(), 3);
	assert_eq!(report.duplicates, 0);
	assert_eq!(state.tracks.len(), 3);
	assert_eq!(state.track_order, report.added);
	assert!(!state.take_artworks_dirty());
	assert_eq!(state.albums().len(), 2, "Dawn and the unknown album");
	assert_eq!(state.artists().len(), 2, "Aurora and the unknown artist");

	// Importing the same folder again adds nothing.
	let (again, _) = read_all(&scanned);
	let report = state.import_tracks(again);
	assert!(report.added.is_empty());
	assert_eq!(report.duplicates, 3);
	assert_eq!(state.tracks.len(), 3);
	assert_eq!(state.track_order.len(), 3);

	// The same file reached through a non-canonical path is still recognized as a duplicate.
	let non_canonical = library.join(".").join("Dawn").join("01 First Light.wav");
	assert!(non_canonical.try_exists().unwrap());
	let (mut duplicate, _) = read_track_metadata(&non_canonical).unwrap();
	duplicate.path = non_canonical.clone();
	let report = state.import_tracks(vec![(duplicate, None)]);
	assert!(report.added.is_empty());
	assert_eq!(report.duplicates, 1);
	assert_eq!(state.tracks.len(), 3);
}

// ----- Library views -----

#[test]
fn groups_albums_and_artists_and_sorts_every_field() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path();
	let specs = [
		Spec {
			file: "Dawn/Zephyr.wav",
			title: "Zephyr",
			artist: "Aurora",
			album: "Dawn",
			number: 1,
			seconds: 1.0,
		},
		Spec {
			file: "Dawn/Awakening.wav",
			title: "Awakening",
			artist: "Aurora",
			album: "Dawn",
			number: 2,
			seconds: 2.0,
		},
		Spec {
			file: "Dusk/Ember.wav",
			title: "Ember",
			artist: "aurora",
			album: "Dusk",
			number: 1,
			seconds: 2.5,
		},
		Spec {
			file: "Bloom/Cherry.wav",
			title: "Cherry",
			artist: "Bloom Band",
			album: "Bloom",
			number: 2,
			seconds: 3.0,
		},
		Spec {
			file: "Bloom/Apple.wav",
			title: "Apple",
			artist: "Bloom Band",
			album: "Bloom",
			number: 1,
			seconds: 1.5,
		},
	];
	let mut imported = Vec::new();
	for spec in &specs {
		imported.push(read_track_metadata(&write_track(root, spec)).unwrap());
	}

	let mut state = AppState::headless();
	let ids = state.import_tracks(imported).added;
	assert_eq!(ids.len(), 5);

	// Deterministic import timestamps for the `AddedAt` ordering.
	let added_at = [
		("Zephyr", 40),
		("Awakening", 30),
		("Ember", 25),
		("Cherry", 10),
		("Apple", 20),
	];
	for track in state.tracks.values_mut() {
		let value = added_at
			.iter()
			.find(|(title, _)| *title == track.title)
			.map(|(_, value)| *value)
			.expect("every fixture title is listed");
		track.added_at = value;
	}

	// Albums are keyed by album title and album artist, and ordered by title.
	let albums = state.albums();
	assert_eq!(
		albums.iter().map(|album| album.title.as_str()).collect::<Vec<_>>(),
		["Bloom", "Dawn", "Dusk"]
	);
	let bloom = &albums[0];
	assert_eq!(bloom.artist, "Bloom Band");
	assert_eq!(titles_of(&state, &bloom.track_ids), ["Apple", "Cherry"]);
	approx(bloom.total_duration_secs, 4.5);
	assert!(bloom.artwork_id.is_none());
	let dawn = &albums[1];
	assert_eq!(dawn.artist, "Aurora");
	assert_eq!(titles_of(&state, &dawn.track_ids), ["Zephyr", "Awakening"]);
	approx(dawn.total_duration_secs, 3.0);
	assert_eq!(albums[2].artist, "aurora");

	// Artists use the track artist, so the two spellings share one entry with two albums.
	let artists = state.artists();
	assert_eq!(
		artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>(),
		["Aurora", "Bloom Band"]
	);
	assert_eq!(artists[0].album_count, 2);
	assert_eq!(artists[0].track_ids.len(), 3);
	assert_eq!(
		titles_of(&state, &artists[0].track_ids),
		["Zephyr", "Awakening", "Ember"]
	);
	assert_eq!(artists[1].album_count, 1);
	assert_eq!(titles_of(&state, &artists[1].track_ids), ["Apple", "Cherry"]);

	// `albums()`/`artists()` agree with the free functions they wrap.
	assert_eq!(albums, mulphine::domain::album_summaries(state.tracks.values()));
	assert_eq!(artists, mulphine::domain::artist_summaries(state.tracks.values()));

	assert_eq!(
		sorted_titles(&mut state, SortField::Title, SortOrder::Asc),
		["Apple", "Awakening", "Cherry", "Ember", "Zephyr"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::Title, SortOrder::Desc),
		["Zephyr", "Ember", "Cherry", "Awakening", "Apple"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::Artist, SortOrder::Asc),
		["Zephyr", "Awakening", "Ember", "Apple", "Cherry"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::Artist, SortOrder::Desc),
		["Apple", "Cherry", "Ember", "Zephyr", "Awakening"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::Album, SortOrder::Asc),
		["Apple", "Cherry", "Zephyr", "Awakening", "Ember"]
	);
	// Descending album order only reverses the albums: tracks inside each album keep their natural
	// disc and track number order, like an album played front to back.
	assert_eq!(
		sorted_titles(&mut state, SortField::Album, SortOrder::Desc),
		["Ember", "Zephyr", "Awakening", "Apple", "Cherry"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::Duration, SortOrder::Asc),
		["Zephyr", "Apple", "Awakening", "Ember", "Cherry"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::Duration, SortOrder::Desc),
		["Cherry", "Ember", "Awakening", "Apple", "Zephyr"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::AddedAt, SortOrder::Asc),
		["Cherry", "Apple", "Ember", "Awakening", "Zephyr"]
	);
	assert_eq!(
		sorted_titles(&mut state, SortField::AddedAt, SortOrder::Desc),
		["Zephyr", "Awakening", "Ember", "Apple", "Cherry"]
	);

	// Choosing the active field again reverses the order; another field starts ascending.
	state.set_sort(SortField::Title);
	assert_eq!((state.sort_field, state.sort_order), (SortField::Title, SortOrder::Asc));
	state.set_sort(SortField::Title);
	assert_eq!(
		(state.sort_field, state.sort_order),
		(SortField::Title, SortOrder::Desc)
	);
	state.set_sort(SortField::Album);
	assert_eq!((state.sort_field, state.sort_order), (SortField::Album, SortOrder::Asc));
}

// ----- Playlists -----

#[test]
fn playlist_crud_and_track_operations() {
	let dir = tempfile::tempdir().unwrap();
	let (mut state, _backend, ids) = library_fixture(dir.path(), 4);
	let missing = PlaylistId::random();

	let playlist = state.playlists.create("  Road Trip  ", "  Summer drive  ").unwrap();
	let id = playlist.id;
	assert_eq!(playlist.name, "Road Trip");
	assert_eq!(playlist.description, "Summer drive");
	assert!(playlist.track_ids.is_empty());
	assert_eq!(state.playlists.create("", "x"), Err(PlaylistError::EmptyName));
	assert_eq!(state.playlists.create(" \t\n ", "x"), Err(PlaylistError::EmptyName));
	assert_eq!(state.playlists.len(), 1);
	assert!(!state.playlists.is_empty());
	assert_eq!(PlaylistError::EmptyName.to_string(), "playlist name must not be empty");

	state.playlists.update(id, "  Night Drive  ", "  Midnight  ").unwrap();
	assert_eq!(state.playlists.get(id).unwrap().name, "Night Drive");
	assert_eq!(state.playlists.get(id).unwrap().description, "Midnight");
	assert_eq!(state.playlists.update(id, "   ", "x"), Err(PlaylistError::EmptyName));
	assert_eq!(
		state.playlists.update(missing, "x", ""),
		Err(PlaylistError::NotFound(missing))
	);

	state.playlists.add_track(id, ids[0]).unwrap();
	state.playlists.add_track(id, ids[0]).unwrap();
	assert_eq!(
		state
			.playlists
			.add_tracks(id, &[ids[0], ids[1], ids[2], ids[1]])
			.unwrap(),
		2
	);
	assert_eq!(state.playlists.get(id).unwrap().track_ids, vec![ids[0], ids[1], ids[2]]);
	assert!(state.playlists.contains_track(id, ids[1]));
	assert!(!state.playlists.contains_track(id, ids[3]));
	assert!(!state.playlists.contains_track(missing, ids[1]));

	assert_eq!(state.playlists.toggle_track(id, ids[3]), Ok(true));
	assert!(state.playlists.contains_track(id, ids[3]));
	assert_eq!(state.playlists.toggle_track(id, ids[3]), Ok(false));
	assert!(!state.playlists.contains_track(id, ids[3]));

	state.playlists.reorder_track(id, 0, 2).unwrap();
	assert_eq!(state.playlists.get(id).unwrap().track_ids, vec![ids[1], ids[2], ids[0]]);
	state.playlists.reorder_track(id, 2, 0).unwrap();
	assert_eq!(state.playlists.get(id).unwrap().track_ids, vec![ids[0], ids[1], ids[2]]);
	state.playlists.reorder_track(id, 1, 1).unwrap();
	assert_eq!(state.playlists.get(id).unwrap().track_ids, vec![ids[0], ids[1], ids[2]]);
	assert_eq!(
		state.playlists.reorder_track(id, 3, 0),
		Err(PlaylistError::IndexOutOfBounds { index: 3, len: 3 })
	);
	assert_eq!(
		state.playlists.reorder_track(id, 0, 9),
		Err(PlaylistError::IndexOutOfBounds { index: 9, len: 3 })
	);
	assert_eq!(
		state.playlists.reorder_track(missing, 0, 0),
		Err(PlaylistError::NotFound(missing))
	);
	assert_eq!(state.playlists.get(id).unwrap().track_ids, vec![ids[0], ids[1], ids[2]]);

	assert_eq!(state.playlists.remove_track_at(id, 1), Ok(ids[1]));
	assert_eq!(state.playlists.get(id).unwrap().track_ids, vec![ids[0], ids[2]]);
	assert_eq!(
		state.playlists.remove_track_at(id, 2),
		Err(PlaylistError::IndexOutOfBounds { index: 2, len: 2 })
	);

	// A playlist can drive playback.
	let list = state.playlists.get(id).unwrap().track_ids.clone();
	state.play_tracks(&list, 1);
	assert_eq!(state.queue.current, Some(ids[2]));

	// Playlists are listed in creation order and can be deleted.
	let second = state.playlists.create("Second", "").unwrap().id;
	assert_eq!(
		state.playlists.all().iter().map(|p| p.id).collect::<Vec<_>>(),
		vec![id, second]
	);
	assert!(state.playlists.delete(id));
	assert!(!state.playlists.delete(id));
	assert_eq!(state.playlists.len(), 1);
	assert!(state.playlists.get(id).is_none());
}

// ----- Queue -----

#[test]
fn queue_reordering_jumping_and_clearing() {
	let dir = tempfile::tempdir().unwrap();
	let (mut state, backend, ids) = library_fixture(dir.path(), 6);

	state.play_tracks(&ids, 1);
	assert_eq!(state.queue.current, Some(ids[1]));
	assert!(state.queue.history.is_empty());
	assert_eq!(state.queue.upcoming, ids[2..].to_vec());
	assert!(state.is_playing);
	assert!(backend.take().iter().any(loaded(ids[1])));

	// Out-of-bounds requests leave the queue untouched.
	state.play_tracks(&ids, 9);
	assert_eq!(state.queue.current, Some(ids[1]));

	state.play_next(ids[4]);
	state.add_to_queue(ids[0]);
	assert_eq!(state.queue.up_next, vec![ids[4], ids[0]]);
	assert!(backend.take().is_empty(), "queueing does not reload the current track");
	state.play_next(TrackId::random());
	assert_eq!(state.queue.up_next, vec![ids[4], ids[0]], "unknown tracks are ignored");

	assert!(state.move_up_next(0, 1));
	assert_eq!(state.queue.up_next, vec![ids[0], ids[4]]);
	assert!(!state.move_up_next(0, 5));
	assert_eq!(state.remove_up_next(0), Some(ids[0]));
	assert_eq!(state.remove_up_next(4), None);
	assert_eq!(state.queue.up_next, vec![ids[4]]);

	assert_eq!(state.queue.upcoming, vec![ids[2], ids[3], ids[4], ids[5]]);
	assert!(state.move_upcoming(0, 2));
	assert_eq!(state.queue.upcoming, vec![ids[3], ids[4], ids[2], ids[5]]);
	assert_eq!(state.queue.original_upcoming, state.queue.upcoming);
	assert!(!state.move_upcoming(0, 9));
	assert_eq!(state.remove_upcoming(1), Some(ids[4]));
	assert_eq!(state.remove_upcoming(9), None);
	assert_eq!(state.queue.upcoming, vec![ids[3], ids[2], ids[5]]);

	// Jumping into the manual queue drops the entries before the target.
	state.jump_to_up_next(0);
	assert_eq!(state.queue.current, Some(ids[4]));
	assert!(state.queue.up_next.is_empty());
	assert_eq!(state.queue.history, vec![ids[1]]);
	assert!(backend.take().iter().any(loaded(ids[4])));

	// Jumping into the context queue skips the entries before the target.
	state.jump_to_upcoming(1);
	assert_eq!(state.queue.current, Some(ids[2]));
	assert_eq!(state.queue.upcoming, vec![ids[5]]);
	assert_eq!(state.queue.original_upcoming, vec![ids[5]]);
	assert_eq!(state.queue.history, vec![ids[1], ids[4]]);

	// Jumping into the history returns the newer entries to the front of the context queue.
	state.jump_to_history(1);
	assert_eq!(state.queue.current, Some(ids[4]));
	assert_eq!(state.queue.history, vec![ids[1]]);
	assert_eq!(state.queue.upcoming, vec![ids[2], ids[5]]);
	assert_eq!(state.queue.original_upcoming, vec![ids[2], ids[5]]);

	state.clear_queue();
	assert!(state.queue.up_next.is_empty());
	assert!(state.queue.upcoming.is_empty());
	assert!(state.queue.original_upcoming.is_empty());
	assert_eq!(state.queue.current, Some(ids[4]));
	assert_eq!(state.queue.history, vec![ids[1]]);
}

#[test]
fn shuffle_keeps_the_current_track_and_restores_the_context_order() {
	let dir = tempfile::tempdir().unwrap();
	let (mut state, _backend, ids) = library_fixture(dir.path(), 12);
	state.play_tracks(&ids, 0);
	let original = state.queue.upcoming.clone();
	assert_eq!(original, ids[1..].to_vec());

	assert!(state.toggle_shuffle());
	assert!(state.queue.shuffled);
	assert_eq!(state.queue.current, Some(ids[0]), "the current track never changes");
	assert_eq!(state.queue.original_upcoming, original);
	assert_eq!(state.queue.upcoming.len(), original.len());
	assert_eq!(
		state.queue.upcoming.iter().copied().collect::<HashSet<_>>(),
		original.iter().copied().collect::<HashSet<_>>()
	);

	// Play two shuffled tracks, then turn shuffle off again.
	state.next_track(false);
	let first = state.queue.current.expect("a shuffled track started");
	state.next_track(false);
	let second = state.queue.current.expect("a second shuffled track started");
	assert_ne!(first, second);
	assert!(!state.toggle_shuffle());
	let expected: Vec<TrackId> = original
		.iter()
		.copied()
		.filter(|id| *id != first && *id != second)
		.collect();
	assert_eq!(state.queue.upcoming, expected);
	assert_eq!(state.queue.original_upcoming, expected);
	assert_eq!(state.queue.current, Some(second));
}

#[test]
fn repeat_modes_handle_auto_advance_and_explicit_skips() {
	let dir = tempfile::tempdir().unwrap();
	let (mut state, backend, ids) = library_fixture(dir.path(), 3);
	assert_eq!(state.queue.repeat, RepeatMode::Off);

	state.play_tracks(&ids, 0);
	assert_eq!(state.cycle_repeat(), RepeatMode::All);
	assert_eq!(state.queue.repeat, RepeatMode::All);
	state.next_track(false);

	// Repeat all restarts the context after its last track.
	state.next_track(true);
	assert_eq!(state.queue.current, Some(ids[2]));
	state.next_track(true);
	assert_eq!(state.queue.current, Some(ids[0]));
	assert_eq!(state.queue.upcoming, vec![ids[1], ids[2]]);

	assert_eq!(state.cycle_repeat(), RepeatMode::One);
	backend.take();
	// A track that ends on its own is replayed under repeat one.
	state.next_track(true);
	assert_eq!(state.queue.current, Some(ids[0]));
	assert_eq!(state.queue.history.last(), Some(&ids[2]));
	assert!(backend.take().iter().any(loaded(ids[0])), "the same track is reloaded");

	// An explicit skip always moves on, even under repeat one.
	state.next_track(false);
	assert_eq!(state.queue.current, Some(ids[1]));
	state.next_track(false);
	assert_eq!(state.queue.current, Some(ids[2]));
	// ... and wraps around at the end of the context.
	state.next_track(false);
	assert_eq!(state.queue.current, Some(ids[0]));

	assert_eq!(state.cycle_repeat(), RepeatMode::Off);
	state.next_track(false);
	state.next_track(false);
	assert_eq!(state.queue.current, Some(ids[2]));
	backend.take();
	state.next_track(true);
	assert_eq!(state.queue.current, None, "playback ends with repeat off");
	assert!(!state.is_playing);
	assert_eq!(backend.take(), vec![AudioCommand::Stop]);
}

#[test]
fn previous_track_restarts_within_three_seconds_and_otherwise_returns() {
	let dir = tempfile::tempdir().unwrap();
	let (mut state, backend, ids) = library_fixture(dir.path(), 2);
	state.play_tracks(&ids, 0);
	state.next_track(false);
	assert_eq!(state.queue.current, Some(ids[1]));
	assert_eq!(state.queue.history, vec![ids[0]]);

	// At the very start of a track, "previous" goes back through the history.
	state.position_secs = 0.5;
	backend.take();
	state.previous_track();
	assert_eq!(state.queue.current, Some(ids[0]));
	assert_eq!(state.queue.upcoming, vec![ids[1]]);
	assert!(backend.take().iter().any(loaded(ids[0])));

	// More than three seconds in, the current track restarts instead.
	state.position_secs = 4.5;
	backend.take();
	state.previous_track();
	assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::ZERO)]);
	assert_eq!(state.position_secs, 0.0);
	assert_eq!(state.queue.current, Some(ids[0]));

	// Exactly three seconds in still counts as "go back" when there is history.
	state.next_track(false);
	assert_eq!(state.queue.current, Some(ids[1]));
	assert_eq!(state.queue.history, vec![ids[0]]);
	state.position_secs = 3.0;
	backend.take();
	state.previous_track();
	assert_eq!(state.queue.current, Some(ids[0]));
	assert!(
		backend.take().iter().any(loaded(ids[0])),
		"three seconds is not past the threshold"
	);

	// With no history the current track simply restarts.
	state.position_secs = 1.0;
	backend.take();
	state.previous_track();
	assert_eq!(backend.take(), vec![AudioCommand::Seek(Duration::ZERO)]);
	assert_eq!(state.queue.current, Some(ids[0]));
}

// ----- Cascade deletion -----

#[test]
fn removing_a_track_cascades_through_playlists_queue_and_artwork() {
	let dir = tempfile::tempdir().unwrap();
	let (mut state, backend, ids) = library_fixture(dir.path(), 3);
	let shared_artwork = ArtworkId("shared".to_owned());
	let solo_artwork = ArtworkId("solo".to_owned());
	state.artworks.insert(shared_artwork.clone(), artwork_asset("shared"));
	state.artworks.insert(solo_artwork.clone(), artwork_asset("solo"));
	state.tracks.get_mut(&ids[0]).unwrap().artwork_id = Some(shared_artwork.clone());
	state.tracks.get_mut(&ids[1]).unwrap().artwork_id = Some(shared_artwork.clone());
	state.tracks.get_mut(&ids[2]).unwrap().artwork_id = Some(solo_artwork.clone());

	let playlist_id = state.playlists.create("Mix", "").unwrap().id;
	state.playlists.add_tracks(playlist_id, &ids).unwrap();
	state.play_tracks(&ids, 0);
	state.add_to_queue(ids[1]);
	backend.take();
	assert!(!state.take_artworks_dirty());

	// Removing the current track advances to the manually queued track.
	assert!(state.remove_track(ids[0]));
	assert!(!state.remove_track(ids[0]));
	assert!(!state.tracks.contains_key(&ids[0]));
	assert_eq!(state.track_order, vec![ids[1], ids[2]]);
	assert_eq!(
		state.playlists.get(playlist_id).unwrap().track_ids,
		vec![ids[1], ids[2]]
	);
	assert_eq!(state.queue.current, Some(ids[1]));
	assert!(state.queue.history.is_empty(), "the removed track is not archived");
	assert!(!state.queue.context.contains(&ids[0]));
	assert!(!state.queue.up_next.contains(&ids[1]));
	assert!(
		state.artworks.contains_key(&shared_artwork),
		"artwork is still used by another track"
	);
	assert!(!state.take_artworks_dirty());
	assert!(state.is_playing);
	let commands = backend.take();
	assert!(commands.iter().any(loaded(ids[1])));
	assert!(
		!commands
			.iter()
			.any(|command| matches!(command, AudioCommand::LoadAndPlay { track_id, .. } if *track_id == ids[0]))
	);

	// The second track shares the artwork: dropping it makes the artwork unused.
	assert!(state.remove_track(ids[1]));
	assert!(!state.artworks.contains_key(&shared_artwork));
	assert!(state.take_artworks_dirty());
	assert_eq!(state.queue.current, Some(ids[2]));
	assert_eq!(state.playlists.get(playlist_id).unwrap().track_ids, vec![ids[2]]);
	assert!(backend.take().iter().any(loaded(ids[2])));

	// Removing the last track empties everything and stops playback.
	assert!(state.remove_track(ids[2]));
	assert!(state.tracks.is_empty());
	assert!(state.queue.is_idle());
	assert!(!state.is_playing);
	assert!(state.playlists.get(playlist_id).unwrap().track_ids.is_empty());
	assert!(!state.artworks.contains_key(&solo_artwork));
	assert!(backend.take().contains(&AudioCommand::Stop));
}

// ----- Persistence -----

#[test]
fn persistence_round_trip_reconciles_deleted_files_and_recovers_from_corruption() {
	let dir = tempfile::tempdir().unwrap();
	let (mut state, _backend, ids) = library_fixture(dir.path(), 3);
	let artwork_id = ArtworkId("cover".to_owned());
	state.artworks.insert(artwork_id.clone(), artwork_asset("cover"));
	state.tracks.get_mut(&ids[0]).unwrap().artwork_id = Some(artwork_id.clone());

	let playlist_id = state.playlists.create("Saved", "notes").unwrap().id;
	state.playlists.add_tracks(playlist_id, &ids).unwrap();
	state.play_tracks(&ids, 0);
	state.next_track(false);
	state.add_to_queue(ids[2]);
	state.set_volume(0.4);
	assert!(state.toggle_mute());
	assert!(state.toggle_shuffle());
	assert_eq!(state.cycle_repeat(), RepeatMode::All);
	state.set_theme(ThemeMode::Dark);

	let persisted = state.to_persisted();
	assert_eq!(persisted.schema_version, SCHEMA_VERSION);
	assert_eq!(persisted.tracks.len(), 3);
	assert_eq!(persisted.playlists.len(), 1);
	assert_eq!(persisted.theme, ThemeMode::Dark);

	let paths = StoragePaths::in_dir(&dir.path().join("store/nested"));
	save_state_to(&paths.state_file, &persisted).unwrap();
	save_artworks_to(&paths.artwork_file, &state.artworks).unwrap();
	assert!(paths.state_file.exists());
	assert!(paths.artwork_file.exists());
	let leftovers = files_with(paths.state_file.parent().unwrap(), |name| name.ends_with(".tmp")).len();
	assert_eq!(leftovers, 0, "atomic writes leave no temporary file behind");

	let loaded = load_state_from(&paths.state_file);
	assert_eq!(loaded.warning, None);
	assert_eq!(loaded.value, persisted);
	let loaded_artworks = load_artworks_from(&paths.artwork_file);
	assert_eq!(loaded_artworks.warning, None);
	assert_eq!(loaded_artworks.value, state.artworks);

	// Restoring through `AppState` keeps the model and pushes the settings to the backend.
	let backend = Arc::new(RecordingBackend::default());
	let restored = AppState::from_persisted(loaded.value.clone(), loaded_artworks.value.clone(), backend.clone());
	assert_eq!(restored.to_persisted(), persisted);
	assert_eq!(restored.track_order, ids);
	assert_eq!(restored.theme, ThemeMode::Dark);
	assert_eq!(restored.playlists.get(playlist_id).unwrap().track_ids, ids);
	assert!(!restored.is_playing);
	assert_eq!(
		backend.take(),
		vec![AudioCommand::SetVolume(0.4), AudioCommand::SetMuted(true)]
	);

	// A file deleted from disk is dropped together with every reference to it.
	fs::remove_file(dir.path().join("Album/03.wav")).unwrap();
	let mut reconciled = loaded.value.clone();
	assert_eq!(reconcile_missing_tracks(&mut reconciled), vec![ids[2]]);
	assert_eq!(reconciled.tracks.len(), 2);
	assert!(reconciled.playlists[0].track_ids.iter().all(|id| *id != ids[2]));
	assert!(!reconciled.queue.up_next.contains(&ids[2]));
	assert!(!reconciled.queue.upcoming.contains(&ids[2]));
	assert!(!reconciled.queue.context.contains(&ids[2]));
	assert_eq!(reconciled.queue.current, Some(ids[1]));
	assert!(
		reconcile_missing_tracks(&mut reconciled).is_empty(),
		"reconciling is idempotent"
	);

	let mut artworks = loaded_artworks.value.clone();
	prune_unused_artworks(&mut artworks, &reconciled.tracks);
	assert_eq!(artworks.len(), 1);
	assert!(artworks.contains_key(&artwork_id));

	// A corrupt state file is backed up next to the original and replaced with defaults.
	let corrupt_state = dir.path().join("corrupt-library.json");
	fs::write(&corrupt_state, b"{ this is not json").unwrap();
	let outcome = load_state_from(&corrupt_state);
	assert_eq!(outcome.value, PersistedState::default());
	assert!(outcome.warning.is_some());
	let backups = files_with(dir.path(), |name| name.starts_with("corrupt-library.json.corrupt-"));
	assert_eq!(backups.len(), 1, "the corrupt file is backed up with a timestamp");
	assert_eq!(fs::read(&backups[0]).unwrap(), b"{ this is not json");

	let corrupt_artworks = dir.path().join("corrupt-artwork.json");
	fs::write(&corrupt_artworks, b"[1, 2").unwrap();
	let outcome = load_artworks_from(&corrupt_artworks);
	assert!(outcome.value.is_empty());
	assert!(outcome.warning.is_some());
	assert_eq!(
		files_with(dir.path(), |name| name.starts_with("corrupt-artwork.json.corrupt-")).len(),
		1
	);

	// Missing files are not treated as corruption.
	let missing = load_state_from(&dir.path().join("absent.json"));
	assert_eq!(missing.warning, None);
	assert_eq!(missing.value, PersistedState::default());
	assert!(load_artworks_from(&dir.path().join("absent.json")).value.is_empty());
}
