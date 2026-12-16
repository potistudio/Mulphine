//! Audio playback on a dedicated worker thread.
//!
//! `rodio::MixerDeviceSink` is not `Send`, so the worker thread creates and owns it for its whole
//! lifetime. The rest of the application talks to the worker through an [`AudioEngine`] handle,
//! which sends [`AudioCommand`]s over a channel and reads the latest [`AudioSnapshot`].
//!
//! Streamed tracks ([`AudioSource::SoundCloud`], [`AudioSource::YouTube`]) are downloaded to a
//! local file by a [`StreamFetcher`] on a thread of their own, so commands keep working meanwhile.
//! They start playing once a few seconds of them are downloaded, and pause whenever playback
//! catches up with the download; the snapshot reports [`AudioSnapshot::is_buffering`] while they
//! wait.

use std::fs::File;
use std::io::BufReader;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lofty::config::ParseOptions;
use lofty::file::AudioFile;
use lofty::probe::Probe;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};

use super::stream::{GrowingFile, StreamFetcher, StreamProgress};
use crate::domain::TrackId;

/// How often the worker refreshes the snapshot when no command arrives.
const TICK_INTERVAL: Duration = Duration::from_millis(50);
/// Audio of a stream downloaded ahead of the playback position before it plays.
const STREAM_AHEAD: Duration = Duration::from_secs(6);
/// A playing stream waits for its download once less than this is downloaded ahead of it.
const STREAM_LOW: Duration = Duration::from_secs(2);

/// Where the audio of a loaded track comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioSource {
	/// An audio file on this computer.
	File(PathBuf),
	/// A SoundCloud track, by SoundCloud's id. It is downloaded by the engine's [`StreamFetcher`].
	SoundCloud(u64),
	/// The audio of a YouTube video, by YouTube's id. It is downloaded like a SoundCloud track.
	YouTube(String),
}

/// A request for the audio worker.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioCommand {
	/// Stops the current track and loads `source`.
	///
	/// The track starts at `start_pos` (the beginning when `None`) and stays paused there when
	/// `paused` is `true`. `duration` is the length known from the library; the container headers
	/// are only probed when it is `None` or zero.
	LoadAndPlay {
		source: AudioSource,
		track_id: TrackId,
		paused: bool,
		start_pos: Option<Duration>,
		duration: Option<Duration>,
	},
	/// Starts downloading a stream that will probably be loaded next, so that it starts at once.
	/// A later [`AudioCommand::LoadAndPlay`] of it takes the download over. Replaces the previous
	/// prefetch; files are ignored. Waits while the loaded stream is still downloading.
	Prefetch(AudioSource),
	/// Resumes playback of the loaded track (restarting it if it already finished).
	Play,
	/// Pauses playback.
	Pause,
	/// Stops playback and unloads the track.
	Stop,
	/// Moves the playback position of the loaded track.
	Seek(Duration),
	/// Sets the volume. Values are clamped to `0.0..=1.0`; non-finite values are ignored.
	SetVolume(f32),
	/// Mutes or unmutes without forgetting the volume.
	SetMuted(bool),
	/// Terminates the worker thread.
	Shutdown,
}

impl AudioCommand {
	/// Builds a [`AudioCommand::LoadAndPlay`] of a file that starts playing from the beginning.
	pub fn load(path: PathBuf, track_id: TrackId) -> Self {
		Self::LoadAndPlay {
			source: AudioSource::File(path),
			track_id,
			paused: false,
			start_pos: None,
			duration: None,
		}
	}
}

/// Emitted once when a loaded track stops for good: it played to its end, or it failed to load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackFinished {
	pub track_id: TrackId,
	/// Identifies the load that finished. Every `LoadAndPlay` gets a new, increasing id, so
	/// consumers can process each event exactly once by remembering the last id they handled.
	pub playback_id: u64,
	/// `true` when the track could not be loaded (the worker then has no track loaded).
	pub failed: bool,
}

/// Point-in-time view of the player state.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioSnapshot {
	/// A track is loaded and not paused.
	pub is_playing: bool,
	/// A track is loaded and paused.
	pub is_paused: bool,
	/// The loaded track is a stream that is still being downloaded. It plays (unless paused) once
	/// the download finishes.
	pub is_buffering: bool,
	pub position_secs: f64,
	/// Duration reported by the decoder, if known.
	pub duration_secs: Option<f64>,
	pub current_track_id: Option<TrackId>,
	/// The most recent natural end or load failure of a track (see [`TrackFinished::playback_id`]).
	pub finished_track_event: Option<TrackFinished>,
	pub last_error: Option<String>,
	/// `false` when no audio output device could be opened.
	pub audio_available: bool,
	pub volume: f32,
	pub muted: bool,
}

impl Default for AudioSnapshot {
	fn default() -> Self {
		Self {
			is_playing: false,
			is_paused: false,
			is_buffering: false,
			position_secs: 0.0,
			duration_secs: None,
			current_track_id: None,
			finished_track_event: None,
			last_error: None,
			audio_available: false,
			volume: 1.0,
			muted: false,
		}
	}
}

/// Anything that can execute [`AudioCommand`]s. Lets application state be tested without audio hardware.
pub trait AudioBackend: Send + Sync {
	/// Queues a command. Never blocks on playback and never panics.
	fn send(&self, command: AudioCommand);
	/// Returns the latest player state.
	fn snapshot(&self) -> AudioSnapshot;
}

/// Backend that ignores every command. Used for tests and headless operation.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullAudioBackend;

impl AudioBackend for NullAudioBackend {
	fn send(&self, _command: AudioCommand) {}

	fn snapshot(&self) -> AudioSnapshot {
		AudioSnapshot::default()
	}
}

/// Shared part of every [`AudioEngine`] clone. Dropping the last clone stops the worker.
struct EngineShared {
	commands: Sender<AudioCommand>,
	snapshot: Arc<Mutex<AudioSnapshot>>,
	worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for EngineShared {
	fn drop(&mut self) {
		// The worker may already be gone; a failed send is fine.
		let _ = self.commands.send(AudioCommand::Shutdown);
		let worker = self.worker.get_mut().unwrap_or_else(PoisonError::into_inner).take();
		if let Some(handle) = worker {
			let _ = handle.join();
		}
	}
}

/// Cheaply clonable handle to the audio worker thread.
#[derive(Clone)]
pub struct AudioEngine {
	shared: Arc<EngineShared>,
}

impl std::fmt::Debug for AudioEngine {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("AudioEngine")
			.field("snapshot", &self.snapshot())
			.finish()
	}
}

