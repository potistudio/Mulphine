//! Downloads of streamed tracks, which the player can read while they are still being written.
//!
//! A [`StreamFetcher`] downloads a track to a file and reports through [`StreamProgress`] how
//! much of it is written. The engine starts playing once a few seconds are there, reading the file
//! with a [`GrowingFile`] that waits for the download whenever it catches up with it.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::engine::AudioSource;

/// How long a waiting read sleeps before it checks again whether its download was cancelled.
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Downloads streamed tracks ([`AudioSource::SoundCloud`], [`AudioSource::YouTube`]) to local files.
pub trait StreamFetcher: Send + Sync {
	/// Blocks until the audio of `source` is in a local file, and returns that file.
	///
	/// Meanwhile it may report the part written so far through `progress`, so that the track starts
	/// playing before the download ends. May stop early with an error once `cancelled` is set: the
	/// track was replaced meanwhile. Errors are shown to the user as they are.
	fn fetch(&self, source: &AudioSource, progress: &StreamProgress, cancelled: &AtomicBool)
	-> Result<PathBuf, String>;
}

/// How much of a download is written, shared between the download and the player reading it.
#[derive(Debug, Default)]
pub struct StreamProgress {
	state: Mutex<Written>,
	changed: Condvar,
}

#[derive(Debug, Default)]
struct Written {
	/// The file being written.
	file: Option<PathBuf>,
	/// Bytes at the start of `file` that are written for good.
	bytes: u64,
	/// Seconds of audio in those bytes.
	seconds: f64,
	/// Set once the download ended: `Ok` when the file is complete.
	end: Option<Result<(), String>>,
}

impl StreamProgress {
	/// Announces that the first `bytes` bytes of `file` are written and hold the first `seconds` of
	/// the track.
	///
	/// The audio must decode from the start of the file without reading its end, as fragmented MP4
	/// and MP3 do. `file` keeps its content when it is renamed afterwards.
	pub fn advance(&self, file: &Path, bytes: u64, seconds: f64) {
		let mut written = self.lock();
		if written.file.as_deref() != Some(file) {
			written.file = Some(file.to_owned());
		}
		written.bytes = bytes;
		written.seconds = seconds;
		drop(written);
		self.changed.notify_all();
	}

	/// Marks the download as ended, which wakes up readers waiting for more.
	pub(super) fn finish(&self, result: Result<(), String>) {
		self.lock().end = Some(result);
		self.changed.notify_all();
	}

	/// The file being written and the seconds of audio written to it, while the download runs.
	pub(super) fn buffered(&self) -> Option<(PathBuf, Duration)> {
		let written = self.lock();
		if written.end.is_some() {
			return None;
		}
		let seconds = Duration::try_from_secs_f64(written.seconds).unwrap_or_default();
		Some((written.file.clone()?, seconds))
	}

	fn lock(&self) -> MutexGuard<'_, Written> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// Reads a file while a download writes it. A read past the written part waits for more, and the
/// file ends only once the download is complete.
pub(super) struct GrowingFile {
	file: File,
	pos: u64,
	progress: Arc<StreamProgress>,
	/// Set when the download is no longer wanted: waiting reads then fail at once.
	cancelled: Arc<AtomicBool>,
}

impl GrowingFile {
	pub(super) fn open(path: &Path, progress: Arc<StreamProgress>, cancelled: Arc<AtomicBool>) -> io::Result<Self> {
		Ok(Self {
			file: File::open(path)?,
			pos: 0,
			progress,
			cancelled,
		})
	}
}

impl Read for GrowingFile {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if buf.is_empty() {
			return Ok(0);
		}
		let mut written = self.progress.lock();
		let readable = loop {
			match &written.end {
				// The file is complete: read it to its end.
				Some(Ok(())) => break buf.len(),
				Some(Err(message)) => return Err(io::Error::other(message.clone())),
				None if written.bytes > self.pos => {
					break usize::try_from(written.bytes - self.pos)
						.unwrap_or(usize::MAX)
						.min(buf.len());
				}
				None if self.cancelled.load(Ordering::Relaxed) => {
					return Err(io::Error::other("曲のダウンロードを中止しました"));
				}
				None => {
					written = self
						.progress
						.changed
						.wait_timeout(written, CANCEL_CHECK_INTERVAL)
						.unwrap_or_else(PoisonError::into_inner)
						.0;
				}
			}
		};
		drop(written);
		let read = self.file.read(&mut buf[..readable])?;
		self.pos += read as u64;
		Ok(read)
	}
}

