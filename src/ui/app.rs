//! Root component, shared UI context, background tasks, and application-wide actions.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use dioxus::desktop::tao::event::{Event, WindowEvent};
use dioxus::desktop::tao::window::Theme;
use dioxus::desktop::use_wry_event_handler;
use dioxus::prelude::*;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::artist_images::run_artist_image_fetcher;
use super::artwork_server::use_artwork_server;
use super::content::Content;
use super::modals::{ModalHost, ToastStack, TrackMenuHost};
use super::now_playing::NowPlaying;
use super::player_bar::PlayerBar;
use super::queue_drawer::QueueDrawer;
use super::sidebar::Sidebar;
use super::soundcloud::SoundCloudView;
use super::title_bar::{TITLEBAR_HEIGHT, TitleBar};
use super::widgets::TrackRows;
use super::window_background;
use super::youtube::YouTubeView;
use crate::audio::metadata::FALLBACK_ACCENT_RGB;
use crate::audio::{AudioBackend, AudioEngine, read_track_metadata, scan_paths};
use crate::domain::{
	AlbumSummary, ArtistImage, ArtistSummary, ArtworkAsset, ArtworkId, PlaylistId, ThemeMode, TrackId, sorted_tracks,
};
use crate::online::Streams;
use crate::state::AppState;
use crate::storage::{
	PersistedState, StoragePaths, load_artist_images_from, load_artworks_from, load_state_from,
	prune_unused_artist_images, save_artist_images_to, save_artworks_to, save_state_to,
};

/// Interval of the playback polling loop while audio plays (keeps the scrubber smooth).
const POLL_INTERVAL_PLAYING: Duration = Duration::from_millis(100);
/// Interval of the playback polling loop while nothing plays.
const POLL_INTERVAL_IDLE: Duration = Duration::from_millis(400);
/// How long a toast stays on screen.
const TOAST_LIFETIME: Duration = Duration::from_millis(3500);
/// Length of the toast exit animation (`toast-out` in the stylesheet).
const TOAST_EXIT: Duration = Duration::from_millis(200);
/// Maximum number of toasts shown at once.
const MAX_TOASTS: usize = 4;
/// Step of the ←/→ seek shortcuts, in seconds.
const SEEK_STEP_SECS: f64 = 5.0;
/// Step of the Ctrl/Cmd + ↑/↓ volume shortcuts.
const VOLUME_STEP: f32 = 0.05;
/// Delay before a keyboard volume change is stored and saved, so a held shortcut saves once.
const VOLUME_COMMIT_DELAY: Duration = Duration::from_millis(250);

/// Length of the dialog exit animation (`modal-out` in the stylesheet).
pub const MODAL_EXIT: Duration = Duration::from_millis(200);
/// Length of the context menu exit animation (`menu-out` in the stylesheet).
pub const MENU_EXIT: Duration = Duration::from_millis(180);
/// Length of the queue drawer slide-out transition.
pub const DRAWER_EXIT: Duration = Duration::from_millis(460);

/// Page shown in the main content area.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
	AllSongs,
	Albums,
	/// Album identified by [`crate::domain::Track::album_key`].
	AlbumDetail(String),
	Artists,
	/// Artist identified by [`crate::domain::artist_key`].
	ArtistDetail(String),
	PlaylistDetail(PlaylistId),
	/// Search and play tracks on SoundCloud.
	SoundCloud,
	/// A SoundCloud playlist, by SoundCloud's id.
	SoundCloudPlaylist(u64),
	/// Search and play the audio of videos on YouTube.
	YouTube,
	/// A YouTube playlist, by YouTube's id.
	YouTubePlaylist(String),
}

/// Dialog shown above the whole window.
#[derive(Clone, Debug, PartialEq)]
pub enum Modal {
	/// New playlist; the track (if any) is added to it once created.
	CreatePlaylist {
		with_track: Option<TrackId>,
	},
	EditPlaylist(PlaylistId),
	DeletePlaylist(PlaylistId),
	/// Toggle the membership of a track in every playlist.
	AddToPlaylist(TrackId),
	/// Pick library tracks to append to a playlist.
	AddSongs(PlaylistId),
	/// Confirm removing a track from the library.
	RemoveTrack(TrackId),
}

/// Context menu of a track row, anchored at a window position.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackMenu {
	pub track_id: TrackId,
	pub x: f64,
	pub y: f64,
	/// Playlist the menu was opened from. The track is looked up by id when an action runs, so
	/// the menu stays correct even if the playlist was reordered meanwhile.
	pub playlist: Option<PlaylistId>,
}

/// Visual style of a toast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
	Success,
	Info,
	Error,
}

/// A transient notification.
#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
	pub id: u64,
	pub kind: ToastKind,
	pub message: String,
	/// `true` while the exit animation plays.
	pub leaving: bool,
	/// When the toast starts leaving (or, while leaving, when it is removed).
	deadline: Instant,
}

/// Locks a mutex, recovering the data if another thread panicked while holding it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Snapshot handed to the background saver. Each part is present only when it is to be written.
struct SaveJob {
	state: Option<PersistedState>,
	artworks: Option<HashMap<ArtworkId, ArtworkAsset>>,
	artist_images: Option<HashMap<String, ArtistImage>>,
}

impl SaveJob {
	/// Combines an older job with a newer one, keeping the newest snapshot of each part.
	fn merge(self, newer: SaveJob) -> SaveJob {
		SaveJob {
			state: newer.state.or(self.state),
			artworks: newer.artworks.or(self.artworks),
			artist_images: newer.artist_images.or(self.artist_images),
		}
	}

	fn write(&self, paths: &StoragePaths) -> std::io::Result<()> {
		if let Some(state) = &self.state {
			save_state_to(&paths.state_file, state)?;
		}
		if let Some(artworks) = &self.artworks {
			save_artworks_to(&paths.artwork_file, artworks)?;
		}
		if let Some(images) = &self.artist_images {
			save_artist_images_to(&paths.artist_image_file, images)?;
		}
		Ok(())
	}
}

