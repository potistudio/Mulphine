//! Small building blocks shared by several screens.

use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use dioxus::prelude::*;

use super::app::{Ctx, Route, TrackMenu, use_ctx};
use super::artwork_server::{artist_image_url, artwork_url};
use super::icons;
use crate::audio::metadata::SUPPORTED_EXTENSIONS;
use crate::domain::{ArtworkId, PlaybackQueue, PlaylistId, Track, TrackId, artist_key, format_duration};

/// An immutable list of tracks shared between renders without copying the tracks.
///
/// Two lists are equal only when they are the same allocation, so comparing props is O(1). A new
/// list is built whenever its content may have changed.
#[derive(Clone, Debug, Default)]
pub struct TrackRows(Rc<[Rc<Track>]>);

impl TrackRows {
	/// Wraps `tracks`.
	pub fn new(tracks: Vec<Rc<Track>>) -> Self {
		Self(tracks.into())
	}

	/// Ids of the tracks, in order.
	pub fn ids(&self) -> Vec<TrackId> {
		self.0.iter().map(|t| t.id).collect()
	}
}

impl std::ops::Deref for TrackRows {
	type Target = [Rc<Track>];

	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

impl PartialEq for TrackRows {
	fn eq(&self, other: &Self) -> bool {
		Rc::ptr_eq(&self.0, &other.0)
	}
}

/// The current track and whether it plays, re-rendering the caller only when one of them changes.
pub fn use_playback_marker() -> Memo<(Option<TrackId>, bool)> {
	let ctx = use_ctx();
	use_memo(move || {
		let state = ctx.state.read();
		(state.queue.current, state.is_playing)
	})
}

/// Formats a total running time the way Apple Music does, e.g. `2時間15分` or `42分`.
pub fn format_total(secs: f64) -> String {
	let minutes = if secs.is_finite() && secs > 0.0 {
		(secs / 60.0).round() as u64
	} else {
		0
	};
	match (minutes / 60, minutes % 60) {
		(0, m) => format!("{m}分"),
		(h, 0) => format!("{h}時間"),
		(h, m) => format!("{h}時間{m}分"),
	}
}

/// `"12曲・48分"`.
pub fn summary_line(count: usize, total_secs: f64) -> String {
	format!("{count}曲・{}", format_total(total_secs))
}

/// Address of an album artwork, if the library has it.
///
/// The image is loaded from its [`artwork_url`], so it does not travel with the page. Artwork ids
/// are content hashes, so the image for an id never changes and is looked up without subscribing
/// to the state.
fn library_artwork_url(ctx: Ctx, artwork_id: Option<&ArtworkId>) -> Option<String> {
	artwork_id
		.filter(|id| ctx.state.peek().artworks.contains_key(*id))
		.map(artwork_url)
}

/// Album artwork, or a placeholder when there is none.
#[component]
pub fn Artwork(artwork_id: Option<ArtworkId>, #[props(default, into)] class: String) -> Element {
	let ctx = use_ctx();
	let url = library_artwork_url(ctx, artwork_id.as_ref());
	rsx! {
		div { class: "artwork {class}",
			if let Some(url) = url {
				img { src: "{url}", alt: "", draggable: "false" }
			} else {
				div { class: "artwork-placeholder", {icons::music_note()} }
			}
		}
	}
}

/// One artwork layer of a [`CurrentArtwork`].
#[derive(Clone, Debug, PartialEq)]
struct ArtworkSlide {
	/// Number of the track change that brought the artwork in. Keys its element, so the artwork on
	/// show keeps its element when it starts sliding out.
	serial: u64,
	artwork_id: Option<ArtworkId>,
	/// Animation class: empty at rest, otherwise which way the artwork slides in or out.
	class: &'static str,
}

/// Turns changes of the current track into the artwork layers of a [`CurrentArtwork`].
#[derive(Default)]
struct ArtworkSlides {
	/// The track whose artwork is on show, or `None` before the first update.
	shown: Option<Option<TrackId>>,
	slides: Vec<ArtworkSlide>,
}

impl ArtworkSlides {
	/// Follows the current track of `queue`, whose artwork is `artwork_id`, and returns the layers.
	///
	/// The first artwork shows at rest. When the track changes, the artwork on show slides out and
	/// the new one follows it in: to the left when the old track went into the history, to the
	/// right when it went back among the upcoming tracks ("previous"). An artwork still sliding out
	/// from an earlier change is dropped.
	fn update(&mut self, queue: &PlaybackQueue, artwork_id: Option<ArtworkId>) -> Vec<ArtworkSlide> {
		let track = queue.current;
		match self.shown.replace(track) {
			None => {
				self.slides = vec![ArtworkSlide {
					serial: 0,
					artwork_id,
					class: "",
				}]
			}
			Some(old) if old == track => {
				// The same track: only its artwork may change, which needs no movement.
				if let Some(on_show) = self.slides.last_mut() {
					on_show.artwork_id = artwork_id;
				}
			}
			Some(old) => {
				let back = old.is_some_and(|old| queue.history.last() != Some(&old) && queue.upcoming.contains(&old));
				let (out, into) = if back {
					("slide-out-back", "slide-in-back")
				} else {
					("slide-out", "slide-in")
				};
				let leaving = self.slides.pop().map(|slide| ArtworkSlide { class: out, ..slide });
				let serial = leaving.as_ref().map_or(0, |slide| slide.serial + 1);
				let entering = ArtworkSlide {
					serial,
					artwork_id,
					class: into,
				};
				self.slides = leaving.into_iter().chain([entering]).collect();
			}
		}
		self.slides.clone()
	}
}

/// Artwork layers of the current track, re-rendering only when they change.
fn use_artwork_slides() -> Memo<Vec<ArtworkSlide>> {
	let ctx = use_ctx();
	// Kept outside the memo, whose closure is replaced on every render.
	let mut slides = use_hook(|| CopyValue::new(ArtworkSlides::default()));
	use_memo(move || {
		let state = ctx.state.read();
		let artwork_id = state.current_track().and_then(|track| track.artwork_id.clone());
		slides.write().update(&state.queue, artwork_id)
	})
}

/// Artwork of the current track that slides sideways when the track changes: to the left when
/// playback moves on and to the right when it goes back.
///
/// `class` sizes the box the artwork rests in. The artwork leaves it while sliding, unclipped.
#[component]
pub fn CurrentArtwork(#[props(into)] class: String) -> Element {
	let slides = use_artwork_slides();
	rsx! {
		div { class: "artwork-slider {class}",
			for slide in slides() {
				Artwork { key: "{slide.serial}", artwork_id: slide.artwork_id, class: slide.class }
			}
		}
	}
}

/// Photo of an artist looked up online, or the artist's album artwork until one is found.
///
/// The photo arrives in the background, so this follows the artist images, but re-renders only
/// when the photo of this artist changes. Like the artwork, it is loaded from its
/// [`artist_image_url`] instead of travelling with the page. The frame stays in place when it
/// arrives; only the image fades in.
#[component]
pub fn ArtistArtwork(name: String, artwork_id: Option<ArtworkId>, #[props(default, into)] class: String) -> Element {
	let ctx = use_ctx();
	let photo = use_memo(use_reactive!(|name| {
		let key = artist_key(&name);
		let images = ctx.artist_images.read();
		let image = images.get(&key).filter(|image| image.asset.is_some())?;
		Some(artist_image_url(&key, image.checked_at))
	}));
	let photo = photo();
	let artwork = if photo.is_none() {
		library_artwork_url(ctx, artwork_id.as_ref())
	} else {
		None
	};
	rsx! {
		div { class: "artwork {class}",
			// Separate branches, so that an arriving photo replaces the artwork with a new image that
			// fades in.
			if let Some(url) = photo {
				img { src: "{url}", alt: "", draggable: "false" }
			} else if let Some(url) = artwork {
				img { src: "{url}", alt: "", draggable: "false" }
			} else {
				div { class: "artwork-placeholder", {icons::artist()} }
			}
		}
	}
}

/// Animated three-bar equalizer marking the current track.
#[component]
pub fn Equalizer(playing: bool) -> Element {
	rsx! {
		span {
			class: if playing { "eq" } else { "eq paused" },
			"aria-hidden": "true",
			span {}
			span {}
			span {}
		}
	}
}

/// Seek bar with elapsed and remaining time.
///
/// While the thumb is dragged the preview lives in local state, so the audio is only sought once
/// on release and the polling loop cannot make the thumb jump back.
#[component]
pub fn Scrubber(duration: f64, #[props(default, into)] class: String) -> Element {
	let ctx = use_ctx();
	let mut preview = use_signal(|| None::<f64>);
	let duration = if duration.is_finite() { duration.max(0.0) } else { 0.0 };
	let position = preview().unwrap_or_else(|| (ctx.position)()).clamp(0.0, duration);
	let percent = if duration > 0.0 {
		position / duration * 100.0
	} else {
		0.0
	};
	let elapsed = format_duration(position);
	let remaining = format_duration(duration - position);
	let dragging = if preview().is_some() { " dragging" } else { "" };

	rsx! {
		div { class: "scrubber {class}{dragging}",
			span { class: "time elapsed", "{elapsed}" }
			input {
				class: "range",
				r#type: "range",
				"aria-label": "再生位置",
				min: "0",
				max: "{duration}",
				step: "0.1",
				value: "{position}",
				disabled: duration <= 0.0,
				style: "--fill: {percent}%;",
				oninput: move |event| preview.set(event.value().parse::<f64>().ok()),
				onchange: move |event| {
					if let Ok(secs) = event.value().parse::<f64>() {
						ctx.seek_to(secs);
					}
					preview.set(None);
				},
			}
			span { class: "time remaining", "-{remaining}" }
		}
	}
}

/// Mute button and volume slider.
///
/// While the thumb is dragged the value lives in local state and only the audio output follows
/// it; the state is updated and saved once on release, so dragging does not re-render the app.
#[component]
pub fn VolumeControl(#[props(default, into)] class: String) -> Element {
	let ctx = use_ctx();
	let mut preview = use_signal(|| None::<f32>);
	let levels = use_memo(move || {
		let state = ctx.state.read();
		(state.volume, state.muted)
	});
	let (volume, muted) = levels();
	// A keyboard volume step is heard at once but saved a moment later; show it meanwhile.
	let pending = (ctx.pending_volume)();
	let shown = preview().or(pending).unwrap_or(if muted { 0.0 } else { volume });
	let percent = shown * 100.0;
	let label = if muted { "ミュートを解除" } else { "ミュート" };

	rsx! {
		div { class: "volume {class}",
			button {
				class: "icon-button small",
				title: label,
				"aria-label": label,
				"aria-pressed": muted,
				onclick: move |_| ctx.toggle_mute(),
				if shown <= 0.0 {
					{icons::volume_mute()}
				} else if shown < 0.5 {
					{icons::volume_low()}
				} else {
					{icons::volume_high()}
				}
			}
			input {
				class: "range",
				r#type: "range",
				"aria-label": "音量",
				"aria-valuetext": format!("{}%", percent.round()),
				min: "0",
				max: "1",
				step: "0.01",
				value: "{shown}",
				style: "--fill: {percent}%;",
				oninput: move |event| {
					if let Ok(value) = event.value().parse::<f32>() {
						preview.set(Some(value));
						ctx.preview_volume(value);
					}
				},
				onchange: move |event| {
					if let Ok(value) = event.value().parse::<f32>() {
						ctx.commit_volume(value);
					}
					preview.set(None);
				},
			}
		}
	}
}

/// What the first column of a track row shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowLead {
	Artwork,
	/// Track or list number.
	Number(usize),
}

