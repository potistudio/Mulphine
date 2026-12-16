//! Left sidebar: brand, appearance toggle, search, library navigation, playlists, and import.

use dioxus::prelude::*;

use super::app::{Modal, Route, use_ctx};
use super::icons;
use super::widgets::{ImportButton, ImportKind};
use crate::domain::{PlaylistId, ThemeMode};

#[component]
pub fn Sidebar() -> Element {
	let ctx = use_ctx();
	let route = ctx.route.read().clone();
	let searching = !ctx.search.read().trim().is_empty();
	let playlists = use_memo(move || {
		ctx.state
			.read()
			.playlists
			.all()
			.iter()
			.map(|p| (p.id, p.name.clone(), p.track_ids.len()))
			.collect::<Vec<_>>()
	});
	let importing = (ctx.importing)();

	let is_active = |target: &Route| -> bool {
		!searching
			&& match (target, &route) {
				(Route::Albums, Route::Albums | Route::AlbumDetail(_)) => true,
				(Route::Artists, Route::Artists | Route::ArtistDetail(_)) => true,
				(Route::SoundCloud, Route::SoundCloud | Route::SoundCloudPlaylist(_)) => true,
				(Route::YouTube, Route::YouTube | Route::YouTubePlaylist(_)) => true,
				(a, b) => a == b,
			}
	};
	let songs_active = is_active(&Route::AllSongs);
	let albums_active = is_active(&Route::Albums);
	let artists_active = is_active(&Route::Artists);
	let soundcloud_active = is_active(&Route::SoundCloud);
	let youtube_active = is_active(&Route::YouTube);

	rsx! {
		aside { class: "sidebar",
			div { class: "sidebar-top",
				div { class: "brand",
					div { class: "brand-mark", {icons::music_note()} }
					span { class: "brand-name", "Mulphine" }
				}
				ThemeToggle {}
				SearchField {}
			}
			nav { class: "sidebar-scroll scroll", "aria-label": "サイドバー",
				div { class: "nav-section",
					div { class: "nav-title", "ライブラリ" }
					NavItem {
						label: "すべての曲",
						active: songs_active,
						route: Route::AllSongs,
						icon: icons::music_note(),
					}
					NavItem {
						label: "アルバム",
						active: albums_active,
						route: Route::Albums,
						icon: icons::album(),
					}
					NavItem {
						label: "アーティスト",
						active: artists_active,
						route: Route::Artists,
						icon: icons::artist(),
					}
				}
				div { class: "nav-section",
					div { class: "nav-title", "ストリーミング" }
					NavItem {
						label: "SoundCloud",
						active: soundcloud_active,
						route: Route::SoundCloud,
						icon: icons::cloud(),
					}
					NavItem {
						label: "YouTube",
						active: youtube_active,
						route: Route::YouTube,
						icon: icons::video(),
					}
				}
				div { class: "nav-section",
					div { class: "nav-title-row",
						span { class: "nav-title", "プレイリスト" }
						button {
							class: "icon-button tiny",
							title: "新規プレイリスト",
							"aria-label": "新規プレイリスト",
							onclick: move |_| ctx.open_modal(Modal::CreatePlaylist { with_track: None }),
							{icons::plus()}
						}
					}
					if playlists.read().is_empty() {
						button {
							class: "nav-empty",
							onclick: move |_| ctx.open_modal(Modal::CreatePlaylist { with_track: None }),
							{icons::plus()}
							span { "新規プレイリスト" }
						}
					}
					for (id , name , count) in playlists() {
						PlaylistItem {
							key: "{id.0}",
							id,
							name,
							count,
							active: !searching && route == Route::PlaylistDetail(id),
						}
					}
				}
			}
			div { class: "sidebar-footer",
				if importing {
					div { class: "import-status",
						span { class: "spinner" }
						span { "読み込み中…" }
					}
				}
				div { class: "import-actions",
					ImportButton {
						kind: ImportKind::Files,
						class: "import-button",
						disabled: importing,
						{icons::file_audio()}
						span { "ファイルを追加" }
					}
					ImportButton {
						kind: ImportKind::Folders,
						class: "import-button",
						disabled: importing,
						{icons::folder()}
						span { "フォルダを追加" }
					}
				}
			}
		}
	}
}