/// The latest unsaved state, shared by the UI, the background saver, and the window close handler.
struct SaveQueue {
	paths: StoragePaths,
	/// Jobs queued since the last write, merged into one.
	pending: Mutex<Option<SaveJob>>,
	/// Held while writing, so the close handler waits for an in-flight write instead of racing it.
	write_lock: Mutex<()>,
}

impl SaveQueue {
	fn new(paths: StoragePaths) -> Self {
		Self {
			paths,
			pending: Mutex::new(None),
			write_lock: Mutex::new(()),
		}
	}

	fn push(&self, job: SaveJob) {
		let mut pending = lock(&self.pending);
		*pending = Some(match pending.take() {
			Some(older) => older.merge(job),
			None => job,
		});
	}

	/// Writes the pending job, if any. On failure the job is kept so the next flush retries it.
	fn flush(&self) -> std::io::Result<()> {
		let _writing = lock(&self.write_lock);
		let Some(job) = lock(&self.pending).take() else {
			return Ok(());
		};
		let result = job.write(&self.paths);
		if result.is_err() {
			let mut pending = lock(&self.pending);
			*pending = Some(match pending.take() {
				Some(newer) => job.merge(newer),
				None => job,
			});
		}
		result
	}
}

/// Connection to the background saver.
#[derive(Clone)]
struct SaveHandle {
	queue: Arc<SaveQueue>,
	/// Wakes the saver after a job was pushed.
	wake: UnboundedSender<()>,
}

/// Handles to every piece of shared UI state. Cheap to copy into event handlers.
#[derive(Clone, Copy)]
pub struct Ctx {
	pub state: Signal<AppState>,
	/// Playback position of the current track, refreshed by the polling loop.
	///
	/// Kept apart from `state` so that progress updates only re-render the scrubbers.
	pub position: Signal<f64>,
	pub route: Signal<Route>,
	pub search: Signal<String>,
	pub modal: Signal<Option<Modal>>,
	pub menu: Signal<Option<TrackMenu>>,
	pub queue_open: Signal<bool>,
	pub now_playing_open: Signal<bool>,
	pub toasts: Signal<Vec<Toast>>,
	/// `true` while imported files are being scanned.
	pub importing: Signal<bool>,
	/// Mirror of [`AppState::library_rev`], set only when the revision changes.
	pub library_rev: Signal<u64>,
	/// Every library track in the current sort order. Rebuilt only when the library or the sort
	/// settings change.
	pub library: Memo<TrackRows>,
	/// Albums of the library, rebuilt only when the library changes.
	pub albums: Memo<Rc<Vec<AlbumSummary>>>,
	/// Artists of the library, rebuilt only when the library changes.
	pub artists: Memo<Rc<Vec<ArtistSummary>>>,
	/// Artist images looked up online, by [`crate::domain::artist_key`].
	///
	/// Kept apart from `state` because lookups finish one by one in the background; each only
	/// re-renders the pictures of that artist.
	pub artist_images: Signal<HashMap<String, ArtistImage>>,
	/// Set when `artist_images` changed since it was last handed to the saver.
	artist_images_dirty: CopyValue<bool>,
	/// The SoundCloud page: the last search and its results, kept while other pages are shown.
	pub soundcloud: Signal<SoundCloudView>,
	/// The YouTube page: the last search and its results, kept while other pages are shown.
	pub youtube: Signal<YouTubeView>,
	/// Volume applied by a keyboard shortcut but not stored in the state yet.
	pub pending_volume: Signal<Option<f32>>,
	/// Identifies the latest scheduled volume commit; older ones are skipped.
	volume_seq: CopyValue<u64>,
	saver: CopyValue<Option<SaveHandle>>,
	toast_seq: CopyValue<u64>,
	/// Wakes the toast timer after the toast list changed.
	toast_wake: CopyValue<Option<UnboundedSender<()>>>,
	/// Set by [`Self::navigate_back`] so the next page restores its previous scroll position.
	restore_scroll: CopyValue<bool>,
}

/// Returns the shared UI context provided by [`App`].
pub fn use_ctx() -> Ctx {
	use_context::<Ctx>()
}

/// Keeps a value on screen for `exit` after `source` stopped providing it, so CSS can play an
/// exit animation.
///
/// Returns the value to render and whether it is leaving. The caller must only read `source`
/// through this hook, so that closing re-renders through the hook state and never flickers.
pub fn use_presence<T: Clone + PartialEq + 'static>(
	source: impl Fn() -> Option<T> + 'static,
	exit: Duration,
) -> (Option<T>, bool) {
	let mut shown = use_signal(|| None::<T>);
	let mut closing = use_signal(|| false);
	let mut generation = use_hook(|| CopyValue::new(0_u64));
	use_effect(move || {
		let current = source();
		let token = {
			let mut value = generation.write();
			*value = value.wrapping_add(1);
			*value
		};
		match current {
			Some(value) => {
				if shown.peek().as_ref() != Some(&value) {
					shown.set(Some(value));
				}
				if *closing.peek() {
					closing.set(false);
				}
			}
			None => {
				if shown.peek().is_some() && !*closing.peek() {
					closing.set(true);
					spawn(async move {
						tokio::time::sleep(exit).await;
						// A newer open or close superseded this one.
						if *generation.peek() == token {
							shown.set(None);
							closing.set(false);
						}
					});
				}
			}
		}
	});
	(shown(), closing())
}

impl Ctx {
	/// Spawns a task owned by the [`App`] scope, which also owns every value in the context.
	///
	/// The task outlives the component that started it, unlike `spawn`. Unlike `spawn_forever`,
	/// which runs the task in the root scope above `App`, it never uses the context's values
	/// outside the scope that owns them.
	pub(super) fn spawn_in_app(fut: impl Future<Output = ()> + 'static) {
		dioxus::core::Runtime::current().spawn(ScopeId::APP, fut);
	}

