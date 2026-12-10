//! Dialogs, the track context menu, and toast notifications.

use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;

use super::app::{MENU_EXIT, MODAL_EXIT, Modal, Route, ToastKind, use_ctx, use_presence};
use super::icons;
use super::virtual_rows::{VirtualRowGroup, use_virtual_rows};
use super::widgets::Artwork;
use crate::domain::{ArtworkId, PlaylistId, TrackId, format_duration, normalize_query};

/// Id of the title element of the open dialog, referenced by `aria-labelledby`.
const MODAL_TITLE_ID: &str = "mulphine-modal-title";

/// Distance in pixels between the tops of two songs in [`AddSongs`]: 44px rows and 2px gaps
/// (`.pick-rows` in the stylesheet).
const SONG_CHOICE_PITCH: f64 = 46.0;

/// Renders the active dialog, if any, and keeps it on screen while its exit animation plays.
#[component]
pub fn ModalHost() -> Element {
	let ctx = use_ctx();
	let (modal, closing) = use_presence(move || ctx.modal.read().clone(), MODAL_EXIT);
	let Some(modal) = modal else {
		return rsx! {};
	};
	let wide = matches!(modal, Modal::AddSongs(_) | Modal::AddToPlaylist(_));

	rsx! {
		div {
			class: if closing { "modal-backdrop closing" } else { "modal-backdrop" },
			onclick: move |_| ctx.close_modal(),
			div {
				class: if wide { "modal wide" } else { "modal" },
				role: "dialog",
				"aria-modal": "true",
				"aria-labelledby": MODAL_TITLE_ID,
				onclick: move |event| event.stop_propagation(),
				{
					// Every dialog is keyed by its target, so reopening it for another target while the
					// previous one fades out starts from a fresh form instead of keeping stale input.
					match modal {
						Modal::CreatePlaylist { with_track } => rsx! {
							PlaylistForm { key: "create-{with_track:?}", editing: None, with_track }
						},
						Modal::EditPlaylist(id) => rsx! {
							PlaylistForm { key: "edit-{id.0}", editing: Some(id), with_track: None }
						},
						Modal::DeletePlaylist(id) => rsx! {
							// The key remounts the dialog when the target changes, so the cached name always
							// belongs to the playlist being deleted, while a closing dialog keeps its text.
							DeletePlaylist { key: "{id.0}", id }
						},
						Modal::AddToPlaylist(track_id) => rsx! {
							AddToPlaylist { key: "{track_id.0}", track_id }
						},
						Modal::AddSongs(id) => rsx! {
							AddSongs { key: "{id.0}", id }
						},
						Modal::RemoveTrack(track_id) => rsx! {
							// See `DeletePlaylist`: the key keeps the cached title in step with the target.
							RemoveTrack { key: "{track_id.0}", track_id }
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
			h2 { class: "modal-title", id: MODAL_TITLE_ID, "{title}" }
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
						// Enter that confirms an IME conversion must not submit the form.
						if event.key() == Key::Enter && !event.data().is_composing() {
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
	// Captured once per target id (the host keys the dialog by it), so the text stays intact while
	// the dialog fades out after the deletion.
	let name = use_hook(|| {
		ctx.state
			.peek()
			.playlists
			.get(id)
			.map(|p| p.name.clone())
			.unwrap_or_default()
	});
	let confirm_name = name.clone();
	rsx! {
		div { class: "modal-header",
			div { class: "modal-icon danger", {icons::trash()} }
			h2 { class: "modal-title", id: MODAL_TITLE_ID, "プレイリストを削除しますか？" }
		}
		div { class: "modal-body",
			p { class: "modal-text",
				"「{name}」を削除します。この操作は取り消せません。プレイリスト内の曲はライブラリに残ります。"
			}
		}
		div { class: "modal-footer",
			// The safe choice gets the initial focus, so Enter does not delete by accident.
			button {
				class: "button secondary",
				onmounted: focus,
				onclick: move |_| ctx.close_modal(),
				"キャンセル"
			}
			button {
				class: "button destructive",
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
	// Captured once per target id (the host keys the dialog by it), so the text stays intact while
	// the dialog fades out after the removal.
	let title = use_hook(|| {
		ctx.state
			.peek()
			.tracks
			.get(&track_id)
			.map(|t| t.title.clone())
			.unwrap_or_default()
	});
	rsx! {
		div { class: "modal-header",
			div { class: "modal-icon danger", {icons::trash()} }
			h2 { class: "modal-title", id: MODAL_TITLE_ID, "この曲をライブラリから削除しますか？" }
		}
		div { class: "modal-body",
			p { class: "modal-text",
				"「{title}」をライブラリとすべてのプレイリストから削除します。ファイル自体は削除されません。"
			}
		}
		div { class: "modal-footer",
			// The safe choice gets the initial focus, so Enter does not delete by accident.
			button {
				class: "button secondary",
				onmounted: focus,
				onclick: move |_| ctx.close_modal(),
				"キャンセル"
			}
			button {
				class: "button destructive",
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
			h2 { class: "modal-title", id: MODAL_TITLE_ID, "プレイリストに追加" }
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
					onmounted: focus,
					oninput: move |event| new_name.set(event.value()),
					onkeydown: move |event| {
						// Enter that confirms an IME conversion must not create a playlist.
						if event.key() == Key::Enter && !event.data().is_composing() {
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

/// A library track listed in [`AddSongs`].
#[derive(Clone, Debug, PartialEq)]
struct SongChoice {
	id: TrackId,
	title: String,
	artist: String,
	artwork_id: Option<ArtworkId>,
	duration: String,
	/// Already in the playlist.
	member: bool,
}

/// Picks library tracks to append to a playlist.
///
/// Only the songs near the visible part of the list are rendered, so the dialog opens at once even
/// with a large library.
#[component]
fn AddSongs(id: PlaylistId) -> Element {
	let ctx = use_ctx();
	let mut query = use_signal(String::new);
	let selected = use_signal(HashSet::<TrackId>::new);
	let choices = use_virtual_rows(SONG_CHOICE_PITCH);
	// Name and members of the playlist; changes only when the playlist itself changes.
	let playlist = use_memo(move || {
		let state = ctx.state.read();
		state.playlists.get(id).map(|p| {
			let members: HashSet<TrackId> = p.track_ids.iter().copied().collect();
			(p.name.clone(), members)
		})
	});
	// Recomputed only when the library, the playlist, or the query changes, not on every selection
	// change. The rows are shared, so a selection change does not copy them.
	let listing = use_memo(move || {
		let playlist = playlist.read();
		let (name, members) = playlist.as_ref()?;
		let needle = normalize_query(&query.read());
		let library = ctx.library.read();
		let rows: Vec<Rc<SongChoice>> = library
			.iter()
			.filter(|t| t.matches_query_lower(&needle))
			.map(|t| {
				Rc::new(SongChoice {
					id: t.id,
					title: t.title.clone(),
					artist: t.artist.clone(),
					artwork_id: t.artwork_id.clone(),
					duration: format_duration(t.duration_secs),
					member: members.contains(&t.id),
				})
			})
			.collect();
		Some((name.clone(), Rc::new(rows), library.is_empty()))
	});
	let Some((name, rows, library_empty)) = listing() else {
		return rsx! {
			div { class: "modal-body",
				p { class: "modal-text", "このプレイリストは見つかりません" }
			}
		};
	};
	let search_empty = normalize_query(&query.read()).is_empty();

	let len = rows.len();
	let range = choices.range(len, None);
	let chosen = selected.read();
	let count = chosen.len();
	let selectable: Vec<TrackId> = rows.iter().filter(|r| !r.member).map(|r| r.id).collect();
	let all_selected = !selectable.is_empty() && selectable.iter().all(|t| chosen.contains(t));
	let row_states: Vec<(usize, Rc<SongChoice>, bool)> = range
		.clone()
		.zip(&rows[range.clone()])
		.map(|(index, r)| (index, Rc::clone(r), chosen.contains(&r.id)))
		.collect();
	drop(chosen);

	rsx! {
		div { class: "modal-header",
			div {
				h2 { class: "modal-title", id: MODAL_TITLE_ID, "曲を追加" }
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
					"aria-label": "ライブラリを検索",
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
					let mut selected = selected;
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
		div {
			class: "pick-list tall scroll",
			role: "listbox",
			"aria-multiselectable": "true",
			"aria-label": "ライブラリの曲",
			if len == 0 {
				if library_empty && search_empty {
					p { class: "modal-hint", "ライブラリに曲がありません" }
				} else {
					p { class: "modal-hint", "一致する曲はありません" }
				}
			} else {
				VirtualRowGroup {
					rows: choices,
					len,
					range,
					class: "pick-rows",
					role: "presentation",
					for (index , song , is_selected) in row_states {
						SongChoiceRow {
							key: "{song.id.0}",
							song,
							is_selected,
							position: index + 1,
							set_size: len,
							selected,
						}
					}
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
						let chosen = selected.peek();
						ctx.library.peek().iter().map(|t| t.id).filter(|t| chosen.contains(t)).collect()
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

/// One selectable row of [`AddSongs`]. Re-renders only when its own selection changes.
#[component]
fn SongChoiceRow(
	song: Rc<SongChoice>,
	is_selected: bool,
	/// Position in the whole list, from 1, which may render only some of its songs.
	position: usize,
	set_size: usize,
	selected: Signal<HashSet<TrackId>>,
) -> Element {
	let track_id = song.id;
	let member = song.member;
	let class = if member {
		"pick-item disabled"
	} else if is_selected {
		"pick-item selected"
	} else {
		"pick-item"
	};
	rsx! {
		button {
			class,
			role: "option",
			disabled: member,
			"aria-selected": member || is_selected,
			"aria-posinset": position,
			"aria-setsize": set_size,
			onclick: move |_| {
				let mut set = selected.write();
				if !set.remove(&track_id) {
					set.insert(track_id);
				}
			},
			Artwork { artwork_id: song.artwork_id.clone(), class: "tiny" }
			span { class: "pick-text",
				span { class: "pick-label ellipsis", "{song.title}" }
				span { class: "pick-sub ellipsis", "{song.artist}" }
			}
			if member {
				span { class: "pick-meta", "追加済み" }
			} else {
				span { class: "pick-meta", "{song.duration}" }
			}
			span { class: "pick-check", {icons::check()} }
		}
	}
}

/// Context menu of a track row.
#[component]
pub fn TrackMenuHost() -> Element {
	let ctx = use_ctx();
	let (menu, closing) = use_presence(move || *ctx.menu.read(), MENU_EXIT);
	let Some(menu) = menu else {
		return rsx! {};
	};
	let track_id = menu.track_id;
	// Keep the menu inside the window; CSS clamps it further, above the player bar.
	let style = format!("--menu-x: {}px; --menu-y: {}px;", menu.x.max(8.0), menu.y.max(8.0));

	rsx! {
		div {
			class: if closing { "menu-layer closing" } else { "menu-layer" },
			onclick: move |_| ctx.close_menu(),
			oncontextmenu: move |event| {
				event.prevent_default();
				ctx.close_menu();
			},
			div {
				class: "context-menu glass",
				role: "menu",
				"aria-label": "曲の操作",
				style,
				onclick: move |event| event.stop_propagation(),
				button {
					class: "menu-item",
					role: "menuitem",
					// Keyboard users land in the menu; Tab stays inside it until it closes.
					onmounted: focus,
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
				if let Some(playlist_id) = menu.playlist {
					button {
						class: "menu-item",
						role: "menuitem",
						onclick: move |_| {
							ctx.close_menu();
							// Looked up by id: the playlist may have been reordered since the menu opened.
							ctx.update(|s| s.playlists.remove_track(playlist_id, track_id).is_ok());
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
	// Moves aside while the queue drawer covers the right edge.
	let shifted = (ctx.queue_open)();
	rsx! {
		div {
			class: if shifted { "toast-stack shifted" } else { "toast-stack" },
			role: "status",
			"aria-live": "polite",
			for toast in toasts {
				div {
					key: "{toast.id}",
					class: format!(
						"toast glass {}{}",
						match toast.kind {
							ToastKind::Success => "success",
							ToastKind::Info => "info",
							ToastKind::Error => "error",
						},
						if toast.leaving { " leaving" } else { "" },
					),
					span { class: "toast-icon",
						{
							match toast.kind {
								ToastKind::Success => icons::check(),
								ToastKind::Info => icons::music_note(),
								ToastKind::Error => icons::alert_circle(),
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
