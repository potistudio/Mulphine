//! Track metadata and derived library views (sorting, albums, artists).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::artist::artist_key;

/// Unique identifier of a track in the library.
#[derive(Serialize, Deserialize, Hash, Eq, PartialEq, Copy, Clone, Debug)]
#[serde(transparent)]
pub struct TrackId(pub Uuid);

impl TrackId {
	/// Generates a new random (v4) identifier.
	pub fn random() -> Self {
		Self(Uuid::new_v4())
	}
}

/// Content-hash key of a cached artwork image.
#[derive(Serialize, Deserialize, Hash, Eq, PartialEq, Ord, PartialOrd, Clone, Debug)]
#[serde(transparent)]
pub struct ArtworkId(pub String);

/// Pre-rendered artwork ready to be embedded in the UI.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ArtworkAsset {
	/// `data:` URI (base64-encoded JPEG or PNG).
	///
	/// Shared so that the UI clones it in O(1); it is still saved as a plain JSON string.
	pub data_uri: Arc<str>,
	/// Representative accent color extracted from the image.
	pub accent_rgb: [u8; 3],
}

/// Where the audio of a track comes from.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackSource {
	/// A file on this computer, at [`Track::path`].
	#[default]
	File,
	/// A track streamed from SoundCloud. [`Track::path`] is empty.
	SoundCloud {
		/// SoundCloud's numeric id of the track.
		id: u64,
		/// Address of the track's page on soundcloud.com.
		url: String,
		/// Address of the artwork to download for the track, if SoundCloud named one.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		artwork_url: Option<String>,
	},
	/// A video streamed from YouTube, of which only the audio plays. [`Track::path`] is empty.
	YouTube {
		/// YouTube's id of the video (11 characters).
		id: String,
		/// Address of the video's page on youtube.com.
		url: String,
	},
}

impl TrackSource {
	/// Returns `true` for a file on this computer.
	pub fn is_file(&self) -> bool {
		matches!(self, Self::File)
	}

	/// The track on its streaming service, or `None` for a file.
	pub fn remote_id(&self) -> Option<RemoteId> {
		match self {
			Self::File => None,
			Self::SoundCloud { id, .. } => Some(RemoteId::SoundCloud(*id)),
			Self::YouTube { id, .. } => Some(RemoteId::YouTube(id.clone())),
		}
	}
}

/// A streamed track, as its service identifies it. Two tracks with equal ids play the same audio.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RemoteId {
	/// SoundCloud's numeric id of a track.
	SoundCloud(u64),
	/// YouTube's id of a video.
	YouTube(String),
}

impl std::fmt::Display for RemoteId {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::SoundCloud(id) => write!(f, "soundcloud:{id}"),
			Self::YouTube(id) => write!(f, "youtube:{id}"),
		}
	}
}

/// A single song: an audio file in the library, or a track streamed from SoundCloud or YouTube.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Track {
	pub id: TrackId,
	/// Audio file of the track. Empty for streamed tracks (see [`Self::source`]).
	pub path: PathBuf,
	pub title: String,
	pub artist: String,
	pub album: String,
	pub album_artist: Option<String>,
	pub track_number: Option<u32>,
	pub disc_number: Option<u32>,
	pub duration_secs: f64,
	pub artwork_id: Option<ArtworkId>,
	/// Time the track was imported, in seconds since the Unix epoch.
	pub added_at: u64,
	/// Where the audio comes from. Files are the default, so older saves still load.
	#[serde(default, skip_serializing_if = "TrackSource::is_file")]
	pub source: TrackSource,
}

impl Track {
	/// SoundCloud's id of a streamed track.
	pub fn soundcloud_id(&self) -> Option<u64> {
		match self.source {
			TrackSource::SoundCloud { id, .. } => Some(id),
			TrackSource::File | TrackSource::YouTube { .. } => None,
		}
	}

	/// The track on its streaming service, or `None` for a file.
	pub fn remote_id(&self) -> Option<RemoteId> {
		self.source.remote_id()
	}

	/// Artist credited for the album: the album artist when present, otherwise the track artist.
	pub fn display_album_artist(&self) -> &str {
		self.tagged_album_artist().unwrap_or(&self.artist)
	}