	// ----- State and persistence -----

	/// Mutates the state without saving it (for transient changes such as play/pause).
	pub fn mutate<R>(self, f: impl FnOnce(&mut AppState) -> R) -> R {
		let result = {
			let mut state = self.state;
			let mut guard = state.write();
			f(&mut guard)
		};
		self.sync_library_rev();
		result
	}

	/// Publishes a new library revision, which rebuilds the views derived from the whole library.
	fn sync_library_rev(self) {
		let rev = self.state.peek().library_rev();
		let mut signal = self.library_rev;
		if *signal.peek() != rev {
			signal.set(rev);
		}
	}

	/// Mutates the state and schedules a save of the result.
	///
	/// The snapshot is taken synchronously and the guard is released before anything is awaited.
	pub fn update<R>(self, f: impl FnOnce(&mut AppState) -> R) -> R {
		let (result, job) = {
			let mut state = self.state;
			let mut guard = state.write();
			let result = f(&mut guard);
			let artworks = guard.take_artworks_dirty().then(|| guard.artworks.clone());
			let job = SaveJob {
				state: Some(guard.to_persisted()),
				artworks,
				artist_images: None,
			};
			(result, job)
		};
		self.sync_library_rev();
		self.queue_save(job);
		result
	}

	/// Saves the current state.
	pub fn save(self) {
		self.update(|_| ());
	}

	/// Hands a job to the background saver.
	fn queue_save(self, job: SaveJob) {
		if let Some(saver) = self.saver.peek().as_ref() {
			saver.queue.push(job);
			// Fails only when the saver stopped; the close handler still flushes the queue.
			let _ = saver.wake.send(());
		}
	}

	/// Stores the outcome of an artist image lookup. It is saved by the next
	/// [`Self::save_artist_images`].
	pub fn record_artist_image(self, key: String, image: ArtistImage) {
		let (mut images, mut dirty) = (self.artist_images, self.artist_images_dirty);
		images.write().insert(key, image);
		dirty.set(true);
	}

	/// Saves the artist images if they changed since they were last saved.
	pub fn save_artist_images(self) {
		let mut dirty = self.artist_images_dirty;
		if !std::mem::take(&mut *dirty.write()) {
			return;
		}
		self.queue_save(SaveJob {
			state: None,
			artworks: None,
			artist_images: Some(self.artist_images.peek().clone()),
		});
	}

	/// Writes everything still waiting to be saved, synchronously, before the window goes away.
	///
	/// A change made just before closing would otherwise be lost with the background saver.
	pub fn save_before_close(self) {
		// A volume shortcut is committed after a short delay; without this the final value of a
		// press shortly before closing would never reach the state or the queued save.
		self.flush_pending_volume();
		// Artist images found since the fetcher last saved them.
		self.save_artist_images();
		let queue = self.saver.peek().as_ref().map(|saver| Arc::clone(&saver.queue));
		if let Some(queue) = queue {
			// Nothing more can be reported while the window closes.
			let _ = queue.flush();
		}
	}

	// ----- Navigation and overlays -----

	/// Shows a page and clears the search so that the page is visible.
	pub fn navigate(self, route: Route) {
		let (mut route_signal, mut search) = (self.route, self.search);
		if !search.peek().is_empty() {
			search.set(String::new());
		}
		if *route_signal.peek() != route {
			route_signal.set(route);
		}
	}

	/// Returns to a list page, restoring the scroll position it had before.
	pub fn navigate_back(self, route: Route) {
		let mut restore = self.restore_scroll;
		restore.set(true);
		self.navigate(route);
	}

	/// Returns `true` once after [`Self::navigate_back`].
	pub fn take_restore_scroll(self) -> bool {
		let mut restore = self.restore_scroll;
		std::mem::take(&mut *restore.write())
	}

	pub fn open_modal(self, modal: Modal) {
		let (mut modal_signal, mut menu) = (self.modal, self.menu);
		menu.set(None);
		modal_signal.set(Some(modal));
	}

	pub fn close_modal(self) {
		let mut modal = self.modal;
		modal.set(None);
	}

	pub fn close_menu(self) {
		let mut menu = self.menu;
		if menu.peek().is_some() {
			menu.set(None);
		}
	}

	pub fn toggle_queue(self) {
		let mut queue = self.queue_open;
		queue.toggle();
	}

	/// Closes the top-most overlay, then clears an active search. Returns `false` when there was
	/// nothing to close.
	///
	/// Overlays close in stacking order: dialog, context menu, queue drawer (drawn above the Now
	/// Playing view), then Now Playing.
	pub fn escape(self) -> bool {
		let (mut menu, mut modal, mut now_playing, mut queue, mut search) = (
			self.menu,
			self.modal,
			self.now_playing_open,
			self.queue_open,
			self.search,
		);
		if modal.peek().is_some() {
			modal.set(None);
		} else if menu.peek().is_some() {
			menu.set(None);
		} else if *queue.peek() {
			queue.set(false);
		} else if *now_playing.peek() {
			now_playing.set(false);
		} else if !search.peek().is_empty() {
			search.set(String::new());
		} else {
			return false;
		}
		true
	}

	// ----- Toasts -----

	/// Shows a notification that disappears after [`TOAST_LIFETIME`].
	///
	/// When more than [`MAX_TOASTS`] are visible, the oldest ones leave early.
	pub fn toast(self, kind: ToastKind, message: impl Into<String>) {
		let mut seq = self.toast_seq;
		let id = {
			let mut value = seq.write();
			*value += 1;
			*value
		};
		let now = Instant::now();
		let mut toasts = self.toasts;
		{
			let mut list = toasts.write();
			list.push(Toast {
				id,
				kind,
				message: message.into(),
				leaving: false,
				deadline: now + TOAST_LIFETIME,
			});
			let mut visible = list.iter().filter(|t| !t.leaving).count();
			for toast in list.iter_mut().filter(|t| !t.leaving) {
				if visible <= MAX_TOASTS {
					break;
				}
				toast.leaving = true;
				toast.deadline = now + TOAST_EXIT;
				visible -= 1;
			}
		}
		self.wake_toasts();
	}