/// Side of a row where a dragged row will land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropEdge {
	Top,
	Bottom,
}

impl DropEdge {
	/// Row class showing the drop indicator.
	pub fn class(self) -> &'static str {
		match self {
			Self::Top => " drop-before",
			Self::Bottom => " drop-after",
		}
	}
}

/// Drag-and-drop state shared by the rows of one list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DragState {
	/// Index of the row being dragged.
	pub from: Signal<Option<usize>>,
	/// Index of the row under the pointer.
	pub over: Signal<Option<usize>>,
}

/// Creates the drag-and-drop state of a list, owned by the calling component.
pub fn use_drag_state() -> DragState {
	use_hook(|| DragState {
		from: Signal::new(None),
		over: Signal::new(None),
	})
}

/// Where a row dragged from `from` lands when dropped on `over`.
///
/// Moving down inserts after the target and moving up inserts before it, matching
/// `reorder_track(from, over)`.
pub fn drop_edge(from: usize, over: usize) -> Option<DropEdge> {
	match from.cmp(&over) {
		std::cmp::Ordering::Less => Some(DropEdge::Bottom),
		std::cmp::Ordering::Greater => Some(DropEdge::Top),
		std::cmp::Ordering::Equal => None,
	}
}

/// The move a drop performs, or `None` when no row is dragged or it lands on itself.
fn drop_move(from: Option<usize>, to: usize) -> Option<(usize, usize)> {
	from.filter(|&from| from != to).map(|from| (from, to))
}

