//! The SoundCloud page: searching SoundCloud, opening track and playlist addresses, and playing,
//! queueing, or saving what was found.
//!
//! Found tracks are played without entering the library ([`AppState::streams`]) until the user
//! adds them. Their artwork is downloaded in the background once they are played or added.
//!
//! [`AppState::streams`]: crate::state::AppState::streams

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use dioxus::prelude::*;

use super::app::{Ctx, ToastKind, use_ctx};
use super::icons;
use super::virtual_rows::{VirtualRowGroup, use_virtual_rows};
use super::widgets::{Equalizer, TRACK_ROW_HEIGHT};
use crate::domain::{TrackId, format_duration};
use crate::online::{LookupError, SoundCloudCatalog, SoundCloudTrack, is_soundcloud_url};

/// What the SoundCloud page shows, kept while other pages are shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SoundCloudSearch {
	/// Text of the last search that was sent.
	pub query: String,
	pub status: SearchStatus,
	/// Tracks found by the last search that finished.
	pub results: Rc<Vec<SoundCloudTrack>>,
	/// Identifies the latest search; the answers of older ones are dropped.
	seq: u64,
}

/// Progress of the latest SoundCloud search.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SearchStatus {
	/// Nothing was searched yet.
	#[default]
	Idle,
	Searching,
	Done,
	/// The search failed, with a message for the user.
	Failed(String),
}

/// The catalog shared by every search, so that the client id is fetched once.
fn catalog() -> Arc<SoundCloudCatalog> {
	static CATALOG: OnceLock<Arc<SoundCloudCatalog>> = OnceLock::new();
	Arc::clone(CATALOG.get_or_init(|| Arc::new(SoundCloudCatalog::new())))
}

/// Message for the user about a failed search.
fn search_error(err: &LookupError) -> String {
	match err {
		LookupError::Http(ureq::Error::StatusCode(404)) => "URL の曲やプレイリストが見つかりませんでした".to_owned(),
		LookupError::Http(_) => "SoundCloud に接続できませんでした。インターネット接続を確認してください".to_owned(),
		_ => "SoundCloud の応答を読み取れませんでした".to_owned(),
	}
}

impl Ctx {
	/// Searches SoundCloud for `query`, or opens it when it is the address of a track or playlist.
	pub fn search_soundcloud(self, query: String) {
		let query = query.trim().to_owned();
		if query.is_empty() {
			return;
		}
		let mut search = self.soundcloud;
		let seq = {
			let mut search = search.write();
			search.seq = search.seq.wrapping_add(1);
			search.query.clone_from(&query);
			search.status = SearchStatus::Searching;
			search.seq
		};
		Self::spawn_in_app(async move {
			let catalog = catalog();
			let result = tokio::task::spawn_blocking(move || {
				if is_soundcloud_url(&query) {
					catalog.open_url(&query)
				} else {
					catalog.search(&query)
				}
			})
			.await;
			let mut search = search.write();
			if search.seq != seq {
				return;
			}
			match result {
				Ok(Ok(tracks)) => {
					search.results = Rc::new(tracks);
					search.status = SearchStatus::Done;
				}
				Ok(Err(err)) => search.status = SearchStatus::Failed(search_error(&err)),
				Err(_) => search.status = SearchStatus::Failed("検索中に問題が発生しました".to_owned()),
			}
		});
	}

	/// Plays the playable ones of `tracks`, starting at `tracks[index]`.
	pub fn play_soundcloud(self, tracks: &[SoundCloudTrack], index: usize) {
		let Some(selected) = tracks.get(index).filter(|t| t.playable) else {
			return;
		};
		let playable: Vec<&SoundCloudTrack> = tracks.iter().filter(|t| t.playable).collect();
		let start = playable.iter().position(|t| t.id == selected.id).unwrap_or(0);
		let ids = self.mutate(|s| s.add_soundcloud_tracks(playable.iter().map(|t| t.to_track()).collect()));
		self.play_list(&ids, start);
		// The artwork of the selected track first, then of the tracks after it.
		let artwork: Vec<(TrackId, SoundCloudTrack)> = ids
			.iter()
			.copied()
			.zip(playable.into_iter().cloned())
			.cycle()
			.skip(start)
			.take(ids.len())
			.collect();
		self.fetch_soundcloud_artwork(artwork);
	}

