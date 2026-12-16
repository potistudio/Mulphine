//! Downloads the audio of YouTube videos for the audio engine, and keeps it in a cache.
//!
//! yt-dlp ([`ytdlp`]) finds the address of the audio: AAC in fragmented MP4 (format 140), which
//! plays from its start while the rest is downloaded. YouTube serves that address only from a
//! moment yt-dlp names (`available_at`, a few seconds later), so the download waits for it. The
//! file is then downloaded a range at a time, a few ranges at once, and written in order while the
//! part written so far is reported to the engine. It stays in the cache folder so that it plays at
//! once next time; the cache keeps the most recently played videos up to [`MAX_CACHE_BYTES`].

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use super::client::{Http, LookupError};
use super::soundcloud_stream::MAX_CACHE_BYTES;
use super::stream_cache::{self, CANCELLED, cache_error, download_in_order};
use super::youtube_catalog::video_url;
use super::ytdlp;
use crate::audio::{AudioSource, StreamFetcher, StreamProgress};
use crate::domain::is_youtube_id;

/// Formats requested from yt-dlp, the first one available: AAC in MP4 downloaded over HTTPS,
/// which the player decodes. The other audio formats are Opus, which it cannot decode.
const FORMAT: &str = "140/bestaudio[ext=m4a][acodec^=mp4a][protocol=https]";
/// What yt-dlp prints of the chosen format.
const STREAM_FIELDS: &str = "%(.{url,filesize,duration,available_at,http_headers,protocol})j";
/// Bytes requested at a time. Measured on a 4-minute video (3.5 MB): a range took about 0.1 s,
/// and the whole file 0.7 s with 8 ranges at once.
const RANGE_BYTES: u64 = 512 * 1024;
/// Largest file accepted, in bytes.
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// How often a wait for [`StreamInfo::available_at`] checks whether it was cancelled.
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Downloads the audio of YouTube videos to a cache folder. Implements [`StreamFetcher`].
pub struct YouTubeStreams {
	http: Http,
	dir: PathBuf,
	max_bytes: u64,
}

impl YouTubeStreams {
	/// Keeps the downloaded audio in `dir`, which is created when needed.
	pub fn new(dir: PathBuf) -> Self {
		Self {
			http: Http::unthrottled(),
			dir,
			max_bytes: MAX_CACHE_BYTES,
		}
	}

	/// The file of the video `id` in the cache. `id` must be valid ([`is_youtube_id`]).
	fn path(&self, id: &str) -> PathBuf {
		self.dir.join(format!("{id}.m4a"))
	}

	/// Downloads the audio of the video `id` into the cache and returns its file.
	fn download(&self, id: &str, progress: &StreamProgress, cancelled: &AtomicBool) -> Result<PathBuf, String> {
		let info: StreamInfo = ytdlp::run_one(&[
			"--no-playlist",
			"--format",
			FORMAT,
			"--print",
			STREAM_FIELDS,
			"--",
			&video_url(id),
		])
		.map_err(|err| err.user_message())?;
		if info.protocol.as_deref().is_some_and(|protocol| protocol != "https") || !info.url.starts_with("https://") {
			return Err("YouTube から再生できない形式の音声が届きました".to_owned());
		}
		wait_until(info.available_at, cancelled)?;

		fs::create_dir_all(&self.dir).map_err(|err| cache_error(&err))?;
		let path = self.path(id);
		let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
		let part = stream_cache::part_path(&self.dir, &name);
		let written = match info.filesize.filter(|&size| size > 0) {
			Some(size) => self.write_ranges(&info, size, &part, progress, cancelled),
			None => self.write_whole(&info, &part),
		};
		stream_cache::complete(&part, &path, written)?;
		stream_cache::evict(&self.dir, self.max_bytes, &path);
		Ok(path)
	}

	/// The request headers that yt-dlp names for the address, such as `User-Agent`.
	fn headers(info: &StreamInfo) -> Vec<(&str, &str)> {
		info.http_headers
			.iter()
			.filter(|(name, _)| name.eq_ignore_ascii_case("user-agent") || name.eq_ignore_ascii_case("accept-language"))
			.map(|(name, value)| (name.as_str(), value.as_str()))
			.collect()
	}