impl AudioEngine {
	/// Starts the worker thread and opens the default output device.
	///
	/// When no device is available (or the thread cannot be spawned) the engine still works:
	/// commands are accepted, `audio_available` is `false`, and `last_error` explains why.
	/// Streamed tracks fail to load; see [`Self::with_streams`].
	pub fn new() -> Self {
		Self::spawn(true, None)
	}

	/// Like [`Self::new`], with `fetcher` downloading streamed tracks.
	pub fn with_streams(fetcher: Arc<dyn StreamFetcher>) -> Self {
		Self::spawn(true, Some(fetcher))
	}

	/// Starts an engine that never opens an output device. Useful for tests and CI.
	pub fn new_headless() -> Self {
		Self::spawn(false, None)
	}

	/// Like [`Self::new_headless`], with `fetcher` downloading streamed tracks.
	pub fn headless_with_streams(fetcher: Arc<dyn StreamFetcher>) -> Self {
		Self::spawn(false, Some(fetcher))
	}

	fn spawn(open_device: bool, fetcher: Option<Arc<dyn StreamFetcher>>) -> Self {
		let (commands, receiver) = mpsc::channel();
		let snapshot = Arc::new(Mutex::new(AudioSnapshot::default()));
		let worker_snapshot = Arc::clone(&snapshot);
		let worker = thread::Builder::new()
			.name("mulphine-audio".to_owned())
			.spawn(move || Worker::new(open_device, worker_snapshot, fetcher).run(receiver));
		let worker = match worker {
			Ok(handle) => Some(handle),
			Err(err) => {
				lock(&snapshot).last_error = Some(format!("オーディオ再生を初期化できませんでした: {err}"));
				None
			}
		};
		Self {
			shared: Arc::new(EngineShared {
				commands,
				snapshot,
				worker: Mutex::new(worker),
			}),
		}
	}
}

impl Default for AudioEngine {
	fn default() -> Self {
		Self::new()
	}
}

impl AudioBackend for AudioEngine {
	fn send(&self, command: AudioCommand) {
		// Fails only after the worker exited, in which case there is nothing left to control.
		let _ = self.shared.commands.send(command);
	}

	fn snapshot(&self) -> AudioSnapshot {
		lock(&self.shared.snapshot).clone()
	}
}

/// Locks a mutex, recovering the data if another thread panicked while holding it.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Removes commands from `batch` whose effect is fully overridden by a later command.
///
/// - Everything after a [`AudioCommand::Shutdown`] is dropped (the shutdown itself is kept).
/// - Transport commands (`LoadAndPlay`, `Play`, `Pause`, `Stop`, `Seek`) before the last
///   `LoadAndPlay` are dropped, because that load replaces the track they act on.
/// - Only the last `SetVolume`, the last `SetMuted`, and the last `Prefetch` are kept.
/// - A `Seek` followed by another `Seek` (with only volume changes in between) is dropped.
///
/// The relative order of the remaining commands is preserved.
pub fn coalesce_commands(mut batch: Vec<AudioCommand>) -> Vec<AudioCommand> {
	if let Some(index) = batch.iter().position(|c| matches!(c, AudioCommand::Shutdown)) {
		batch.truncate(index + 1);
	}
	let is_volume = |c: &AudioCommand| matches!(c, AudioCommand::SetVolume(_) | AudioCommand::SetMuted(_));
	let last_load = batch
		.iter()
		.rposition(|c| matches!(c, AudioCommand::LoadAndPlay { .. }));
	let last_volume = batch.iter().rposition(|c| matches!(c, AudioCommand::SetVolume(_)));
	let last_muted = batch.iter().rposition(|c| matches!(c, AudioCommand::SetMuted(_)));
	let last_prefetch = batch.iter().rposition(|c| matches!(c, AudioCommand::Prefetch(_)));
	let mut keep = vec![true; batch.len()];
	for (index, command) in batch.iter().enumerate() {
		keep[index] = match command {
			AudioCommand::SetVolume(_) => Some(index) == last_volume,
			AudioCommand::SetMuted(_) => Some(index) == last_muted,
			AudioCommand::Prefetch(_) => Some(index) == last_prefetch,
			AudioCommand::Shutdown => true,
			AudioCommand::Seek(_) if last_load.is_none_or(|load| index > load) => !batch[index + 1..]
				.iter()
				.find(|c| !is_volume(c))
				.is_some_and(|c| matches!(c, AudioCommand::Seek(_))),
			_ => last_load.is_none_or(|load| index >= load),
		};
	}
	batch
		.into_iter()
		.zip(keep)
		.filter_map(|(command, keep)| keep.then_some(command))
		.collect()
}

/// The output device. It must stay alive on the worker thread while players are connected to it.
struct Output {
	sink: MixerDeviceSink,
}

/// The download of a streamed track, running on a thread of its own.
struct Fetch {
	result: Receiver<Result<PathBuf, String>>,
	/// The part downloaded so far, which can be played already.
	progress: Arc<StreamProgress>,
	/// Where playback starts once enough is downloaded.
	start: Duration,
	cancelled: Arc<AtomicBool>,
}

impl Drop for Fetch {
	/// Tells the download to stop: its track was replaced or the worker stopped.
	fn drop(&mut self) {
		self.cancelled.store(true, Ordering::Relaxed);
	}
}

/// A prefetched stream ([`AudioCommand::Prefetch`]) when its track is loaded.
enum Prefetched {
	/// Nothing was prefetched for it, or the prefetch failed.
	Missing,
	/// The download still runs.
	Pending(Fetch),
	/// The download finished, in this file.
	Done(PathBuf),
}

/// The track currently loaded in the worker.
struct Loaded {
	/// Where the audio comes from. A stream becomes its downloaded file once it is ready, so that
	/// a reload does not download it again.
	source: AudioSource,
	track_id: TrackId,
	playback_id: u64,
	duration: Option<Duration>,
	/// Present while audio output is available. A fresh player is created for every load so that
	/// `get_pos()` restarts at zero (it keeps growing after the end of a reused player).
	sink: Option<Player>,
	/// Present while a stream is being downloaded. There is no sink until enough of it is there.
	fetch: Option<Fetch>,
	/// The sink reads a download that was not complete when it opened. Such a sink cannot seek
	/// backward, so seeks open a new one.
	growing: bool,
	/// The sink is held paused until more of its download arrives.
	stalled: bool,
	paused: bool,
	finished: bool,
}

