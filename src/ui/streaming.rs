//! What the pages of the streaming services share: lists of found tracks that play without
//! entering the library, loading and error screens, and the artwork of streamed tracks.
//!
//! Found tracks are played as [`AppState::streams`] until the user adds them. Their artwork is
//! downloaded in the background once they are played or added.
//!
//! [`AppState::streams`]: crate::state::AppState::streams

use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;

use super::app::{Ctx, use_ctx};
use super::icons;
use super::virtual_rows::{VirtualRowGroup, use_virtual_rows};
use super::widgets::{Equalizer, TRACK_ROW_HEIGHT};
use crate::domain::{RemoteId, TrackId, TrackSource, format_duration};
use crate::online::{SoundCloudTrack, YouTubeTrack};

/// Tracks after the current one whose artwork is downloaded ahead of their turn.
const ARTWORK_AHEAD: usize = 20;

/// Something loaded from a streaming service.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Remote<T> {
	/// Not requested yet.
	#[default]
	Idle,
	/// Requested by the load with this sequence number.
	Loading(u64),
	Ready(T),
	/// The request failed, with a message for the user.
	Failed(String),
}

/// A track found on a streaming service, as the lists show it.
pub trait StreamEntry: Clone + PartialEq + 'static {
	/// The track on its service; equal for the track in the library.
	fn remote_id(&self) -> RemoteId;
	fn title(&self) -> &str;
	fn artist(&self) -> &str;
	fn duration_secs(&self) -> f64;
	/// Address of a small picture of it.
	fn thumbnail_url(&self) -> Option<String>;
	/// The service lets it be played here.
	fn playable(&self) -> bool;
	/// A short tag shown after the title, with its explanation.
	fn tag(&self) -> Option<(&'static str, &'static str)> {
		None
	}
}

impl StreamEntry for SoundCloudTrack {
	fn remote_id(&self) -> RemoteId {
		RemoteId::SoundCloud(self.id)
	}
	fn title(&self) -> &str {
		&self.title
	}
	fn artist(&self) -> &str {
		&self.artist
	}
	fn duration_secs(&self) -> f64 {
		self.duration_secs
	}
	fn thumbnail_url(&self) -> Option<String> {
		SoundCloudTrack::thumbnail_url(self).map(str::to_owned)
	}
	fn playable(&self) -> bool {
		self.playable
	}
	fn tag(&self) -> Option<(&'static str, &'static str)> {
		self.preview_only
			.then_some(("試聴", "SoundCloud では試聴部分のみ再生できます"))
	}
}

impl StreamEntry for YouTubeTrack {
	fn remote_id(&self) -> RemoteId {
		RemoteId::YouTube(self.id.clone())
	}
	fn title(&self) -> &str {
		&self.title
	}
	fn artist(&self) -> &str {
		&self.artist
	}
	fn duration_secs(&self) -> f64 {
		self.duration_secs
	}
	fn thumbnail_url(&self) -> Option<String> {
		Some(YouTubeTrack::thumbnail_url(self))
	}
	fn playable(&self) -> bool {
		self.playable
	}
}

/// The artwork of a streamed track still without one: where to download it from.
enum MissingArtwork {
	SoundCloud { id: u64, artwork_url: Option<String> },
	YouTube(String),
}

impl Ctx {
	/// Downloads the artwork of the streamed tracks `ids` that have none yet, one at a time, in
	/// order.
	pub(super) fn fetch_stream_artwork(self, ids: Vec<TrackId>) {
		let state = self.state;
		let missing = move |id: TrackId| {
			let state = state.peek();
			let track = state.track(id).filter(|t| t.artwork_id.is_none())?;
			match &track.source {
				TrackSource::SoundCloud { id, artwork_url, .. } => Some(MissingArtwork::SoundCloud {
					id: *id,
					artwork_url: artwork_url.clone(),
				}),
				TrackSource::YouTube { id, .. } => Some(MissingArtwork::YouTube(id.clone())),
				TrackSource::File => None,
			}
		};
		if !ids.iter().any(|id| missing(*id).is_some()) {
			return;
		}
		Self::spawn_in_app(async move {
			for id in ids {
				// Another download may have finished it meanwhile.
				let Some(artwork) = missing(id) else {
					continue;
				};
				let downloaded = tokio::task::spawn_blocking(move || match artwork {
					MissingArtwork::SoundCloud { id, artwork_url } => {
						super::soundcloud::catalog().artwork(id, artwork_url.as_deref())
					}
					MissingArtwork::YouTube(id) => super::youtube::catalog().artwork(&id),
				})
				.await;
				let Ok(Ok(Some((artwork_id, asset)))) = downloaded else {
					continue;
				};
				// Saved, so that the queue and the library keep the artwork after a restart.
				self.update(|s| s.attach_artwork(id, artwork_id, asset));
			}
		});
	}
}