impl DragState {
	/// Starts dragging the row at `index`.
	pub fn start(mut self, index: usize) {
		self.from.set(Some(index));
		// A drop target left over from an earlier drag must not show an indicator.
		if self.over.peek().is_some() {
			self.over.set(None);
		}
	}

	/// Marks the row at `index` as the one under the pointer.
	///
	/// Ignored unless a row of this list is being dragged, so a drag from another list never
	/// leaves a stale target behind.
	pub fn enter(mut self, index: usize) {
		if self.from.peek().is_none() {
			return;
		}
		if *self.over.peek() != Some(index) {
			self.over.set(Some(index));
		}
	}

	/// Clears the drop indicator when the pointer leaves the row at `index`.
	pub fn leave(mut self, index: usize) {
		if *self.over.peek() == Some(index) {
			self.over.set(None);
		}
	}

	/// Ends the drag and returns `(from, to)` when it moves a row.
	pub fn finish(mut self, to: usize) -> Option<(usize, usize)> {
		let from = self.from.take();
		self.over.set(None);
		drop_move(from, to)
	}

	pub fn cancel(mut self) {
		if self.from.peek().is_some() {
			self.from.set(None);
		}
		if self.over.peek().is_some() {
			self.over.set(None);
		}
	}

	/// `true` while a row of this list is dragged. Subscribes the caller.
	pub fn active(&self) -> bool {
		(self.from)().is_some()
	}

