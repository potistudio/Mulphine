//! Downloads the audio of SoundCloud tracks for the audio engine, and keeps it in a cache.
//!
//! SoundCloud streams most tracks only as HLS: a playlist of short segments that form one file
//! (fragmented MP4 with AAC, or MP3) when joined. The segments are downloaded a few at a time and
//! written in order, and the part written so far is reported to the engine, which plays it while
//! the rest arrives. The file stays in the cache folder so that it plays at once next time; the
//! cache keeps the most recently played tracks up to [`MAX_CACHE_BYTES`].

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::Deserialize;

use super::client::{Http, LookupError};
use super::soundcloud_api::{self, MAX_RESPONSE_BYTES};
use super::soundcloud_catalog::{ApiTrack, Codec, StreamKind, Transcoding};
use super::stream_cache::{self, cache_error, download_in_order};
use crate::audio::{AudioSource, StreamFetcher, StreamProgress};

/// Most bytes a cache of streamed tracks keeps. Older tracks are deleted beyond it.
pub const MAX_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest segment accepted, in bytes.
const MAX_SEGMENT_BYTES: u64 = 32 * 1024 * 1024;
/// Largest file of a progressive stream accepted, in bytes.
const MAX_PROGRESSIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Downloads SoundCloud tracks to a cache folder. Implements [`StreamFetcher`].
pub struct SoundCloudStreams {
	http: Http,
	dir: PathBuf,
	max_bytes: u64,
}

impl SoundCloudStreams {
	/// Keeps the downloaded tracks in `dir`, which is created when needed.
	pub fn new(dir: PathBuf) -> Self {
		Self {
			http: Http::unthrottled(),
			dir,
			max_bytes: MAX_CACHE_BYTES,
		}
	}

	/// The downloaded audio of SoundCloud's track `id`, if the cache has it.
	fn cached(&self, id: u64) -> Option<PathBuf> {
		[Codec::Aac, Codec::Mp3]
			.into_iter()
			.map(|codec| self.dir.join(format!("{id}.{}", codec.extension())))
			.find(|path| path.is_file())
	}

	/// Downloads track `id` into the cache and returns its file.
	fn download(&self, id: u64, progress: &StreamProgress, cancelled: &AtomicBool) -> Result<PathBuf, String> {
		let track: ApiTrack = soundcloud_api::api(&self.http, &format!("tracks/{id}"), &[]).map_err(describe)?;
		let transcodings = track.media.as_ref().map_or(&[][..], |media| &media.transcodings);
		let transcoding = best_transcoding(transcodings)
			.ok_or_else(|| "この曲は SoundCloud の制限により再生できません".to_owned())?;
		let Some((kind, codec)) = transcoding.stream_kind() else {
			unreachable!("only playable encodings are ranked");
		};
		let mut query = Vec::new();
		if let Some(token) = track.track_authorization.as_deref() {
			query.push(("track_authorization", token));
		}
		let url = transcoding.url.as_deref().unwrap_or_default();
		let stream: StreamUrl =
			soundcloud_api::get_json(&self.http, url, &query, MAX_RESPONSE_BYTES).map_err(describe)?;

		fs::create_dir_all(&self.dir).map_err(|err| cache_error(&err))?;
		let name = format!("{id}.{}", codec.extension());
		let part = stream_cache::part_path(&self.dir, &name);
		let written = match kind {
			StreamKind::Progressive => self.write_progressive(&stream.url, &part),
			StreamKind::Hls => self.write_hls(&stream.url, &part, progress, cancelled),
		};
		let path = self.dir.join(name);
		stream_cache::complete(&part, &path, written)?;
		stream_cache::evict(&self.dir, self.max_bytes, &path);
		Ok(path)
	}

	fn write_progressive(&self, url: &str, part: &Path) -> Result<(), String> {
		let bytes = self.http.get(url, &[], MAX_PROGRESSIVE_BYTES).map_err(describe)?;
		fs::write(part, bytes).map_err(|err| cache_error(&err))
	}