	/// Album artist read from the tags, or `None` when the tag is missing or blank.
	fn tagged_album_artist(&self) -> Option<&str> {
		self.album_artist.as_deref().filter(|name| !name.trim().is_empty())
	}

	/// Identifies the album the track belongs to; tracks with equal keys form one album.
	///
	/// With an album artist tag, the key is the album title plus that artist. Without one, the
	/// track artist cannot be used, because compilations credit a different artist on every
	/// track. The key is then the album title plus the album folder (see [`album_folder`]).
	/// Text is compared case-insensitively.
	pub fn album_key(&self) -> String {
		let album = self.album.to_lowercase();
		match self.tagged_album_artist() {
			Some(artist) => format!("{album}\u{1f}artist\u{1f}{}", artist.to_lowercase()),
			None => format!(
				"{album}\u{1f}folder\u{1f}{}",
				album_folder(&self.path).to_string_lossy().to_lowercase()
			),
		}
	}

	/// Returns `true` when `query` (case-insensitive) appears in the title, artist, or album.
	///
	/// An empty or whitespace-only query matches every track. When filtering many tracks, prepare
	/// the query once with [`normalize_query`] and call [`Self::matches_query_lower`] instead.
	pub fn matches_query(&self, query: &str) -> bool {
		self.matches_query_lower(&normalize_query(query))
	}

	/// Same as [`Self::matches_query`] for a query already prepared with [`normalize_query`].
	pub fn matches_query_lower(&self, query_lower: &str) -> bool {
		query_lower.is_empty()
			|| [&self.title, &self.artist, &self.album]
				.iter()
				.any(|field| contains_ignore_case(field, query_lower))
	}
}

/// Folder that holds an album: the parent folder of `path`, or its grandparent when the parent is
/// a disc folder such as `Disc 2` or `CD1`.
fn album_folder(path: &Path) -> &Path {
	let Some(parent) = path.parent() else {
		return Path::new("");
	};
	let is_disc_folder = parent
		.file_name()
		.is_some_and(|name| is_disc_folder_name(&name.to_string_lossy()));
	match parent.parent() {
		Some(grandparent) if is_disc_folder => grandparent,
		_ => parent,
	}
}

/// Returns `true` for folder names like `Disc 1`, `disk_2`, or `CD03` (case-insensitive).
fn is_disc_folder_name(name: &str) -> bool {
	let name = name.trim().to_lowercase();
	["disc", "disk", "cd"].iter().any(|prefix| {
		name.strip_prefix(prefix).is_some_and(|rest| {
			let number = rest.trim_start_matches([' ', '_', '-', '.']);
			!number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
		})
	})
}

/// Artist shown for an album whose tracks have different artists and no album artist tag.
pub const VARIOUS_ARTISTS: &str = "さまざまなアーティスト";

/// Trims and lowercases a search query for [`Track::matches_query_lower`].
pub fn normalize_query(query: &str) -> String {
	query.trim().to_lowercase()
}

/// Returns `true` when `needle_lower` (already lowercase) appears in `haystack`, ignoring case.
///
/// An empty needle matches every haystack. ASCII text is compared without allocating; other text
/// is lowercased first.
pub fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
	if needle_lower.is_empty() {
		return true;
	}
	if haystack.is_ascii() && needle_lower.is_ascii() {
		let (haystack, needle) = (haystack.as_bytes(), needle_lower.as_bytes());
		needle.len() <= haystack.len()
			&& haystack
				.windows(needle.len())
				.any(|window| window.eq_ignore_ascii_case(needle))
	} else {
		haystack.to_lowercase().contains(needle_lower)
	}
}

/// Longest track duration accepted from tags or saved files: one week, in seconds.
pub const MAX_DURATION_SECS: f64 = 604_800.0;

/// Clamps a duration to `0.0..=MAX_DURATION_SECS`. Negative and non-finite values become `0.0`.
pub fn sanitize_duration_secs(secs: f64) -> f64 {
	if secs.is_finite() && secs > 0.0 {
		secs.min(MAX_DURATION_SECS)
	} else {
		0.0
	}
}