	/// Downloads the file of `size` bytes a range at a time and writes it to `part`, reporting each
	/// range to `progress`.
	fn write_ranges(
		&self,
		info: &StreamInfo,
		size: u64,
		part: &Path,
		progress: &StreamProgress,
		cancelled: &AtomicBool,
	) -> Result<(), String> {
		if size > MAX_FILE_BYTES {
			return Err("YouTube の音声が大きすぎるため再生できません".to_owned());
		}
		let ranges = ranges(size, RANGE_BYTES);
		let headers = Self::headers(info);
		let mut file = BufWriter::new(File::create(part).map_err(|err| cache_error(&err))?);
		let seconds_per_byte = info.duration.filter(|d| d.is_finite() && *d > 0.0).unwrap_or(0.0) / size as f64;
		let mut bytes = 0_u64;
		download_in_order(
			&ranges,
			cancelled,
			|index| {
				let (start, end) = ranges[index];
				let range = format!("bytes={start}-{end}");
				let mut request = headers.clone();
				request.push(("Range", &range));
				let data = self
					.http
					.get_with_headers(&info.url, &[], &request, RANGE_BYTES)
					.map_err(describe)?;
				if data.len() as u64 != end - start + 1 {
					return Err("YouTube から音声の一部しか届きませんでした".to_owned());
				}
				Ok(data)
			},
			|_, data| {
				file.write_all(data)
					.and_then(|()| file.flush())
					.map_err(|err| cache_error(&err))?;
				bytes += data.len() as u64;
				progress.advance(part, bytes, bytes as f64 * seconds_per_byte);
				Ok(())
			},
		)
	}

	/// Downloads the file at once, when its size is unknown, and writes it to `part`.
	fn write_whole(&self, info: &StreamInfo, part: &Path) -> Result<(), String> {
		let bytes = self
			.http
			.get_with_headers(&info.url, &[], &Self::headers(info), MAX_FILE_BYTES)
			.map_err(describe)?;
		fs::write(part, bytes).map_err(|err| cache_error(&err))
	}
}

impl StreamFetcher for YouTubeStreams {
	fn fetch(
		&self,
		source: &AudioSource,
		progress: &StreamProgress,
		cancelled: &AtomicBool,
	) -> Result<PathBuf, String> {
		let AudioSource::YouTube(id) = source else {
			return Err("この曲はストリーミング再生に対応していません".to_owned());
		};
		if !is_youtube_id(id) {
			return Err("YouTube の動画 ID が正しくありません".to_owned());
		}
		let path = self.path(id);
		if path.is_file() {
			stream_cache::touch(&path);
			return Ok(path);
		}
		self.download(id, progress, cancelled)
	}
}

/// What yt-dlp found of the audio of a video.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct StreamInfo {
	url: String,
	/// Bytes of the file, when YouTube names it.
	filesize: Option<u64>,
	/// Seconds.
	duration: Option<f64>,
	/// Time, in seconds since the Unix epoch, from which YouTube serves `url`.
	available_at: Option<f64>,
	http_headers: HashMap<String, String>,
	protocol: Option<String>,
}

/// Waits until `available_at`, in seconds since the Unix epoch, or fails once `cancelled` is set.
fn wait_until(available_at: Option<f64>, cancelled: &AtomicBool) -> Result<(), String> {
	let Some(at) = available_at
		.filter(|at| at.is_finite() && *at > 0.0)
		.and_then(|at| Duration::try_from_secs_f64(at).ok())
	else {
		return Ok(());
	};
	loop {
		if cancelled.load(Ordering::Relaxed) {
			return Err(CANCELLED.to_owned());
		}
		let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
		let Some(left) = at.checked_sub(now).filter(|left| !left.is_zero()) else {
			return Ok(());
		};
		std::thread::sleep(left.min(CANCEL_CHECK_INTERVAL));
	}
}

/// The ranges, first and last byte, of a file of `size` bytes cut every `step` bytes.
fn ranges(size: u64, step: u64) -> Vec<(u64, u64)> {
	(0..size.div_ceil(step))
		.map(|i| (i * step, ((i + 1) * step).min(size) - 1))
		.collect()
}

