//! Full-window "Now Playing" view with an ambient background tinted by the artwork.

use dioxus::prelude::*;

use super::app::use_ctx;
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
	let info = info();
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
			"aria-label": "再生中",
			"aria-hidden": !open,
			div { class: "np-ambient" }
			button {
				class: "icon-button np-close",
				title: "閉じる",
				"aria-label": "フルスクリーンプレーヤーを閉じる",
				onclick: move |_| {
					let mut open = ctx.now_playing_open;
					open.set(false);
				},
				{icons::chevron_down()}
			}
			div { class: "np-body",
				div { class: "np-artwork",
					Artwork { artwork_id, class: "large" }
				}
				div { class: "np-meta",
					if let Some(info) = &info {
						h2 { class: "np-title", title: "{info.title}", "{info.title}" }
						p { class: "np-subtitle", "{info.artist} — {info.album}" }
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