/// Field used to order the song list.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortField {
	#[default]
	AddedAt,
	Title,
	Artist,
	Album,
	Duration,
}

/// Direction of a sort.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortOrder {
	#[default]
	Asc,
	Desc,
}

impl SortOrder {
	/// Returns the opposite direction.
	pub fn toggle(self) -> Self {
		match self {
			Self::Asc => Self::Desc,
			Self::Desc => Self::Asc,
		}
	}
}

/// An album derived from the tracks sharing the same [`Track::album_key`].
#[derive(Clone, Debug, PartialEq)]
pub struct AlbumSummary {
	/// [`Track::album_key`] shared by every track of the album.
	pub key: String,
	pub title: String,
	/// Album artist tag, the track artist shared by every track, or [`VARIOUS_ARTISTS`].
	pub artist: String,
	/// `true` when [`Self::artist`] is [`VARIOUS_ARTISTS`].
	pub various_artists: bool,
	pub artwork_id: Option<ArtworkId>,
	/// Tracks ordered by disc number, track number, then title.
	pub track_ids: Vec<TrackId>,
	pub total_duration_secs: f64,
}

/// An artist derived from the tracks sharing the same track artist.
#[derive(Clone, Debug, PartialEq)]
pub struct ArtistSummary {
	pub name: String,
	pub album_count: usize,
	/// Tracks ordered by album, disc number, track number, then title.
	pub track_ids: Vec<TrackId>,
	pub artwork_id: Option<ArtworkId>,
}

/// Formats a duration as `m:ss`, or `h:mm:ss` when it reaches one hour.
///
/// Negative, NaN, and infinite inputs are rendered as `"0:00"`. Fractions are truncated.
pub fn format_duration(secs: f64) -> String {
	if !secs.is_finite() || secs <= 0.0 {
		return "0:00".to_owned();
	}
	// `as` saturates for out-of-range floats, which is acceptable for display purposes.
	let total = secs as u64;
	let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
	if hours > 0 {
		format!("{hours}:{minutes:02}:{seconds:02}")
	} else {
		format!("{minutes}:{seconds:02}")
	}
}

/// Case-insensitive comparison used for every user-visible text ordering.
fn cmp_text(a: &str, b: &str) -> Ordering {
	a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b))
}

/// Ordering of tracks inside an album: disc, track number (unnumbered last), then title.
fn cmp_album_position(a: &Track, b: &Track) -> Ordering {
	let disc = a.disc_number.unwrap_or(1).cmp(&b.disc_number.unwrap_or(1));
	let number = match (a.track_number, b.track_number) {
		(Some(x), Some(y)) => x.cmp(&y),
		(Some(_), None) => Ordering::Less,
		(None, Some(_)) => Ordering::Greater,
		(None, None) => Ordering::Equal,
	};
	disc.then(number).then_with(|| cmp_text(&a.title, &b.title))
}

/// Final tie-breaker so that sorting is deterministic regardless of input order.
fn cmp_stable_identity(a: &Track, b: &Track) -> Ordering {
	a.path.cmp(&b.path).then_with(|| a.id.0.cmp(&b.id.0))
}

/// Lowercased text of a track, computed once per sort instead of once per comparison.
///
/// Only the keys used by the sort field are built: `primary` and `secondary` stay empty (and do not
/// allocate) for [`SortField::AddedAt`], [`SortField::Title`], and [`SortField::Duration`].
struct SortKey<'a> {
	track: &'a Track,
	/// Lowercased title, used by [`SortField::Title`] and by the album position tie-breaker.
	title: String,
	/// Lowercased artist ([`SortField::Artist`]) or album title ([`SortField::Album`]).
	primary: String,
	/// Lowercased album title ([`SortField::Artist`]) or [`Track::album_key`] ([`SortField::Album`]).
	secondary: String,
}

