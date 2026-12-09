//! Dialogs, the track context menu, and toast notifications.

use std::collections::HashSet;

use dioxus::prelude::*;

use super::app::{Modal, Route, ToastKind, use_ctx};
use super::icons;
use super::widgets::Artwork;
use crate::domain::{PlaylistId, TrackId, format_duration};

/// Renders the active dialog, if any.
#[component]
pub fn ModalHost() -> Element {
	let ctx = use_ctx();
	let Some(modal) = ctx.modal.read().clone() else {
		return rsx! {};
	};
	let wide = matches!(modal, Modal::AddSongs(_) | Modal::AddToPlaylist(_));

	rsx! {
		div { class: "modal-backdrop", onclick: move |_| ctx.close_modal(),
			div {
				class: if wide { "modal wide" } else { "modal" },
				role: "dialog",
				"aria-modal": "true",
				onclick: move |event| event.stop_propagation(),
				{
					match modal {
						Modal::CreatePlaylist { with_track } => rsx! {
							PlaylistForm { editing: None, with_track }
						},
						Modal::EditPlaylist(id) => rsx! {
							PlaylistForm { editing: Some(id), with_track: None }
						},
						Modal::DeletePlaylist(id) => rsx! {
							DeletePlaylist { id }
						},
						Modal::AddToPlaylist(track_id) => rsx! {
							AddToPlaylist { track_id }
						},
						Modal::AddSongs(id) => rsx! {
							AddSongs { id }
						},
						Modal::RemoveTrack(track_id) => rsx! {
							RemoveTrack { track_id }
						},
					}
				}
			}
		}
	}
}

/// Moves keyboard focus into a freshly mounted field.
async fn focus(event: MountedEvent) {
	// Focus is best effort; the dialog stays usable without it.
	let _ = event.data().set_focus(true).await;
}

/// Create or edit a playlist.
#[component]
fn PlaylistForm(editing: Option<PlaylistId>, with_track: Option<TrackId>) -> Element {
	let ctx = use_ctx();
	let mut name = use_signal(|| {
		editing
			.and_then(|id| ctx.state.peek().playlists.get(id).map(|p| p.name.clone()))
			.unwrap_or_default()
	});
	let mut description = use_signal(|| {
		editing
			.and_then(|id| ctx.state.peek().playlists.get(id).map(|p| p.description.clone()))
			.unwrap_or_default()
	});
	let mut show_error = use_signal(|| false);
	let invalid = name.read().trim().is_empty();

	let mut submit = move || {
		let new_name = name.read().trim().to_owned();
		if new_name.is_empty() {
			show_error.set(true);
			return;
		}
		let desc = description.read().clone();
		match editing {
			Some(id) => {
				if ctx.update(|s| s.playlists.update(id, &new_name, &desc)).is_ok() {
					ctx.toast(ToastKind::Success, "プレイリストを更新しました");
				}
				ctx.close_modal();
			}
			None => {
				let created = ctx.update(|s| {
					let id = s.playlists.create(&new_name, &desc).map(|p| p.id).ok()?;
					if let Some(track_id) = with_track {
						let _ = s.playlists.add_track(id, track_id);
					}
					Some(id)
				});
				let Some(id) = created else {
					show_error.set(true);
					return;
				};
				ctx.close_modal();
				if with_track.is_some() {
					ctx.toast(ToastKind::Success, format!("「{new_name}」に追加しました"));
				} else {
					ctx.toast(ToastKind::Success, format!("プレイリスト「{new_name}」を作成しました"));
					ctx.navigate(Route::PlaylistDetail(id));
				}
			}
		}
	};

	let title = if editing.is_some() {
		"プレイリストを編集"
	} else {
		"新規プレイリスト"
	};
	let action = if editing.is_some() { "保存" } else { "作成" };

	rsx! {
		div { class: "modal-header",
			h2 { class: "modal-title", "{title}" }
		}
		div { class: "modal-body",
			label { class: "field",
				span { class: "field-label", "名前" }
				input {
					class: if show_error() && invalid { "text-input invalid" } else { "text-input" },
					r#type: "text",
					placeholder: "プレイリスト名",
					maxlength: "120",
					value: "{name}",
					onmounted: focus,
					oninput: move |event| {
						name.set(event.value());
						show_error.set(false);
					},
					onkeydown: move |event| {
						if event.key() == Key::Enter {
							submit();
						}
					},
				}
				if show_error() && invalid {
					span { class: "field-error", "プレイリスト名を入力してください" }
				}
			}
			label { class: "field",
				span { class: "field-label", "説明（任意）" }
				textarea {
					class: "text-input",
					rows: "3",
					placeholder: "このプレイリストについて",
					maxlength: "500",
					value: "{description}",
					oninput: move |event| description.set(event.value()),
				}
			}
		}
		div { class: "modal-footer",
			button { class: "button secondary", onclick: move |_| ctx.close_modal(), "キャンセル" }
			button { class: "button primary", onclick: move |_| submit(), "{action}" }
		}
	}
}