/// Parameters of [`Worker::load`].
struct LoadRequest {
	source: AudioSource,
	track_id: TrackId,
	start: Duration,
	paused: bool,
	duration: Option<Duration>,
}

/// State owned by the worker thread.
struct Worker {
	output: Option<Output>,
	fetcher: Option<Arc<dyn StreamFetcher>>,
	/// The stream downloaded ahead of its load ([`AudioCommand::Prefetch`]).
	prefetch: Option<(AudioSource, Fetch)>,
	/// A prefetch that waits for the loaded stream to finish downloading, so that it does not slow
	/// that download down.
	deferred_prefetch: Option<AudioSource>,
	loaded: Option<Loaded>,
	next_playback_id: u64,
	volume: f32,
	muted: bool,
	finished_event: Option<TrackFinished>,
	last_error: Option<String>,
	snapshot: Arc<Mutex<AudioSnapshot>>,
	/// The last value written to `snapshot`, used to skip redundant publishes.
	published: Option<AudioSnapshot>,
}

impl Worker {
	fn new(open_device: bool, snapshot: Arc<Mutex<AudioSnapshot>>, fetcher: Option<Arc<dyn StreamFetcher>>) -> Self {
		let (output, last_error) = if open_device {
			match DeviceSinkBuilder::open_default_sink() {
				Ok(mut sink) => {
					// The worker drops the device on shutdown on purpose; the drop message is noise.
					sink.log_on_drop(false);
					(Some(Output { sink }), None)
				}
				Err(err) => (None, Some(format!("オーディオ出力デバイスを開けませんでした: {err}"))),
			}
		} else {
			(None, Some("オーディオ出力が無効です".to_owned()))
		};
		Self {
			output,
			fetcher,
			prefetch: None,
			deferred_prefetch: None,
			loaded: None,
			next_playback_id: 1,
			volume: 1.0,
			muted: false,
			finished_event: None,
			last_error,
			snapshot,
			published: None,
		}
	}

	fn run(mut self, commands: Receiver<AudioCommand>) {
		self.publish();
		loop {
			let mut batch = Vec::new();
			let mut disconnected = false;
			match commands.recv_timeout(TICK_INTERVAL) {
				Ok(command) => batch.push(command),
				Err(RecvTimeoutError::Timeout) => {}
				Err(RecvTimeoutError::Disconnected) => disconnected = true,
			}
			// Drain the burst that queued up meanwhile so that rapid seeks, volume drags, and track
			// skips are applied once instead of one tick at a time.
			while !batch.is_empty() {
				match commands.try_recv() {
					Ok(command) => batch.push(command),
					Err(TryRecvError::Empty) => break,
					Err(TryRecvError::Disconnected) => {
						disconnected = true;
						break;
					}
				}
			}
			let batch = coalesce_commands(batch);
			let shutdown = batch.iter().any(|c| matches!(c, AudioCommand::Shutdown));
			// Without a command and without audible playback nothing can change, so idle ticks skip
			// rebuilding (and cloning the error of) the snapshot.
			if batch.is_empty() && !disconnected && !self.is_advancing() {
				continue;
			}

			let step = catch_unwind(AssertUnwindSafe(|| {
				for command in batch {
					self.handle(command);
				}
				self.poll_fetch();
				self.detect_end();
				self.publish();
			}));
			if step.is_err() {
				self.recover_from_panic();
			}
			if shutdown || disconnected {
				break;
			}
		}
		if let Some(sink) = self.loaded.as_ref().and_then(|l| l.sink.as_ref()) {
			sink.stop();
		}
	}

	/// Drops the audio output after an unexpected panic so the UI learns about it instead of freezing.
	fn recover_from_panic(&mut self) {
		let loaded = self.loaded.take();
		let output = self.output.take();
		// Dropping the sink or stream may panic again; contain it as well.
		let _ = catch_unwind(AssertUnwindSafe(move || {
			drop(loaded);
			drop(output);
		}));
		self.finished_event = None;
		self.last_error = Some("音声エンジンで予期しないエラーが発生したため、再生を停止しました".to_owned());
		self.publish();
	}

	/// `true` while a loaded track plays or downloads, so its position, its end, or its download
	/// changes without any command.
	fn is_advancing(&self) -> bool {
		self.loaded
			.as_ref()
			.is_some_and(|l| l.fetch.is_some() || (l.sink.is_some() && !l.paused && !l.finished))
	}

	fn effective_volume(&self) -> f32 {
		if self.muted { 0.0 } else { self.volume }
	}

	fn handle(&mut self, command: AudioCommand) {
		match command {
			AudioCommand::LoadAndPlay {
				source,
				track_id,
				paused,
				start_pos,
				duration,
			} => self.load(LoadRequest {
				source,
				track_id,
				start: start_pos.unwrap_or_default(),
				paused,
				duration: duration.filter(|d| !d.is_zero()),
			}),
			AudioCommand::Prefetch(source) => self.prefetch(source),
			AudioCommand::Play => self.play(),
			AudioCommand::Pause => {
				if let Some(loaded) = self.loaded.as_mut() {
					// A stale end-of-track event must not override the user's pause.
					self.finished_event = None;
					// Also remembered for a finished track, so a later seek reloads it paused.
					loaded.paused = true;
					if !loaded.finished
						&& let Some(sink) = &loaded.sink
					{
						sink.pause();
					}
				}
			}
			AudioCommand::Stop => {
				// Nothing is loaded afterwards, so a pending end-of-track event no longer applies.
				self.finished_event = None;
				if let Some(sink) = self.loaded.take().and_then(|l| l.sink) {
					sink.stop();
				}
			}
			AudioCommand::Seek(position) => self.seek(position),
			AudioCommand::SetVolume(volume) => {
				if volume.is_finite() {
					self.volume = volume.clamp(0.0, 1.0);
					self.apply_volume();
				}
			}
			AudioCommand::SetMuted(muted) => {
				self.muted = muted;
				self.apply_volume();
			}
			// Handled by the run loop.
			AudioCommand::Shutdown => {}
		}
	}

	fn apply_volume(&self) {
		if let Some(sink) = self.loaded.as_ref().and_then(|l| l.sink.as_ref()) {
			sink.set_volume(self.effective_volume());
		}
	}

	fn play(&mut self) {
		let Some(loaded) = self.loaded.as_mut() else {
			return;
		};
		self.finished_event = None;
		if loaded.finished {
			// The sink is empty after the end of the track: reload it from the start.
			let request = LoadRequest {
				source: loaded.source.clone(),
				track_id: loaded.track_id,
				start: Duration::ZERO,
				paused: false,
				duration: loaded.duration,
			};
			self.load(request);
			return;
		}
		loaded.paused = false;
		if let Some(sink) = &loaded.sink
			&& !loaded.stalled
		{
			sink.play();
		}
	}