	/// Writes the segments of the HLS playlist at `url` to `part`, reporting each to `progress`.
	fn write_hls(
		&self,
		url: &str,
		part: &Path,
		progress: &StreamProgress,
		cancelled: &AtomicBool,
	) -> Result<(), String> {
		let text = self.http.get(url, &[], MAX_RESPONSE_BYTES).map_err(describe)?;
		let playlist = parse_media_playlist(&String::from_utf8_lossy(&text), url)?;
		let mut file = BufWriter::new(File::create(part).map_err(|err| cache_error(&err))?);
		// The init section holds no audio.
		let items: Vec<(&str, f64)> = playlist
			.init
			.iter()
			.map(|init| (init.as_str(), 0.0))
			.chain(playlist.segments.iter().map(|s| (s.url.as_str(), s.seconds)))
			.collect();
		let (mut bytes, mut seconds) = (0_u64, 0.0);
		download_in_order(
			&items,
			cancelled,
			|index| self.http.get(items[index].0, &[], MAX_SEGMENT_BYTES).map_err(describe),
			|index, data| {
				file.write_all(data)
					.and_then(|()| file.flush())
					.map_err(|err| cache_error(&err))?;
				bytes += data.len() as u64;
				seconds += items[index].1;
				progress.advance(part, bytes, seconds);
				Ok(())
			},
		)
	}
}

impl StreamFetcher for SoundCloudStreams {
	fn fetch(
		&self,
		source: &AudioSource,
		progress: &StreamProgress,
		cancelled: &AtomicBool,
	) -> Result<PathBuf, String> {
		let AudioSource::SoundCloud(id) = *source else {
			return Err("この曲はストリーミング再生に対応していません".to_owned());
		};
		if let Some(path) = self.cached(id) {
			stream_cache::touch(&path);
			return Ok(path);
		}
		self.download(id, progress, cancelled)
	}
}

/// Answer of a [`Transcoding::url`].
#[derive(Deserialize)]
struct StreamUrl {
	url: String,
}

/// The encoding to download: the best one by [`Transcoding::rank`].
fn best_transcoding(transcodings: &[Transcoding]) -> Option<&Transcoding> {
	transcodings
		.iter()
		.filter_map(|t| Some((t.rank()?, t)))
		.min_by_key(|(rank, _)| *rank)
		.map(|(_, t)| t)
}

/// Message for the user about a failed request.
fn describe(err: LookupError) -> String {
	match err {
		LookupError::Http(ureq::Error::StatusCode(404)) => "SoundCloud にこの曲が見つかりませんでした".to_owned(),
		LookupError::Http(ureq::Error::StatusCode(401 | 403)) => {
			"SoundCloud がこの曲の再生を許可しませんでした".to_owned()
		}
		err => format!("SoundCloud から曲を取得できませんでした: {err}"),
	}
}

/// The files of an HLS media playlist, as absolute addresses.
#[derive(Clone, Debug, Default, PartialEq)]
struct MediaPlaylist {
	/// The initialization section (`EXT-X-MAP`) that precedes the segments.
	init: Option<String>,
	segments: Vec<Segment>,
}

/// A media segment of an HLS playlist.
#[derive(Clone, Debug, PartialEq)]
struct Segment {
	url: String,
	/// Seconds of audio in it (`EXTINF`), zero when unknown.
	seconds: f64,
}