	/// Drop indicator of the row at `index`. Subscribes the caller.
	pub fn edge(&self, index: usize) -> Option<DropEdge> {
		let (from, over) = ((self.from)(), (self.over)());
		match (from, over) {
			(Some(from), Some(over)) if over == index => drop_edge(from, over),
			_ => None,
		}
	}

	/// `true` for the row being dragged. Subscribes the caller.
	pub fn is_dragging(&self, index: usize) -> bool {
		(self.from)() == Some(index)
	}
}

/// A row that belongs to a playlist and can be reordered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaylistSlot {
	pub playlist_id: PlaylistId,
	pub index: usize,
	pub len: usize,
	pub drag: DragState,
}

/// Opens the track context menu below `anchor`, or at the pointer when the element cannot be
/// measured.
pub fn open_menu_at(mut signal: Signal<Option<TrackMenu>>, menu: TrackMenu, anchor: Option<Rc<MountedData>>) {
	let Some(anchor) = anchor else {
		signal.set(Some(menu));
		return;
	};
	spawn(async move {
		let placed = match anchor.get_client_rect().await {
			Ok(rect) => TrackMenu {
				x: rect.min_x(),
				y: rect.max_y() + 4.0,
				..menu
			},
			Err(_) => menu,
		};
		signal.set(Some(placed));
	});
}

/// Height in pixels of a [`TrackRow`] in a list that renders only its visible rows
/// (`.track-rows > .track-row` in the stylesheet).
pub const TRACK_ROW_HEIGHT: f64 = 52.0;

