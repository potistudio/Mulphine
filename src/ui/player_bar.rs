//! Floating playback bar at the bottom of the window.

use std::sync::Arc;

use dioxus::prelude::*;

use super::app::{Route, use_ctx};
use super::artwork_server::decode_data_uri;
use super::icons;
use super::widgets::{Artwork, Scrubber, VolumeControl};
use crate::audio::metadata::{ARTWORK_GRADIENT_STOPS, artwork_gradient_rgb, decode_artwork};
use crate::domain::{ArtworkId, RepeatMode, artist_key};

/// Largest queue length the badge spells out.
const BADGE_MAX: usize = 99;

/// What the bar shows about the current track.
#[derive(Clone, Debug, PartialEq)]
pub struct NowPlayingInfo {
	pub title: String,
	pub artist: String,
	pub album: String,
	pub artwork_id: Option<ArtworkId>,
	pub duration_secs: f64,
	pub artist_route: Route,
	pub album_route: Route,
}

/// Returns the current track's display data, re-rendering only when it changes.
pub fn use_now_playing() -> Memo<Option<NowPlayingInfo>> {
	let ctx = use_ctx();
	use_memo(move || {
		ctx.state.read().current_track().map(|track| NowPlayingInfo {
			title: track.title.clone(),
			artist: track.artist.clone(),
			album: track.album.clone(),
			artwork_id: track.artwork_id.clone(),
			duration_secs: track.duration_secs,
			artist_route: Route::ArtistDetail(artist_key(&track.artist)),
			album_route: Route::AlbumDetail(track.album_key()),
		})
	})
}

/// Text of the queue badge: the count, capped at `99+`.
pub fn badge_text(count: usize) -> String {
	if count > BADGE_MAX {
		format!("{BADGE_MAX}+")
	} else {
		count.to_string()
	}
}

/// Number of queued tracks after the current one, re-rendering only when it changes.
pub fn use_queue_count() -> Memo<usize> {
	let ctx = use_ctx();
	use_memo(move || {
		let state = ctx.state.read();
		state.queue.up_next.len() + state.queue.upcoming.len()
	})
}

/// Accessible name of a queue button, including the number of queued tracks.
pub fn queue_button_label(count: usize) -> String {
	match count {
		0 => "再生キューを表示".to_owned(),
		count => format!("再生キューを表示（{count}曲）"),
	}
}

/// Colors of the bar's gradient, taken from the current artwork by [`artwork_gradient_rgb`].
///
/// The artwork is decoded only when it changes, not on every change of the state.
fn use_artwork_gradient() -> Memo<Option<[[u8; 3]; ARTWORK_GRADIENT_STOPS]>> {
	let ctx = use_ctx();
	let data_uri = use_memo(move || {
		let state = ctx.state.read();
		let artwork = state.queue.current.and_then(|id| state.artwork_for(id))?;
		Some(Arc::clone(&artwork.data_uri))
	});
	use_memo(move || {
		let (_, bytes) = decode_data_uri(&data_uri()?)?;
		artwork_gradient_rgb(&decode_artwork(&bytes).ok()?)
	})
}

/// Inline style handing the gradient colors to the stylesheet as `--bar-tint-1` and onwards.
fn gradient_style(colors: &[[u8; 3]; ARTWORK_GRADIENT_STOPS]) -> String {
	colors
		.iter()
		.enumerate()
		.map(|(index, [r, g, b])| format!("--bar-tint-{}: rgb({r}, {g}, {b});", index + 1))
		.collect::<Vec<_>>()
		.join(" ")
}