/// Downloads the artwork of the streamed tracks about to play: the current one and the next
/// [`ARTWORK_AHEAD`] in play order, whichever way they were queued. Each track is tried once per
/// run of the app.
pub fn use_queue_artwork(ctx: Ctx) {
	let wanted = use_memo(move || ctx.state.read().streams_missing_artwork(ARTWORK_AHEAD));
	let tried = use_hook(|| Rc::new(std::cell::RefCell::new(HashSet::<TrackId>::new())));
	use_effect(move || {
		let fresh: Vec<TrackId> = wanted
			.read()
			.iter()
			.copied()
			.filter(|id| tried.borrow_mut().insert(*id))
			.collect();
		if !fresh.is_empty() {
			ctx.fetch_stream_artwork(fresh);
		}
	});
}

/// Shown while something loads from a streaming service.
#[component]
pub fn Loading(message: String) -> Element {
	rsx! {
		div { class: "empty-state compact",
			span { class: "spinner large" }
			p { "{message}" }
		}
	}
}

/// Shown when something could not be loaded from a streaming service.
#[component]
pub fn Failure(title: String, message: String, on_retry: EventHandler<()>) -> Element {
	rsx! {
		div { class: "empty-state compact",
			div { class: "empty-icon", {icons::alert_circle()} }
			h2 { "{title}" }
			p { "{message}" }
			button { class: "button secondary", onclick: move |_| on_retry.call(()),
				span { "再試行" }
			}
		}
	}
}

/// Picture of an account or channel, or a placeholder.
#[component]
pub fn Avatar(url: Option<String>, class: String) -> Element {
	rsx! {
		div { class: "artwork round {class}",
			if let Some(url) = url {
				img { src: "{url}", alt: "", draggable: "false" }
			} else {
				div { class: "artwork-placeholder", {icons::artist()} }
			}
		}
	}
}

/// Buttons that play the playable ones of `tracks` in order (from the first playable one, whose
/// index goes to `on_play`) or shuffled.
#[component]
pub fn PlayAll<T: StreamEntry>(
	tracks: Rc<Vec<T>>,
	on_play: EventHandler<usize>,
	on_shuffle: EventHandler<()>,
) -> Element {
	let first = tracks.iter().position(StreamEntry::playable);
	rsx! {
		div { class: "page-actions",
			button {
				class: "button primary",
				disabled: first.is_none(),
				onclick: move |_| {
					if let Some(first) = first {
						on_play.call(first);
					}
				},
				{icons::play()}
				span { "再生" }
			}
			button {
				class: "button secondary",
				disabled: first.is_none(),
				onclick: move |_| on_shuffle.call(()),
				{icons::shuffle()}
				span { "シャッフル" }
			}
		}
	}
}

/// What a list of found tracks asks for, by the index of the track in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
	Play(usize),
	/// Queue right after the current track (`true`) or at the end of the manual queue.
	Queue(usize, bool),
	/// Add to the library.
	Save(usize),
}

/// The found tracks. Only the rows near the screen are rendered.
#[component]
pub fn StreamList<T: StreamEntry>(tracks: Rc<Vec<T>>, on_action: EventHandler<RowAction>) -> Element {
	let ctx = use_ctx();
	// The current track, and whether it plays.
	let marker = use_memo(move || {
		let state = ctx.state.read();
		let current = state.current_track().and_then(|t| t.remote_id());
		(current, state.is_playing, state.buffering)
	});
	let saved = use_memo(move || {
		let _ = (ctx.library_rev)();
		ctx.state
			.peek()
			.tracks
			.values()
			.filter_map(|t| t.remote_id())
			.collect::<HashSet<RemoteId>>()
	});
	let (current, playing, buffering) = marker();
	let rows = use_virtual_rows(TRACK_ROW_HEIGHT);
	let len = tracks.len();
	let range = rows.range(len, None);
	rsx! {
		div { class: "track-table soundcloud-table", role: "table", "aria-rowcount": len + 1,
			div { class: "track-row header no-album", role: "row", "aria-rowindex": 1,
				div { class: "cell lead", role: "columnheader", "aria-label": "再生" }
				div { class: "cell title", role: "columnheader", "曲名" }
				div { class: "cell artist", role: "columnheader", "アーティスト" }
				div { class: "cell actions", role: "columnheader", "aria-label": "操作" }
				div { class: "cell duration", role: "columnheader", "aria-label": "再生時間", {icons::clock()} }
			}
			VirtualRowGroup {
				rows,
				len,
				range: range.clone(),
				class: "track-rows",
				role: "rowgroup",
				for (index , track) in tracks.iter().enumerate().skip(range.start).take(range.len()) {
					{
						let id = track.remote_id();
						let is_current = current.as_ref() == Some(&id);
						rsx! {
							StreamRow {
								key: "{id}",
								track: track.clone(),
								is_current,
								is_playing: playing && is_current,
								buffering: buffering && is_current,
								saved: saved.read().contains(&id),
								stripe: index % 2 == 0,
								row_index: index + 2,
								index,
								on_action,
							}
						}
					}
				}
			}
		}
	}
}

