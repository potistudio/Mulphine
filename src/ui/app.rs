//! Root component, shared UI context, background tasks, and application-wide actions.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::content::Content;
use super::modals::{ModalHost, ToastStack, TrackMenuHost};
use super::now_playing::NowPlaying;
use super::player_bar::PlayerBar;
use super::queue_drawer::QueueDrawer;
use super::sidebar::Sidebar;
use crate::audio::metadata::{FALLBACK_ACCENT_RGB, SUPPORTED_EXTENSIONS};
use crate::audio::{AudioBackend, AudioEngine, read_track_metadata, scan_paths};
use crate::domain::{ArtworkAsset, ArtworkId, PlaylistId, ThemeMode, TrackId};
use crate::state::AppState;
use crate::storage::{
	PersistedState, StoragePaths, load_artworks_from, load_state_from, save_artworks_to, save_state_to,
};

/// Interval of the playback polling loop.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long a toast stays on screen.
const TOAST_LIFETIME: Duration = Duration::from_millis(3500);
/// Maximum number of toasts shown at once.
const MAX_TOASTS: usize = 4;
/// Step of the ←/→ seek shortcuts, in seconds.
const SEEK_STEP_SECS: f64 = 5.0;

/// Page shown in the main content area.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
	AllSongs,
	Albums,
	/// Album identified by [`super::widgets::album_key`].
	AlbumDetail(String),
	Artists,
	/// Artist identified by [`super::widgets::artist_key`].
	ArtistDetail(String),
	PlaylistDetail(PlaylistId),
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
	/// Playlist and index when the menu was opened from a playlist row.
	pub playlist_slot: Option<(PlaylistId, usize)>,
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
}

/// Snapshot handed to the background saver.
struct SaveJob {
	state: PersistedState,
	/// Present only when the artwork cache changed.
	artworks: Option<HashMap<ArtworkId, ArtworkAsset>>,
}

impl SaveJob {
	/// Combines an older job with a newer one, keeping the newest artwork snapshot.
	fn merge(self, newer: SaveJob) -> SaveJob {
		SaveJob {
			state: newer.state,
			artworks: newer.artworks.or(self.artworks),
		}
	}

	fn write(self, paths: &StoragePaths) -> std::io::Result<()> {
		save_state_to(&paths.state_file, &self.state)?;
		if let Some(artworks) = &self.artworks {
			save_artworks_to(&paths.artwork_file, artworks)?;
		}
		Ok(())
	}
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
	/// `true` from opening a file dialog until its import finished.
	import_busy: CopyValue<bool>,
	saver: CopyValue<Option<UnboundedSender<SaveJob>>>,
	toast_seq: CopyValue<u64>,
}

/// Returns the shared UI context provided by [`App`].
pub fn use_ctx() -> Ctx {
	use_context::<Ctx>()
}

impl Ctx {
	// ----- State and persistence -----