/// Reads an HLS media playlist fetched from `base`.
///
/// Fails for encrypted segments and for a playlist of playlists, which the player cannot use.
fn parse_media_playlist(text: &str, base: &str) -> Result<MediaPlaylist, String> {
	let mut playlist = MediaPlaylist::default();
	let mut seconds = 0.0;
	for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
		if let Some(info) = line.strip_prefix("#EXTINF:") {
			let duration = info.split(',').next().unwrap_or_default().trim();
			seconds = duration
				.parse::<f64>()
				.ok()
				.filter(|s| s.is_finite() && *s > 0.0)
				.unwrap_or(0.0);
		} else if let Some(attributes) = line.strip_prefix("#EXT-X-MAP:") {
			playlist.init = attribute(attributes, "URI").map(|uri| resolve_url(base, &uri));
		} else if let Some(attributes) = line.strip_prefix("#EXT-X-KEY:") {
			if attribute(attributes, "METHOD").is_some_and(|method| method != "NONE") {
				return Err("この曲は暗号化されているため再生できません".to_owned());
			}
		} else if line.starts_with("#EXT-X-STREAM-INF") {
			return Err("SoundCloud から予期しない形式の曲が届きました".to_owned());
		} else if !line.starts_with('#') {
			playlist.segments.push(Segment {
				url: resolve_url(base, line),
				seconds: std::mem::take(&mut seconds),
			});
		}
	}
	if playlist.segments.is_empty() {
		return Err("SoundCloud から空の曲が届きました".to_owned());
	}
	Ok(playlist)
}

/// The value of attribute `name` in an HLS attribute list such as `URI="init.mp4",BYTERANGE=10`.
fn attribute(list: &str, name: &str) -> Option<String> {
	let mut rest = list;
	while !rest.is_empty() {
		let (key, after) = rest.split_once('=')?;
		let (value, after) = match after.strip_prefix('"') {
			Some(quoted) => {
				let (value, after) = quoted.split_once('"')?;
				(value, after.strip_prefix(',').unwrap_or(after))
			}
			None => after.split_once(',').unwrap_or((after, "")),
		};
		if key.trim() == name {
			return Some(value.to_owned());
		}
		rest = after;
	}
	None
}