	/// Starts the exit animation of a toast.
	pub fn dismiss_toast(self, id: u64) {
		let mut toasts = self.toasts;
		let deadline = Instant::now() + TOAST_EXIT;
		if let Some(toast) = toasts.write().iter_mut().find(|t| t.id == id && !t.leaving) {
			toast.leaving = true;
			toast.deadline = deadline;
		}
		self.wake_toasts();
	}

	fn wake_toasts(self) {
		if let Some(wake) = self.toast_wake.peek().as_ref() {
			// Fails only when the timer stopped together with the app.
			let _ = wake.send(());
		}
	}

	/// Starts the exit of toasts whose time is up and removes those whose exit finished.
	fn expire_toasts(self, now: Instant) {
		let mut toasts = self.toasts;
		if !toasts.peek().iter().any(|t| t.deadline <= now) {
			return;
		}
		let mut list = toasts.write();
		list.retain(|t| !(t.leaving && t.deadline <= now));
		for toast in list.iter_mut().filter(|t| !t.leaving && t.deadline <= now) {
			toast.leaving = true;
			toast.deadline = now + TOAST_EXIT;
		}
	}

	// ----- Playback -----

	/// Mirrors the state's position into [`Self::position`] after a track change or seek.
	pub fn sync_position(self) {
		let mut position = self.position;
		let secs = self.state.peek().position_secs;
		if *position.peek() != secs {
			position.set(secs);
		}
	}

	/// Plays `ids` in order starting at `index`.
	pub fn play_list(self, ids: &[TrackId], index: usize) {
		self.update(|s| s.play_tracks(ids, index));
		self.sync_position();
	}

	/// Plays `ids` from the first track with shuffle turned off.
	pub fn play_all(self, ids: &[TrackId]) {
		if ids.is_empty() {
			return;
		}
		self.update(|s| {
			if s.queue.shuffled {
				s.toggle_shuffle();
			}
			s.play_tracks(ids, 0);
		});
		self.sync_position();
	}

	/// Plays `ids` in random order, starting from a random track.
	pub fn shuffle_all(self, ids: &[TrackId]) {
		if ids.is_empty() {
			return;
		}
		let start = rand::random_range(0..ids.len());
		self.update(|s| {
			if !s.queue.shuffled {
				s.toggle_shuffle();
			}
			s.play_tracks(ids, start);
		});
		self.sync_position();
	}

	pub fn toggle_play(self) {
		self.mutate(AppState::toggle_play_pause);
		self.sync_position();
	}

	pub fn next(self) {
		self.update(|s| s.next_track(false));
		self.sync_position();
	}

	pub fn previous(self) {
		let position = *self.position.peek();
		self.update(|s| {
			// The polling loop keeps the live position in `self.position`; the "restart or go
			// back" decision needs it.
			s.position_secs = position;
			s.previous_track();
		});
		self.sync_position();
	}

	pub fn seek_to(self, secs: f64) {
		self.mutate(|s| s.seek(secs));
		self.sync_position();
	}

	/// Seeks relative to the current position.
	pub fn seek_by(self, delta: f64) {
		let target = *self.position.peek() + delta;
		self.seek_to(target);
	}

	pub fn toggle_shuffle(self) {
		self.update(AppState::toggle_shuffle);
	}

	pub fn cycle_repeat(self) {
		self.update(AppState::cycle_repeat);
	}

	pub fn toggle_mute(self) {
		self.update(AppState::toggle_mute);
	}

	/// Applies a volume to the audio output while the slider moves, without touching the state
	/// (so nothing else re-renders). Call [`Self::commit_volume`] when the slider is released.
	pub fn preview_volume(self, volume: f32) {
		self.state.peek().preview_volume(volume);
	}

	/// Stores the final volume of a slider drag and saves it.
	pub fn commit_volume(self, volume: f32) {
		self.update(|s| s.set_volume(volume));
	}

	/// Raises or lowers the volume by `delta`.
	///
	/// The new volume is heard (and shown) at once, but stored and saved only after
	/// [`VOLUME_COMMIT_DELAY`] without another step, so holding the shortcut saves once.
	pub fn step_volume(self, delta: f32) {
		let mut pending = self.pending_volume;
		let base = (*pending.peek()).unwrap_or_else(|| self.state.peek().volume);
		let volume = (base + delta).clamp(0.0, 1.0);
		if !volume.is_finite() {
			return;
		}
		self.preview_volume(volume);
		pending.set(Some(volume));
		let mut seq = self.volume_seq;
		let token = {
			let mut value = seq.write();
			*value = value.wrapping_add(1);
			*value
		};
		Self::spawn_in_app(async move {
			tokio::time::sleep(VOLUME_COMMIT_DELAY).await;
			// A later step rescheduled the commit.
			if *seq.peek() == token {
				self.commit_volume(volume);
				pending.set(None);
			}
		});
	}

	pub fn set_theme(self, mode: ThemeMode) {
		if self.state.peek().theme != mode {
			self.update(|s| s.set_theme(mode));
		}
	}

	/// Commits a volume step that is still waiting for its debounce.
	///
	/// Used when the window closes: a shortcut pressed within [`VOLUME_COMMIT_DELAY`] of closing
	/// must still reach the state (and the queued save) instead of being dropped with the timer.
	pub fn flush_pending_volume(self) {
		let Some(volume) = *self.pending_volume.peek() else {
			return;
		};
		self.commit_volume(volume);
		let mut pending = self.pending_volume;
		pending.set(None);
	}

	// ----- Track actions -----

