//! Full-window "Now Playing" view with an ambient background tinted by the artwork.

use dioxus::prelude::*;

use super::app::{Route, use_ctx};
use super::icons;
use super::player_bar::{TransportControls, use_now_playing};
use super::widgets::{Artwork, Scrubber, VolumeControl};

/// The overlay stays mounted so that both opening and closing are animated by CSS.
#[component]
pub fn NowPlaying() -> Element {
	let ctx = use_ctx();
	let info = use_now_playing();
	let playing = use_memo(move || ctx.state.read().is_playing);
	let open = (ctx.now_playing_open)();
	let queue_open = (ctx.queue_open)();
	let info = info();
	// Leaves the full-screen view and shows a library page.
	let go = move |route: Route| {
		let mut open = ctx.now_playing_open;
		open.set(false);
		ctx.navigate(route);
	};
	let duration = info.as_ref().map_or(0.0, |i| i.duration_secs);
	let artwork_id = info.as_ref().and_then(|i| i.artwork_id.clone());
	let class = format!(
		"now-playing{}{}",
		if open { " open" } else { "" },
		if playing() { " playing" } else { "" },
	);

	rsx! {
		section {
			class,
			role: "dialog",
			"aria-modal": "true",
			"aria-label": "再生中プレーヤー",
			"aria-hidden": !open,
			inert: if open { None } else { Some("") },
			div { class: "np-ambient" }
			button {
				class: "icon-button np-close",
				title: "閉じる",
				"aria-label": "再生中プレーヤーを閉じる",
				onclick: move |_| {
					let mut open = ctx.now_playing_open;
					open.set(false);
				},
				{icons::chevron_down()}
			}
			button {
				class: if queue_open { "icon-button np-queue active" } else { "icon-button np-queue" },
				title: "再生キュー",
				"aria-label": "再生キューを表示",
				"aria-pressed": queue_open,
				onclick: move |_| ctx.toggle_queue(),
				{icons::queue()}
			}
			div { class: "np-body",
				div { class: "np-artwork",
					Artwork { artwork_id, class: "large" }
				}
				div { class: "np-meta",
					if let Some(info) = &info {
						h2 { class: "np-title", title: "{info.title}", "{info.title}" }
						p { class: "np-subtitle",
							button {
								class: "link",
								title: "アーティストを表示",
								onclick: {
									let route = info.artist_route.clone();
									move |_| go(route.clone())
								},
								"{info.artist}"
							}
							" — "
							button {
								class: "link",
								title: "アルバムを表示",
								onclick: {
									let route = info.album_route.clone();
									move |_| go(route.clone())
								},
								"{info.album}"
							}
						}
					} else {
						h2 { class: "np-title", "再生していません" }
						p { class: "np-subtitle", "曲を選んで再生しましょう" }
					}
				}
				Scrubber { duration, class: "large" }
				TransportControls { large: true }
				VolumeControl { class: "np-volume" }
			}
		}
	}
}