	fn seek(&mut self, position: Duration) {
		let Some(loaded) = self.loaded.as_mut() else {
			return;
		};
		// A stale end-of-track event must not override the user's seek.
		self.finished_event = None;
		let position = loaded.duration.map_or(position, |d| position.min(d));
		if let Some(fetch) = loaded.fetch.as_mut() {
			// Playback starts there once enough is downloaded.
			fetch.start = position;
			if let Some(sink) = loaded.sink.take() {
				sink.stop();
			}
			loaded.growing = false;
			loaded.stalled = false;
			return;
		}
		if loaded.finished {
			// Nothing is left in the sink to seek in, so reload it there, keeping the paused state.
			let request = LoadRequest {
				source: loaded.source.clone(),
				track_id: loaded.track_id,
				start: position,
				paused: loaded.paused,
				duration: loaded.duration,
			};
			self.load(request);
			return;
		}
		if loaded.growing
			&& let AudioSource::File(path) = &loaded.source
		{
			// The download is complete by now: play the whole file from there.
			let (path, paused) = (path.clone(), loaded.paused);
			match self.open_player(&path, position, paused) {
				Ok(sink) => {
					if let Some(loaded) = self.loaded.as_mut() {
						if let Some(old) = std::mem::replace(&mut loaded.sink, sink) {
							old.stop();
						}
						loaded.growing = false;
					}
				}
				Err(message) => self.last_error = Some(message),
			}
			return;
		}
		if let Some(sink) = &loaded.sink
			&& let Err(err) = sink.try_seek(position)
		{
			self.last_error = Some(format!("シークできませんでした: {err}"));
		}
	}

	/// Replaces the loaded track. Failures are reported through `last_error` and a failed
	/// [`TrackFinished`] event, never by panicking.
	fn load(&mut self, request: LoadRequest) {
		let LoadRequest {
			source,
			track_id,
			start,
			paused,
			duration,
		} = request;
		if let Some(sink) = self.loaded.take().and_then(|l| l.sink) {
			sink.stop();
		}
		self.finished_event = None;
		self.deferred_prefetch = None;
		let playback_id = self.next_playback_id;
		self.next_playback_id = self.next_playback_id.saturating_add(1);

		let path = match source {
			AudioSource::File(path) => path,
			stream => {
				let fetch = match self.take_prefetch(&stream) {
					Prefetched::Done(path) => Err(path),
					Prefetched::Pending(mut fetch) => {
						fetch.start = start;
						Ok(Ok(fetch))
					}
					Prefetched::Missing => Ok(self.start_fetch(&stream, start)),
				};
				// A finished prefetch is played like a file.
				let fetch = match fetch {
					Ok(fetch) => fetch,
					Err(path) => {
						self.load_file(path, track_id, playback_id, start, paused, duration);
						return;
					}
				};
				match fetch {
					Ok(fetch) => {
						self.loaded = Some(Loaded {
							source: stream,
							track_id,
							playback_id,
							duration,
							sink: None,
							fetch: Some(fetch),
							growing: false,
							stalled: false,
							paused,
							finished: false,
						});
					}
					Err(message) => self.fail_load(track_id, playback_id, message),
				}
				return;
			}
		};
		self.load_file(path, track_id, playback_id, start, paused, duration);
	}

	/// Loads the file `path` as playback `playback_id` of `track_id`.
	fn load_file(
		&mut self,
		path: PathBuf,
		track_id: TrackId,
		playback_id: u64,
		start: Duration,
		paused: bool,
		duration: Option<Duration>,
	) {
		match self.open_player(&path, start, paused) {
			Ok(sink) => {
				self.loaded = Some(Loaded {
					duration: duration.or_else(|| probe_duration(&path)),
					source: AudioSource::File(path),
					track_id,
					playback_id,
					sink,
					fetch: None,
					growing: false,
					stalled: false,
					paused,
					finished: false,
				});
			}
			Err(message) => self.fail_load(track_id, playback_id, message),
		}
	}

	/// Reports a load that failed: nothing is loaded afterwards.
	fn fail_load(&mut self, track_id: TrackId, playback_id: u64, message: String) {
		self.loaded = None;
		self.last_error = Some(message);
		self.finished_event = Some(TrackFinished {
			track_id,
			playback_id,
			failed: true,
		});
	}

	/// Starts downloading `source` ahead of its load, unless it is loaded or prefetched already.
	fn prefetch(&mut self, source: AudioSource) {
		if matches!(source, AudioSource::File(_))
			|| self
				.prefetch
				.as_ref()
				.is_some_and(|(prefetched, _)| *prefetched == source)
			|| self
				.loaded
				.as_ref()
				.is_some_and(|l| l.source == source && l.fetch.is_some())
		{
			return;
		}
		if self.loaded.as_ref().is_some_and(|l| l.fetch.is_some()) {
			self.deferred_prefetch = Some(source);
			return;
		}
		// Replacing an earlier prefetch cancels it.
		self.prefetch = self
			.start_fetch(&source, Duration::ZERO)
			.ok()
			.map(|fetch| (source, fetch));
	}

	/// The prefetch of `source`, if there is one. A prefetch of another stream is kept.
	fn take_prefetch(&mut self, source: &AudioSource) -> Prefetched {
		let fetch = match self.prefetch.take() {
			Some((prefetched, fetch)) if prefetched == *source => fetch,
			other => {
				self.prefetch = other;
				return Prefetched::Missing;
			}
		};
		match fetch.result.try_recv() {
			Ok(Ok(path)) => Prefetched::Done(path),
			Err(TryRecvError::Empty) => Prefetched::Pending(fetch),
			// It may have failed for a reason that is gone by now, so it is tried again.
			Ok(Err(_)) | Err(TryRecvError::Disconnected) => Prefetched::Missing,
		}
	}

