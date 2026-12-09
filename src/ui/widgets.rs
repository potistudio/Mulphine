//! Small building blocks shared by several screens.

use dioxus::prelude::*;

use super::app::{Route, TrackMenu, use_ctx};
use super::icons;
use crate::domain::{ArtworkId, PlaylistId, Track, format_duration};

/// Identifies an album in [`Route::AlbumDetail`], matching how albums are grouped.
pub fn album_key(title: &str, album_artist: &str) -> String {
	format!("{}\u{1f}{}", title.to_lowercase(), album_artist.to_lowercase())
}

/// Identifies an artist in [`Route::ArtistDetail`], matching how artists are grouped.
pub fn artist_key(name: &str) -> String {
	name.to_lowercase()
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

/// Album artwork, or a placeholder when there is none.
///
/// Artwork ids are content hashes, so the image for an id never changes and is read without
/// subscribing to the state.
#[component]
pub fn Artwork(artwork_id: Option<ArtworkId>, #[props(default, into)] class: String) -> Element {
	let ctx = use_ctx();
	let uri = artwork_id
		.as_ref()
		.and_then(|id| ctx.state.peek().artworks.get(id).map(|asset| asset.data_uri.clone()));
	rsx! {
		div { class: "artwork {class}",
			if let Some(uri) = uri {
				img { src: "{uri}", alt: "", draggable: "false" }
			} else {
				div { class: "artwork-placeholder", {icons::music_note()} }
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
#[component]
pub fn VolumeControl(#[props(default, into)] class: String) -> Element {
	let ctx = use_ctx();
	let (volume, muted) = {
		let state = ctx.state.read();
		(state.volume, state.muted)
	};
	let shown = if muted { 0.0 } else { volume };
	let percent = shown * 100.0;
	let label = if muted { "消音を解除" } else { "消音" };

	rsx! {
		div { class: "volume {class}",
			button {
				class: "icon-button small",
				title: label,
				"aria-label": label,
				onclick: move |_| ctx.toggle_mute(),
				if muted || volume <= 0.0 {
					{icons::volume_mute()}
				} else if volume < 0.5 {
					{icons::volume_low()}
				} else {
					{icons::volume_high()}
				}
			}
			input {
				class: "range",
				r#type: "range",
				"aria-label": "音量",
				min: "0",
				max: "1",
				step: "0.01",
				value: "{shown}",
				style: "--fill: {percent}%;",
				oninput: move |event| {
					if let Ok(value) = event.value().parse::<f32>() {
						ctx.set_volume(value);
					}
				},
				onchange: move |_| ctx.save(),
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

impl DragState {
	/// Ends the drag and returns `(from, to)` when it moves a row.
	pub fn finish(mut self, to: usize) -> Option<(usize, usize)> {
		let from = self.from.take();
		self.over.set(None);
		from.filter(|&from| from != to).map(|from| (from, to))
	}

	pub fn cancel(mut self) {
		self.from.set(None);
		self.over.set(None);
	}

	/// Index to highlight as drop target.
	pub fn target(&self) -> Option<usize> {
		let (from, over) = ((self.from)(), (self.over)());
		over.filter(|&over| from.is_some_and(|from| from != over))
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

/// One song in a track list.
#[component]
pub fn TrackRow(
	track: Track,
	lead: RowLead,
	#[props(default = true)] show_album: bool,
	is_current: bool,
	is_playing: bool,
	slot: Option<PlaylistSlot>,
	#[props(default)] drop_target: bool,
	on_play: EventHandler<()>,
) -> Element {
	let ctx = use_ctx();
	let id = track.id;
	let duration = format_duration(track.duration_secs);
	let album_route = Route::AlbumDetail(album_key(&track.album, track.display_album_artist()));
	let artist_route = Route::ArtistDetail(artist_key(&track.artist));
	let playlist_slot = slot.map(|s| (s.playlist_id, s.index));
	let class = format!(
		"track-row{}{}{}{}",
		if show_album { " with-album" } else { " no-album" },
		if is_current { " current" } else { "" },
		if slot.is_some() { " reorderable" } else { "" },
		if drop_target { " drop-target" } else { "" },
	);
	let open_menu = move |event: MouseEvent| {
		event.prevent_default();
		event.stop_propagation();
		let point = event.client_coordinates();
		let mut menu = ctx.menu;
		menu.set(Some(TrackMenu {
			track_id: id,
			x: point.x,
			y: point.y,
			playlist_slot,
		}));
	};

	rsx! {
		div {
			class,
			role: "row",
			draggable: if slot.is_some() { "true" } else { "false" },
			"data-dnd": slot.is_some(),
			ondoubleclick: move |_| on_play.call(()),
			oncontextmenu: open_menu,
			ondragstart: move |_| {
				if let Some(mut slot) = slot {
					slot.drag.from.set(Some(slot.index));
				}
			},
			ondragover: move |event| {
				if let Some(mut slot) = slot {
					event.prevent_default();
					if *slot.drag.over.peek() != Some(slot.index) {
						slot.drag.over.set(Some(slot.index));
					}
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
				div { class: "cell grip", title: "ドラッグして並べ替え", {icons::grip()} }
			}
			div { class: "cell lead",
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
			div { class: "cell title",
				span { class: "ellipsis", title: "{track.title}", "{track.title}" }
			}
			div { class: "cell artist",
				span {
					class: "ellipsis link",
					onclick: move |_| ctx.navigate(artist_route.clone()),
					"{track.artist}"
				}
			}
			if show_album {
				div { class: "cell album",
					span {
						class: "ellipsis link",
						onclick: move |_| ctx.navigate(album_route.clone()),
						"{track.album}"
					}
				}
			}
			div {
				class: "cell actions",
				ondoubleclick: move |event| event.stop_propagation(),
				button {
					class: "row-action",
					title: "次に再生",
					onclick: move |_| ctx.play_next(id),
					{icons::play_next()}
				}
				button {
					class: "row-action",
					title: "キューに追加",
					onclick: move |_| ctx.add_to_queue(id),
					{icons::play_last()}
				}
				if let Some(slot) = slot {
					button {
						class: "row-action",
						title: "上へ移動",
						disabled: slot.index == 0,
						onclick: move |_| {
							ctx.update(|s| s.playlists.reorder_track(slot.playlist_id, slot.index, slot.index.saturating_sub(1)).is_ok());
						},
						{icons::arrow_up()}
					}
					button {
						class: "row-action",
						title: "下へ移動",
						disabled: slot.index + 1 >= slot.len,
						onclick: move |_| {
							ctx.update(|s| s.playlists.reorder_track(slot.playlist_id, slot.index, slot.index + 1).is_ok());
						},
						{icons::arrow_down()}
					}
					button {
						class: "row-action",
						title: "プレイリストから削除",
						onclick: move |_| {
							ctx.update(|s| s.playlists.remove_track_at(slot.playlist_id, slot.index).is_ok());
						},
						{icons::close()}
					}
				} else {
					button {
						class: "row-action",
						title: "プレイリストに追加",
						onclick: move |_| ctx.open_modal(super::app::Modal::AddToPlaylist(id)),
						{icons::plus()}
					}
					button {
						class: "row-action danger",
						title: "ライブラリから削除",
						onclick: move |_| ctx.open_modal(super::app::Modal::RemoveTrack(id)),
						{icons::trash()}
					}
				}
				button {
					class: "row-action",
					title: "その他",
					onclick: open_menu,
					{icons::more_horiz()}
				}
			}
			div { class: "cell duration", "{duration}" }
		}
	}
}

/// Header row of a track list.
#[component]
pub fn TrackListHeader(#[props(default = true)] show_album: bool, #[props(default)] reorderable: bool) -> Element {
	let class = format!(
		"track-row header{}{}",
		if show_album { " with-album" } else { " no-album" },
		if reorderable { " reorderable" } else { "" },
	);
	rsx! {
		div { class, role: "row",
			if reorderable {
				div { class: "cell grip" }
			}
			div { class: "cell lead" }
			div { class: "cell title", "曲名" }
			div { class: "cell artist", "アーティスト" }
			if show_album {
				div { class: "cell album", "アルバム" }
			}
			div { class: "cell actions" }
			div { class: "cell duration", title: "再生時間", {icons::clock()} }
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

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
	fn keys_are_case_insensitive() {
		assert_eq!(
			album_key("Abbey Road", "The Beatles"),
			album_key("abbey road", "THE BEATLES")
		);
		assert_ne!(album_key("A", "B"), album_key("AB", ""));
		assert_eq!(artist_key("Aimer"), "aimer");
	}
}