	/// Queues `track` right after the current track (`next`), or at the end of the manual queue.
	pub fn queue_soundcloud(self, track: &SoundCloudTrack, next: bool) {
		if !track.playable {
			return;
		}
		let Some(&id) = self.mutate(|s| s.add_soundcloud_tracks(vec![track.to_track()])).first() else {
			return;
		};
		if next {
			self.play_next(id);
		} else {
			self.add_to_queue(id);
		}
		self.fetch_soundcloud_artwork(vec![(id, track.clone())]);
	}

	/// Adds `track` to the library.
	pub fn save_soundcloud(self, track: &SoundCloudTrack) {
		match self.update(|s| s.add_soundcloud_to_library(track.to_track())) {
			Some(id) => {
				self.toast(
					ToastKind::Success,
					format!("「{}」をライブラリに追加しました", track.title),
				);
				self.fetch_soundcloud_artwork(vec![(id, track.clone())]);
			}
			None => self.toast(ToastKind::Info, "この曲はすでにライブラリにあります"),
		}
	}

	/// Downloads the artwork of the tracks that have none yet, one at a time, in order.
	fn fetch_soundcloud_artwork(self, tracks: Vec<(TrackId, SoundCloudTrack)>) {
		let state = self.state;
		let missing = move |id: TrackId| state.peek().track(id).is_some_and(|t| t.artwork_id.is_none());
		let tracks: Vec<(TrackId, SoundCloudTrack)> = tracks
			.into_iter()
			.filter(|(id, track)| track.thumbnail_url().is_some() && missing(*id))
			.collect();
		if tracks.is_empty() {
			return;
		}
		Self::spawn_in_app(async move {
			for (id, track) in tracks {
				// Another download may have finished it meanwhile.
				if !missing(id) {
					continue;
				}
				let catalog = catalog();
				let Ok(Ok(Some((artwork_id, asset)))) =
					tokio::task::spawn_blocking(move || catalog.artwork(&track)).await
				else {
					continue;
				};
				// Saved, so that the queue and the library keep the artwork after a restart.
				self.update(|s| s.attach_artwork(id, artwork_id, asset));
			}
		});
	}
}

/// The SoundCloud page.
#[component]
pub fn SoundCloudPage() -> Element {
	let ctx = use_ctx();
	let mut input = use_signal(|| ctx.soundcloud.peek().query.clone());
	let (status, results, query) = {
		let search = ctx.soundcloud.read();
		(search.status.clone(), Rc::clone(&search.results), search.query.clone())
	};
	let searching = status == SearchStatus::Searching;
	let text = input();
	let submit = move || ctx.search_soundcloud(input.peek().clone());

	rsx! {
		header { class: "page-header",
			div { class: "page-heading",
				h1 { class: "page-title", "SoundCloud" }
				p { class: "page-subtitle", "曲を検索するか、曲やプレイリストの URL を貼り付けて再生できます" }
			}
		}
		div { class: "soundcloud-bar", role: "search",
			label { class: "search-field soundcloud-field",
				{icons::search()}
				input {
					r#type: "search",
					placeholder: "曲名・アーティスト・SoundCloud の URL",
					"aria-label": "SoundCloud を検索",
					autocomplete: "off",
					spellcheck: "false",
					value: "{text}",
					oninput: move |event| input.set(event.value()),
					onkeydown: move |event| {
						if event.key() == Key::Enter && !event.is_composing() {
							submit();
						}
					},
				}
			}
			button {
				class: "button primary",
				disabled: text.trim().is_empty() || searching,
				onclick: move |_| submit(),
				if is_soundcloud_url(&text) {
					span { "開く" }
				} else {
					span { "検索" }
				}
			}
		}
		match status {
			SearchStatus::Idle => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::cloud()} }
					h2 { "SoundCloud の曲を聴く" }
					p { "見つけた曲はライブラリに追加しなくても再生でき、＋ボタンでライブラリに追加できます。" }
				}
			},
			SearchStatus::Searching => rsx! {
				div { class: "empty-state compact",
					span { class: "spinner large" }
					p { "「{query}」を検索しています…" }
				}
			},
			SearchStatus::Failed(message) => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::alert_circle()} }
					h2 { "検索できませんでした" }
					p { "{message}" }
					button { class: "button secondary", onclick: move |_| ctx.search_soundcloud(query.clone()),
						span { "再試行" }
					}
				}
			},
			SearchStatus::Done if results.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::search()} }
					h2 { "曲が見つかりませんでした" }
					p { "別のキーワードや URL を試してみてください。" }
				}
			},
			SearchStatus::Done => rsx! {
				h2 { class: "section-title", "曲（{results.len()}）" }
				SoundCloudList { tracks: results }
			},
		}
	}
}