/// One song in a track list.
///
/// The drop indicator and the dragged state come in as props computed by the list, so that only
/// the affected rows re-render while dragging. `stripe` shades every other row, and `row_index`
/// is the row's position in the whole table, which may render only some of its rows.
#[component]
pub fn TrackRow(
	track: Rc<Track>,
	lead: RowLead,
	#[props(default = true)] show_album: bool,
	is_current: bool,
	is_playing: bool,
	#[props(default)] stripe: bool,
	row_index: Option<usize>,
	slot: Option<PlaylistSlot>,
	#[props(default)] drop_edge: Option<DropEdge>,
	#[props(default)] dragging: bool,
	on_play: EventHandler<()>,
) -> Element {
	let ctx = use_ctx();
	let mut more_button = use_signal(|| None::<Rc<MountedData>>);
	let id = track.id;
	let duration = format_duration(track.duration_secs);
	let album_route = Route::AlbumDetail(track.album_key());
	let artist_route = Route::ArtistDetail(artist_key(&track.artist));
	let playlist = slot.map(|s| s.playlist_id);
	let class = format!(
		"track-row{}{}{}{}{}{}",
		if show_album { " with-album" } else { " no-album" },
		if is_current { " current" } else { "" },
		if stripe { " stripe" } else { "" },
		if slot.is_some() { " reorderable" } else { "" },
		drop_edge.map_or("", DropEdge::class),
		if dragging { " dragging" } else { "" },
	);
	let menu_at = move |x: f64, y: f64| TrackMenu {
		track_id: id,
		x,
		y,
		playlist,
	};
	let play_label = if is_current && is_playing {
		format!("「{}」を一時停止", track.title)
	} else {
		format!("「{}」を再生", track.title)
	};
	let more_label = format!("「{}」のその他の操作", track.title);

	rsx! {
		div {
			class,
			role: "row",
			"aria-rowindex": row_index,
			"aria-current": if is_current { "true" } else { "false" },
			draggable: if slot.is_some() { "true" } else { "false" },
			"data-dnd": slot.is_some(),
			"data-dnd-group": if slot.is_some() { "playlist" } else { "" },
			ondoubleclick: move |_| on_play.call(()),
			oncontextmenu: move |event| {
				event.prevent_default();
				event.stop_propagation();
				let point = event.client_coordinates();
				let mut menu = ctx.menu;
				menu.set(Some(menu_at(point.x, point.y)));
			},
			ondragstart: move |_| {
				if let Some(slot) = slot {
					slot.drag.start(slot.index);
				}
			},
			ondragover: move |event| {
				if let Some(slot) = slot {
					event.prevent_default();
					slot.drag.enter(slot.index);
				}
			},
			ondragleave: move |_| {
				if let Some(slot) = slot {
					slot.drag.leave(slot.index);
				}
			},
			ondrop: move |event| {
				if let Some(slot) = slot {
					event.prevent_default();
					if let Some((from, to)) = slot.drag.finish(slot.index) {
						ctx.update(|s| s.playlists.reorder_track(slot.playlist_id, from, to).is_ok());
					}
				}
			},
			ondragend: move |_| {
				if let Some(slot) = slot {
					slot.drag.cancel();
				}
			},
			if slot.is_some() {
				div {
					class: "cell grip",
					role: "cell",
					title: "ドラッグして並べ替え",
					{icons::grip()}
				}
			}
			div { class: "cell lead", role: "cell",
				{
					match lead {
						RowLead::Artwork => rsx! {
							Artwork { artwork_id: track.artwork_id.clone(), class: "thumb" }
						},
						RowLead::Number(number) => rsx! {
							span { class: "track-number", "{number}" }
						},
					}
				}
				if is_current {
					div { class: "lead-now",
						Equalizer { playing: is_playing }
					}
				}
				button {
					class: "lead-play",
					title: if is_current && is_playing { "一時停止" } else { "再生" },
					"aria-label": play_label,
					ondoubleclick: move |event| event.stop_propagation(),
					onclick: move |_| {
						if is_current {
							ctx.toggle_play();
						} else {
							on_play.call(());
						}
					},
					if is_current && is_playing {
						{icons::pause()}
					} else {
						{icons::play()}
					}
				}
			}
			div { class: "cell title", role: "cell",
				span { class: "ellipsis", title: "{track.title}", "{track.title}" }
			}
			div { class: "cell artist", role: "cell",
				button {
					class: "link ellipsis",
					title: "{track.artist}",
					ondoubleclick: move |event| event.stop_propagation(),
					onclick: move |_| ctx.navigate(artist_route.clone()),
					"{track.artist}"
				}
			}
			if show_album {
				div { class: "cell album", role: "cell",
					button {
						class: "link ellipsis",
						title: "{track.album}",
						ondoubleclick: move |event| event.stop_propagation(),
						onclick: move |_| ctx.navigate(album_route.clone()),
						"{track.album}"
					}
				}
			}
			div {
				class: "cell actions",
				role: "cell",
				ondoubleclick: move |event| event.stop_propagation(),
				if let Some(slot) = slot {
					button {
						class: "row-action",
						title: "上へ移動",
						"aria-label": "上へ移動",
						disabled: slot.index == 0,
						onclick: move |_| {
							ctx.update(|s| s.playlists.reorder_track(slot.playlist_id, slot.index, slot.index.saturating_sub(1)).is_ok());
						},
						{icons::arrow_up()}
					}
					button {
						class: "row-action",
						title: "下へ移動",
						"aria-label": "下へ移動",
						disabled: slot.index + 1 >= slot.len,
						onclick: move |_| {
							ctx.update(|s| s.playlists.reorder_track(slot.playlist_id, slot.index, slot.index + 1).is_ok());
						},
						{icons::arrow_down()}
					}
				}
				button {
					class: "row-action",
					title: "その他",
					"aria-label": more_label,
					"aria-haspopup": "menu",
					onmounted: move |event| more_button.set(Some(event.data())),
					onclick: move |event| {
						event.stop_propagation();
						let point = event.client_coordinates();
						open_menu_at(ctx.menu, menu_at(point.x, point.y), more_button.peek().clone());
					},
					{icons::more_horiz()}
				}
			}
			div { class: "cell duration", role: "cell", "{duration}" }
		}
	}
}