/// Resolves `reference`, an address in a playlist fetched from `base`.
fn resolve_url(base: &str, reference: &str) -> String {
	if reference.contains("://") {
		return reference.to_owned();
	}
	let scheme_end = base.find("://").map_or(0, |i| i + 3);
	if let Some(path) = reference.strip_prefix("//") {
		return format!("{}{path}", &base[..scheme_end]);
	}
	let without_query = base.split(['?', '#']).next().unwrap_or(base);
	if reference.starts_with('/') {
		let host_end = without_query[scheme_end..]
			.find('/')
			.map_or(without_query.len(), |i| scheme_end + i);
		return format!("{}{reference}", &without_query[..host_end]);
	}
	let dir_end = without_query
		.rfind('/')
		.filter(|&i| i >= scheme_end)
		.map_or(without_query.len(), |i| i + 1);
	let dir = &without_query[..dir_end];
	if dir.ends_with('/') {
		format!("{dir}{reference}")
	} else {
		format!("{dir}/{reference}")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const BASE: &str = "https://cdn.example.com/aac_160k/abc/playlist.m3u8?expires=1&Signature=x";

	#[test]
	fn media_playlists_list_the_init_section_and_segments() {
		let text = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:10\n#EXT-X-PLAYLIST-TYPE:VOD\n\
			#EXT-X-MAP:URI=\"https://cdn.example.com/aac_160k/abc/init.mp4?expires=1\"\n\
			#EXTINF:10.0,\nhttps://cdn.example.com/aac_160k/abc/data000.m4s?expires=1\n\
			#EXTINF:3.8,\ndata001.m4s?expires=1\n#EXT-X-ENDLIST\n";
		let playlist = parse_media_playlist(text, BASE).unwrap();
		assert_eq!(
			playlist.init.as_deref(),
			Some("https://cdn.example.com/aac_160k/abc/init.mp4?expires=1")
		);
		assert_eq!(
			playlist.segments,
			[
				Segment {
					url: "https://cdn.example.com/aac_160k/abc/data000.m4s?expires=1".to_owned(),
					seconds: 10.0,
				},
				Segment {
					url: "https://cdn.example.com/aac_160k/abc/data001.m4s?expires=1".to_owned(),
					seconds: 3.8,
				},
			]
		);

		let mp3 = parse_media_playlist(
			"#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:10,\n/media/0.mp3\nno-info.mp3\n",
			BASE,
		)
		.unwrap();
		assert_eq!(mp3.init, None);
		assert_eq!(
			mp3.segments,
			[
				Segment {
					url: "https://cdn.example.com/media/0.mp3".to_owned(),
					seconds: 10.0,
				},
				Segment {
					url: "https://cdn.example.com/aac_160k/abc/no-info.mp3".to_owned(),
					seconds: 0.0,
				},
			]
		);
	}

	#[test]
	fn unusable_playlists_are_refused() {
		let encrypted = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\",KEYFORMAT=\"x\"\n#EXTINF:10,\na.m4s\n";
		assert!(parse_media_playlist(encrypted, BASE).unwrap_err().contains("暗号化"));
		let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n";
		assert!(parse_media_playlist(master, BASE).is_err());
		assert!(parse_media_playlist("#EXTM3U\n#EXT-X-ENDLIST\n", BASE).is_err());
	}

	#[test]
	fn attributes_may_be_quoted_and_contain_commas() {
		let list = r#"METHOD=AES-128,URI="https://k.example.com/key?a=1,b=2",IV=0x01"#;
		assert_eq!(attribute(list, "METHOD").as_deref(), Some("AES-128"));
		assert_eq!(
			attribute(list, "URI").as_deref(),
			Some("https://k.example.com/key?a=1,b=2")
		);
		assert_eq!(attribute(list, "IV").as_deref(), Some("0x01"));
		assert_eq!(attribute(list, "KEYFORMAT"), None);
	}

	#[test]
	fn relative_addresses_resolve_against_the_playlist() {
		assert_eq!(
			resolve_url(BASE, "https://other.example.com/x"),
			"https://other.example.com/x"
		);
		assert_eq!(
			resolve_url(BASE, "//other.example.com/x"),
			"https://other.example.com/x"
		);
		assert_eq!(resolve_url(BASE, "/root.m4s"), "https://cdn.example.com/root.m4s");
		assert_eq!(
			resolve_url(BASE, "seg.m4s?t=1"),
			"https://cdn.example.com/aac_160k/abc/seg.m4s?t=1"
		);
		assert_eq!(
			resolve_url("https://cdn.example.com", "seg.m4s"),
			"https://cdn.example.com/seg.m4s"
		);
	}

	#[test]
	fn the_best_full_encoding_is_chosen() {
		let api: ApiTrack = serde_json::from_str(super::super::soundcloud_catalog::tests::TRACK_JSON).unwrap();
		let transcodings = &api.media.as_ref().unwrap().transcodings;
		let best = best_transcoding(transcodings).unwrap();
		assert_eq!(best.preset.as_deref(), Some("aac_160k"));
		assert_eq!(best_transcoding(&[]), None);
	}

	#[test]
	fn cached_tracks_are_found_by_id_in_either_format() {
		let dir = tempfile::tempdir().unwrap();
		let streams = SoundCloudStreams::new(dir.path().to_owned());
		fs::write(dir.path().join("2.mp3"), b"x").unwrap();
		fs::write(dir.path().join("3.m4a-1-1.part"), b"x").unwrap();
		assert_eq!(streams.cached(2), Some(dir.path().join("2.mp3")));
		assert_eq!(streams.cached(3), None, "a partial download is not cached");
	}

	/// Run with `cargo test -- --ignored soundcloud_stream` to download a track from the live
	/// service and decode it.
	#[test]
	#[ignore = "sends requests to soundcloud.com"]
	fn soundcloud_stream_downloads_a_playable_track() {
		let dir = tempfile::tempdir().unwrap();
		let streams = SoundCloudStreams::new(dir.path().to_owned());
		let path = streams
			.fetch(
				&AudioSource::SoundCloud(293),
				&StreamProgress::default(),
				&AtomicBool::new(false),
			)
			.unwrap();
		assert!(fs::metadata(&path).unwrap().len() > 1_000_000);
		let decoder = rodio::Decoder::try_from(File::open(&path).unwrap()).unwrap();
		assert!(decoder.take(44_100).count() > 0);
		let again = streams
			.fetch(
				&AudioSource::SoundCloud(293),
				&StreamProgress::default(),
				&AtomicBool::new(true),
			)
			.unwrap();
		assert_eq!(again, path, "served from the cache");
	}
}