/// The found tracks. Only the rows near the screen are rendered.
#[component]
fn SoundCloudList(tracks: Rc<Vec<SoundCloudTrack>>) -> Element {
	let ctx = use_ctx();
	// SoundCloud id of the current track, and whether it plays.
	let marker = use_memo(move || {
		let state = ctx.state.read();
		let current = state.current_track().and_then(|t| t.soundcloud_id());
		(current, state.is_playing, state.buffering)
	});
	let saved = use_memo(move || {
		let _ = (ctx.library_rev)();
		ctx.state
			.peek()
			.tracks
			.values()
			.filter_map(|t| t.soundcloud_id())
			.collect::<HashSet<u64>>()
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
					SoundCloudRow {
						key: "{track.id}",
						track: track.clone(),
						is_current: current == Some(track.id),
						is_playing: playing && current == Some(track.id),
						buffering: buffering && current == Some(track.id),
						saved: saved.read().contains(&track.id),
						stripe: index % 2 == 0,
						row_index: index + 2,
						on_play: {
							let tracks = Rc::clone(&tracks);
							move |_| ctx.play_soundcloud(&tracks, index)
						},
					}
				}
			}
		}
	}
}

/// One found track.
#[component]
fn SoundCloudRow(
	track: SoundCloudTrack,
	is_current: bool,
	is_playing: bool,
	buffering: bool,
	saved: bool,
	stripe: bool,
	row_index: usize,
	on_play: EventHandler<()>,
) -> Element {
	let ctx = use_ctx();
	let duration = format_duration(track.duration_secs);
	let class = format!(
		"track-row no-album soundcloud-row{}{}{}",
		if is_current { " current" } else { "" },
		if stripe { " stripe" } else { "" },
		if track.playable { "" } else { " unavailable" },
	);
	let play_label = if is_current && is_playing {
		format!("「{}」を一時停止", track.title)
	} else {
		format!("「{}」を再生", track.title)
	};
	let (next_track, queue_track, save_track) = (track.clone(), track.clone(), track.clone());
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
			"aria-disabled": if track.playable { "false" } else { "true" },
			ondoubleclick: move |_| on_play.call(()),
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
				if track.playable {
					button {
						class: "lead-play",
						title: if is_current && is_playing { "一時停止" } else { "再生" },
						"aria-label": play_label,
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
			}
			div { class: "cell title", role: "cell",
				span { class: "ellipsis", title: "{track.title}", "{track.title}" }
				if !track.playable {
					span { class: "row-tag", "再生不可" }
				} else if track.preview_only {
					span { class: "row-tag", title: "SoundCloud では試聴部分のみ再生できます", "試聴" }
				}
			}
			div { class: "cell artist", role: "cell",
				span { class: "ellipsis", title: "{track.artist}", "{track.artist}" }
			}
			div {
				class: "cell actions",
				role: "cell",
				ondoubleclick: move |event| event.stop_propagation(),
				button {
					class: "row-action",
					title: "次に再生",
					"aria-label": "「{track.title}」を次に再生",
					disabled: !track.playable,
					onclick: move |_| ctx.queue_soundcloud(&next_track, true),
					{icons::play_next()}
				}
				button {
					class: "row-action",
					title: "キューに追加",
					"aria-label": "「{track.title}」をキューに追加",
					disabled: !track.playable,
					onclick: move |_| ctx.queue_soundcloud(&queue_track, false),
					{icons::play_last()}
				}
				button {
					class: if saved { "row-action saved" } else { "row-action" },
					title: save_label,
					"aria-label": "{save_label}：「{track.title}」",
					disabled: saved || !track.playable,
					onclick: move |_| ctx.save_soundcloud(&save_track),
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
