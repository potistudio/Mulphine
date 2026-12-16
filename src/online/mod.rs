//! Information looked up on the internet: artist images from Deezer, and from SoundCloud for
//! artists that Deezer has none of; and tracks streamed from SoundCloud and YouTube.
//!
//! For artist images only artist names and album titles are sent; track titles are compared on
//! this computer. Lookups block, so callers run them on a blocking thread; [`pending_lookups`]
//! tells which artists need one, and callers store the results.
//!
//! [`SoundCloudCatalog`] searches SoundCloud for the terms the user enters,
//! [`SoundCloudAccountCache`] keeps the likes and playlists of accounts between runs, and
//! [`SoundCloudStreams`] downloads the tracks the user plays. [`YouTubeCatalog`] does the same for
//! YouTube through yt-dlp ([`ytdlp`]), and [`Streams`] downloads from either service.

mod client;
mod deezer;
mod soundcloud;
mod soundcloud_api;
mod soundcloud_cache;
mod soundcloud_catalog;
mod soundcloud_stream;
mod stream_cache;
mod streams;
mod youtube_catalog;
mod youtube_stream;
pub mod ytdlp;

use std::collections::{HashMap, HashSet};

pub use client::{ArtistImageClient, Lookup, LookupError};
pub use soundcloud_cache::{CachedAccount, SoundCloudAccountCache};
pub use soundcloud_catalog::{
	AccountPlaylists, Opened, SoundCloudCatalog, SoundCloudPlaylist, SoundCloudTrack, is_soundcloud_url,
};
pub use soundcloud_stream::{MAX_CACHE_BYTES, SoundCloudStreams};
pub use streams::Streams;
pub use youtube_catalog::{
	Opened as YouTubeOpened, YouTubeCatalog, YouTubePlaylist, YouTubeTrack, YouTubeUrl, is_playlist_id, is_youtube_url,
	parse_youtube_url,
};
pub use youtube_stream::YouTubeStreams;
pub use ytdlp::YouTubeError;

use crate::audio::metadata::{UNKNOWN_ALBUM, UNKNOWN_ARTIST};
use crate::domain::{ArtistImage, ArtistSummary, Track, TrackId, VARIOUS_ARTISTS, artist_key};

/// Most album titles of one artist used to confirm a match.
pub const MAX_ALBUMS_PER_LOOKUP: usize = 3;

/// Folded names ([`match_key`]) that stand for no particular artist, besides the app's own
/// [`UNKNOWN_ARTIST`] and [`VARIOUS_ARTISTS`].
const PLACEHOLDER_ARTISTS: &[&str] = &[
	"unknown",
	"unknownartist",
	"various",
	"variousartists",
	"va",
	"オムニバス",
	"ヴァリアスアーティスト",
	"アーティスト不明",
];

/// An artist to look up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistQuery {
	/// [`artist_key`] of the artist, under which the result is stored.
	pub key: String,
	/// Name of the artist, as tagged.
	pub name: String,
	/// Titles of the artist's albums in the library, the albums with the most tracks first.
	pub albums: Vec<String>,
	/// Titles of the artist's tracks in the library, each once ([`match_key`]). Never sent.
	pub titles: Vec<String>,
}

/// Returns `true` for names that stand for no particular artist, such as "Unknown Artist" or
/// "Various Artists". Their images are never looked up.
pub fn is_placeholder_artist(name: &str) -> bool {
	let key = match_key(name);
	key.is_empty()
		|| [UNKNOWN_ARTIST, VARIOUS_ARTISTS]
			.iter()
			.any(|placeholder| match_key(placeholder) == key)
		|| PLACEHOLDER_ARTISTS.contains(&key.as_str())
}