	/// Starts downloading a stream on a thread of its own.
	fn start_fetch(&self, source: &AudioSource, start: Duration) -> Result<Fetch, String> {
		let fetcher = self
			.fetcher
			.clone()
			.ok_or_else(|| "この曲はストリーミング再生に対応していません".to_owned())?;
		let (sender, result) = mpsc::channel();
		let progress = Arc::new(StreamProgress::default());
		let cancelled = Arc::new(AtomicBool::new(false));
		let (thread_progress, thread_cancelled) = (Arc::clone(&progress), Arc::clone(&cancelled));
		let thread_source = source.clone();
		thread::Builder::new()
			.name("mulphine-stream".to_owned())
			.spawn(move || {
				let result = catch_unwind(AssertUnwindSafe(|| {
					fetcher.fetch(&thread_source, &thread_progress, &thread_cancelled)
				}))
				.unwrap_or_else(|_| Err("曲をダウンロードできませんでした".to_owned()));
				// The worker learns the result before a player reading the download sees its end, so
				// that a failure is not taken for the end of the track. The worker may have moved
				// on; then nobody waits for the result.
				let _ = sender.send(result.clone());
				thread_progress.finish(result.map(drop));
			})
			.map_err(|err| format!("曲のダウンロードを開始できませんでした: {err}"))?;
		Ok(Fetch {
			result,
			progress,
			start,
			cancelled,
		})
	}

	/// Follows the download of the loaded stream: starts playing it once enough is there, holds it
	/// while playback catches up with the download, and reports its failure.
	fn poll_fetch(&mut self) {
		let Some(fetch) = self.loaded.as_ref().and_then(|l| l.fetch.as_ref()) else {
			return;
		};
		match fetch.result.try_recv() {
			Ok(Ok(path)) => self.finish_fetch(path),
			Ok(Err(message)) => self.fail_fetch(message),
			Err(TryRecvError::Disconnected) => self.fail_fetch("曲をダウンロードできませんでした".to_owned()),
			Err(TryRecvError::Empty) => self.follow_download(),
		}
	}

	fn fail_fetch(&mut self, message: String) {
		if let Some(loaded) = self.loaded.take() {
			if let Some(sink) = loaded.sink {
				sink.stop();
			}
			self.fail_load(loaded.track_id, loaded.playback_id, message);
		}
	}

	/// The loaded stream is downloaded to `path`.
	fn finish_fetch(&mut self, path: PathBuf) {
		let Some(loaded) = self.loaded.as_mut() else {
			return;
		};
		let Some(fetch) = loaded.fetch.take() else {
			return;
		};
		if loaded.duration.is_none() {
			loaded.duration = probe_duration(&path);
		}
		loaded.source = AudioSource::File(path.clone());
		if let Some(sink) = &loaded.sink {
			// It already plays the download, which now runs to the end.
			if std::mem::take(&mut loaded.stalled) && !loaded.paused {
				sink.play();
			}
		} else {
			let paused = loaded.paused;
			match self.open_player(&path, fetch.start, paused) {
				Ok(sink) => {
					if let Some(loaded) = self.loaded.as_mut() {
						loaded.sink = sink;
					}
				}
				Err(message) => self.fail_fetch(message),
			}
		}
		drop(fetch);
		if let Some(source) = self.deferred_prefetch.take() {
			self.prefetch(source);
		}
	}

	/// Starts or holds the loaded stream depending on how much of it is downloaded.
	fn follow_download(&mut self) {
		if self.output.is_none() {
			// Nothing would play the download; it is opened once complete.
			return;
		}
		let Some(loaded) = self.loaded.as_mut() else {
			return;
		};
		let Some(fetch) = loaded.fetch.as_ref() else {
			return;
		};
		let Some((file, buffered)) = fetch.progress.buffered() else {
			return;
		};
		let duration = loaded.duration;
		// Close to the end, the rest arrives with the end of the download.
		let ahead = move |position: Duration| {
			let wanted = position.saturating_add(STREAM_AHEAD);
			duration.map_or(wanted, |d| wanted.min(d)) <= buffered
		};
		match &loaded.sink {
			None => {
				if !ahead(fetch.start) {
					return;
				}
				let (start, paused) = (fetch.start, loaded.paused);
				let reader = GrowingFile::open(&file, Arc::clone(&fetch.progress), Arc::clone(&fetch.cancelled));
				let decoder = reader.map_err(|err| err.to_string()).and_then(|reader| {
					Decoder::builder()
						.with_data(reader)
						.build()
						.map_err(|err| err.to_string())
				});
				// Without a decodable start, the track plays once the download is complete.
				let Ok(decoder) = decoder else {
					return;
				};
				let sink = self.start_player(decoder, start, paused);
				if let Some(loaded) = self.loaded.as_mut() {
					loaded.sink = sink;
					loaded.growing = true;
				}
			}
			Some(sink) => {
				let position = sink.get_pos();
				if !loaded.stalled && buffered < position.saturating_add(STREAM_LOW) {
					loaded.stalled = true;
					sink.pause();
				} else if loaded.stalled && ahead(position) {
					loaded.stalled = false;
					if !loaded.paused {
						sink.play();
					}
				}
			}
		}
	}

	/// Opens `path` in a new player that starts at `start`, paused when `paused`. There is no
	/// player without audio output.
	fn open_player(&mut self, path: &Path, start: Duration, paused: bool) -> Result<Option<Player>, String> {
		let source = open_source(path)?;
		Ok(self.start_player(source, start, paused))
	}

	/// Plays `source` in a new player that starts at `start`, paused when `paused`. There is no
	/// player without audio output.
	fn start_player(&mut self, source: impl Source + Send + 'static, start: Duration, paused: bool) -> Option<Player> {
		let sink = self
			.output
			.as_ref()
			.map(|output| Player::connect_new(output.sink.mixer()));
		if let Some(sink) = &sink {
			sink.set_volume(self.effective_volume());
			// Appending while paused and seeking before `play` keeps the start silent.
			sink.pause();
			sink.append(source);
			self.last_error = None;
			if !start.is_zero()
				&& let Err(err) = sink.try_seek(start)
			{
				self.last_error = Some(format!("シークできませんでした: {err}"));
			}
			if !paused {
				sink.play();
			}
		}
		sink
	}

	/// Marks the loaded track as finished, exactly once, when its sink runs dry.
	fn detect_end(&mut self) {
		let Some(loaded) = self.loaded.as_mut() else {
			return;
		};
		let ended = loaded.sink.as_ref().is_some_and(Player::empty);
		if ended && !loaded.paused && !loaded.finished {
			loaded.finished = true;
			self.finished_event = Some(TrackFinished {
				track_id: loaded.track_id,
				playback_id: loaded.playback_id,
				failed: false,
			});
		}
	}

