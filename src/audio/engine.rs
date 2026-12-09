//! Audio playback on a dedicated worker thread.
//!
//! `rodio::OutputStream` is not `Send`, so the worker thread creates and owns it for its whole
//! lifetime. The rest of the application talks to the worker through an [`AudioEngine`] handle,
//! which sends [`AudioCommand`]s over a channel and reads the latest [`AudioSnapshot`].

use std::fs::File;
use std::io::BufReader;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lofty::config::ParseOptions;
use lofty::file::AudioFile;
use lofty::probe::Probe;
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};

use crate::domain::TrackId;

/// How often the worker refreshes the snapshot when no command arrives.
const TICK_INTERVAL: Duration = Duration::from_millis(50);

/// A request for the audio worker.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioCommand {
	/// Stops the current track and loads `path`.
	///
	/// The track starts at `start_pos` (the beginning when `None`) and stays paused there when
	/// `paused` is `true`. `duration` is the length known from the library; the container headers
	/// are only probed when it is `None` or zero.
	LoadAndPlay {
		path: PathBuf,
		track_id: TrackId,
		paused: bool,
		start_pos: Option<Duration>,
		duration: Option<Duration>,
	},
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
	/// Builds a [`AudioCommand::LoadAndPlay`] that starts playing from the beginning.
	pub fn load(path: PathBuf, track_id: TrackId) -> Self {
		Self::LoadAndPlay {
			path,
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
	pub fn new() -> Self {
		Self::spawn(true)
	}

	/// Starts an engine that never opens an output device. Useful for tests and CI.
	pub fn new_headless() -> Self {
		Self::spawn(false)
	}

	fn spawn(open_device: bool) -> Self {
		let (commands, receiver) = mpsc::channel();
		let snapshot = Arc::new(Mutex::new(AudioSnapshot::default()));
		let worker_snapshot = Arc::clone(&snapshot);
		let worker = thread::Builder::new()
			.name("mulphine-audio".to_owned())
			.spawn(move || Worker::new(open_device, worker_snapshot).run(receiver));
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
/// - Only the last `SetVolume` and the last `SetMuted` are kept.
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
	let mut keep = vec![true; batch.len()];
	for (index, command) in batch.iter().enumerate() {
		keep[index] = match command {
			AudioCommand::SetVolume(_) => Some(index) == last_volume,
			AudioCommand::SetMuted(_) => Some(index) == last_muted,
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

/// The output device. Both parts must stay alive together on the worker thread.
struct Output {
	_stream: OutputStream,
	handle: OutputStreamHandle,
}

/// The track currently loaded in the worker.
struct Loaded {
	path: PathBuf,
	track_id: TrackId,
	playback_id: u64,
	duration: Option<Duration>,
	/// Present while audio output is available. A fresh sink is created for every load so that
	/// `get_pos()` restarts at zero (rodio 0.20 keeps growing it after the end of a reused sink).
	sink: Option<Sink>,
	paused: bool,
	finished: bool,
}

/// Parameters of [`Worker::load`].
struct LoadRequest {
	path: PathBuf,
	track_id: TrackId,
	start: Duration,
	paused: bool,
	duration: Option<Duration>,
}

/// State owned by the worker thread.
struct Worker {
	output: Option<Output>,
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
	fn new(open_device: bool, snapshot: Arc<Mutex<AudioSnapshot>>) -> Self {
		let (output, last_error) = if open_device {
			match OutputStream::try_default() {
				Ok((stream, handle)) => (
					Some(Output {
						_stream: stream,
						handle,
					}),
					None,
				),
				Err(err) => (None, Some(format!("オーディオ出力デバイスを開けませんでした: {err}"))),
			}
		} else {
			(None, Some("オーディオ出力が無効です".to_owned()))
		};
		Self {
			output,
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

	/// `true` while a loaded track plays, so its position (or its end) changes without any command.
	fn is_advancing(&self) -> bool {
		self.loaded
			.as_ref()
			.is_some_and(|l| l.sink.is_some() && !l.paused && !l.finished)
	}

	fn effective_volume(&self) -> f32 {
		if self.muted { 0.0 } else { self.volume }
	}

	fn handle(&mut self, command: AudioCommand) {
		match command {
			AudioCommand::LoadAndPlay {
				path,
				track_id,
				paused,
				start_pos,
				duration,
			} => self.load(LoadRequest {
				path,
				track_id,
				start: start_pos.unwrap_or_default(),
				paused,
				duration: duration.filter(|d| !d.is_zero()),
			}),
			AudioCommand::Play => self.play(),
			AudioCommand::Pause => {
				if let Some(loaded) = self.loaded.as_mut() {
					// A stale end-of-track event must not override the user's pause.
					self.finished_event = None;
					// Also remembered for a finished track, so a later seek reloads it paused.
					loaded.paused = true;
					if !loaded.finished {
						if let Some(sink) = &loaded.sink {
							sink.pause();
						}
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
				path: loaded.path.clone(),
				track_id: loaded.track_id,
				start: Duration::ZERO,
				paused: false,
				duration: loaded.duration,
			};
			self.load(request);
			return;
		}
		loaded.paused = false;
		if let Some(sink) = &loaded.sink {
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
		if loaded.finished {
			// Nothing is left in the sink to seek in, so reload it there, keeping the paused state.
			let request = LoadRequest {
				path: loaded.path.clone(),
				track_id: loaded.track_id,
				start: position,
				paused: loaded.paused,
				duration: loaded.duration,
			};
			self.load(request);
			return;
		}
		if let Some(sink) = &loaded.sink {
			if let Err(err) = sink.try_seek(position) {
				self.last_error = Some(format!("シークできませんでした: {err}"));
			}
		}
	}

	/// Replaces the loaded track. Failures are reported through `last_error` and a failed
	/// [`TrackFinished`] event, never by panicking.
	fn load(&mut self, request: LoadRequest) {
		let LoadRequest {
			path,
			track_id,
			start,
			paused,
			duration,
		} = request;
		if let Some(sink) = self.loaded.take().and_then(|l| l.sink) {
			sink.stop();
		}
		self.finished_event = None;
		let playback_id = self.next_playback_id;
		self.next_playback_id = self.next_playback_id.saturating_add(1);
		let failed = TrackFinished {
			track_id,
			playback_id,
			failed: true,
		};

		let source = match open_source(&path) {
			Ok(source) => source,
			Err(message) => {
				self.last_error = Some(message);
				self.finished_event = Some(failed);
				return;
			}
		};
		let duration = duration.or_else(|| probe_duration(&path));

		let sink = match &self.output {
			Some(output) => match Sink::try_new(&output.handle) {
				Ok(sink) => Some(sink),
				Err(err) => {
					self.last_error = Some(format!("再生を開始できませんでした: {err}"));
					self.finished_event = Some(failed);
					return;
				}
			},
			None => None,
		};
		if let Some(sink) = &sink {
			sink.set_volume(self.effective_volume());
			// Appending while paused and seeking before `play` keeps the start silent.
			sink.pause();
			sink.append(source);
			self.last_error = None;
			if !start.is_zero() {
				if let Err(err) = sink.try_seek(start) {
					self.last_error = Some(format!("シークできませんでした: {err}"));
				}
			}
			if !paused {
				sink.play();
			}
		}
		self.loaded = Some(Loaded {
			path,
			track_id,
			playback_id,
			duration,
			sink,
			paused,
			finished: false,
		});
	}

	/// Marks the loaded track as finished, exactly once, when its sink runs dry.
	fn detect_end(&mut self) {
		let Some(loaded) = self.loaded.as_mut() else {
			return;
		};
		let ended = loaded.sink.as_ref().is_some_and(Sink::empty);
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
			Some(l) => {
				let pos = l.sink.as_ref().map_or(0.0, |s| s.get_pos().as_secs_f64());
				duration_secs.map_or(pos, |d| pos.min(d))
			}
			None => 0.0,
		};
		AudioSnapshot {
			is_playing: loaded.is_some_and(|l| l.sink.is_some() && !l.paused && !l.finished),
			is_paused: loaded.is_some_and(|l| l.paused && !l.finished),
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
/// `Source::total_duration` is not used because rodio 0.20's Symphonia decoder computes the
/// fractional part incorrectly (0.2 s is reported as 5 ns).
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
	Decoder::new(BufReader::new(file))
		.map_err(|err| format!("音声ファイルを読み込めませんでした（{}）: {err}", path.display()))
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
			path,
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
		let mut worker = Worker::new(false, Arc::clone(&snapshot));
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
		// Nothing after a shutdown is executed.
		assert_eq!(
			coalesce_commands(vec![AudioCommand::Play, AudioCommand::Shutdown, load(a)]),
			vec![AudioCommand::Play, AudioCommand::Shutdown]
		);
		assert!(coalesce_commands(Vec::new()).is_empty());
	}
}