impl Seek for GrowingFile {
	/// Moves within the file. The end is unknown while the download runs, so seeking from it fails.
	fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
		let target = match pos {
			SeekFrom::Start(offset) => Some(offset),
			SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
			SeekFrom::End(_) => return Err(io::Error::from(io::ErrorKind::Unsupported)),
		};
		let target = target.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
		self.pos = self.file.seek(SeekFrom::Start(target))?;
		Ok(self.pos)
	}
}

#[cfg(test)]
mod tests {
	use std::io::Write;
	use std::thread;

	use super::*;

	#[test]
	fn reads_wait_for_the_download_and_end_with_it() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("track.part");
		let mut file = File::create(&path).unwrap();
		let progress = Arc::new(StreamProgress::default());
		assert_eq!(progress.buffered(), None, "nothing is written yet");

		file.write_all(b"abcd").unwrap();
		// Bytes beyond the announced part are not read yet.
		file.write_all(b"ef").unwrap();
		progress.advance(&path, 4, 1.5);
		assert_eq!(progress.buffered(), Some((path.clone(), Duration::from_millis(1500))));

		let mut reader = GrowingFile::open(&path, Arc::clone(&progress), Arc::new(AtomicBool::new(false))).unwrap();
		let mut buf = [0; 16];
		assert_eq!(reader.read(&mut buf).unwrap(), 4);
		assert_eq!(&buf[..4], b"abcd");

		let writer = {
			let progress = Arc::clone(&progress);
			let path = path.clone();
			thread::spawn(move || {
				thread::sleep(Duration::from_millis(50));
				file.write_all(b"gh").unwrap();
				progress.advance(&path, 8, 3.0);
				thread::sleep(Duration::from_millis(50));
				// Renaming a finished download keeps the open file readable.
				fs_rename(&path);
				progress.finish(Ok(()));
			})
		};
		let mut rest = Vec::new();
		reader.read_to_end(&mut rest).unwrap();
		writer.join().unwrap();
		assert_eq!(rest, b"efgh");
		assert_eq!(progress.buffered(), None, "the download ended");