	/// Builds the snapshot of the current state.
	fn current_snapshot(&self) -> AudioSnapshot {
		let loaded = self.loaded.as_ref();
		let duration_secs = loaded.and_then(|l| l.duration).map(|d| d.as_secs_f64());
		let position_secs = match loaded {
			Some(l) if l.finished => duration_secs.unwrap_or(0.0),
			Some(Loaded {
				fetch: Some(fetch),
				sink: None,
				..
			}) => fetch.start.as_secs_f64(),
			Some(l) => {
				let pos = l.sink.as_ref().map_or(0.0, |s| s.get_pos().as_secs_f64());
				duration_secs.map_or(pos, |d| pos.min(d))
			}
			None => 0.0,
		};
		AudioSnapshot {
			is_playing: loaded.is_some_and(|l| l.sink.is_some() && !l.paused && !l.finished),
			is_paused: loaded.is_some_and(|l| l.paused && !l.finished),
			is_buffering: loaded.is_some_and(|l| l.fetch.is_some() && (l.sink.is_none() || l.stalled)),
			position_secs,
			duration_secs,
			current_track_id: loaded.map(|l| l.track_id),
			finished_track_event: self.finished_event,
			last_error: self.last_error.clone(),
			audio_available: self.output.is_some(),
			volume: self.volume,
			muted: self.muted,
		}
	}

	/// Writes the snapshot for other threads, unless nothing changed since the last write.
	fn publish(&mut self) {
		let snapshot = self.current_snapshot();
		if self.published.as_ref() == Some(&snapshot) {
			return;
		}
		*lock(&self.snapshot) = snapshot.clone();
		self.published = Some(snapshot);
	}
}

/// Reads the duration from the container headers.
///
/// `Source::total_duration` is not used because the Symphonia decoder does not report it for every
/// container, while the headers are cheap to read.
fn probe_duration(path: &Path) -> Option<Duration> {
	let options = ParseOptions::new().read_tags(false).read_cover_art(false);
	let file = Probe::open(path)
		.ok()?
		.options(options)
		.guess_file_type()
		.ok()?
		.read()
		.ok()?;
	Some(file.properties().duration()).filter(|d| !d.is_zero())
}

/// Opens and decodes an audio file.
fn open_source(path: &Path) -> Result<Decoder<BufReader<File>>, String> {
	let file = File::open(path).map_err(|err| format!("ファイルを開けませんでした（{}）: {err}", path.display()))?;
	// `TryFrom<File>` records the byte length, which the decoder needs to seek backward.
	Decoder::try_from(file).map_err(|err| format!("音声ファイルを読み込めませんでした（{}）: {err}", path.display()))
}

#[cfg(test)]
mod tests {
	use std::time::Instant;

	use super::*;
	use crate::audio::metadata::tests::write_test_wav;

