//! Slide-over drawer with the playback queue and history.

use std::collections::HashMap;

use dioxus::prelude::*;

use super::app::{DRAWER_EXIT, use_ctx, use_presence};
use super::icons;
use super::player_bar::use_now_playing;
use super::widgets::{Artwork, DragState, DropEdge, Equalizer, use_drag_state};
use crate::domain::{ArtworkId, Track, TrackId};

/// Maximum number of upcoming or history entries rendered at once.
const LIST_LIMIT: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
	UpNext,
	History,
}

/// Which list of the queue an entry belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
	/// Manually queued tracks (`queue.up_next`).
	Manual,
	/// Rest of the playback context (`queue.upcoming`).
	Context,
	/// Previously played tracks (`queue.history`).
	History,
}

impl Section {
	/// `data-dnd-group` of the rows: rows can only be dropped within their own list.
	fn dnd_group(self) -> &'static str {
		match self {
			Self::Manual => "manual",
			Self::Context => "context",
			Self::History => "",
		}
	}
}

/// Display data of a queue entry.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
	track_id: TrackId,
	/// Position in the queue list, counting entries whose track is missing from the library.
	index: usize,
	/// How many earlier entries of the same list hold the same track. Together with the track id
	/// it gives a key that survives reordering.
	occurrence: usize,
	title: String,
	artist: String,
	artwork_id: Option<ArtworkId>,
}

/// Every list of the drawer, plus the full lengths of the queue lists.
#[derive(Clone, Debug, Default, PartialEq)]
struct Listing {
	manual: Vec<Entry>,
	context: Vec<Entry>,
	/// Newest first.
	history: Vec<Entry>,
	manual_len: usize,
	context_len: usize,
}

/// Builds the entries of `ids`, keeping the original indices even when a track is missing.
fn entries<'a>(
	ids: &[TrackId],
	track: impl Fn(TrackId) -> Option<&'a Track>,
	order: impl Iterator<Item = usize>,
	limit: usize,
) -> Vec<Entry> {
	let mut seen: HashMap<TrackId, usize> = HashMap::new();
	let occurrences: Vec<usize> = ids
		.iter()
		.map(|id| {
			let count = seen.entry(*id).or_insert(0);
			let occurrence = *count;
			*count += 1;
			occurrence
		})
		.collect();
	order
		.filter_map(|index| {
			let id = ids.get(index)?;
			let track = track(*id)?;
			Some(Entry {
				track_id: *id,
				index,
				occurrence: occurrences.get(index).copied().unwrap_or(0),
				title: track.title.clone(),
				artist: track.artist.clone(),
				artwork_id: track.artwork_id.clone(),
			})
		})
		.take(limit)
		.collect()
}

#[component]
pub fn QueueDrawer() -> Element {
	let ctx = use_ctx();
	let open = (ctx.queue_open)();
	// The list stays mounted while the drawer slides out, and is dropped once it is hidden.
	let (shown, _) = use_presence(move || (ctx.queue_open)().then_some(()), DRAWER_EXIT);
	let close = move |_| {
		let mut open = ctx.queue_open;
		open.set(false);
	};

	rsx! {
		aside {
			class: if open { "queue-drawer glass open" } else { "queue-drawer glass" },
			"aria-label": "再生キュー",
			"aria-hidden": !open,
			// `inert` is not a boolean attribute for the renderer, so it is removed (None) instead of
			// being set to "false", which would still make the drawer inert.
			inert: if open { None } else { Some("") },
			if shown.is_some() {
				QueueContents { on_close: close }
			}
		}
	}
}