/// Artists whose image should be looked up at `now`, in the order of `artists`.
///
/// An artist needs a lookup when no result is stored for it or the stored one is stale
/// ([`ArtistImage::is_stale`]). Placeholder names ([`is_placeholder_artist`]) and the keys in
/// `skip` are left out.
pub fn pending_lookups(
	artists: &[ArtistSummary],
	tracks: &HashMap<TrackId, Track>,
	images: &HashMap<String, ArtistImage>,
	skip: &HashSet<String>,
	now: u64,
) -> Vec<ArtistQuery> {
	artists
		.iter()
		.filter_map(|artist| {
			let key = artist_key(&artist.name);
			let needed = images.get(&key).is_none_or(|image| image.is_stale(now));
			(needed && !skip.contains(&key) && !is_placeholder_artist(&artist.name)).then(|| ArtistQuery {
				albums: album_titles(artist, tracks),
				titles: track_titles(artist, tracks),
				name: artist.name.clone(),
				key,
			})
		})
		.collect()
}

/// Titles of the albums with tracks of `artist`, the albums with the most of its tracks first, at
/// most [`MAX_ALBUMS_PER_LOOKUP`]. Unknown albums are left out.
fn album_titles(artist: &ArtistSummary, tracks: &HashMap<TrackId, Track>) -> Vec<String> {
	// Track count and first spelling of each title, ignoring case.
	let mut counts: HashMap<String, (usize, &str)> = HashMap::new();
	for track in artist.track_ids.iter().filter_map(|id| tracks.get(id)) {
		if track.album == UNKNOWN_ALBUM || track.album.trim().is_empty() {
			continue;
		}
		counts.entry(track.album.to_lowercase()).or_insert((0, &track.album)).0 += 1;
	}
	let mut albums: Vec<(usize, &str)> = counts.into_values().collect();
	albums.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
	albums
		.into_iter()
		.take(MAX_ALBUMS_PER_LOOKUP)
		.map(|(_, title)| title.to_owned())
		.collect()
}

/// Titles of the tracks of `artist`, in library order, each once ([`match_key`]). Blank titles
/// are left out.
fn track_titles(artist: &ArtistSummary, tracks: &HashMap<TrackId, Track>) -> Vec<String> {
	let mut seen = HashSet::new();
	artist
		.track_ids
		.iter()
		.filter_map(|id| tracks.get(id))
		.map(|track| track.title.trim())
		.filter(|title| !title.is_empty() && seen.insert(match_key(title)))
		.map(str::to_owned)
		.collect()
}

/// Folds a name for comparison: full-width ASCII becomes ASCII, case is ignored, and everything
/// but letters and digits is dropped, so `ＹＯＡＳＯＢＩ` equals `yoasobi` and `B'z` equals `B’z`.
/// A name without letters or digits (such as `!!!`) is only trimmed and lowercased.
fn match_key(name: &str) -> String {
	let folded: String = name
		.chars()
		.map(fold_full_width)
		.flat_map(char::to_lowercase)
		.filter(|c| c.is_alphanumeric())
		.collect();
	if folded.is_empty() {
		name.trim().to_lowercase()
	} else {
		folded
	}
}