	/// Polls the engine until `condition` holds or a timeout elapses.
	fn wait_for(engine: &AudioEngine, condition: impl Fn(&AudioSnapshot) -> bool) -> AudioSnapshot {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			let snapshot = engine.snapshot();
			if condition(&snapshot) || Instant::now() > deadline {
				return snapshot;
			}
			thread::sleep(Duration::from_millis(10));
		}
	}

	#[test]
	fn headless_engine_reports_unavailable_audio_and_clamps_volume() {
		let engine = AudioEngine::new_headless();
		engine.send(AudioCommand::SetVolume(3.0));
		engine.send(AudioCommand::SetMuted(true));
		let snapshot = wait_for(&engine, |s| s.muted);
		assert!(!snapshot.audio_available);
		assert!(snapshot.last_error.is_some());
		assert!(snapshot.muted);
		assert_eq!(snapshot.volume, 1.0);

		engine.send(AudioCommand::SetVolume(-1.0));
		assert_eq!(wait_for(&engine, |s| s.volume == 0.0).volume, 0.0);

		// Non-finite volumes are ignored, like in `AppState::set_volume`.
		engine.send(AudioCommand::SetVolume(f32::NAN));
		engine.send(AudioCommand::SetMuted(false));
		let snapshot = wait_for(&engine, |s| !s.muted);
		assert_eq!(snapshot.volume, 0.0);
	}

	#[test]
	fn headless_engine_tracks_loaded_track_without_playing() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("tone.wav");
		write_test_wav(&path, 0.2);
		let track_id = TrackId::random();

		let engine = AudioEngine::new_headless();
		engine.send(AudioCommand::load(path, track_id));
		let snapshot = wait_for(&engine, |s| s.current_track_id.is_some());
		assert_eq!(snapshot.current_track_id, Some(track_id));
		assert!(!snapshot.is_playing);
		let duration = snapshot.duration_secs.unwrap_or_default();
		assert!((duration - 0.2).abs() < 0.05, "duration was {duration}");

		engine.send(AudioCommand::Stop);
		assert_eq!(
			wait_for(&engine, |s| s.current_track_id.is_none()).current_track_id,
			None
		);
	}

	#[test]
	fn known_duration_and_paused_start_are_respected() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("tone.wav");
		write_test_wav(&path, 0.2);
		let track_id = TrackId::random();

		let engine = AudioEngine::new_headless();
		engine.send(AudioCommand::LoadAndPlay {
			source: AudioSource::File(path),
			track_id,
			paused: true,
			start_pos: Some(Duration::from_millis(100)),
			duration: Some(Duration::from_secs(7)),
		});
		let snapshot = wait_for(&engine, |s| s.current_track_id.is_some());
		assert_eq!(
			snapshot.duration_secs,
			Some(7.0),
			"the library duration wins over probing"
		);
		assert!(snapshot.is_paused);
		assert!(!snapshot.is_playing);
	}

	#[test]
	fn loading_a_missing_file_reports_an_error_and_a_failed_event() {
		let engine = AudioEngine::new_headless();
		let path = PathBuf::from("this/file/does/not/exist.mp3");
		let track_id = TrackId::random();
		engine.send(AudioCommand::load(path, track_id));
		let snapshot = wait_for(&engine, |s| {
			s.last_error.as_deref().is_some_and(|e| e.contains("exist.mp3"))
		});
		assert!(snapshot.last_error.unwrap().contains("exist.mp3"));
		assert_eq!(snapshot.current_track_id, None);
		let event = snapshot.finished_track_event.expect("a failed load is announced");
		assert!(event.failed);
		assert_eq!(event.track_id, track_id);
	}

	#[test]
	fn stop_clears_the_finished_event_in_the_snapshot() {
		let snapshot = Arc::new(Mutex::new(AudioSnapshot::default()));
		let mut worker = Worker::new(false, Arc::clone(&snapshot), None);
		let track_id = TrackId::random();
		worker.handle(AudioCommand::load(PathBuf::from("missing/track.mp3"), track_id));
		worker.publish();
		let published = lock(&snapshot).clone();
		assert_eq!(
			published.finished_track_event,
			Some(TrackFinished {
				track_id,
				playback_id: 1,
				failed: true,
			})
		);

		worker.handle(AudioCommand::Stop);
		worker.publish();
		let published = lock(&snapshot).clone();
		assert_eq!(
			published.finished_track_event, None,
			"nothing is loaded after a stop, so a pending end event no longer applies"
		);
		assert_eq!(published.current_track_id, None);
		assert!(!published.is_playing && !published.is_paused);
	}

	/// Fetcher that hands out `path` once [`Self::release`] was called, or fails without a path.
	struct FakeFetcher {
		path: Option<PathBuf>,
		released: Mutex<bool>,
		ready: std::sync::Condvar,
		cancelled: Mutex<Vec<bool>>,
		calls: std::sync::atomic::AtomicUsize,
	}

	impl FakeFetcher {
		fn new(path: Option<PathBuf>) -> Arc<Self> {
			Arc::new(Self {
				path,
				released: Mutex::new(false),
				ready: std::sync::Condvar::new(),
				cancelled: Mutex::new(Vec::new()),
				calls: std::sync::atomic::AtomicUsize::new(0),
			})
		}

		fn release(&self) {
			*lock(&self.released) = true;
			self.ready.notify_all();
		}
	}

	impl StreamFetcher for FakeFetcher {
		fn fetch(
			&self,
			source: &AudioSource,
			_progress: &StreamProgress,
			cancelled: &AtomicBool,
		) -> Result<PathBuf, String> {
			assert_eq!(*source, AudioSource::SoundCloud(7));
			self.calls.fetch_add(1, Ordering::Relaxed);
			let released = self
				.ready
				.wait_while(lock(&self.released), |released| !*released)
				.unwrap_or_else(PoisonError::into_inner);
			drop(released);
			lock(&self.cancelled).push(cancelled.load(Ordering::Relaxed));
			self.path.clone().ok_or_else(|| "offline".to_owned())
		}
	}

	fn stream(track_id: TrackId, paused: bool, start_pos: Option<Duration>) -> AudioCommand {
		AudioCommand::LoadAndPlay {
			source: AudioSource::SoundCloud(7),
			track_id,
			paused,
			start_pos,
			duration: None,
		}
	}

	#[test]
	fn streams_buffer_until_downloaded_and_keep_commands_meanwhile() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("tone.wav");
		write_test_wav(&path, 0.5);
		let fetcher = FakeFetcher::new(Some(path.clone()));
		let engine = AudioEngine::headless_with_streams(fetcher.clone());
		let track_id = TrackId::random();

		engine.send(stream(track_id, false, None));
		let snapshot = wait_for(&engine, |s| s.is_buffering);
		assert!(snapshot.is_buffering);
		assert_eq!(snapshot.current_track_id, Some(track_id));
		assert!(!snapshot.is_playing);

		// Commands sent while the stream downloads apply once it is ready.
		engine.send(AudioCommand::Pause);
		engine.send(AudioCommand::Seek(Duration::from_millis(200)));
		let snapshot = wait_for(&engine, |s| s.is_paused && s.position_secs > 0.0);
		assert!(snapshot.is_buffering && snapshot.is_paused);
		assert!(
			(snapshot.position_secs - 0.2).abs() < 1e-9,
			"{}",
			snapshot.position_secs
		);

		fetcher.release();
		let snapshot = wait_for(&engine, |s| !s.is_buffering);
		assert!(!snapshot.is_buffering);
		assert!(snapshot.is_paused, "the pause sent while downloading is kept");
		assert!((snapshot.duration_secs.unwrap_or_default() - 0.5).abs() < 0.05);
		assert_eq!(snapshot.finished_track_event, None);
		assert_eq!(*lock(&fetcher.cancelled), [false]);
	}

	#[test]
	fn failed_downloads_are_announced_and_replaced_ones_cancelled() {
		let fetcher = FakeFetcher::new(None);
		let engine = AudioEngine::headless_with_streams(fetcher.clone());
		let (first, second) = (TrackId::random(), TrackId::random());

		engine.send(stream(first, false, None));
		wait_for(&engine, |s| s.current_track_id == Some(first));
		engine.send(stream(second, false, None));
		wait_for(&engine, |s| s.current_track_id == Some(second));
		fetcher.release();
		let snapshot = wait_for(&engine, |s| s.finished_track_event.is_some());
		let event = snapshot.finished_track_event.expect("the failure is announced");
		assert_eq!((event.track_id, event.failed), (second, true));
		assert_eq!(snapshot.last_error.as_deref(), Some("offline"));
		assert!(!snapshot.is_buffering);
		assert_eq!(snapshot.current_track_id, None);
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while lock(&fetcher.cancelled).len() < 2 && std::time::Instant::now() < deadline {
			thread::sleep(Duration::from_millis(10));
		}
		let mut cancelled = lock(&fetcher.cancelled).clone();
		cancelled.sort();
		assert_eq!(cancelled, [false, true], "the replaced download was told to stop");
	}

	#[test]
	fn a_load_takes_over_the_prefetch_of_its_stream() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("tone.wav");
		write_test_wav(&path, 0.5);
		let fetcher = FakeFetcher::new(Some(path));
		let engine = AudioEngine::headless_with_streams(fetcher.clone());
		let calls = || fetcher.calls.load(Ordering::Relaxed);

		engine.send(AudioCommand::Prefetch(AudioSource::SoundCloud(7)));
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while calls() == 0 && std::time::Instant::now() < deadline {
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(calls(), 1);
		// Neither a file nor the same stream replaces the prefetch.
		engine.send(AudioCommand::Prefetch(AudioSource::File(PathBuf::from("ignored.wav"))));
		thread::sleep(Duration::from_millis(20));
		engine.send(AudioCommand::Prefetch(AudioSource::SoundCloud(7)));
		thread::sleep(Duration::from_millis(20));
		let track_id = TrackId::random();
		engine.send(stream(track_id, false, None));
		assert!(wait_for(&engine, |s| s.is_buffering).is_buffering);
		fetcher.release();
		let snapshot = wait_for(&engine, |s| !s.is_buffering);
		assert!(!snapshot.is_buffering && snapshot.finished_track_event.is_none());
		assert_eq!(calls(), 1, "the stream is downloaded once");

		// A finished prefetch starts at once.
		engine.send(AudioCommand::Stop);
		engine.send(AudioCommand::Prefetch(AudioSource::SoundCloud(7)));
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while lock(&fetcher.cancelled).len() < 2 && std::time::Instant::now() < deadline {
			thread::sleep(Duration::from_millis(5));
		}
		thread::sleep(Duration::from_millis(20));
		engine.send(stream(track_id, true, None));
		let snapshot = wait_for(&engine, |s| s.current_track_id.is_some());
		assert!(!snapshot.is_buffering, "no download is waited for");
		assert_eq!(calls(), 2);
	}

	/// Fetcher that writes the first [`Self::AT_ONCE_SECS`] of a WAV file at once, and the rest on
	/// [`Self::release`].
	struct GrowingFetcher {
		wav: PathBuf,
		released: Mutex<bool>,
		ready: std::sync::Condvar,
	}

	impl GrowingFetcher {
		const AT_ONCE_SECS: u64 = 8;

		fn release(&self) {
			*lock(&self.released) = true;
			self.ready.notify_all();
		}
	}

	impl StreamFetcher for GrowingFetcher {
		fn fetch(
			&self,
			_source: &AudioSource,
			progress: &StreamProgress,
			_cancelled: &AtomicBool,
		) -> Result<PathBuf, String> {
			let bytes = std::fs::read(&self.wav).unwrap();
			// The header, then 8000 samples of two bytes a second (see `write_test_wav`).
			let head = 44 + Self::AT_ONCE_SECS as usize * 16_000;
			let part = self.wav.with_extension("part");
			std::fs::write(&part, &bytes[..head]).unwrap();
			progress.advance(&part, head as u64, Self::AT_ONCE_SECS as f64);
			drop(
				self.ready
					.wait_while(lock(&self.released), |released| !*released)
					.unwrap_or_else(PoisonError::into_inner),
			);
			let mut file = File::options().append(true).open(&part).unwrap();
			std::io::Write::write_all(&mut file, &bytes[head..]).unwrap();
			let path = self.wav.with_extension("stream.wav");
			std::fs::rename(&part, &path).unwrap();
			Ok(path)
		}
	}

	/// Needs an audio output device: passes without checking anything when there is none.
	#[test]
	fn streams_play_while_they_download() {
		let dir = tempfile::tempdir().unwrap();
		let wav = dir.path().join("tone.wav");
		write_test_wav(&wav, 10.0);
		let fetcher = Arc::new(GrowingFetcher {
			wav,
			released: Mutex::new(false),
			ready: std::sync::Condvar::new(),
		});
		let engine = AudioEngine::with_streams(fetcher.clone());
		if !wait_for(&engine, |s| s.audio_available).audio_available {
			fetcher.release();
			return;
		}
		engine.send(AudioCommand::SetMuted(true));
		engine.send(AudioCommand::LoadAndPlay {
			source: AudioSource::SoundCloud(7),
			track_id: TrackId::random(),
			paused: false,
			start_pos: None,
			duration: Some(Duration::from_secs(10)),
		});
		let snapshot = wait_for(&engine, |s| s.is_playing && s.position_secs > 0.0);
		assert!(
			snapshot.is_playing && !snapshot.is_buffering,
			"plays before the download ends"
		);

		fetcher.release();
		thread::sleep(Duration::from_millis(200));
		// The player read the download as it grew; seeking back plays the complete file.
		engine.send(AudioCommand::Seek(Duration::from_secs(3)));
		let snapshot = wait_for(&engine, |s| (3.0..5.0).contains(&s.position_secs));
		assert!(
			(3.0..5.0).contains(&snapshot.position_secs),
			"{}",
			snapshot.position_secs
		);
		assert!(snapshot.is_playing && !snapshot.is_buffering);
		assert_eq!(snapshot.last_error, None);
		assert_eq!(snapshot.finished_track_event, None);
	}

	#[test]
	fn streams_fail_without_a_fetcher() {
		let engine = AudioEngine::new_headless();
		let track_id = TrackId::random();
		engine.send(stream(track_id, false, None));
		let snapshot = wait_for(&engine, |s| s.finished_track_event.is_some());
		assert!(snapshot.finished_track_event.is_some_and(|e| e.failed));
		assert!(!snapshot.is_buffering);
	}

	#[test]
	fn clones_share_the_worker_and_drop_cleanly() {
		let engine = AudioEngine::new_headless();
		let clone = engine.clone();
		drop(engine);
		clone.send(AudioCommand::SetVolume(0.5));
		assert_eq!(wait_for(&clone, |s| s.volume == 0.5).volume, 0.5);
		drop(clone);
	}

	#[test]
	fn null_backend_is_inert() {
		let backend = NullAudioBackend;
		backend.send(AudioCommand::Play);
		assert_eq!(backend.snapshot(), AudioSnapshot::default());
	}

	#[test]
	fn coalescing_keeps_only_effective_commands() {
		let (a, b) = (TrackId::random(), TrackId::random());
		let load = |id| AudioCommand::load(PathBuf::from("x.wav"), id);
		let seek = |secs| AudioCommand::Seek(Duration::from_secs(secs));

		// Bursts of seeks and volume changes collapse to the last value.
		assert_eq!(
			coalesce_commands(vec![
				AudioCommand::SetVolume(0.1),
				seek(1),
				AudioCommand::SetVolume(0.2),
				seek(2),
				AudioCommand::SetVolume(0.3),
			]),
			vec![seek(2), AudioCommand::SetVolume(0.3)]
		);
		// A later load supersedes the transport commands before it, but not the mute state.
		assert_eq!(
			coalesce_commands(vec![
				load(a),
				seek(5),
				AudioCommand::SetMuted(true),
				AudioCommand::Pause,
				load(b),
				AudioCommand::Play,
			]),
			vec![AudioCommand::SetMuted(true), load(b), AudioCommand::Play]
		);
		// A seek separated by a pause is meaningful and stays.
		assert_eq!(
			coalesce_commands(vec![seek(1), AudioCommand::Pause, seek(2)]),
			vec![seek(1), AudioCommand::Pause, seek(2)]
		);
		// Only the last prefetch counts.
		let prefetch = |id| AudioCommand::Prefetch(AudioSource::SoundCloud(id));
		assert_eq!(
			coalesce_commands(vec![prefetch(1), AudioCommand::Play, prefetch(2)]),
			vec![AudioCommand::Play, prefetch(2)]
		);
		// Nothing after a shutdown is executed.
		assert_eq!(
			coalesce_commands(vec![AudioCommand::Play, AudioCommand::Shutdown, load(a)]),
			vec![AudioCommand::Play, AudioCommand::Shutdown]
		);
		assert!(coalesce_commands(Vec::new()).is_empty());
	}
}