/// Shuffle, previous, play/pause, next, and repeat buttons.
#[component]
pub fn TransportControls(#[props(default)] large: bool) -> Element {
	let ctx = use_ctx();
	let (playing, buffering, shuffled, repeat, has_track) = {
		let state = ctx.state.read();
		(
			state.is_playing,
			state.buffering,
			state.queue.shuffled,
			state.queue.repeat,
			state.queue.current.is_some(),
		)
	};
	let size = if large { " large" } else { "" };
	let shuffle_label = if shuffled {
		"シャッフル：オン"
	} else {
		"シャッフル：オフ"
	};
	let repeat_label = match repeat {
		RepeatMode::Off => "リピート：オフ",
		RepeatMode::All => "リピート：すべて",
		RepeatMode::One => "リピート：1曲",
	};
	let play_label = match (playing, buffering) {
		(true, true) => "読み込み中（一時停止）",
		(true, false) => "一時停止",
		(false, _) => "再生",
	};

	rsx! {
		div { class: "transport{size}",
			button {
				class: if shuffled { "toggle-button active" } else { "toggle-button" },
				title: shuffle_label,
				"aria-label": shuffle_label,
				"aria-pressed": shuffled,
				onclick: move |_| ctx.toggle_shuffle(),
				{icons::shuffle()}
			}
			button {
				class: "transport-button",
				title: "前へ",
				"aria-label": "前へ",
				disabled: !has_track,
				onclick: move |_| ctx.previous(),
				{icons::prev()}
			}
			button {
				class: "play-button",
				title: play_label,
				"aria-label": play_label,
				disabled: !has_track,
				onclick: move |_| ctx.toggle_play(),
				if playing && buffering {
					span { class: "spinner" }
				} else if playing {
					{icons::pause()}
				} else {
					{icons::play()}
				}
			}
			button {
				class: "transport-button",
				title: "次へ",
				"aria-label": "次へ",
				disabled: !has_track,
				onclick: move |_| ctx.next(),
				{icons::next()}
			}
			button {
				class: if repeat == RepeatMode::Off { "toggle-button" } else { "toggle-button active" },
				title: repeat_label,
				"aria-label": repeat_label,
				"aria-pressed": repeat != RepeatMode::Off,
				onclick: move |_| ctx.cycle_repeat(),
				if repeat == RepeatMode::One {
					{icons::repeat_one()}
				} else {
					{icons::repeat()}
				}
			}
		}
	}
}

#[component]
pub fn PlayerBar() -> Element {
	let ctx = use_ctx();
	let info = use_now_playing();
	let gradient = use_artwork_gradient();
	let queued = use_queue_count();
	let queue_open = (ctx.queue_open)();
	let queue_label = queue_button_label(queued());
	let info = info();
	let duration = info.as_ref().map_or(0.0, |i| i.duration_secs);
	let artwork_id = info.as_ref().and_then(|i| i.artwork_id.clone());
	let tint = gradient().as_ref().map(gradient_style).unwrap_or_default();
	let has_track = info.is_some();
	let open_now_playing = move |_| {
		if has_track {
			let mut open = ctx.now_playing_open;
			open.set(true);
		}
	};

	rsx! {
		footer { class: "player-bar glass", style: tint, "aria-label": "プレーヤー",
			div { class: "pb-left",
				button {
					class: "pb-artwork",
					title: "再生中プレーヤー",
					"aria-label": "再生中プレーヤーを開く",
					disabled: !has_track,
					onclick: open_now_playing,
					Artwork { artwork_id, class: "small" }
				}
				div { class: "pb-meta",
					if let Some(info) = &info {
						button {
							class: "pb-title ellipsis",
							title: "{info.title}",
							"aria-label": "「{info.title}」を再生中プレーヤーで開く",
							onclick: open_now_playing,
							"{info.title}"
						}
						div { class: "pb-subtitle ellipsis", "{info.artist} — {info.album}" }
					} else {
						div { class: "pb-title idle", "再生していません" }
						div { class: "pb-subtitle", "曲を選んで再生しましょう" }
					}
				}
			}
			div { class: "pb-center",
				TransportControls {}
				Scrubber { duration, class: "compact" }
			}
			div { class: "pb-right",
				button {
					class: "icon-button",
					title: "再生中プレーヤー",
					"aria-label": "再生中プレーヤーを開く",
					disabled: !has_track,
					onclick: open_now_playing,
					{icons::expand()}
				}
				button {
					class: if queue_open { "icon-button with-badge active" } else { "icon-button with-badge" },
					title: "再生キュー",
					"aria-label": queue_label,
					"aria-pressed": queue_open,
					onclick: move |_| ctx.toggle_queue(),
					{icons::queue()}
					if queued() > 0 {
						span { class: "badge", "aria-hidden": "true", {badge_text(queued())} }
					}
				}
				VolumeControl {}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn badge_caps_at_ninety_nine() {
		assert_eq!(badge_text(1), "1");
		assert_eq!(badge_text(99), "99");
		assert_eq!(badge_text(100), "99+");
		assert_eq!(badge_text(12_345), "99+");
	}

	#[test]
	fn gradient_colors_become_the_bar_tints() {
		assert_eq!(
			gradient_style(&[[1, 2, 3], [40, 50, 60], [200, 210, 220]]),
			"--bar-tint-1: rgb(1, 2, 3); --bar-tint-2: rgb(40, 50, 60); --bar-tint-3: rgb(200, 210, 220);"
		);
	}
}