/// Confirms deleting a playlist.
#[component]
fn DeletePlaylist(id: PlaylistId) -> Element {
	let ctx = use_ctx();
	let name = ctx
		.state
		.read()
		.playlists
		.get(id)
		.map(|p| p.name.clone())
		.unwrap_or_default();
	let confirm_name = name.clone();
	rsx! {
		div { class: "modal-header",
			div { class: "modal-icon danger", {icons::trash()} }
			h2 { class: "modal-title", "プレイリストを削除しますか？" }
		}
		div { class: "modal-body",
			p { class: "modal-text",
				"「{name}」を削除します。この操作は取り消せません。プレイリスト内の曲はライブラリに残ります。"
			}
		}
		div { class: "modal-footer",
			button { class: "button secondary", onclick: move |_| ctx.close_modal(), "キャンセル" }
			button {
				class: "button destructive",
				onmounted: focus,
				onclick: move |_| {
					if ctx.update(|s| s.playlists.delete(id)) {
						ctx.toast(ToastKind::Info, format!("「{confirm_name}」を削除しました"));
					}
					ctx.close_modal();
					if *ctx.route.peek() == Route::PlaylistDetail(id) {
						ctx.navigate(Route::AllSongs);
					}
				},
				"削除"
			}
		}
	}
}

/// Confirms removing a track from the library.
#[component]
fn RemoveTrack(track_id: TrackId) -> Element {
	let ctx = use_ctx();
	let title = ctx
		.state
		.read()
		.tracks
		.get(&track_id)
		.map(|t| t.title.clone())
		.unwrap_or_default();
	rsx! {
		div { class: "modal-header",
			div { class: "modal-icon danger", {icons::trash()} }
			h2 { class: "modal-title", "ライブラリから削除しますか？" }
		}
		div { class: "modal-body",
			p { class: "modal-text",
				"「{title}」をライブラリとすべてのプレイリストから削除します。ファイル自体は削除されません。"
			}
		}
		div { class: "modal-footer",
			button { class: "button secondary", onclick: move |_| ctx.close_modal(), "キャンセル" }
			button {
				class: "button destructive",
				onmounted: focus,
				onclick: move |_| {
					ctx.close_modal();
					ctx.remove_track(track_id);
				},
				"削除"
			}
		}
	}
}

/// Toggles a track's membership in each playlist, with inline playlist creation.
#[component]
fn AddToPlaylist(track_id: TrackId) -> Element {
	let ctx = use_ctx();
	let mut new_name = use_signal(String::new);
	let (track, playlists) = {
		let state = ctx.state.read();
		let track = state
			.tracks
			.get(&track_id)
			.map(|t| (t.title.clone(), t.artist.clone(), t.artwork_id.clone()));
		let playlists: Vec<(PlaylistId, String, usize, bool)> = state
			.playlists
			.all()
			.iter()
			.map(|p| (p.id, p.name.clone(), p.track_ids.len(), p.track_ids.contains(&track_id)))
			.collect();
		(track, playlists)
	};
	let Some((title, artist, artwork_id)) = track else {
		return rsx! {
			div { class: "modal-body",
				p { class: "modal-text", "この曲はライブラリにありません" }
			}
		};
	};

	let mut create = move || {
		let name = new_name.read().trim().to_owned();
		if name.is_empty() {
			return;
		}
		let created = ctx.update(|s| {
			let id = s.playlists.create(&name, "").map(|p| p.id).ok()?;
			s.playlists.add_track(id, track_id).ok()
		});
		if created.is_some() {
			new_name.set(String::new());
			ctx.toast(ToastKind::Success, format!("「{name}」を作成して追加しました"));
		}
	};
	let can_create = !new_name.read().trim().is_empty();

	rsx! {
		div { class: "modal-header",
			h2 { class: "modal-title", "プレイリストに追加" }
			button {
				class: "icon-button small",
				title: "閉じる",
				"aria-label": "閉じる",
				onclick: move |_| ctx.close_modal(),
				{icons::close()}
			}
		}
		div { class: "modal-track",
			Artwork { artwork_id, class: "small" }
			div { class: "queue-meta",
				div { class: "queue-title ellipsis", "{title}" }
				div { class: "queue-subtitle ellipsis", "{artist}" }
			}
		}
		div { class: "modal-body",
			div { class: "inline-create",
				input {
					class: "text-input",
					r#type: "text",
					placeholder: "新規プレイリスト名",
					maxlength: "120",
					value: "{new_name}",
					oninput: move |event| new_name.set(event.value()),
					onkeydown: move |event| {
						if event.key() == Key::Enter {
							create();
						}
					},
				}
				button {
					class: "button primary",
					disabled: !can_create,
					onclick: move |_| create(),
					{icons::plus()}
					span { "作成" }
				}
			}
			if playlists.is_empty() {
				p { class: "modal-hint", "プレイリストはまだありません。名前を入力して作成しましょう。" }
			} else {
				div { class: "pick-list scroll", role: "listbox", "aria-multiselectable": "true",
					for (id , name , count , member) in playlists {
						button {
							key: "{id.0}",
							class: if member { "pick-item selected" } else { "pick-item" },
							role: "option",
							"aria-selected": member,
							onclick: move |_| {
								ctx.update(|s| s.playlists.toggle_track(id, track_id).is_ok());
							},
							span { class: "pick-icon", {icons::playlist()} }
							span { class: "pick-label ellipsis", "{name}" }
							span { class: "pick-meta", "{count}曲" }
							span { class: "pick-check", {icons::check()} }
						}
					}
				}
			}
		}
		div { class: "modal-footer",
			button { class: "button primary", onclick: move |_| ctx.close_modal(), "完了" }
		}
	}
}