/// One found track, at `index` in its list.
#[component]
fn StreamRow<T: StreamEntry>(
	track: T,
	is_current: bool,
	is_playing: bool,
	buffering: bool,
	saved: bool,
	stripe: bool,
	row_index: usize,
	index: usize,
	on_action: EventHandler<RowAction>,
) -> Element {
	let ctx = use_ctx();
	let playable = track.playable();
	let title = track.title().to_owned();
	let artist = track.artist().to_owned();
	let duration = format_duration(track.duration_secs());
	let class = format!(
		"track-row no-album soundcloud-row{}{}{}",
		if is_current { " current" } else { "" },
		if stripe { " stripe" } else { "" },
		if playable { "" } else { " unavailable" },
	);
	let play_label = if is_current && is_playing {
		format!("「{title}」を一時停止")
	} else {
		format!("「{title}」を再生")
	};
	let save_label = if saved {
		"ライブラリに追加済み"
	} else {
		"ライブラリに追加"
	};

	rsx! {
		div {
			class,
			role: "row",
			"aria-rowindex": row_index,
			"aria-current": if is_current { "true" } else { "false" },
			"aria-disabled": if playable { "false" } else { "true" },
			ondoubleclick: move |_| on_action.call(RowAction::Play(index)),
			div { class: "cell lead", role: "cell",
				div { class: "artwork thumb",
					if let Some(url) = track.thumbnail_url() {
						img { src: "{url}", alt: "", loading: "lazy", draggable: "false" }
					} else {
						div { class: "artwork-placeholder", {icons::music_note()} }
					}
				}
				if is_current {
					div { class: "lead-now",
						if buffering {
							span { class: "spinner" }
						} else {
							Equalizer { playing: is_playing }
						}
					}
				}
				if playable {
					button {
						class: "lead-play",
						title: if is_current && is_playing { "一時停止" } else { "再生" },
						"aria-label": play_label,
						ondoubleclick: move |event| event.stop_propagation(),
						onclick: move |_| {
							if is_current {
								ctx.toggle_play();
							} else {
								on_action.call(RowAction::Play(index));
							}
						},
						if is_current && is_playing {
							{icons::pause()}
						} else {
							{icons::play()}
						}
					}
				}
			}
			div { class: "cell title", role: "cell",
				span { class: "ellipsis", title: "{title}", "{title}" }
				if !playable {
					span { class: "row-tag", "再生不可" }
				} else if let Some((tag, explanation)) = track.tag() {
					span { class: "row-tag", title: explanation, "{tag}" }
				}
			}
			div { class: "cell artist", role: "cell",
				span { class: "ellipsis", title: "{artist}", "{artist}" }
			}
			div {
				class: "cell actions",
				role: "cell",
				ondoubleclick: move |event| event.stop_propagation(),
				button {
					class: "row-action",
					title: "次に再生",
					"aria-label": "「{title}」を次に再生",
					disabled: !playable,
					onclick: move |_| on_action.call(RowAction::Queue(index, true)),
					{icons::play_next()}
				}
				button {
					class: "row-action",
					title: "キューに追加",
					"aria-label": "「{title}」をキューに追加",
					disabled: !playable,
					onclick: move |_| on_action.call(RowAction::Queue(index, false)),
					{icons::play_last()}
				}
				button {
					class: if saved { "row-action saved" } else { "row-action" },
					title: save_label,
					"aria-label": "{save_label}：「{title}」",
					disabled: saved || !playable,
					onclick: move |_| on_action.call(RowAction::Save(index)),
					if saved {
						{icons::check()}
					} else {
						{icons::plus()}
					}
				}
			}
			div { class: "cell duration", role: "cell", "{duration}" }
		}
	}
}