/// Message for the user about a failed request.
fn describe(err: LookupError) -> String {
	match err {
		LookupError::Http(ureq::Error::StatusCode(403)) => {
			"YouTube が音声のダウンロードを許可しませんでした。もう一度お試しください".to_owned()
		}
		err => format!("YouTube から音声を取得できませんでした: {err}"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn files_are_cut_into_ranges() {
		assert_eq!(ranges(10, 4), [(0, 3), (4, 7), (8, 9)]);
		assert_eq!(ranges(8, 4), [(0, 3), (4, 7)]);
		assert_eq!(ranges(1, 4), [(0, 0)]);
		assert!(ranges(0, 4).is_empty());
	}

	#[test]
	fn the_stream_is_read_from_yt_dlp() {
		let info: StreamInfo = serde_json::from_str(
			r#"{"url": "https://rr4---sn-x.googlevideo.com/videoplayback?itag=140", "filesize": 3655347,
			"duration": 226, "available_at": 1797434476.5, "protocol": "https",
			"http_headers": {"User-Agent": "Mozilla/5.0", "Accept": "*/*", "Sec-Fetch-Mode": "navigate"}}"#,
		)
		.unwrap();
		assert_eq!(info.filesize, Some(3_655_347));
		assert_eq!(info.available_at, Some(1_797_434_476.5));
		assert_eq!(YouTubeStreams::headers(&info), [("User-Agent", "Mozilla/5.0")]);
	}

	#[test]
	fn the_wait_for_the_address_ends_at_once_when_due_or_cancelled() {
		assert_eq!(wait_until(None, &AtomicBool::new(false)), Ok(()));
		assert_eq!(wait_until(Some(1.0), &AtomicBool::new(false)), Ok(()), "in the past");
		let far = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 3600.0;
		assert_eq!(wait_until(Some(far), &AtomicBool::new(true)), Err(CANCELLED.to_owned()));
		let soon = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 0.2;
		let start = std::time::Instant::now();
		assert_eq!(wait_until(Some(soon), &AtomicBool::new(false)), Ok(()));
		assert!(start.elapsed() >= Duration::from_millis(150));
	}

	#[test]
	fn only_valid_ids_are_fetched_and_the_cache_is_used() {
		let dir = tempfile::tempdir().unwrap();
		let streams = YouTubeStreams::new(dir.path().to_owned());
		let fetch = |id: &str| {
			streams.fetch(
				&AudioSource::YouTube(id.to_owned()),
				&StreamProgress::default(),
				&AtomicBool::new(true),
			)
		};
		assert!(fetch("../../../xx").is_err());
		fs::write(dir.path().join("ZRtdQ81jPUQ.m4a"), b"audio").unwrap();
		assert_eq!(fetch("ZRtdQ81jPUQ"), Ok(dir.path().join("ZRtdQ81jPUQ.m4a")));
		assert!(
			streams
				.fetch(
					&AudioSource::SoundCloud(1),
					&StreamProgress::default(),
					&AtomicBool::new(false)
				)
				.is_err()
		);
	}

	/// Run with `cargo test -- --ignored youtube_stream` to download a video's audio with the
	/// installed yt-dlp and decode it.
	#[test]
	#[ignore = "runs yt-dlp, which sends requests to youtube.com"]
	fn youtube_stream_downloads_playable_audio() {
		let dir = tempfile::tempdir().unwrap();
		let streams = YouTubeStreams::new(dir.path().to_owned());
		let progress = StreamProgress::default();
		let source = AudioSource::YouTube("jNQXAC9IVRw".to_owned());
		let path = streams.fetch(&source, &progress, &AtomicBool::new(false)).unwrap();
		assert!(fs::metadata(&path).unwrap().len() > 100_000);
		let decoder = rodio::Decoder::try_from(File::open(&path).unwrap()).unwrap();
		assert!(decoder.take(44_100).count() > 0);
		let again = streams.fetch(&source, &progress, &AtomicBool::new(true)).unwrap();
		assert_eq!(again, path, "served from the cache");
	}
}