	pub fn play_next(self, track_id: TrackId) {
		self.update(|s| s.play_next(track_id));
		self.sync_position();
		self.toast(ToastKind::Success, "「次に再生」に追加しました");
	}

	pub fn add_to_queue(self, track_id: TrackId) {
		self.update(|s| s.add_to_queue(track_id));
		self.sync_position();
		self.toast(ToastKind::Success, "キューに追加しました");
	}

	/// Removes a track from the library (asks for confirmation through a modal elsewhere).
	pub fn remove_track(self, track_id: TrackId) {
		let title = self.state.peek().tracks.get(&track_id).map(|t| t.title.clone());
		if self.update(|s| s.remove_track(track_id)) {
			self.sync_position();
			if let Some(title) = title {
				self.toast(ToastKind::Info, format!("「{title}」をライブラリから削除しました"));
			}
		}
	}

	// ----- Import -----

	/// Imports the files and folders the user picked; ignored while another import is running.
	pub fn import(self, paths: Vec<PathBuf>) {
		let mut importing = self.importing;
		if paths.is_empty() || *importing.peek() {
			return;
		}
		importing.set(true);
		Self::spawn_in_app(async move { self.import_paths(paths).await });
	}

	async fn import_paths(self, paths: Vec<PathBuf>) {
		let mut importing = self.importing;
		let scanned = tokio::task::spawn_blocking(move || {
			let files = scan_paths(&paths);
			let mut imported = Vec::with_capacity(files.len());
			let mut failed = 0_usize;
			for file in &files {
				match read_track_metadata(file) {
					Ok(entry) => imported.push(entry),
					Err(_) => failed += 1,
				}
			}
			(imported, failed, files.len())
		})
		.await;
		importing.set(false);

		let Ok((imported, failed, found)) = scanned else {
			self.toast(ToastKind::Error, "ファイルの読み込み中に問題が発生しました");
			return;
		};
		if found == 0 {
			self.toast(ToastKind::Info, "対応しているオーディオファイルが見つかりませんでした");
			return;
		}
		let report = self.update(|s| s.import_tracks(imported));
		let added = report.added.len();
		let mut details = Vec::new();
		if report.duplicates > 0 {
			details.push(format!("登録済み{}曲", report.duplicates));
		}
		if failed > 0 {
			details.push(format!("読み込み失敗{failed}曲"));
		}
		let details = if details.is_empty() {
			String::new()
		} else {
			format!("（{}）", details.join("・"))
		};
		let (kind, headline) = match (added, failed) {
			(0, 0) => (ToastKind::Info, "新しい曲はありませんでした".to_owned()),
			(0, _) => (ToastKind::Error, "曲を追加できませんでした".to_owned()),
			(n, _) => (ToastKind::Success, format!("{n}曲をライブラリに追加しました")),
		};
		self.toast(kind, format!("{headline}{details}"));
	}
}

/// Document-level event handling that has to run synchronously in the webview.
///
/// - Keyboard shortcuts are captured on `window` so they work regardless of focus. Typing in text
///   fields is never intercepted, except for Escape, which closes overlays. Playback shortcuts are
///   suppressed while a dialog or the context menu is open, and Space with a modifier (e.g. the
///   Ctrl+Space IME toggle) is left alone.
/// - Ctrl/Cmd+F never opens the webview's find bar. It focuses the search field of an open dialog
///   if it has one, does nothing over the Now Playing view, and focuses the sidebar search otherwise.
/// - Tab is trapped inside an open dialog, the context menu, or the expanded Now Playing view.
/// - Enter and Space activate focused `role="button"` / `role="option"` elements.
/// - `dragover` must be cancelled synchronously for an element to accept a drop, so rows marked
///   with `data-dnd="true"` are handled here, but only for drags from the same `data-dnd-group`.
/// - The scroll position of each page is remembered so that a back link can restore it.
const DOCUMENT_SCRIPT: &str = r#"
const dnd = { group: null };
document.addEventListener("dragstart", (event) => {
	const row = event.target instanceof Element ? event.target.closest("[data-dnd-group]") : null;
	dnd.group = row ? row.dataset.dndGroup : null;
});
document.addEventListener("dragend", () => { dnd.group = null; });
document.addEventListener("dragover", (event) => {
	const target = event.target instanceof Element ? event.target.closest('[data-dnd="true"]') : null;
	if (target && dnd.group !== null && target.dataset.dndGroup === dnd.group) event.preventDefault();
});

const scrollMemory = new Map();
document.addEventListener("scroll", (event) => {
	const el = event.target;
	if (el instanceof Element && el.classList.contains("content") && el.dataset.view) {
		scrollMemory.set(el.dataset.view, el.scrollTop);
	}
}, true);
window.mulphineRestoreScroll = (view) => {
	requestAnimationFrame(() => {
		const top = scrollMemory.get(view);
		const el = document.querySelector(`.content[data-view="${CSS.escape(view)}"]`);
		if (el && top !== undefined) el.scrollTop = top;
	});
};

const FOCUSABLE = 'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), '
	+ 'textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';
const dialogOpen = () => document.querySelector(".modal-backdrop:not(.closing)") !== null;
const menuOpen = () => document.querySelector(".menu-layer:not(.closing)") !== null;
const trapRoots = () => {
	const dialog = document.querySelector('.modal-backdrop:not(.closing) [aria-modal="true"]');
	if (dialog) return [dialog];
	const menu = document.querySelector('.menu-layer:not(.closing) [role="menu"]');
	if (menu) return [menu];
	const nowPlaying = document.querySelector(".now-playing.open");
	if (!nowPlaying) return null;
	const drawer = document.querySelector(".queue-drawer.open");
	return drawer ? [nowPlaying, drawer] : [nowPlaying];
};
const trapFocus = (event) => {
	const roots = trapRoots();
	if (!roots) return;
	const items = roots
		.flatMap((root) => Array.from(root.querySelectorAll(FOCUSABLE)))
		.filter((el) => el.getClientRects().length > 0);
	event.preventDefault();
	if (items.length === 0) return;
	const index = items.indexOf(document.activeElement);
	const last = items.length - 1;
	const next = event.shiftKey
		? items[index <= 0 ? last : index - 1]
		: items[index === -1 || index === last ? 0 : index + 1];
	next.focus();
};