/// Picks library tracks to append to a playlist.
#[component]
fn AddSongs(id: PlaylistId) -> Element {
	let ctx = use_ctx();
	let mut query = use_signal(String::new);
	let mut selected = use_signal(HashSet::<TrackId>::new);
	let (name, rows) = {
		let state = ctx.state.read();
		let Some(playlist) = state.playlists.get(id) else {
			return rsx! {
				div { class: "modal-body",
					p { class: "modal-text", "このプレイリストは見つかりません" }
				}
			};
		};
		let query = query.read();
		let rows: Vec<_> = state
			.sorted_library()
			.into_iter()
			.filter(|t| t.matches_query(&query))
			.map(|t| {
				(
					t.id,
					t.title.clone(),
					t.artist.clone(),
					t.artwork_id.clone(),
					format_duration(t.duration_secs),
					playlist.track_ids.contains(&t.id),
				)
			})
			.collect();
		(playlist.name.clone(), rows)
	};
	let count = selected.read().len();
	let selectable: Vec<TrackId> = rows.iter().filter(|r| !r.5).map(|r| r.0).collect();
	let all_selected = !selectable.is_empty() && selectable.iter().all(|t| selected.read().contains(t));

	rsx! {
		div { class: "modal-header",
			div {
				h2 { class: "modal-title", "曲を追加" }
				p { class: "modal-subtitle ellipsis", "「{name}」に追加する曲を選択" }
			}
			button {
				class: "icon-button small",
				title: "閉じる",
				"aria-label": "閉じる",
				onclick: move |_| ctx.close_modal(),
				{icons::close()}
			}
		}
		div { class: "modal-toolbar",
			div { class: "search-field",
				{icons::search()}
				input {
					r#type: "text",
					placeholder: "ライブラリを検索",
					autocomplete: "off",
					spellcheck: "false",
					value: "{query}",
					onmounted: focus,
					oninput: move |event| query.set(event.value()),
				}
			}
			button {
				class: "text-button",
				disabled: selectable.is_empty(),
				onclick: move |_| {
					let mut set = selected.write();
					if all_selected {
						for track_id in &selectable {
							set.remove(track_id);
						}
					} else {
						set.extend(selectable.iter().copied());
					}
				},
				if all_selected {
					"選択を解除"
				} else {
					"すべて選択"
				}
			}
		}
		div { class: "pick-list tall scroll", role: "listbox", "aria-multiselectable": "true",
			if rows.is_empty() {
				p { class: "modal-hint", "一致する曲はありません" }
			}
			for (track_id , title , artist , artwork_id , duration , member) in rows {
				button {
					key: "{track_id.0}",
					class: if member { "pick-item disabled" } else if selected.read().contains(&track_id) { "pick-item selected" } else { "pick-item" },
					role: "option",
					disabled: member,
					"aria-selected": member || selected.read().contains(&track_id),
					onclick: move |_| {
						let mut set = selected.write();
						if !set.remove(&track_id) {
							set.insert(track_id);
						}
					},
					Artwork { artwork_id, class: "tiny" }
					span { class: "pick-text",
						span { class: "pick-label ellipsis", "{title}" }
						span { class: "pick-sub ellipsis", "{artist}" }
					}
					if member {
						span { class: "pick-meta", "追加済み" }
					} else {
						span { class: "pick-meta", "{duration}" }
					}
					span { class: "pick-check", {icons::check()} }
				}
			}
		}
		div { class: "modal-footer",
			button { class: "button secondary", onclick: move |_| ctx.close_modal(), "キャンセル" }
			button {
				class: "button primary",
				disabled: count == 0,
				onclick: move |_| {
					let ids: Vec<TrackId> = {
						let order = ctx.state.peek();
						let chosen = selected.read();
						order.sorted_library().into_iter().map(|t| t.id).filter(|t| chosen.contains(t)).collect()
					};
					let added = ctx.update(|s| s.playlists.add_tracks(id, &ids)).unwrap_or(0);
					ctx.close_modal();
					if added > 0 {
						ctx.toast(ToastKind::Success, format!("{added}曲を追加しました"));
					}
				},
				if count > 0 {
					"{count}曲を追加"
				} else {
					"追加"
				}
			}
		}
	}
}