impl<'a> SortKey<'a> {
	fn new(track: &'a Track, field: SortField) -> Self {
		let (primary, secondary) = match field {
			SortField::Artist => (track.artist.to_lowercase(), track.album.to_lowercase()),
			SortField::Album => (track.album.to_lowercase(), track.album_key()),
			SortField::AddedAt | SortField::Title | SortField::Duration => (String::new(), String::new()),
		};
		Self {
			track,
			title: track.title.to_lowercase(),
			primary,
			secondary,
		}
	}
}

/// [`cmp_text`] on precomputed lowercase keys.
fn cmp_keyed(a_lower: &str, a: &str, b_lower: &str, b: &str) -> Ordering {
	a_lower.cmp(b_lower).then_with(|| a.cmp(b))
}

/// [`cmp_album_position`] on precomputed keys.
fn cmp_keyed_album_position(a: &SortKey<'_>, b: &SortKey<'_>) -> Ordering {
	let (x, y) = (a.track, b.track);
	let disc = x.disc_number.unwrap_or(1).cmp(&y.disc_number.unwrap_or(1));
	let number = match (x.track_number, y.track_number) {
		(Some(p), Some(q)) => p.cmp(&q),
		(Some(_), None) => Ordering::Less,
		(None, Some(_)) => Ordering::Greater,
		(None, None) => Ordering::Equal,
	};
	disc.then(number)
		.then_with(|| cmp_keyed(&a.title, &x.title, &b.title, &y.title))
}

/// Returns the tracks sorted by `field` in the given `order`.
///
/// Ties are broken by album position and path so that the result is deterministic.
/// [`SortField::Album`] orders albums by title, then [`Track::album_key`], so two albums with the
/// same title never interleave. It only reverses the album order for
/// [`SortOrder::Desc`]: tracks inside each album always keep their natural disc and track number
/// order.
pub fn sorted_tracks<'a, I>(tracks: I, field: SortField, order: SortOrder) -> Vec<&'a Track>
where
	I: IntoIterator<Item = &'a Track>,
{
	let apply_order = |ordering: Ordering| match order {
		SortOrder::Asc => ordering,
		SortOrder::Desc => ordering.reverse(),
	};
	let mut keyed: Vec<SortKey<'a>> = tracks.into_iter().map(|track| SortKey::new(track, field)).collect();
	keyed.sort_by(|a, b| {
		let (x, y) = (a.track, b.track);
		let primary = match field {
			SortField::AddedAt => apply_order(x.added_at.cmp(&y.added_at)),
			SortField::Title => apply_order(cmp_keyed(&a.title, &x.title, &b.title, &y.title)),
			SortField::Artist => apply_order(
				cmp_keyed(&a.primary, &x.artist, &b.primary, &y.artist)
					.then_with(|| cmp_keyed(&a.secondary, &x.album, &b.secondary, &y.album)),
			),
			SortField::Album => apply_order(
				cmp_keyed(&a.primary, &x.album, &b.primary, &y.album).then_with(|| a.secondary.cmp(&b.secondary)),
			),
			SortField::Duration => apply_order(x.duration_secs.total_cmp(&y.duration_secs)),
		};
		primary
			.then_with(|| cmp_keyed_album_position(a, b))
			.then_with(|| cmp_stable_identity(x, y))
	});
	keyed.into_iter().map(|key| key.track).collect()
}

/// Groups tracks into albums by [`Track::album_key`].
///
/// Albums are sorted by title, then artist. The first available artwork in track order is used.
pub fn album_summaries<'a, I>(tracks: I) -> Vec<AlbumSummary>
where
	I: IntoIterator<Item = &'a Track>,
{
	let mut groups: HashMap<String, Vec<&Track>> = HashMap::new();
	for track in tracks {
		groups.entry(track.album_key()).or_default().push(track);
	}

	let mut albums: Vec<AlbumSummary> = groups
		.into_iter()
		.map(|(key, mut members)| {
			members.sort_by(|a, b| cmp_album_position(a, b).then_with(|| cmp_stable_identity(a, b)));
			let first = members[0];
			let shared_artist = members
				.iter()
				.all(|t| t.display_album_artist().to_lowercase() == first.display_album_artist().to_lowercase());
			AlbumSummary {
				key,
				title: first.album.clone(),
				artist: if shared_artist {
					first.display_album_artist().to_owned()
				} else {
					VARIOUS_ARTISTS.to_owned()
				},
				various_artists: !shared_artist,
				artwork_id: members.iter().find_map(|t| t.artwork_id.clone()),
				track_ids: members.iter().map(|t| t.id).collect(),
				total_duration_secs: members.iter().map(|t| t.duration_secs.max(0.0)).sum(),
			}
		})
		.collect();
	albums.sort_by(|a, b| {
		cmp_text(&a.title, &b.title)
			.then_with(|| cmp_text(&a.artist, &b.artist))
			.then_with(|| a.key.cmp(&b.key))
	});
	albums
}