const isTextField = (el) => {
	if (!el) return false;
	if (el.isContentEditable || el.tagName === "TEXTAREA" || el.tagName === "SELECT") return true;
	if (el.tagName !== "INPUT") return false;
	return !["range", "checkbox", "radio", "button", "submit"].includes(el.type);
};
const isInteractive = (el) => el instanceof Element
	&& el.matches('button, a[href], [role="button"], [role="option"], [role="tab"], [role="radio"], [role="menuitem"]');
const LETTER_COMMANDS = { KeyM: "mute", KeyS: "shuffle", KeyR: "repeat", KeyQ: "queue" };

window.addEventListener("keydown", (event) => {
	if (event.isComposing || event.keyCode === 229) return;
	const active = document.activeElement;
	const modifier = event.ctrlKey || event.metaKey;
	if (modifier && (event.key === "f" || event.key === "F")) {
		// Always block the webview's find bar.
		event.preventDefault();
		if (dialogOpen()) {
			// Only the dialog's own search field (e.g. in "Add songs") may take focus.
			const field = document.querySelector(".modal-backdrop:not(.closing) .search-field input");
			if (field) { field.focus(); field.select(); }
			return;
		}
		if (document.querySelector(".now-playing.open")) return;
		const search = document.getElementById("mulphine-search");
		if (search) { search.focus(); search.select(); }
		return;
	}
	if (event.key === "Escape") {
		if (active && active.id === "mulphine-search") active.blur();
		dioxus.send("escape");
		return;
	}
	if (event.key === "Tab" && !modifier && !event.altKey) {
		trapFocus(event);
		return;
	}
	if (isTextField(active) || event.altKey) return;

	const plain = !modifier && !event.shiftKey;
	const keyboardFocus = active instanceof Element && active !== document.body && active.matches(":focus-visible");
	const activates = event.key === "Enter" || event.code === "Space";
	if (activates && plain && keyboardFocus && active.tagName !== "BUTTON"
		&& active.matches('[role="button"], [role="option"]')) {
		event.preventDefault();
		active.click();
		return;
	}
	if (dialogOpen() || menuOpen()) return;

	const isRange = active instanceof Element && active.tagName === "INPUT" && active.type === "range";
	let command = null;
	if (event.code === "Space") {
		// A keyboard-focused control keeps its native Space behavior.
		if (!plain || (keyboardFocus && isInteractive(active))) return;
		command = "toggle";
	} else if (event.key === "ArrowLeft" && !isRange && !event.shiftKey) {
		command = modifier ? "previous" : "seek-back";
	} else if (event.key === "ArrowRight" && !isRange && !event.shiftKey) {
		command = modifier ? "next" : "seek-forward";
	} else if (event.key === "ArrowUp" && modifier && !event.shiftKey) {
		command = "volume-up";
	} else if (event.key === "ArrowDown" && modifier && !event.shiftKey) {
		command = "volume-down";
	} else if (plain && !event.repeat && LETTER_COMMANDS[event.code]) {
		command = LETTER_COMMANDS[event.code];
	}
	if (command) {
		event.preventDefault();
		dioxus.send(command);
	}
});
"#;

/// Builds the context from the persisted library. Returns load warnings to surface as toasts.
fn create_ctx(engine: AudioEngine) -> (Ctx, Option<StoragePaths>, Vec<String>) {
	let paths = StoragePaths::default_location();
	let mut warnings = Vec::new();
	let (persisted, artworks, mut artist_images) = match &paths {
		Some(paths) => {
			// Tracks whose files are missing are kept on purpose: they may live on a drive that
			// is currently disconnected.
			let state = load_state_from(&paths.state_file);
			let artworks = load_artworks_from(&paths.artwork_file);
			let artist_images = load_artist_images_from(&paths.artist_image_file);
			warnings.extend(state.warning);
			warnings.extend(artworks.warning);
			warnings.extend(artist_images.warning);
			(state.value, artworks.value, artist_images.value)
		}
		None => {
			warnings.push("保存先のフォルダが見つからないため、ライブラリは保存されません".to_owned());
			(PersistedState::default(), HashMap::new(), HashMap::new())
		}
	};
	// Images of artists that left the library are dropped, and the cleaned cache is saved.
	let artist_images_dirty = prune_unused_artist_images(&mut artist_images, &persisted.tracks) > 0;
	let backend: Arc<dyn AudioBackend> = Arc::new(engine);
	// Restoring also drops artwork that no track uses (see `AppState::artworks_dirty`).
	let state = AppState::from_persisted(persisted, artworks, backend);
	let library_rev = Signal::new(state.library_rev());
	let state = Signal::new(state);
	// The derived views read the state with `peek` and subscribe only to the library revision (and
	// the sort settings), so playback, queue, and volume changes never rebuild them.
	let sort = Memo::new(move || {
		let state = state.read();
		(state.sort_field, state.sort_order)
	});
	let library = Memo::new(move || {
		let _ = library_rev();
		let (field, order) = sort();
		let state = state.peek();
		let tracks = sorted_tracks(state.tracks.values(), field, order);
		TrackRows::new(tracks.into_iter().map(|t| Rc::new(t.clone())).collect())
	});
	let albums = Memo::new(move || {
		let _ = library_rev();
		Rc::new(state.peek().albums())
	});
	let artists = Memo::new(move || {
		let _ = library_rev();
		Rc::new(state.peek().artists())
	});
	let ctx = Ctx {
		state,
		position: Signal::new(0.0),
		route: Signal::new(Route::AllSongs),
		search: Signal::new(String::new()),
		modal: Signal::new(None),
		menu: Signal::new(None),
		queue_open: Signal::new(false),
		now_playing_open: Signal::new(false),
		toasts: Signal::new(Vec::new()),
		importing: Signal::new(false),
		library_rev,
		library,
		albums,
		artists,
		artist_images: Signal::new(artist_images),
		artist_images_dirty: CopyValue::new(artist_images_dirty),
		soundcloud: Signal::new(SoundCloudView::default()),
		youtube: Signal::new(YouTubeView::default()),
		pending_volume: Signal::new(None),
		volume_seq: CopyValue::new(0),
		saver: CopyValue::new(None),
		toast_seq: CopyValue::new(0),
		toast_wake: CopyValue::new(None),
		restore_scroll: CopyValue::new(false),
	};
	(ctx, paths, warnings)
}