/// Context menu of a track row.
#[component]
pub fn TrackMenuHost() -> Element {
	let ctx = use_ctx();
	let Some(menu) = *ctx.menu.read() else {
		return rsx! {};
	};
	let track_id = menu.track_id;
	// Keep the menu inside the window; CSS clamps it further with `min()`.
	let style = format!("--menu-x: {}px; --menu-y: {}px;", menu.x.max(8.0), menu.y.max(8.0));

	rsx! {
		div {
			class: "menu-layer",
			onclick: move |_| ctx.close_menu(),
			oncontextmenu: move |event| {
				event.prevent_default();
				ctx.close_menu();
			},
			div {
				class: "context-menu glass",
				role: "menu",
				style,
				onclick: move |event| event.stop_propagation(),
				button {
					class: "menu-item",
					role: "menuitem",
					onclick: move |_| {
						ctx.close_menu();
						ctx.play_next(track_id);
					},
					{icons::play_next()}
					span { "次に再生" }
				}
				button {
					class: "menu-item",
					role: "menuitem",
					onclick: move |_| {
						ctx.close_menu();
						ctx.add_to_queue(track_id);
					},
					{icons::play_last()}
					span { "キューに追加" }
				}
				div { class: "menu-separator" }
				button {
					class: "menu-item",
					role: "menuitem",
					onclick: move |_| ctx.open_modal(Modal::AddToPlaylist(track_id)),
					{icons::plus()}
					span { "プレイリストに追加…" }
				}
				button {
					class: "menu-item",
					role: "menuitem",
					onclick: move |_| ctx.open_modal(Modal::CreatePlaylist { with_track: Some(track_id) }),
					{icons::playlist()}
					span { "新規プレイリストに追加…" }
				}
				if let Some((playlist_id, index)) = menu.playlist_slot {
					button {
						class: "menu-item",
						role: "menuitem",
						onclick: move |_| {
							ctx.close_menu();
							ctx.update(|s| s.playlists.remove_track_at(playlist_id, index).is_ok());
						},
						{icons::close()}
						span { "プレイリストから削除" }
					}
				}
				div { class: "menu-separator" }
				button {
					class: "menu-item danger",
					role: "menuitem",
					onclick: move |_| ctx.open_modal(Modal::RemoveTrack(track_id)),
					{icons::trash()}
					span { "ライブラリから削除…" }
				}
			}
		}
	}
}

/// Stack of toast notifications above the player bar.
#[component]
pub fn ToastStack() -> Element {
	let ctx = use_ctx();
	let toasts = ctx.toasts.read().clone();
	rsx! {
		div { class: "toast-stack", role: "status", "aria-live": "polite",
			for toast in toasts {
				div {
					key: "{toast.id}",
					class: match toast.kind {
						ToastKind::Success => "toast glass success",
						ToastKind::Info => "toast glass info",
						ToastKind::Error => "toast glass error",
					},
					span { class: "toast-icon",
						{
							match toast.kind {
								ToastKind::Success => icons::check(),
								ToastKind::Info => icons::music_note(),
								ToastKind::Error => icons::close(),
							}
						}
					}
					span { class: "toast-message", "{toast.message}" }
					button {
						class: "toast-close",
						title: "閉じる",
						"aria-label": "通知を閉じる",
						onclick: move |_| ctx.dismiss_toast(toast.id),
						{icons::close()}
					}
				}
			}
		}
	}
}