	/// Mutates the state without saving it (for transient changes such as play/pause).
	pub fn mutate<R>(self, f: impl FnOnce(&mut AppState) -> R) -> R {
		let mut state = self.state;
		let mut guard = state.write();
		f(&mut guard)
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
				state: guard.to_persisted(),
				artworks,
			};
			(result, job)
		};
		if let Some(sender) = self.saver.read().as_ref() {
			// Fails only when the saver stopped, in which case there is nothing left to do.
			let _ = sender.send(job);
		}
		result
	}

	/// Saves the current state.
	pub fn save(self) {
		self.update(|_| ());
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

	/// Closes the top-most overlay. Returns `false` when nothing was open.
	pub fn escape(self) -> bool {
		let (mut menu, mut modal, mut now_playing, mut queue) =
			(self.menu, self.modal, self.now_playing_open, self.queue_open);
		if menu.peek().is_some() {
			menu.set(None);
		} else if modal.peek().is_some() {
			modal.set(None);
		} else if *now_playing.peek() {
			now_playing.set(false);
		} else if *queue.peek() {
			queue.set(false);
		} else {
			return false;
		}
		true
	}

	// ----- Toasts -----

	/// Shows a notification that disappears after [`TOAST_LIFETIME`].
	pub fn toast(self, kind: ToastKind, message: impl Into<String>) {
		let mut seq = self.toast_seq;
		let id = {
			let mut value = seq.write();
			*value += 1;
			*value
		};
		let mut toasts = self.toasts;
		{
			let mut list = toasts.write();
			list.push(Toast {
				id,
				kind,
				message: message.into(),
			});
			let excess = list.len().saturating_sub(MAX_TOASTS);
			list.drain(..excess);
		}
		// Spawned at the root so the timer survives the component that raised the toast.
		spawn_forever(async move {
			tokio::time::sleep(TOAST_LIFETIME).await;
			toasts.write().retain(|t| t.id != id);
		});
	}

	pub fn dismiss_toast(self, id: u64) {
		let mut toasts = self.toasts;
		toasts.write().retain(|t| t.id != id);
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

	/// Changes the volume while the slider moves. Call [`Self::save`] when it is released.
	pub fn set_volume(self, volume: f32) {
		self.mutate(|s| s.set_volume(volume));
	}

	pub fn set_theme(self, mode: ThemeMode) {
		if self.state.peek().theme != mode {
			self.update(|s| s.set_theme(mode));
		}
	}

	// ----- Track actions -----

	pub fn play_next(self, track_id: TrackId) {
		self.update(|s| s.play_next(track_id));
		self.sync_position();
		self.toast(ToastKind::Success, "次に再生します");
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

	/// Lets the user pick audio files and imports them.
	pub fn import_files(self) {
		self.run_import(async {
			rfd::AsyncFileDialog::new()
				.set_title("ファイルを追加")
				.add_filter("オーディオファイル", SUPPORTED_EXTENSIONS)
				.pick_files()
				.await
				.map(|files| files.iter().map(|f| f.path().to_path_buf()).collect())
		});
	}

	/// Lets the user pick a folder and imports every audio file inside it.
	pub fn import_folder(self) {
		self.run_import(async {
			rfd::AsyncFileDialog::new()
				.set_title("フォルダを追加")
				.pick_folder()
				.await
				.map(|folder| vec![folder.path().to_path_buf()])
		});
	}

	fn run_import(self, pick: impl Future<Output = Option<Vec<PathBuf>>> + 'static) {
		let mut busy = self.import_busy;
		if *busy.peek() {
			return;
		}
		busy.set(true);
		spawn_forever(async move {
			if let Some(paths) = pick.await {
				self.import_paths(paths).await;
			}
			busy.set(false);
		});
	}

	async fn import_paths(self, paths: Vec<PathBuf>) {
		let mut importing = self.importing;
		importing.set(true);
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
			self.toast(ToastKind::Info, "追加できるオーディオファイルが見つかりませんでした");
			return;
		}
		let report = self.update(|s| s.import_tracks(imported));
		let added = report.added.len();
		let mut details = Vec::new();
		if report.duplicates > 0 {
			details.push(format!("登録済み {} 曲", report.duplicates));
		}
		if failed > 0 {
			details.push(format!("読み込み失敗 {failed} 曲"));
		}
		let details = if details.is_empty() {
			String::new()
		} else {
			format!("（{}）", details.join("・"))
		};
		let (kind, headline) = match (added, failed) {
			(0, 0) => (ToastKind::Info, "新しい曲はありませんでした".to_owned()),
			(0, _) => (ToastKind::Error, "曲を追加できませんでした".to_owned()),
			(n, _) => (ToastKind::Success, format!("{n} 曲をライブラリに追加しました")),
		};
		self.toast(kind, format!("{headline}{details}"));
	}
}

/// Document-level event handling that has to run synchronously in the webview.
///
/// - Keyboard shortcuts are captured on `window` so they work regardless of focus. Typing in text
///   fields is never intercepted, except for Escape, which closes overlays.
/// - `dragover` must be cancelled synchronously for an element to accept a drop, so rows marked
///   with `data-dnd="true"` are handled here.
const DOCUMENT_SCRIPT: &str = r#"
document.addEventListener("dragover", (event) => {
	const target = event.target instanceof Element ? event.target.closest('[data-dnd="true"]') : null;
	if (target) event.preventDefault();
});
const isTextField = (el) => {
	if (!el) return false;
	if (el.isContentEditable || el.tagName === "TEXTAREA" || el.tagName === "SELECT") return true;
	if (el.tagName !== "INPUT") return false;
	return !["range", "checkbox", "radio", "button", "submit"].includes(el.type);
};
window.addEventListener("keydown", (event) => {
	if (event.isComposing || event.keyCode === 229) return;
	const active = document.activeElement;
	const modifier = event.ctrlKey || event.metaKey;
	if (modifier && (event.key === "f" || event.key === "F")) {
		event.preventDefault();
		const search = document.getElementById("mulphine-search");
		if (search) { search.focus(); search.select(); }
		return;
	}
	if (event.key === "Escape") {
		if (active && active.id === "mulphine-search") active.blur();
		dioxus.send("escape");
		return;
	}
	if (isTextField(active) || event.altKey) return;
	const isRange = active && active.tagName === "INPUT" && active.type === "range";
	let command = null;
	if (event.code === "Space" || event.key === " ") {
		command = "toggle";
	} else if (event.key === "ArrowLeft" && !isRange) {
		command = modifier ? "previous" : "seek-back";
	} else if (event.key === "ArrowRight" && !isRange) {
		command = modifier ? "next" : "seek-forward";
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
	let (persisted, artworks) = match &paths {
		Some(paths) => {
			// Tracks whose files are missing are kept on purpose: they may live on a drive that
			// is currently disconnected.
			let state = load_state_from(&paths.state_file);
			let artworks = load_artworks_from(&paths.artwork_file);
			warnings.extend(state.warning);
			warnings.extend(artworks.warning);
			(state.value, artworks.value)
		}
		None => {
			warnings.push("保存先のフォルダが見つからないため、ライブラリは保存されません".to_owned());
			(PersistedState::default(), HashMap::new())
		}
	};
	let backend: Arc<dyn AudioBackend> = Arc::new(engine);
	let state = AppState::from_persisted(persisted, artworks, backend);
	let ctx = Ctx {
		state: Signal::new(state),
		position: Signal::new(0.0),
		route: Signal::new(Route::AllSongs),
		search: Signal::new(String::new()),
		modal: Signal::new(None),
		menu: Signal::new(None),
		queue_open: Signal::new(false),
		now_playing_open: Signal::new(false),
		toasts: Signal::new(Vec::new()),
		importing: Signal::new(false),
		import_busy: CopyValue::new(false),
		saver: CopyValue::new(None),
		toast_seq: CopyValue::new(0),
	};
	(ctx, paths, warnings)
}

/// Writes save jobs one at a time on a blocking thread, coalescing jobs that queue up meanwhile.
async fn run_saver(ctx: Ctx, paths: StoragePaths, mut jobs: UnboundedReceiver<SaveJob>) {
	let mut failing = false;
	while let Some(mut job) = jobs.recv().await {
		while let Ok(newer) = jobs.try_recv() {
			job = job.merge(newer);
		}
		let paths = paths.clone();
		let result = tokio::task::spawn_blocking(move || job.write(&paths)).await;
		let ok = matches!(result, Ok(Ok(())));
		// Report a failure once, not on every subsequent save.
		if !ok && !failing {
			ctx.toast(ToastKind::Error, "ライブラリを保存できませんでした");
		}
		failing = !ok;
	}
}

/// Polls the audio engine, advancing the queue when a track ends and publishing the position.
async fn run_playback_poller(ctx: Ctx, engine: AudioEngine) {
	let mut handled_finish = 0_u64;
	let mut position = ctx.position;
	loop {
		tokio::time::sleep(POLL_INTERVAL).await;
		let snapshot = engine.snapshot();
		let finished = snapshot
			.finished_track_event
			.is_some_and(|event| event.playback_id > handled_finish);
		let error_changed = snapshot.last_error != ctx.state.peek().last_error;
		if finished || error_changed {
			if let Some(event) = snapshot.finished_track_event {
				handled_finish = handled_finish.max(event.playback_id);
			}
			// A finished track changes the queue, so the result is saved.
			ctx.update(AppState::poll_audio);
			if error_changed {
				if let Some(error) = ctx.state.peek().last_error.clone() {
					ctx.toast(ToastKind::Error, error);
				}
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
			"escape" => {
				ctx.escape();
			}
			_ => {}
		}
	}
}

/// Root component.
#[component]
pub fn App() -> Element {
	let engine = use_hook(AudioEngine::new);
	let ctx = use_hook(|| {
		let (ctx, paths, warnings) = create_ctx(engine.clone());
		if let Some(paths) = paths {
			let (sender, receiver) = unbounded_channel();
			let mut saver = ctx.saver;
			saver.set(Some(sender));
			spawn(run_saver(ctx, paths, receiver));
		}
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
	use_hook(|| {
		spawn(run_playback_poller(ctx, engine.clone()));
		spawn(run_keyboard(ctx));
	});

	let theme = use_memo(move || ctx.state.read().theme);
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
			style: "--ambient-rgb: {r}, {g}, {b};",
			Sidebar {}
			main { class: "main", Content {} }
			PlayerBar {}
			QueueDrawer {}
			NowPlaying {}
			TrackMenuHost {}
			ModalHost {}
			ToastStack {}
		}
	}
}