/// Header and lists of the drawer. Only mounted while the drawer is visible.
#[component]
fn QueueContents(on_close: EventHandler<MouseEvent>) -> Element {
	let ctx = use_ctx();
	let mut tab = use_signal(|| Tab::UpNext);
	let manual_drag = use_drag_state();
	let context_drag = use_drag_state();
	let now = use_now_playing();
	let playing = use_memo(move || ctx.state.read().is_playing);
	let listing = use_memo(move || {
		let state = ctx.state.read();
		let queue = &state.queue;
		Listing {
			manual: entries(&queue.up_next, |id| state.track(id), 0..queue.up_next.len(), LIST_LIMIT),
			context: entries(
				&queue.upcoming,
				|id| state.track(id),
				0..queue.upcoming.len(),
				LIST_LIMIT,
			),
			history: entries(
				&queue.history,
				|id| state.track(id),
				(0..queue.history.len()).rev(),
				LIST_LIMIT,
			),
			manual_len: queue.up_next.len(),
			context_len: queue.upcoming.len(),
		}
	});
	let current_tab = tab();
	let dnd_active = manual_drag.active() || context_drag.active();
	let listing = listing.read();
	let has_queue = !listing.manual.is_empty() || !listing.context.is_empty();

	rsx! {
		header { class: "drawer-header",
			div {
				class: if current_tab == Tab::History { "segmented is-second" } else { "segmented" },
				role: "tablist",
				"aria-label": "表示する一覧",
				span { class: "segmented-thumb" }
				button {
					class: if current_tab == Tab::UpNext { "segment active" } else { "segment" },
					role: "tab",
					"aria-selected": current_tab == Tab::UpNext,
					onclick: move |_| tab.set(Tab::UpNext),
					"次に再生"
				}
				button {
					class: if current_tab == Tab::History { "segment active" } else { "segment" },
					role: "tab",
					"aria-selected": current_tab == Tab::History,
					onclick: move |_| tab.set(Tab::History),
					"履歴"
				}
			}
			button {
				class: "icon-button small",
				title: "閉じる",
				"aria-label": "再生キューを閉じる",
				onclick: move |event| on_close.call(event),
				{icons::close()}
			}
		}
		div { class: if dnd_active { "drawer-body scroll dnd-active" } else { "drawer-body scroll" },
			if current_tab == Tab::UpNext {
				if let Some(info) = now() {
					div { class: "drawer-section-title", "再生中" }
					div { class: "now-card",
						Artwork { artwork_id: info.artwork_id.clone(), class: "small" }
						div { class: "queue-meta",
							div { class: "queue-title ellipsis", "{info.title}" }
							div { class: "queue-subtitle ellipsis", "{info.artist}" }
						}
						Equalizer { playing: playing() }
					}
				}
				if has_queue {
					button {
						class: "text-button clear-queue",
						onclick: move |_| ctx.update(|s| s.clear_queue()),
						"再生キューをクリア"
					}
				}
				if !listing.manual.is_empty() {
					div { class: "drawer-section-title", id: "queue-manual-title", "次に再生" }
					div { role: "list", "aria-labelledby": "queue-manual-title",
						for entry in listing.manual.iter().cloned() {
							QueueItem {
								key: "m-{entry.track_id.0}-{entry.occurrence}",
								drop_edge: manual_drag.edge(entry.index),
								dragging: manual_drag.is_dragging(entry.index),
								entry,
								section: Section::Manual,
								len: listing.manual_len,
								drag: Some(manual_drag),
							}
						}
					}
				}
				if !listing.context.is_empty() {
					div { class: "drawer-section-title", id: "queue-context-title", "再生予定" }
					div { role: "list", "aria-labelledby": "queue-context-title",
						for entry in listing.context.iter().cloned() {
							QueueItem {
								key: "c-{entry.track_id.0}-{entry.occurrence}",
								drop_edge: context_drag.edge(entry.index),
								dragging: context_drag.is_dragging(entry.index),
								entry,
								section: Section::Context,
								len: listing.context_len,
								drag: Some(context_drag),
							}
						}
					}
				}
				if !has_queue {
					div { class: "drawer-empty",
						{icons::queue()}
						p { "再生キューに曲はありません" }
					}
				}
			} else if !listing.history.is_empty() {
				div { role: "list", "aria-label": "再生履歴",
					for entry in listing.history.iter().cloned() {
						QueueItem {
							key: "h-{entry.track_id.0}-{entry.occurrence}",
							entry,
							section: Section::History,
							len: 0,
							drag: None,
						}
					}
				}
			} else {
				div { class: "drawer-empty",
					{icons::clock()}
					p { "再生履歴はありません" }
				}
			}
		}
	}
}