/// Maps a full-width ASCII form (U+FF01 to U+FF5E) to its ASCII counterpart.
fn fold_full_width(c: char) -> char {
	match c {
		'\u{FF01}'..='\u{FF5E}' => char::from_u32(u32::from(c) - 0xFEE0).unwrap_or(c),
		_ => c,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::domain::artist_summaries;
	use crate::domain::track::tests::track;

	#[test]
	fn match_keys_ignore_width_case_and_punctuation() {
		assert_eq!(match_key("ＹＯＡＳＯＢＩ"), "yoasobi");
		assert_eq!(match_key("B'z"), match_key("B’z"));
		assert_eq!(match_key("Mrs. GREEN APPLE"), match_key("Mrs GREEN APPLE"));
		assert_eq!(match_key("ずっと真夜中でいいのに。"), "ずっと真夜中でいいのに");
		assert_eq!(match_key("Official髭男dism"), "official髭男dism");
		assert_ne!(match_key("YOASOBI"), match_key("YOASOBl"));
		assert_eq!(match_key("  !!! "), "!!!", "names without letters keep their symbols");
	}

	#[test]
	fn placeholder_artists_are_recognized() {
		for name in [
			UNKNOWN_ARTIST,
			VARIOUS_ARTISTS,
			"Various Artists",
			"V.A.",
			"[unknown]",
			"オムニバス",
			"  ",
		] {
			assert!(is_placeholder_artist(name), "{name:?}");
		}
		for name in ["YOASOBI", "米津玄師", "!!!", "Vaundy"] {
			assert!(!is_placeholder_artist(name), "{name:?}");
		}
	}

	#[test]
	fn pending_lookups_skip_known_placeholder_and_failed_artists() {
		let tracks = [
			track("One", "Found", "A"),
			track("Two", "Fresh Miss", "A"),
			track("Three", "Stale Miss", "A"),
			track("Four", "New", "A"),
			track("Five", "Failed", "A"),
			track("Six", UNKNOWN_ARTIST, "A"),
		];
		let by_id: HashMap<TrackId, Track> = tracks.iter().map(|t| (t.id, t.clone())).collect();
		let artists = artist_summaries(&tracks);
		let now = 100 * crate::domain::ARTIST_IMAGE_RETRY_SECS;
		let image = |asset: bool, checked_at: u64| {
			let asset = asset.then(|| crate::domain::ArtworkAsset {
				data_uri: "data:".into(),
				accent_rgb: [0; 3],
			});
			ArtistImage::new(asset, checked_at)
		};
		let images = HashMap::from([
			("found".to_owned(), image(true, 0)),
			("fresh miss".to_owned(), image(false, now - 1)),
			("stale miss".to_owned(), image(false, 0)),
		]);
		let skip = HashSet::from(["failed".to_owned()]);

		let pending = pending_lookups(&artists, &by_id, &images, &skip, now);
		let names: Vec<&str> = pending.iter().map(|q| q.name.as_str()).collect();
		assert_eq!(names, ["New", "Stale Miss"]);
		assert_eq!(pending[0].key, "new");
		assert_eq!(pending[0].albums, ["A"]);
		assert_eq!(pending[0].titles, ["Four"]);
	}

	#[test]
	fn track_titles_are_listed_once() {
		let tracks = [
			track("夜に駆ける", "Artist", "A"),
			track("Ｉｄｏｌ", "Artist", "A"),
			track("idol", "Artist", "B"),
			track("  ", "Artist", "B"),
		];
		let by_id: HashMap<TrackId, Track> = tracks.iter().map(|t| (t.id, t.clone())).collect();
		let artists = artist_summaries(&tracks);

		let mut titles = track_titles(&artists[0], &by_id);
		titles.sort();
		assert_eq!(titles.len(), 2, "{titles:?}");
		assert!(titles.contains(&"夜に駆ける".to_owned()));
	}

	#[test]
	fn album_titles_put_the_biggest_albums_first() {
		let tracks = [
			track("1", "Artist", "Single"),
			track("2", "Artist", "Album"),
			track("3", "Artist", "album"),
			track("4", "Artist", "EP"),
			track("5", "Artist", "EP"),
			track("6", "Artist", "Album"),
			track("7", "Artist", UNKNOWN_ALBUM),
			track("8", "Artist", "Another"),
		];
		let by_id: HashMap<TrackId, Track> = tracks.iter().map(|t| (t.id, t.clone())).collect();
		let artists = artist_summaries(&tracks);

		let titles = album_titles(&artists[0], &by_id);
		assert_eq!(titles.len(), MAX_ALBUMS_PER_LOOKUP);
		assert_eq!(titles[0].to_lowercase(), "album", "three tracks, ignoring case");
		assert_eq!(titles[1], "EP");
		assert_eq!(titles[2], "Another", "ties are ordered by title");
	}
}