/// Header row of a track list, the first row of its table.
#[component]
pub fn TrackListHeader(#[props(default = true)] show_album: bool, #[props(default)] reorderable: bool) -> Element {
	let class = format!(
		"track-row header{}{}",
		if show_album { " with-album" } else { " no-album" },
		if reorderable { " reorderable" } else { "" },
	);
	rsx! {
		div { class, role: "row", "aria-rowindex": 1,
			if reorderable {
				div { class: "cell grip", role: "columnheader", "aria-label": "並べ替え" }
			}
			div { class: "cell lead", role: "columnheader", "aria-label": "再生" }
			div { class: "cell title", role: "columnheader", "曲名" }
			div { class: "cell artist", role: "columnheader", "アーティスト" }
			if show_album {
				div { class: "cell album", role: "columnheader", "アルバム" }
			}
			div { class: "cell actions", role: "columnheader", "aria-label": "操作" }
			div {
				class: "cell duration",
				role: "columnheader",
				title: "再生時間",
				"aria-label": "再生時間",
				{icons::clock()}
			}
		}
	}
}

/// What an [`ImportButton`] lets the user pick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImportKind {
	/// Audio files.
	Files,
	/// Folders, scanned for audio files.
	Folders,
}

/// A button that opens the native file or folder picker and imports what the user picked.
///
/// Dioxus desktop opens the native picker when an `<input type="file">` is clicked, so the button
/// clicks a hidden one.
#[component]
pub fn ImportButton(kind: ImportKind, class: &'static str, disabled: bool, children: Element) -> Element {
	let ctx = use_ctx();
	let input_id = use_hook(|| {
		static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
		format!("import-input-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
	});
	let accept = use_hook(|| {
		SUPPORTED_EXTENSIONS
			.iter()
			.map(|ext| format!(".{ext}"))
			.collect::<Vec<_>>()
			.join(",")
	});
	let click_input = format!("document.getElementById('{input_id}').click()");
	rsx! {
		button {
			class,
			disabled,
			onclick: move |_| {
				document::eval(&click_input);
			},
			{children}
		}
		input {
			id: input_id,
			r#type: "file",
			hidden: true,
			multiple: true,
			directory: kind == ImportKind::Folders,
			accept,
			onchange: move |evt| ctx.import(evt.files().iter().map(dioxus::html::FileData::path).collect()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn art(name: &str) -> Option<ArtworkId> {
		Some(ArtworkId(name.to_owned()))
	}

	fn slide(serial: u64, artwork: &str, class: &'static str) -> ArtworkSlide {
		ArtworkSlide {
			serial,
			artwork_id: art(artwork),
			class,
		}
	}

	#[test]
	fn artwork_slides_left_when_moving_on_and_right_when_going_back() {
		let [a, b, c] = std::array::from_fn(|_| TrackId::random());
		let mut queue = PlaybackQueue::default();
		let mut slides = ArtworkSlides::default();
		queue.play_from_list(&[a, b, c], 0);
		assert_eq!(
			slides.update(&queue, art("a")),
			[slide(0, "a", "")],
			"the first artwork rests"
		);

		queue.next(false);
		assert_eq!(
			slides.update(&queue, art("b")),
			[slide(0, "a", "slide-out"), slide(1, "b", "slide-in")]
		);

		queue.previous_or_restart(0.0);
		assert_eq!(
			slides.update(&queue, art("a")),
			[slide(1, "b", "slide-out-back"), slide(2, "a", "slide-in-back")]
		);
	}

	#[test]
	fn jumping_back_in_the_history_slides_right() {
		let [a, b, c] = std::array::from_fn(|_| TrackId::random());
		let mut queue = PlaybackQueue::default();
		queue.play_from_list(&[a, b, c], 0);
		queue.next(false);
		queue.next(false);
		let mut slides = ArtworkSlides::default();
		slides.update(&queue, art("c"));

		queue.jump_to_history(0);
		assert_eq!(
			slides.update(&queue, art("a")),
			[slide(0, "c", "slide-out-back"), slide(1, "a", "slide-in-back")]
		);
	}

	#[test]
	fn artwork_rests_while_the_track_stays() {
		let a = TrackId::random();
		let mut queue = PlaybackQueue::default();
		queue.play_from_list(&[a], 0);
		let mut slides = ArtworkSlides::default();
		slides.update(&queue, None);
		// The same track's artwork arriving later replaces the placeholder in place.
		assert_eq!(slides.update(&queue, art("a")), [slide(0, "a", "")]);
	}

	#[test]
	fn a_new_change_drops_the_artwork_still_sliding_out() {
		let [a, b, c] = std::array::from_fn(|_| TrackId::random());
		let mut queue = PlaybackQueue::default();
		queue.play_from_list(&[a, b, c], 0);
		let mut slides = ArtworkSlides::default();
		slides.update(&queue, art("a"));
		queue.next(false);
		slides.update(&queue, art("b"));

		queue.next(false);
		assert_eq!(
			slides.update(&queue, art("c")),
			[slide(1, "b", "slide-out"), slide(2, "c", "slide-in")]
		);
	}

	#[test]
	fn formats_totals_like_apple_music() {
		assert_eq!(format_total(0.0), "0分");
		assert_eq!(format_total(f64::NAN), "0分");
		assert_eq!(format_total(42.0 * 60.0), "42分");
		assert_eq!(format_total(3600.0), "1時間");
		assert_eq!(format_total(2.0 * 3600.0 + 15.0 * 60.0 + 10.0), "2時間15分");
		assert_eq!(summary_line(12, 48.0 * 60.0), "12曲・48分");
	}

	#[test]
	fn drop_edge_follows_the_drag_direction() {
		assert_eq!(drop_edge(0, 3), Some(DropEdge::Bottom));
		assert_eq!(drop_edge(3, 0), Some(DropEdge::Top));
		assert_eq!(drop_edge(2, 2), None);
		assert_eq!(DropEdge::Top.class(), " drop-before");
		assert_eq!(DropEdge::Bottom.class(), " drop-after");
	}

	#[test]
	fn drops_only_move_a_row_that_changes_place() {
		assert_eq!(drop_move(None, 2), None, "no drag in progress");
		assert_eq!(drop_move(Some(2), 2), None, "dropping on itself moves nothing");
		assert_eq!(drop_move(Some(0), 4), Some((0, 4)));
		assert_eq!(drop_move(Some(4), 0), Some((4, 0)));
	}
}