		assert_eq!(reader.seek(SeekFrom::Start(2)).unwrap(), 2);
		assert_eq!(reader.seek(SeekFrom::Current(1)).unwrap(), 3);
		assert!(reader.seek(SeekFrom::End(0)).is_err());
		let mut tail = Vec::new();
		reader.read_to_end(&mut tail).unwrap();
		assert_eq!(tail, b"defgh");
	}

	fn fs_rename(path: &Path) {
		std::fs::rename(path, path.with_extension("m4a")).unwrap();
	}

	#[test]
	fn waiting_reads_fail_with_the_download_or_once_cancelled() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("track.part");
		File::create(&path).unwrap();
		let progress = Arc::new(StreamProgress::default());
		progress.advance(&path, 0, 0.0);

		let cancelled = Arc::new(AtomicBool::new(false));
		let mut reader = GrowingFile::open(&path, Arc::clone(&progress), Arc::clone(&cancelled)).unwrap();
		let waiting = thread::spawn(move || reader.read(&mut [0; 4]));
		thread::sleep(Duration::from_millis(30));
		cancelled.store(true, Ordering::Relaxed);
		assert!(waiting.join().unwrap().is_err());

		let mut reader = GrowingFile::open(&path, Arc::clone(&progress), Arc::new(AtomicBool::new(false))).unwrap();
		let waiting = thread::spawn(move || reader.read(&mut [0; 4]));
		thread::sleep(Duration::from_millis(30));
		progress.finish(Err("offline".to_owned()));
		assert_eq!(waiting.join().unwrap().unwrap_err().to_string(), "offline");
	}

	/// A decoder fed from a download that is still running plays all of it.
	#[test]
	fn the_decoder_plays_a_download_while_it_grows() {
		let dir = tempfile::tempdir().unwrap();
		let complete = dir.path().join("tone.wav");
		crate::audio::metadata::tests::write_test_wav(&complete, 0.5);
		let bytes = std::fs::read(&complete).unwrap();
		let path = dir.path().join("tone.part");
		let mut file = File::create(&path).unwrap();
		let progress = Arc::new(StreamProgress::default());
		let half = bytes.len() / 2;
		file.write_all(&bytes[..half]).unwrap();
		progress.advance(&path, half as u64, 0.25);

		let reader = GrowingFile::open(&path, Arc::clone(&progress), Arc::new(AtomicBool::new(false))).unwrap();
		let decoder = rodio::Decoder::builder().with_data(reader).build().unwrap();
		let writer = {
			let progress = Arc::clone(&progress);
			thread::spawn(move || {
				thread::sleep(Duration::from_millis(50));
				file.write_all(&bytes[half..]).unwrap();
				progress.advance(&path, bytes.len() as u64, 0.5);
				progress.finish(Ok(()));
			})
		};
		let samples = decoder.count();
		writer.join().unwrap();
		let expected = rodio::Decoder::try_from(File::open(&complete).unwrap())
			.unwrap()
			.count();
		assert_eq!(samples, expected);
	}

	/// Plays `source` from a live service while `streams` download it: decodes it once 20 seconds
	/// are there, seeks forward, and plays the rest to the end of the complete download.
	fn play_growing_download(streams: Arc<dyn StreamFetcher>, source: AudioSource) {
		use rodio::Source;

		let progress = Arc::new(StreamProgress::default());
		let cancelled = Arc::new(AtomicBool::new(false));
		let download = {
			let (progress, cancelled) = (Arc::clone(&progress), Arc::clone(&cancelled));
			thread::spawn(move || {
				let result = streams.fetch(&source, &progress, &cancelled);
				progress.finish(result.clone().map(drop));
				result
			})
		};
		let deadline = std::time::Instant::now() + Duration::from_secs(30);
		let file = loop {
			match progress.buffered() {
				Some((file, seconds)) if seconds >= Duration::from_secs(20) => break file,
				_ if download.is_finished() => panic!("the download ended before 20 s: {:?}", download.join().unwrap()),
				_ if std::time::Instant::now() > deadline => panic!("nothing was downloaded"),
				_ => thread::sleep(Duration::from_millis(20)),
			}
		};
		let reader = GrowingFile::open(&file, Arc::clone(&progress), Arc::clone(&cancelled)).unwrap();
		let mut decoder = rodio::Decoder::builder().with_data(reader).build().unwrap();
		assert!(decoder.by_ref().take(44_100).count() > 0);
		decoder.try_seek(Duration::from_secs(15)).unwrap();
		assert!(decoder.by_ref().take(44_100).count() > 0);
		let path = download.join().unwrap().unwrap();
		assert!(path.is_file());
		// The rest plays to the end of the complete download.
		assert!(decoder.count() > 44_100);
	}

	/// Run with `cargo test -- --ignored soundcloud_growing` to play a SoundCloud track from the
	/// live service while it downloads.
	#[test]
	#[ignore = "sends requests to soundcloud.com"]
	fn soundcloud_growing_download_decodes_and_seeks_forward() {
		let dir = tempfile::tempdir().unwrap();
		let streams = Arc::new(crate::online::SoundCloudStreams::new(dir.path().to_owned()));
		play_growing_download(streams, AudioSource::SoundCloud(293));
	}

	/// Run with `cargo test -- --ignored youtube_growing` to play the audio of a YouTube video,
	/// found by the installed yt-dlp, while it downloads. The video is an hour long, because the
	/// few ranges of a short one arrive together and end the download before it can be played.
	#[test]
	#[ignore = "runs yt-dlp, which sends requests to youtube.com"]
	fn youtube_growing_download_decodes_and_seeks_forward() {
		let dir = tempfile::tempdir().unwrap();
		let streams = Arc::new(crate::online::YouTubeStreams::new(dir.path().to_owned()));
		play_growing_download(streams, AudioSource::YouTube("C5dOIYD7TeU".to_owned()));
	}
}