/// Groups tracks by track artist ([`artist_key`]), sorted by artist name.
pub fn artist_summaries<'a, I>(tracks: I) -> Vec<ArtistSummary>
where
	I: IntoIterator<Item = &'a Track>,
{
	let mut groups: HashMap<String, Vec<&Track>> = HashMap::new();
	for track in tracks {
		groups.entry(artist_key(&track.artist)).or_default().push(track);
	}

	let mut artists: Vec<ArtistSummary> = groups
		.into_values()
		.map(|members| {
			let mut keyed: Vec<(String, &Track)> = members.into_iter().map(|t| (t.album_key(), t)).collect();
			keyed.sort_by(|(key_a, a), (key_b, b)| {
				cmp_text(&a.album, &b.album)
					.then_with(|| key_a.cmp(key_b))
					.then_with(|| cmp_album_position(a, b))
					.then_with(|| cmp_stable_identity(a, b))
			});
			let mut album_keys: Vec<&str> = keyed.iter().map(|(key, _)| key.as_str()).collect();
			album_keys.dedup();
			let members: Vec<&Track> = keyed.iter().map(|&(_, t)| t).collect();
			ArtistSummary {
				name: members[0].artist.clone(),
				album_count: album_keys.len(),
				track_ids: members.iter().map(|t| t.id).collect(),
				artwork_id: members.iter().find_map(|t| t.artwork_id.clone()),
			}
		})
		.collect();
	artists.sort_by(|a, b| cmp_text(&a.name, &b.name));
	artists
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;

	/// Builds a track with sensible defaults for tests.
	pub(crate) fn track(title: &str, artist: &str, album: &str) -> Track {
		Track {
			id: TrackId::random(),
			path: PathBuf::from(format!("/music/{artist}/{album}/{title}.mp3")),
			title: title.to_owned(),
			artist: artist.to_owned(),
			album: album.to_owned(),
			album_artist: None,
			track_number: None,
			disc_number: None,
			duration_secs: 180.0,
			artwork_id: None,
			added_at: 0,
			source: TrackSource::File,
		}
	}

	fn titles(list: &[&Track]) -> Vec<String> {
		list.iter().map(|t| t.title.clone()).collect()
	}

	#[test]
	fn format_duration_handles_common_and_edge_cases() {
		assert_eq!(format_duration(0.0), "0:00");
		assert_eq!(format_duration(5.9), "0:05");
		assert_eq!(format_duration(225.0), "3:45");
		assert_eq!(format_duration(3600.0), "1:00:00");
		assert_eq!(format_duration(3725.0), "1:02:05");
		assert_eq!(format_duration(-3.0), "0:00");
		assert_eq!(format_duration(f64::NAN), "0:00");
		assert_eq!(format_duration(f64::INFINITY), "0:00");
		assert_eq!(format_duration(f64::NEG_INFINITY), "0:00");
	}

	#[test]
	fn sorts_by_each_field_and_direction() {
		let mut a = track("banana", "Zed", "Beta");
		a.added_at = 3;
		a.duration_secs = 200.0;
		let mut b = track("Apple", "alpha", "Gamma");
		b.added_at = 1;
		b.duration_secs = 100.0;
		let mut c = track("cherry", "Mid", "alpha");
		c.added_at = 2;
		c.duration_secs = 300.0;
		let all = [a, b, c];

		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Title, SortOrder::Asc)),
			["Apple", "banana", "cherry"]
		);
		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Title, SortOrder::Desc)),
			["cherry", "banana", "Apple"]
		);
		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Artist, SortOrder::Asc)),
			["Apple", "cherry", "banana"]
		);
		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Album, SortOrder::Asc)),
			["cherry", "banana", "Apple"]
		);
		assert_eq!(
			titles(&sorted_tracks(&all, SortField::AddedAt, SortOrder::Asc)),
			["Apple", "cherry", "banana"]
		);
		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Duration, SortOrder::Desc)),
			["cherry", "banana", "Apple"]
		);
	}

	#[test]
	fn album_sort_respects_disc_and_track_numbers() {
		let mut one = track("Z first", "A", "Album");
		one.track_number = Some(1);
		let mut two = track("A second", "A", "Album");
		two.track_number = Some(2);
		let mut disc_two = track("M disc two", "A", "Album");
		disc_two.disc_number = Some(2);
		disc_two.track_number = Some(1);
		let unnumbered = track("B unnumbered", "A", "Album");
		let all = [disc_two, unnumbered, two, one];

		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Album, SortOrder::Asc)),
			["Z first", "A second", "B unnumbered", "M disc two"]
		);
	}

	#[test]
	fn album_sort_descending_keeps_track_order_inside_albums() {
		let mut first = track("First", "A", "Alpha");
		first.track_number = Some(1);
		let mut second = track("Second", "A", "Alpha");
		second.track_number = Some(2);
		let mut opener = track("Opener", "B", "Beta");
		opener.track_number = Some(1);
		let mut closer = track("Closer", "B", "Beta");
		closer.track_number = Some(2);
		let all = [second, closer, first, opener];

		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Album, SortOrder::Desc)),
			["Opener", "Closer", "First", "Second"]
		);
	}

	#[test]
	fn album_sort_keeps_same_titled_albums_by_different_artists_apart() {
		let mut a1 = track("A one", "Alpha", "Greatest Hits");
		a1.track_number = Some(1);
		let mut a2 = track("A two", "Alpha", "Greatest Hits");
		a2.track_number = Some(2);
		let mut b1 = track("B one", "Beta", "Greatest Hits");
		b1.track_number = Some(1);
		let mut b2 = track("B two", "Beta", "Greatest Hits");
		b2.track_number = Some(2);
		let all = [b2, a1, b1, a2];

		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Album, SortOrder::Asc)),
			["A one", "A two", "B one", "B two"]
		);
		assert_eq!(
			titles(&sorted_tracks(&all, SortField::Album, SortOrder::Desc)),
			["B one", "B two", "A one", "A two"]
		);
	}

	#[test]
	fn contains_ignore_case_accepts_an_empty_needle() {
		assert!(contains_ignore_case("", ""));
		assert!(contains_ignore_case("abc", ""));
		assert!(contains_ignore_case("夜に駆ける", ""));
	}

	#[test]
	fn durations_are_sanitized() {
		assert_eq!(sanitize_duration_secs(12.5), 12.5);
		assert_eq!(sanitize_duration_secs(-1.0), 0.0);
		assert_eq!(sanitize_duration_secs(f64::NAN), 0.0);
		assert_eq!(sanitize_duration_secs(f64::INFINITY), 0.0);
		assert_eq!(sanitize_duration_secs(1e12), MAX_DURATION_SECS);
	}

	#[test]
	fn groups_albums_by_title_and_album_artist() {
		let mut t1 = track("One", "Singer", "Record");
		t1.album_artist = Some("singer".to_owned());
		t1.track_number = Some(2);
		t1.duration_secs = 100.0;
		let mut t2 = track("Two", "Guest", "record");
		t2.album_artist = Some("Singer".to_owned());
		t2.track_number = Some(1);
		t2.duration_secs = 50.0;
		t2.artwork_id = Some(ArtworkId("cover".to_owned()));
		let t3 = track("Three", "Other", "Record");
		let t4 = track("Four", "Singer", "Another");
		let all = [t1.clone(), t2.clone(), t3, t4];

		let albums = album_summaries(&all);
		assert_eq!(albums.len(), 3);
		assert_eq!(albums[0].title, "Another");
		let record = albums
			.iter()
			.find(|a| a.artist == "Singer" && a.title.eq_ignore_ascii_case("record"))
			.unwrap();
		assert_eq!(record.track_ids, vec![t2.id, t1.id]);
		assert_eq!(record.total_duration_secs, 150.0);
		assert_eq!(record.artwork_id, Some(ArtworkId("cover".to_owned())));
	}

	#[test]
	fn compilation_without_album_artist_is_one_album_per_folder() {
		let mut tracks: Vec<Track> = ["Alpha", "Beta", "Gamma"]
			.iter()
			.enumerate()
			.map(|(index, artist)| {
				let mut t = track(&format!("Song {index}"), artist, "All Nighter");
				t.path = PathBuf::from(format!("/music/All Nighter/{index:02}.flac"));
				t.track_number = Some(3 - index as u32);
				t
			})
			.collect();
		let mut other_folder = track("Elsewhere", "Alpha", "All Nighter");
		other_folder.path = PathBuf::from("/music/Another/All Nighter.flac");
		tracks.push(other_folder);

		let albums = album_summaries(&tracks);
		assert_eq!(albums.len(), 2);
		let compilation = albums.iter().find(|a| a.track_ids.len() == 3).unwrap();
		assert_eq!(compilation.artist, VARIOUS_ARTISTS);
		assert!(compilation.various_artists);
		assert_eq!(compilation.track_ids, vec![tracks[2].id, tracks[1].id, tracks[0].id]);
		let single = albums.iter().find(|a| a.track_ids.len() == 1).unwrap();
		assert_eq!(single.artist, "Alpha");
		assert!(!single.various_artists);

		let sorted = sorted_tracks(&tracks[..3], SortField::Album, SortOrder::Asc);
		assert_eq!(titles(&sorted), ["Song 2", "Song 1", "Song 0"]);
	}

	#[test]
	fn disc_folders_belong_to_the_parent_album() {
		let mut one = track("One", "A", "Double");
		one.path = PathBuf::from("/music/Double/Disc 1/01.flac");
		let mut two = track("Two", "B", "Double");
		two.path = PathBuf::from("/music/Double/CD2/01.flac");
		assert_eq!(one.album_key(), two.album_key());
		assert_eq!(album_summaries(&[one, two]).len(), 1);

		assert!(is_disc_folder_name("Disc 1"));
		assert!(is_disc_folder_name("disk_02"));
		assert!(is_disc_folder_name("CD3"));
		assert!(!is_disc_folder_name("CD"));
		assert!(!is_disc_folder_name("Discovery"));
	}

	#[test]
	fn album_artist_tag_groups_across_folders() {
		let mut one = track("One", "A", "Record");
		one.album_artist = Some("Band".to_owned());
		let mut two = track("Two", "B", "record");
		two.album_artist = Some("BAND".to_owned());
		assert_ne!(one.path.parent(), two.path.parent());
		assert_eq!(one.album_key(), two.album_key());
	}

	#[test]
	fn groups_artists_and_counts_albums() {
		let a1 = track("One", "Singer", "First");
		let a2 = track("Two", "singer", "Second");
		let a3 = track("Three", "Singer", "First");
		let b1 = track("Solo", "Band", "Only");
		let all = [a1, a2, a3, b1];

		let artists = artist_summaries(&all);
		assert_eq!(artists.len(), 2);
		assert_eq!(artists[0].name, "Band");
		assert_eq!(artists[0].album_count, 1);
		assert_eq!(artists[1].album_count, 2);
		assert_eq!(artists[1].track_ids.len(), 3);
	}

	#[test]
	fn matches_query_is_case_insensitive() {
		let t = track("Hello World", "Artist", "Album");
		assert!(t.matches_query("hello"));
		assert!(t.matches_query("ARTIST"));
		assert!(t.matches_query("   "));
		assert!(!t.matches_query("missing"));
		assert!(t.matches_query_lower(&normalize_query("  WORLD ")));

		let japanese = track("夜に駆ける", "YOASOBI", "THE BOOK");
		assert!(japanese.matches_query("駆け"));
		assert!(japanese.matches_query("yoasobi"));
		assert!(!japanese.matches_query("朝"));
	}
}