/// One entry of the queue or history.
#[component]
fn QueueItem(
	entry: Entry,
	section: Section,
	/// Full length of the entry's list (for disabling "move down").
	len: usize,
	drag: Option<DragState>,
	#[props(default)] drop_edge: Option<DropEdge>,
	#[props(default)] dragging: bool,
) -> Element {
	let ctx = use_ctx();
	let index = entry.index;
	let class = format!(
		"queue-item{}{}{}",
		if drag.is_some() { " reorderable" } else { "" },
		drop_edge.map_or("", DropEdge::class),
		if dragging { " dragging" } else { "" },
	);
	let move_item = move |from: usize, to: usize| match section {
		Section::Manual => ctx.update(|s| s.move_up_next(from, to)),
		Section::Context => ctx.update(|s| s.move_upcoming(from, to)),
		Section::History => false,
	};
	let play_label = format!("「{}」を再生", entry.title);

	// The whole entry (including the action buttons) is the drag source and drop target, so there
	// is no dead zone; only the body is the play button.
	rsx! {
		div {
			class,
			role: "listitem",
			draggable: if drag.is_some() { "true" } else { "false" },
			"data-dnd": drag.is_some(),
			"data-dnd-group": section.dnd_group(),
			ondragstart: move |_| {
				if let Some(drag) = drag {
					drag.start(index);
				}
			},
			ondragover: move |event| {
				if let Some(drag) = drag {
					event.prevent_default();
					drag.enter(index);
				}
			},
			ondragleave: move |_| {
				if let Some(drag) = drag {
					drag.leave(index);
				}
			},
			ondrop: move |event| {
				if let Some(drag) = drag {
					event.prevent_default();
					if let Some((from, to)) = drag.finish(index) {
						move_item(from, to);
					}
				}
			},
			ondragend: move |_| {
				if let Some(drag) = drag {
					drag.cancel();
				}
			},
			div {
				class: "queue-item-body",
				role: "button",
				tabindex: "0",
				"aria-label": play_label,
				onclick: move |_| {
					match section {
						Section::Manual => ctx.update(|s| s.jump_to_up_next(index)),
						Section::Context => ctx.update(|s| s.jump_to_upcoming(index)),
						Section::History => ctx.update(|s| s.jump_to_history(index)),
					}
					ctx.sync_position();
				},
				if drag.is_some() {
					span { class: "queue-grip", title: "ドラッグして並べ替え", "aria-hidden": "true", {icons::grip()} }
				}
				Artwork { artwork_id: entry.artwork_id.clone(), class: "small" }
				div { class: "queue-meta",
					div { class: "queue-title ellipsis", "{entry.title}" }
					div { class: "queue-subtitle ellipsis", "{entry.artist}" }
				}
			}
			if section != Section::History {
				div { class: "queue-actions",
					button {
						class: "row-action",
						title: "上へ移動",
						"aria-label": "上へ移動",
						disabled: index == 0,
						onclick: move |_| {
							move_item(index, index.saturating_sub(1));
						},
						{icons::arrow_up()}
					}
					button {
						class: "row-action",
						title: "下へ移動",
						"aria-label": "下へ移動",
						disabled: index + 1 >= len,
						onclick: move |_| {
							move_item(index, index + 1);
						},
						{icons::arrow_down()}
					}
					button {
						class: "row-action",
						title: "再生キューから削除",
						"aria-label": "再生キューから削除",
						onclick: move |_| {
							match section {
								Section::Manual => ctx.update(|s| s.remove_up_next(index)),
								Section::Context => ctx.update(|s| s.remove_upcoming(index)),
								Section::History => None,
							};
						},
						{icons::close()}
					}
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::domain::track::tests::track;

	#[test]
	fn entries_truncate_at_the_list_limit_keeping_indices_and_occurrences() {
		let a = track("A", "x", "y");
		let b = track("B", "x", "y");
		let tracks = HashMap::from([(a.id, a.clone()), (b.id, b.clone())]);
		let ids: Vec<TrackId> = (0..LIST_LIMIT + 7)
			.map(|index| if index % 2 == 0 { a.id } else { b.id })
			.collect();

		let list = entries(&ids, |id| tracks.get(&id), 0..ids.len(), LIST_LIMIT);
		assert_eq!(list.len(), LIST_LIMIT, "the list is cut off at the limit");
		let indices: Vec<usize> = list.iter().map(|e| e.index).collect();
		assert_eq!(
			indices,
			(0..LIST_LIMIT).collect::<Vec<usize>>(),
			"indices are not renumbered"
		);
		// Every second entry holds the same track, so its counter keeps rising inside the cut.
		assert_eq!(list[0].occurrence, 0);
		assert_eq!(list[1].occurrence, 0);
		assert_eq!(list[2].occurrence, 1);
		assert_eq!(list[LIST_LIMIT - 1].occurrence, (LIST_LIMIT - 1) / 2);
		assert_eq!(list[LIST_LIMIT - 1].track_id, b.id);

		// A limit of zero renders nothing but still needs no special casing.
		assert!(entries(&ids, |id| tracks.get(&id), 0..ids.len(), 0).is_empty());
	}

	#[test]
	fn entries_keep_original_indices_and_count_repeats() {
		let a = track("A", "x", "y");
		let b = track("B", "x", "y");
		let missing = TrackId::random();
		let ids = vec![a.id, missing, b.id, a.id];
		let tracks = HashMap::from([(a.id, a.clone()), (b.id, b.clone())]);

		let list = entries(&ids, |id| tracks.get(&id), 0..ids.len(), LIST_LIMIT);
		let summary: Vec<(usize, usize, &str)> =
			list.iter().map(|e| (e.index, e.occurrence, e.title.as_str())).collect();
		assert_eq!(summary, vec![(0, 0, "A"), (2, 0, "B"), (3, 1, "A")]);

		let newest_first = entries(&ids, |id| tracks.get(&id), (0..ids.len()).rev(), 2);
		let indices: Vec<usize> = newest_first.iter().map(|e| e.index).collect();
		assert_eq!(indices, vec![3, 2]);
	}
}