/// Writes queued saves on a blocking thread, one at a time, whenever it is woken.
///
/// A failure is reported once; after a successful write a new failure is reported again.
async fn run_saver(ctx: Ctx, queue: Arc<SaveQueue>, mut wake: UnboundedReceiver<()>) {
	let mut failing = false;
	while wake.recv().await.is_some() {
		while wake.try_recv().is_ok() {}
		let queue = Arc::clone(&queue);
		let result = tokio::task::spawn_blocking(move || queue.flush()).await;
		let ok = matches!(result, Ok(Ok(())));
		if !ok && !failing {
			ctx.toast(ToastKind::Error, "ライブラリを保存できませんでした");
		}
		failing = !ok;
	}
}

/// Removes toasts when their time is up. One task serves every toast.
async fn run_toast_timer(ctx: Ctx, mut wake: UnboundedReceiver<()>) {
	loop {
		let next = ctx.toasts.peek().iter().map(|t| t.deadline).min();
		match next {
			None => {
				if wake.recv().await.is_none() {
					return;
				}
			}
			Some(deadline) => {
				tokio::select! {
					() = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
					message = wake.recv() => {
						if message.is_none() {
							return;
						}
					}
				}
				ctx.expire_toasts(Instant::now());
			}
		}
	}
}

/// Polls the audio engine, advancing the queue when a track ends and publishing the position.
async fn run_playback_poller(ctx: Ctx, engine: AudioEngine) {
	let mut position = ctx.position;
	loop {
		let interval = if ctx.state.peek().is_playing {
			POLL_INTERVAL_PLAYING
		} else {
			POLL_INTERVAL_IDLE
		};
		tokio::time::sleep(interval).await;
		let snapshot = engine.snapshot();
		let (wants, error_changed) = {
			let state = ctx.state.peek();
			(
				state.wants_audio_tick(&snapshot),
				snapshot.last_error != state.last_error,
			)
		};
		if wants {
			// Only a consumed end or failure changes the queue, so only then is the state saved.
			if ctx.mutate(|s| s.handle_audio_tick(&snapshot)) {
				ctx.save();
			}
			if error_changed && let Some(error) = snapshot.last_error.clone() {
				ctx.toast(ToastKind::Error, error);
			}
		}

		let secs = {
			let state = ctx.state.peek();
			let live = snapshot.current_track_id.is_some() && snapshot.current_track_id == state.queue.current;
			if live {
				snapshot.position_secs
			} else {
				state.position_secs
			}
		};
		if (*position.peek() - secs).abs() > 0.01 {
			position.set(secs);
		}
	}
}

/// Installs [`DOCUMENT_SCRIPT`] and receives its keyboard commands.
async fn run_keyboard(ctx: Ctx) {
	let mut eval = document::eval(DOCUMENT_SCRIPT);
	while let Ok(command) = eval.recv::<String>().await {
		match command.as_str() {
			"toggle" => ctx.toggle_play(),
			"seek-back" => ctx.seek_by(-SEEK_STEP_SECS),
			"seek-forward" => ctx.seek_by(SEEK_STEP_SECS),
			"previous" => ctx.previous(),
			"next" => ctx.next(),
			"mute" => ctx.toggle_mute(),
			"shuffle" => ctx.toggle_shuffle(),
			"repeat" => ctx.cycle_repeat(),
			"queue" => ctx.toggle_queue(),
			"volume-up" => ctx.step_volume(VOLUME_STEP),
			"volume-down" => ctx.step_volume(-VOLUME_STEP),
			"escape" => {
				ctx.escape();
			}
			_ => {}
		}
	}
}

/// Native window theme matching the app theme.
fn native_theme(mode: ThemeMode) -> Theme {
	match mode {
		ThemeMode::Light => Theme::Light,
		ThemeMode::Dark => Theme::Dark,
	}
}

