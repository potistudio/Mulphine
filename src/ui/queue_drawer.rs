//! Slide-over drawer with the playback queue and history.

use dioxus::prelude::*;

use super::app::use_ctx;
use super::icons;
use super::player_bar::use_now_playing;
use super::widgets::{Artwork, DragState, Equalizer, use_drag_state};
use crate::domain::{ArtworkId, TrackId};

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

/// Display data of a queue entry.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
	track_id: TrackId,
	title: String,
	artist: String,
	artwork_id: Option<ArtworkId>,
}

#[component]
pub fn QueueDrawer() -> Element {
	let ctx = use_ctx();
	let mut tab = use_signal(|| Tab::UpNext);
	let manual_drag = use_drag_state();
	let context_drag = use_drag_state();
	let open = (ctx.queue_open)();
	let now = use_now_playing();
	let (playing, manual, context, history, history_total) = {
		let state = ctx.state.read();
		let entries = |ids: &mut dyn Iterator<Item = &TrackId>| -> Vec<Entry> {
			ids.filter_map(|id| state.tracks.get(id))
				.take(LIST_LIMIT)
				.map(|t| Entry {
					track_id: t.id,
					title: t.title.clone(),
					artist: t.artist.clone(),
					artwork_id: t.artwork_id.clone(),
				})
				.collect()
		};
		(
			state.is_playing,
			entries(&mut state.queue.up_next.iter()),
			entries(&mut state.queue.upcoming.iter()),
			entries(&mut state.queue.history.iter().rev()),
			state.queue.history.len(),
		)
	};
	let (manual_len, context_len, history_len) = (manual.len(), context.len(), history.len());
	let (manual_target, context_target) = (manual_drag.target(), context_drag.target());
	let current_tab = tab();
	let close = move |_| {
		let mut open = ctx.queue_open;
		open.set(false);
	};

	rsx! {
		aside {
			class: if open { "queue-drawer glass open" } else { "queue-drawer glass" },
			"aria-label": "キュー",
			"aria-hidden": !open,
			header { class: "drawer-header",
				div {
					class: if current_tab == Tab::History { "segmented is-second" } else { "segmented" },
					role: "tablist",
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
					"aria-label": "キューを閉じる",
					onclick: close,
					{icons::close()}
				}
			}
			div { class: "drawer-body scroll",
				if current_tab == Tab::UpNext {
					if let Some(info) = now() {
						div { class: "drawer-section-title", "再生中" }
						div { class: "now-card",
							Artwork { artwork_id: info.artwork_id.clone(), class: "small" }
							div { class: "queue-meta",
								div { class: "queue-title ellipsis", "{info.title}" }
								div { class: "queue-subtitle ellipsis", "{info.artist}" }
							}
							Equalizer { playing }
						}
					}
					if manual_len + context_len > 0 {
						button {
							class: "text-button clear-queue",
							onclick: move |_| ctx.update(|s| s.clear_queue()),
							"キューをクリア"
						}
					}
					if manual_len > 0 {
						div { class: "drawer-section-title", "次に再生" }
						for (index , entry) in manual.into_iter().enumerate() {
							QueueItem {
								key: "m-{index}-{entry.track_id.0}",
								entry,
								section: Section::Manual,
								index,
								len: manual_len,
								drag: Some(manual_drag),
								drop_target: manual_target == Some(index),
							}
						}
					}
					if context_len > 0 {
						div { class: "drawer-section-title", "再生予定" }
						for (index , entry) in context.into_iter().enumerate() {
							QueueItem {
								key: "c-{index}-{entry.track_id.0}",
								entry,
								section: Section::Context,
								index,
								len: context_len,
								drag: Some(context_drag),
								drop_target: context_target == Some(index),
							}
						}
					}
					if manual_len + context_len == 0 {
						div { class: "drawer-empty",
							{icons::queue()}
							p { "キューに曲はありません" }
						}
					}
				} else if history_len > 0 {
					for (offset , entry) in history.into_iter().enumerate() {
						QueueItem {
							key: "h-{offset}-{entry.track_id.0}",
							entry,
							section: Section::History,
							// The list is shown newest first.
							index: history_total - 1 - offset,
							len: history_len,
							drag: None,
							drop_target: false,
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
}

/// One entry of the queue or history.
#[component]
fn QueueItem(
	entry: Entry,
	section: Section,
	index: usize,
	len: usize,
	drag: Option<DragState>,
	drop_target: bool,
) -> Element {
	let ctx = use_ctx();
	let class = format!(
		"queue-item{}{}",
		if drag.is_some() { " reorderable" } else { "" },
		if drop_target { " drop-target" } else { "" },
	);
	let move_item = move |from: usize, to: usize| match section {
		Section::Manual => ctx.update(|s| s.move_up_next(from, to)),
		Section::Context => ctx.update(|s| s.move_upcoming(from, to)),
		Section::History => false,
	};

	rsx! {
		div {
			class,
			role: "button",
			tabindex: "0",
			draggable: if drag.is_some() { "true" } else { "false" },
			"data-dnd": drag.is_some(),
			onclick: move |_| {
				match section {
					Section::Manual => ctx.update(|s| s.jump_to_up_next(index)),
					Section::Context => ctx.update(|s| s.jump_to_upcoming(index)),
					Section::History => ctx.update(|s| s.jump_to_history(index)),
				}
				ctx.sync_position();
			},
			ondragstart: move |_| {
				if let Some(mut drag) = drag {
					drag.from.set(Some(index));
				}
			},
			ondragover: move |event| {
				if let Some(mut drag) = drag {
					event.prevent_default();
					if *drag.over.peek() != Some(index) {
						drag.over.set(Some(index));
					}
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
			Artwork { artwork_id: entry.artwork_id.clone(), class: "small" }
			div { class: "queue-meta",
				div { class: "queue-title ellipsis", "{entry.title}" }
				div { class: "queue-subtitle ellipsis", "{entry.artist}" }
			}
			if section != Section::History {
				div { class: "queue-actions", onclick: move |event| event.stop_propagation(),
					button {
						class: "row-action",
						title: "上へ移動",
						disabled: index == 0,
						onclick: move |_| {
							move_item(index, index.saturating_sub(1));
						},
						{icons::arrow_up()}
					}
					button {
						class: "row-action",
						title: "下へ移動",
						disabled: index + 1 >= len,
						onclick: move |_| {
							move_item(index, index + 1);
						},
						{icons::arrow_down()}
					}
					button {
						class: "row-action",
						title: "キューから削除",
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
