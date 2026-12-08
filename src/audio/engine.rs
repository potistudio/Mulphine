//! Audio playback on a dedicated worker thread.
//!
//! `rodio::OutputStream` is not `Send`, so the worker thread creates and owns it for its whole
//! lifetime. The rest of the application talks to the worker through an [`AudioEngine`] handle,
//! which sends [`AudioCommand`]s over a channel and reads the latest [`AudioSnapshot`].

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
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
	/// Stops the current track, loads `path`, and starts playing it from the beginning.
	LoadAndPlay { path: PathBuf, track_id: TrackId },
	/// Resumes playback of the loaded track (restarting it if it already finished).
	Play,
	/// Pauses playback.
	Pause,
	/// Stops playback and unloads the track.
	Stop,
	/// Moves the playback position of the loaded track.
	Seek(Duration),
	/// Sets the volume. Values are clamped to `0.0..=1.0`.
	SetVolume(f32),
	/// Mutes or unmutes without forgetting the volume.
	SetMuted(bool),
	/// Terminates the worker thread.
	Shutdown,
}

/// Emitted once when a loaded track plays to its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackFinished {
	pub track_id: TrackId,
	/// Identifies the load that finished. Every `LoadAndPlay` gets a new, increasing id, so
	/// consumers can process each event exactly once by remembering the last id they handled.
	pub playback_id: u64,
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
	/// The most recent natural end of a track (see [`TrackFinished::playback_id`]).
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
				lock(&snapshot).last_error = Some(format!("音声スレッドを開始できませんでした: {err}"));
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
		}
	}

	fn run(mut self, commands: Receiver<AudioCommand>) {
		self.publish();
		loop {
			match commands.recv_timeout(TICK_INTERVAL) {
				Ok(AudioCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
				Ok(command) => self.handle(command),
				Err(RecvTimeoutError::Timeout) => {}
			}
			self.detect_end();
			self.publish();
		}
		if let Some(sink) = self.loaded.as_ref().and_then(|l| l.sink.as_ref()) {
			sink.stop();
		}
	}

	fn effective_volume(&self) -> f32 {
		if self.muted { 0.0 } else { self.volume }
	}

	fn handle(&mut self, command: AudioCommand) {
		match command {
			AudioCommand::LoadAndPlay { path, track_id } => self.load(path, track_id, Duration::ZERO, false),
			AudioCommand::Play => self.play(),
			AudioCommand::Pause => {
				if let Some(loaded) = self.loaded.as_mut().filter(|l| !l.finished) {
					loaded.paused = true;
					if let Some(sink) = &loaded.sink {
						sink.pause();
					}
				}
			}
			AudioCommand::Stop => {
				if let Some(sink) = self.loaded.take().and_then(|l| l.sink) {
					sink.stop();
				}
			}
			AudioCommand::Seek(position) => self.seek(position),
			AudioCommand::SetVolume(volume) => {
				self.volume = if volume.is_finite() {
					volume.clamp(0.0, 1.0)
				} else {
					0.0
				};
				self.apply_volume();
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
		if loaded.finished {
			// The sink is empty after the end of the track: reload it from the start.
			let (path, track_id) = (loaded.path.clone(), loaded.track_id);
			self.load(path, track_id, Duration::ZERO, false);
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
		let position = loaded.duration.map_or(position, |d| position.min(d));
		if loaded.finished {
			// Nothing is left in the sink to seek in, so reload and keep the track paused there.
			let (path, track_id) = (loaded.path.clone(), loaded.track_id);
			self.load(path, track_id, position, true);
			return;
		}
		if let Some(sink) = &loaded.sink {
			if let Err(err) = sink.try_seek(position) {
				self.last_error = Some(format!("シークできませんでした: {err}"));
			}
		}
	}

	/// Replaces the loaded track. Failures are reported through `last_error`, never by panicking.
	fn load(&mut self, path: PathBuf, track_id: TrackId, start: Duration, paused: bool) {
		if let Some(sink) = self.loaded.take().and_then(|l| l.sink) {
			sink.stop();
		}
		self.finished_event = None;
		let playback_id = self.next_playback_id;
		self.next_playback_id += 1;

		let source = match open_source(&path) {
			Ok(source) => source,
			Err(message) => {
				self.last_error = Some(message);
				return;
			}
		};
		let duration = probe_duration(&path);

		let sink = match &self.output {
			Some(output) => match Sink::try_new(&output.handle) {
				Ok(sink) => Some(sink),
				Err(err) => {
					self.last_error = Some(format!("再生を開始できませんでした: {err}"));
					return;
				}
			},
			None => None,
		};
		if let Some(sink) = &sink {
			sink.set_volume(self.effective_volume());
			sink.pause();
			sink.append(source);
			if !start.is_zero() {
				if let Err(err) = sink.try_seek(start) {
					self.last_error = Some(format!("シークできませんでした: {err}"));
				}
			}
			if !paused {
				sink.play();
			}
			self.last_error = None;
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
			});
		}
	}

	fn publish(&self) {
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
		let mut snapshot = lock(&self.snapshot);
		*snapshot = AudioSnapshot {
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
		};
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
	let file = File::open(path).map_err(|err| format!("ファイルを開けませんでした ({}): {err}", path.display()))?;
	Decoder::new(BufReader::new(file)).map_err(|err| format!("デコードできませんでした ({}): {err}", path.display()))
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
	}

	#[test]
	fn headless_engine_tracks_loaded_track_without_playing() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("tone.wav");
		write_test_wav(&path, 0.2);
		let track_id = TrackId::random();

		let engine = AudioEngine::new_headless();
		engine.send(AudioCommand::LoadAndPlay { path, track_id });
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
	fn loading_a_missing_file_reports_an_error() {
		let engine = AudioEngine::new_headless();
		let path = PathBuf::from("this/file/does/not/exist.mp3");
		engine.send(AudioCommand::LoadAndPlay {
			path,
			track_id: TrackId::random(),
		});
		let snapshot = wait_for(&engine, |s| {
			s.last_error.as_deref().is_some_and(|e| e.contains("exist.mp3"))
		});
		assert!(snapshot.last_error.unwrap().contains("exist.mp3"));
		assert_eq!(snapshot.current_track_id, None);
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
}