/// Light / dark segmented control.
#[component]
fn ThemeToggle() -> Element {
	let ctx = use_ctx();
	let theme = use_memo(move || ctx.state.read().theme);
	let dark = theme() == ThemeMode::Dark;
	rsx! {
		div {
			class: if dark { "segmented theme-toggle is-second" } else { "segmented theme-toggle" },
			role: "radiogroup",
			"aria-label": "外観モード",
			span { class: "segmented-thumb" }
			button {
				class: if dark { "segment" } else { "segment active" },
				role: "radio",
				"aria-checked": !dark,
				onclick: move |_| ctx.set_theme(ThemeMode::Light),
				{icons::sun()}
				span { "ライト" }
			}
			button {
				class: if dark { "segment active" } else { "segment" },
				role: "radio",
				"aria-checked": dark,
				onclick: move |_| ctx.set_theme(ThemeMode::Dark),
				{icons::moon()}
				span { "ダーク" }
			}
		}
	}
}

/// Frosted search box. `Ctrl+F` / `Cmd+F` focuses it.
#[component]
fn SearchField() -> Element {
	let ctx = use_ctx();
	let mut search = ctx.search;
	let value = search.read().clone();
	rsx! {
		div { class: "search-field",
			{icons::search()}
			input {
				id: "mulphine-search",
				r#type: "text",
				placeholder: "検索",
				"aria-label": "曲名・アーティスト・アルバムで検索",
				autocomplete: "off",
				spellcheck: "false",
				value: "{value}",
				oninput: move |event| search.set(event.value()),
			}
			if !value.is_empty() {
				button {
					class: "search-clear",
					title: "検索をクリア",
					"aria-label": "検索をクリア",
					onclick: move |_| search.set(String::new()),
					{icons::close()}
				}
			}
		}
	}
}

/// One library navigation entry.
#[component]
fn NavItem(label: String, active: bool, route: Route, icon: Element) -> Element {
	let ctx = use_ctx();
	rsx! {
		button {
			class: if active { "nav-item active" } else { "nav-item" },
			"aria-current": if active { "page" } else { "false" },
			onclick: move |_| ctx.navigate(route.clone()),
			span { class: "nav-icon", {icon} }
			span { class: "nav-label ellipsis", "{label}" }
		}
	}
}

/// One playlist entry with hover-revealed rename and delete buttons.
///
/// The link and the action buttons are siblings, so no button is nested inside another
/// interactive element.
#[component]
fn PlaylistItem(id: PlaylistId, name: String, count: usize, active: bool) -> Element {
	let ctx = use_ctx();
	rsx! {
		div { class: if active { "nav-item playlist-item active" } else { "nav-item playlist-item" },
			div {
				class: "playlist-link",
				role: "button",
				tabindex: "0",
				title: "{name}",
				"aria-label": "{name}（{count}曲）",
				"aria-current": if active { "page" } else { "false" },
				onclick: move |_| ctx.navigate(Route::PlaylistDetail(id)),
				span { class: "nav-icon", {icons::playlist()} }
				span { class: "nav-label ellipsis", "{name}" }
				span { class: "nav-badge", "aria-hidden": "true", "{count}" }
			}
			span { class: "nav-item-actions",
				button {
					class: "icon-button tiny",
					title: "編集",
					"aria-label": "{name}を編集",
					onclick: move |event| {
						event.stop_propagation();
						ctx.open_modal(Modal::EditPlaylist(id));
					},
					{icons::edit()}
				}
				button {
					class: "icon-button tiny danger",
					title: "削除",
					"aria-label": "{name}を削除",
					onclick: move |event| {
						event.stop_propagation();
						ctx.open_modal(Modal::DeletePlaylist(id));
					},
					{icons::trash()}
				}
			}
		}
	}
}