/// Root component.
#[component]
pub fn App() -> Element {
	let engine = use_hook(|| {
		// Streamed tracks are downloaded to the cache folder, or to a temporary one without it.
		let cache = StoragePaths::default_cache_dir().unwrap_or_else(std::env::temp_dir);
		AudioEngine::with_streams(Arc::new(Streams::new(&cache)))
	});
	let ctx = use_hook(|| {
		let (ctx, paths, warnings) = create_ctx(engine.clone());
		if let Some(paths) = paths {
			let queue = Arc::new(SaveQueue::new(paths));
			let (wake, receiver) = unbounded_channel();
			let mut saver = ctx.saver;
			saver.set(Some(SaveHandle {
				queue: Arc::clone(&queue),
				wake,
			}));
			spawn(run_saver(ctx, queue, receiver));
			// Write the image caches once when restoring cleaned them up.
			if ctx.state.peek().artworks_dirty() {
				ctx.save();
			}
			ctx.save_artist_images();
		}
		let (toast_wake, toast_receiver) = unbounded_channel();
		let mut wake = ctx.toast_wake;
		wake.set(Some(toast_wake));
		spawn(run_toast_timer(ctx, toast_receiver));
		if !warnings.is_empty() {
			spawn(async move {
				for warning in warnings {
					ctx.toast(ToastKind::Error, warning);
				}
			});
		}
		ctx
	});
	use_context_provider(|| ctx);
	use_artwork_server(ctx);
	super::streaming::use_queue_artwork(ctx);
	use_hook(|| {
		spawn(run_playback_poller(ctx, engine.clone()));
		spawn(run_keyboard(ctx));
	});
	// Artist images are looked up in the background, again whenever the library changes.
	let artist_wake = use_hook(|| {
		let (wake, receiver) = unbounded_channel();
		spawn(run_artist_image_fetcher(ctx, receiver));
		wake
	});
	use_effect(move || {
		let _ = (ctx.artists)();
		// Fails only when the fetcher stopped together with the app.
		let _ = artist_wake.send(());
	});

	use_wry_event_handler(move |event, _| {
		let closing = matches!(
			event,
			Event::WindowEvent {
				event: WindowEvent::CloseRequested,
				..
			} | Event::LoopDestroyed
		);
		if closing {
			ctx.save_before_close();
		}
	});

	let theme = use_memo(move || ctx.state.read().theme);
	// Keeps the native parts of the window (the window buttons on macOS) and the page background
	// in step with the theme.
	use_effect(move || {
		let mode = theme();
		let (r, g, b, a) = window_background(mode);
		let window = dioxus::desktop::window();
		window.set_theme(Some(native_theme(mode)));
		window.set_background_color(Some((r, g, b, a)));
		document::eval(&format!(
			"document.documentElement.dataset.theme = '{name}';\
			 document.documentElement.style.colorScheme = '{name}';\
			 document.documentElement.style.background = 'rgb({r}, {g}, {b})';\
			 document.body.style.background = 'rgb({r}, {g}, {b})';",
			name = mode.as_str(),
		));
	});
	let accent = use_memo(move || {
		let state = ctx.state.read();
		state
			.queue
			.current
			.and_then(|id| state.artwork_for(id))
			.map_or(FALLBACK_ACCENT_RGB, |artwork| artwork.accent_rgb)
	});
	let [r, g, b] = accent();

	rsx! {
		div {
			class: "app",
			"data-theme": theme().as_str(),
			style: "--ambient-color: rgb({r}, {g}, {b}); --titlebar-height: {TITLEBAR_HEIGHT}px;",
			Sidebar {}
			main { class: "main", Content {} }
			PlayerBar {}
			NowPlaying {}
			QueueDrawer {}
			TrackMenuHost {}
			ModalHost {}
			ToastStack {}
			TitleBar {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::domain::track::tests::track;

	fn job(volume: f32, artworks: Option<HashMap<ArtworkId, ArtworkAsset>>) -> SaveJob {
		SaveJob {
			state: Some(PersistedState {
				volume,
				..PersistedState::default()
			}),
			artworks,
			artist_images: None,
		}
	}

	fn images_job(images: HashMap<String, ArtistImage>) -> SaveJob {
		SaveJob {
			state: None,
			artworks: None,
			artist_images: Some(images),
		}
	}

	#[test]
	fn save_queue_merges_jobs_and_flushes_the_latest_state() {
		let dir = tempfile::tempdir().unwrap();
		let paths = StoragePaths::in_dir(dir.path());
		let queue = SaveQueue::new(paths.clone());
		let artworks = HashMap::from([(
			ArtworkId("a".to_owned()),
			ArtworkAsset {
				data_uri: "".into(),
				accent_rgb: [1, 2, 3],
			},
		)]);
		queue.push(job(0.2, Some(artworks.clone())));
		queue.push(job(0.7, None));
		queue.flush().unwrap();
		assert_eq!(load_state_from(&paths.state_file).value.volume, 0.7);
		assert_eq!(load_artworks_from(&paths.artwork_file).value, artworks);
		// Nothing pending: a second flush is a no-op.
		queue.flush().unwrap();
	}

	#[test]
	fn save_jobs_write_only_the_parts_they_carry() {
		let dir = tempfile::tempdir().unwrap();
		let paths = StoragePaths::in_dir(dir.path());
		let queue = SaveQueue::new(paths.clone());
		let images = HashMap::from([("artist".to_owned(), ArtistImage::new(None, 5))]);
		queue.push(job(0.3, None));
		queue.push(images_job(images.clone()));
		queue.flush().unwrap();
		assert_eq!(
			load_state_from(&paths.state_file).value.volume,
			0.3,
			"a later images-only job keeps the queued state"
		);
		assert_eq!(load_artist_images_from(&paths.artist_image_file).value, images);
		assert!(!paths.artwork_file.exists());

		std::fs::remove_file(&paths.state_file).unwrap();
		queue.push(images_job(HashMap::new()));
		queue.flush().unwrap();
		assert!(
			!paths.state_file.exists(),
			"an images-only job leaves the state file alone"
		);
		assert!(load_artist_images_from(&paths.artist_image_file).value.is_empty());
	}

	#[test]
	fn failed_flush_keeps_the_job_for_a_retry() {
		let dir = tempfile::tempdir().unwrap();
		// A directory where the state file should be makes every write fail.
		let blocked = dir.path().join("blocked");
		std::fs::create_dir_all(blocked.join("library.json")).unwrap();
		let queue = SaveQueue::new(StoragePaths::in_dir(&blocked));
		let mut state = PersistedState::default();
		state.tracks.push(track("Kept", "A", "B"));
		queue.push(SaveJob {
			state: Some(state),
			artworks: None,
			artist_images: None,
		});
		assert!(queue.flush().is_err());
		assert!(lock(&queue.pending).is_some(), "the job survives the failure");
	}

	#[test]
	fn native_theme_follows_the_app_theme() {
		assert_eq!(native_theme(ThemeMode::Light), Theme::Light);
		assert_eq!(native_theme(ThemeMode::Dark), Theme::Dark);
	}
}
