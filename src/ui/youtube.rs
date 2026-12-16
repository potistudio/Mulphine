//! The YouTube pages: searching YouTube, opening video, playlist, and channel addresses, the
//! public playlists of a channel, and playing, queueing, or saving the audio of what was found.
//!
//! YouTube is read through yt-dlp ([`crate::online::ytdlp`]), which the user installs. Found
//! videos are played without entering the library until the user adds them (see
//! [`super::streaming`]).

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use dioxus::prelude::*;

use super::app::{Ctx, Route, ToastKind, use_ctx};
use super::icons;
use super::streaming::{self, Avatar, Failure, Loading, Remote, RowAction, StreamList};
use super::widgets::summary_line;
use crate::domain::{TrackId, YouTubeChannel};
use crate::online::{
	YouTubeCatalog, YouTubeError, YouTubeOpened, YouTubePlaylist, YouTubeTrack, YouTubeUrl, is_youtube_url,
	parse_youtube_url, ytdlp,
};

/// What the YouTube pages show, kept while other pages are shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct YouTubeView {
	pub tab: YouTubeTab,
	/// Text of the last search that was sent.
	pub query: String,
	/// Videos found by the last search.
	pub results: Remote<Rc<Vec<YouTubeTrack>>>,
	/// The lookup of a channel address typed on the playlists tab.
	pub channel_lookup: Remote<()>,
	/// The form that adds a channel is shown, although a channel is there already.
	pub adding_channel: bool,
	/// The playlists loaded for each added channel, by channel id, kept while another channel is
	/// shown so that switching back shows them at once. Each channel is loaded once per run.
	channels: HashMap<String, ChannelView>,
	/// The playlist opened last.
	pub playlist: Option<OpenPlaylist>,
	/// Identifies the latest load; answers of replaced loads are dropped.
	seq: u64,
}

impl YouTubeView {
	/// What was loaded for the channel `id`; nothing yet when it was never shown.
	pub fn channel(&self, id: &str) -> ChannelView {
		self.channels.get(id).cloned().unwrap_or_default()
	}

	/// Closes the form that adds a channel.
	fn close_channel_form(&mut self) {
		self.channel_lookup = Remote::Idle;
		self.adding_channel = false;
	}
}

/// The playlists loaded for one YouTube channel. Its load keeps going while another channel is
/// shown.
///
/// The first load shows the playlists as they arrive. Shown playlists stay while they are loaded
/// again and are replaced once the new load is complete.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelView {
	/// Ready with the first page, then growing.
	pub playlists: Remote<Rc<Vec<YouTubePlaylist>>>,
	/// A load is on its way: later pages of the first load, or a reload.
	pub more: bool,
	/// The shown playlists are being loaded again.
	pub reloading: bool,
	/// Why a load stopped although some playlists are shown, for the user.
	pub error: Option<String>,
	/// Identifies the load in progress; pages of replaced loads are dropped.
	seq: u64,
}

/// A message from the thread that loads the playlists of a channel.
enum PlaylistsPage {
	Playlists(Vec<YouTubePlaylist>),
	/// Every page arrived.
	Done,
	Failed(String),
}

/// Tabs of the YouTube page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum YouTubeTab {
	#[default]
	Search,
	Playlists,
}

/// A YouTube playlist shown on its page.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenPlaylist {
	pub id: String,
	/// What is known of it: from the card that opened it until its videos arrive.
	pub summary: Option<YouTubePlaylist>,
	pub tracks: Remote<Rc<Vec<YouTubeTrack>>>,
}

/// The catalog shared by every request.
pub(super) fn catalog() -> Arc<YouTubeCatalog> {
	static CATALOG: OnceLock<Arc<YouTubeCatalog>> = OnceLock::new();
	Arc::clone(CATALOG.get_or_init(|| Arc::new(YouTubeCatalog::new())))
}

/// Message for the user about a load that failed on its thread.
const THREAD_FAILED: &str = "YouTube との通信中に問題が発生しました";

/// The address of the channel that `text` names: a channel address, or a handle such as
/// `@name`.
fn channel_url(text: &str) -> Option<String> {
	let text = text.trim();
	let text = match text.strip_prefix('@') {
		Some(handle) if !handle.is_empty() => format!("https://www.youtube.com/@{handle}"),
		_ => text.to_owned(),
	};
	match parse_youtube_url(&text)? {
		YouTubeUrl::Channel(url) => Some(url),
		YouTubeUrl::Video(_) | YouTubeUrl::Playlist(_) => None,
	}
}

impl Ctx {
	/// Loads something into `slot` of the YouTube view: runs `fetch` on a blocking thread and
	/// stores what `finish` makes of its result. A later load of the same slot replaces this one.
	fn load_youtube<T, U, S>(
		self,
		slot: S,
		fetch: impl FnOnce(&YouTubeCatalog) -> Result<T, YouTubeError> + Send + 'static,
		finish: impl FnOnce(Self, T) -> Remote<U> + 'static,
	) where
		T: Send + 'static,
		U: Clone + 'static,
		S: for<'a> Fn(&'a mut YouTubeView) -> Option<&'a mut Remote<U>> + Copy + 'static,
	{
		let mut view = self.youtube;
		let seq = {
			let mut view = view.write();
			view.seq = view.seq.wrapping_add(1);
			let seq = view.seq;
			let Some(target) = slot(&mut view) else {
				return;
			};
			*target = Remote::Loading(seq);
			seq
		};
		let is_current = move || {
			let mut current = view.peek().clone();
			matches!(slot(&mut current), Some(Remote::Loading(s)) if *s == seq)
		};
		Self::spawn_in_app(async move {
			let catalog = catalog();
			let result = tokio::task::spawn_blocking(move || fetch(&catalog)).await;
			if !is_current() {
				return;
			}
			let outcome = match result {
				Ok(Ok(value)) => finish(self, value),
				Ok(Err(err)) => Remote::Failed(err.user_message()),
				Err(_) => Remote::Failed(THREAD_FAILED.to_owned()),
			};
			let mut view = view.write();
			if let Some(target) = slot(&mut view)
				&& matches!(target, Remote::Loading(s) if *s == seq)
			{
				*target = outcome;
			}
		});
	}

	/// Searches YouTube for `query`, or opens it when it is the address of a video, playlist, or
	/// channel.
	pub fn search_youtube(self, query: String) {
		let query = query.trim().to_owned();
		if query.is_empty() {
			return;
		}
		let mut view = self.youtube;
		view.write().query.clone_from(&query);
		self.load_youtube(
			|v| Some(&mut v.results),
			move |catalog| {
				if is_youtube_url(&query) {
					catalog.open_url(&query)
				} else {
					catalog.search(&query).map(YouTubeOpened::Tracks)
				}
			},
			|ctx, opened| match opened {
				YouTubeOpened::Tracks(tracks) => Remote::Ready(Rc::new(tracks)),
				YouTubeOpened::Channel(channel) => {
					ctx.choose_youtube_channel(channel);
					Remote::Idle
				}
			},
		);
	}

	/// Shows the YouTube tab `tab`, loading what it shows when needed.
	pub fn show_youtube_tab(self, tab: YouTubeTab) {
		let mut view = self.youtube;
		if view.peek().tab != tab {
			view.write().tab = tab;
		}
		if tab != YouTubeTab::Playlists {
			return;
		}
		let Some(id) = self.state.peek().youtube_channel().map(|c| c.id.clone()) else {
			return;
		};
		let idle = matches!(view.peek().channel(&id).playlists, Remote::Idle);
		if idle {
			self.load_youtube_playlists();
		}
	}

	/// Looks up the channel at the address or handle `text` and shows its playlists.
	pub fn find_youtube_channel(self, text: String) {
		let text = text.trim().to_owned();
		if text.is_empty() {
			return;
		}
		let url = channel_url(&text);
		self.load_youtube(
			|v| Some(&mut v.channel_lookup),
			move |catalog| url.map(|url| catalog.channel(&url)).transpose(),
			|ctx, channel| match channel {
				Some(channel) => {
					ctx.choose_youtube_channel(channel);
					Remote::Idle
				}
				None => Remote::Failed(
					"YouTube のチャンネルの URL（https://www.youtube.com/@名前）か、@名前 を入力してください"
						.to_owned(),
				),
			},
		);
	}

	/// Adds `channel` (or refreshes it, when it was added before) and shows its playlists.
	fn choose_youtube_channel(self, channel: YouTubeChannel) {
		let name = channel.name.clone();
		let id = channel.id.clone();
		self.update(|s| s.add_youtube_channel(channel));
		{
			// Added again: load it again.
			let mut view = self.youtube;
			view.write().channels.remove(&id);
		}
		self.show_youtube_channel();
		self.toast(ToastKind::Info, format!("{name} のプレイリストを表示します"));
	}

	/// Shows the added YouTube channel `id`.
	pub fn select_youtube_channel(self, id: &str) {
		let shown = self.state.peek().youtube_channel().map(|c| c.id.clone());
		if shown.as_deref() == Some(id) {
			self.show_adding_youtube_channel(false);
			return;
		}
		if self.update(|s| s.select_youtube_channel(id)) {
			self.show_youtube_channel();
		}
	}

	/// Removes the YouTube channel `id`, showing another one when it was shown.
	pub fn remove_youtube_channel(self, id: &str) {
		self.update(|s| s.remove_youtube_channel(id));
		{
			// Its load in progress stops once its pages have nowhere to go.
			let mut view = self.youtube;
			view.write().channels.remove(id);
		}
		self.show_youtube_channel();
	}

	/// Shows or hides the form that adds a YouTube channel.
	pub fn show_adding_youtube_channel(self, adding: bool) {
		let mut view = self.youtube;
		let mut view = view.write();
		view.adding_channel = adding;
		view.channel_lookup = Remote::Idle;
	}

	/// Shows the playlists of the channel that is now shown, loading them unless they were loaded
	/// before.
	fn show_youtube_channel(self) {
		{
			let mut view = self.youtube;
			view.write().close_channel_form();
		}
		self.show_youtube_tab(YouTubeTab::Playlists);
	}

	/// Loads the playlists of the shown channel. The first load shows them from the first page on
	/// and adds the later pages as they arrive; a reload replaces the shown ones once complete.
	pub fn load_youtube_playlists(self) {
		let Some(channel) = self.state.peek().youtube_channel().cloned() else {
			return;
		};
		let id = channel.id.clone();
		let mut view = self.youtube;
		let (seq, reloading) = {
			let mut view = view.write();
			view.seq = view.seq.wrapping_add(1);
			let seq = view.seq;
			let loaded = view.channels.entry(id.clone()).or_default();
			let reloading = matches!(loaded.playlists, Remote::Ready(_));
			if !reloading {
				loaded.playlists = Remote::Loading(seq);
			}
			loaded.seq = seq;
			loaded.more = true;
			loaded.reloading = reloading;
			loaded.error = None;
			(seq, reloading)
		};
		Self::spawn_in_app(async move {
			let (sender, mut pages) = tokio::sync::mpsc::unbounded_channel();
			let catalog = catalog();
			tokio::task::spawn_blocking(move || {
				// Sending fails once the load was replaced, which stops yt-dlp.
				let result =
					catalog.channel_playlists(&channel, |page| sender.send(PlaylistsPage::Playlists(page)).is_ok());
				let _ = sender.send(match result {
					Ok(()) => PlaylistsPage::Done,
					Err(err) => PlaylistsPage::Failed(err.user_message()),
				});
			});
			let mut fresh = Vec::new();
			let mut outcome = Err(THREAD_FAILED.to_owned());
			let is_current = {
				let id = id.clone();
				move || view.peek().channels.get(&id).is_some_and(|l| l.seq == seq)
			};
			while let Some(page) = pages.recv().await {
				// Dropping `pages` stops a load that was replaced or whose channel was removed.
				if !is_current() {
					return;
				}
				match page {
					PlaylistsPage::Playlists(page) if reloading => fresh.extend(page),
					PlaylistsPage::Playlists(page) => {
						let mut view = view.write();
						if let Some(loaded) = view.channels.get_mut(&id) {
							match &mut loaded.playlists {
								Remote::Ready(playlists) => Rc::make_mut(playlists).extend(page),
								playlists => *playlists = Remote::Ready(Rc::new(page)),
							}
						}
					}
					PlaylistsPage::Done => outcome = Ok(()),
					PlaylistsPage::Failed(message) => outcome = Err(message),
				}
			}
			let mut view = view.write();
			let Some(loaded) = view.channels.get_mut(&id).filter(|l| l.seq == seq) else {
				return;
			};
			loaded.more = false;
			loaded.reloading = false;
			match (outcome, &mut loaded.playlists) {
				(Ok(()), playlists) => {
					if reloading {
						*playlists = Remote::Ready(Rc::new(fresh));
					} else if matches!(playlists, Remote::Loading(_)) {
						*playlists = Remote::Ready(Rc::default());
					}
				}
				(Err(message), Remote::Ready(_)) if reloading => {
					loaded.error = Some(format!("最新のプレイリストを読み込めませんでした：{message}"));
				}
				(Err(message), Remote::Ready(playlists)) => {
					loaded.error = Some(format!("{} 件より先を読み込めませんでした：{message}", playlists.len()));
				}
				(Err(message), playlists) => *playlists = Remote::Failed(message),
			}
		});
	}

	/// Opens the page of the YouTube playlist `playlist`.
	pub fn open_youtube_playlist(self, playlist: &YouTubePlaylist) {
		self.load_youtube_playlist(playlist.id.clone(), Some(playlist.clone()), false);
		self.navigate(Route::YouTubePlaylist(playlist.id.clone()));
	}

	/// Loads the videos of the YouTube playlist `id`, and plays them once loaded when `play`.
	pub fn load_youtube_playlist(self, id: String, summary: Option<YouTubePlaylist>, play: bool) {
		{
			let mut view = self.youtube;
			let mut view = view.write();
			match view.playlist.as_mut() {
				Some(open) if open.id == id => {
					if summary.is_some() {
						open.summary = summary;
					}
				}
				_ => {
					view.playlist = Some(OpenPlaylist {
						id: id.clone(),
						summary,
						tracks: Remote::Idle,
					});
				}
			}
			if let Some(OpenPlaylist {
				tracks: Remote::Ready(tracks),
				..
			}) = &view.playlist
			{
				// Already loaded.
				if play {
					let tracks = Rc::clone(tracks);
					drop(view);
					self.play_youtube(&tracks, 0);
				}
				return;
			}
		}
		let fetched = id.clone();
		self.load_youtube(
			|v| Some(&mut v.playlist.as_mut()?.tracks),
			move |catalog| catalog.playlist(&fetched),
			move |ctx, (summary, tracks)| {
				let mut view = ctx.youtube;
				if let Some(open) = view.write().playlist.as_mut().filter(|p| p.id == id) {
					open.summary = Some(summary);
				}
				if play {
					ctx.play_youtube(&tracks, 0);
				}
				Remote::Ready(Rc::new(tracks))
			},
		);
	}

	/// Adds the playable ones of `tracks` as streams and returns their ids, in order.
	fn youtube_ids(self, tracks: &[YouTubeTrack]) -> Vec<TrackId> {
		let playable = tracks
			.iter()
			.filter(|t| t.playable)
			.map(YouTubeTrack::to_track)
			.collect();
		self.mutate(|s| s.add_stream_tracks(playable))
	}

	/// Plays the playable ones of `tracks`, starting at `tracks[index]`.
	pub fn play_youtube(self, tracks: &[YouTubeTrack], index: usize) {
		if !tracks.get(index).is_some_and(|t| t.playable) {
			return;
		}
		// Position among the playable videos, which are the ones queued.
		let start = tracks[..index].iter().filter(|t| t.playable).count();
		let ids = self.youtube_ids(tracks);
		self.play_list(&ids, start);
	}

	/// Plays the playable ones of `tracks` in random order.
	pub fn shuffle_youtube(self, tracks: &[YouTubeTrack]) {
		let ids = self.youtube_ids(tracks);
		self.shuffle_all(&ids);
	}

	/// Queues `track` right after the current track (`next`), or at the end of the manual queue.
	pub fn queue_youtube(self, track: &YouTubeTrack, next: bool) {
		if !track.playable {
			return;
		}
		let Some(&id) = self.mutate(|s| s.add_stream_tracks(vec![track.to_track()])).first() else {
			return;
		};
		if next {
			self.play_next(id);
		} else {
			self.add_to_queue(id);
		}
	}

	/// Adds the audio of `track` to the library.
	pub fn save_youtube(self, track: &YouTubeTrack) {
		match self.update(|s| s.add_stream_to_library(track.to_track())) {
			Some(id) => {
				self.toast(
					ToastKind::Success,
					format!("「{}」をライブラリに追加しました", track.title),
				);
				// Library views show it whether or not it is queued.
				self.fetch_stream_artwork(vec![id]);
			}
			None => self.toast(ToastKind::Info, "この曲はすでにライブラリにあります"),
		}
	}

	/// Does what a row of a list of YouTube videos asks for.
	fn youtube_row_action(self, tracks: &[YouTubeTrack], action: RowAction) {
		match action {
			RowAction::Play(index) => self.play_youtube(tracks, index),
			RowAction::Queue(index, next) => {
				if let Some(track) = tracks.get(index) {
					self.queue_youtube(track, next);
				}
			}
			RowAction::Save(index) => {
				if let Some(track) = tracks.get(index) {
					self.save_youtube(track);
				}
			}
		}
	}
}

/// The YouTube page: search, and the playlists of the chosen channel.
#[component]
pub fn YouTubePage() -> Element {
	let ctx = use_ctx();
	let tab = ctx.youtube.read().tab;
	// Looked up once per visit: installing yt-dlp meanwhile shows up on the next visit.
	let installed = use_hook(ytdlp::is_installed);
	let subtitle = match tab {
		YouTubeTab::Search => "動画を検索するか、動画やプレイリストの URL を貼り付けて音声を再生できます",
		YouTubeTab::Playlists => "チャンネルが公開しているプレイリストを再生できます",
	};
	let tabs = [(YouTubeTab::Search, "検索"), (YouTubeTab::Playlists, "プレイリスト")];

	rsx! {
		header { class: "page-header",
			div { class: "page-heading",
				h1 { class: "page-title", "YouTube" }
				p { class: "page-subtitle", "{subtitle}" }
			}
		}
		if !installed {
			MissingYtDlp {}
		}
		div { class: "sort-bar soundcloud-tabs", role: "tablist", "aria-label": "YouTube の表示",
			for (value , label) in tabs {
				button {
					class: if value == tab { "sort-pill active" } else { "sort-pill" },
					role: "tab",
					"aria-selected": value == tab,
					onclick: move |_| ctx.show_youtube_tab(value),
					"{label}"
				}
			}
		}
		match tab {
			YouTubeTab::Search => rsx! {
				SearchTab {}
			},
			YouTubeTab::Playlists => rsx! {
				PlaylistsTab {}
			},
		}
	}
}

/// How to install yt-dlp, shown while it is missing.
#[component]
fn MissingYtDlp() -> Element {
	let command = if cfg!(target_os = "macos") {
		"brew install yt-dlp deno"
	} else if cfg!(windows) {
		"winget install yt-dlp.yt-dlp DenoLand.Deno"
	} else {
		"pipx install yt-dlp（Deno も別途インストール）"
	};
	rsx! {
		div { class: "soundcloud-note youtube-setup", role: "note",
			{icons::alert_circle()}
			span {
				"YouTube を使うには yt-dlp と Deno が必要です。インストール例："
				code { "{command}" }
			}
		}
	}
}

/// Search box and the videos found.
#[component]
fn SearchTab() -> Element {
	let ctx = use_ctx();
	let mut input = use_signal(|| ctx.youtube.peek().query.clone());
	let (results, query) = {
		let view = ctx.youtube.read();
		(view.results.clone(), view.query.clone())
	};
	let searching = matches!(results, Remote::Loading(_));
	let text = input();
	let submit = move || ctx.search_youtube(input.peek().clone());

	rsx! {
		div { class: "soundcloud-bar", role: "search",
			label { class: "search-field soundcloud-field",
				{icons::search()}
				input {
					r#type: "search",
					placeholder: "曲名・アーティスト・YouTube の URL",
					"aria-label": "YouTube を検索",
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
				if is_youtube_url(&text) {
					span { "開く" }
				} else {
					span { "検索" }
				}
			}
		}
		match results {
			Remote::Idle => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::video()} }
					h2 { "YouTube の音声を聴く" }
					p {
						"見つけた動画は音声だけを再生します。ライブラリに追加しなくても再生でき、＋ボタンでライブラリに追加できます。チャンネルの URL を開くと、そのチャンネルのプレイリストを表示します。"
					}
				}
			},
			Remote::Loading(_) => rsx! {
				Loading { message: format!("「{query}」を検索しています…") }
			},
			Remote::Failed(message) => rsx! {
				Failure {
					title: "検索できませんでした",
					message,
					on_retry: move |_| ctx.search_youtube(query.clone()),
				}
			},
			Remote::Ready(tracks) if tracks.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::search()} }
					h2 { "動画が見つかりませんでした" }
					p { "別のキーワードや URL を試してみてください。" }
				}
			},
			Remote::Ready(tracks) => rsx! {
				h2 { class: "section-title", "動画（{tracks.len()}）" }
				YouTubeList { tracks }
			},
		}
	}
}

/// The chosen channel, as `use_memo` so that only a change of it re-renders.
fn use_channel() -> Memo<Option<YouTubeChannel>> {
	let ctx = use_ctx();
	use_memo(move || ctx.state.read().youtube_channel().cloned())
}

/// The playlists of the chosen channel.
#[component]
fn PlaylistsTab() -> Element {
	let ctx = use_ctx();
	let Some(channel) = use_channel()() else {
		return rsx! {
			ChannelForm { cancellable: false }
		};
	};
	if ctx.youtube.read().adding_channel {
		return rsx! {
			ChannelForm { cancellable: true }
		};
	}
	let ChannelView {
		playlists,
		more,
		reloading,
		error,
		..
	} = ctx.youtube.read().channel(&channel.id);
	rsx! {
		ChannelBar { channel, loading: more || matches!(playlists, Remote::Loading(_)) }
		match playlists {
			Remote::Idle | Remote::Loading(_) => rsx! {
				Loading { message: "プレイリストを読み込んでいます…" }
			},
			Remote::Failed(message) => rsx! {
				Failure {
					title: "プレイリストを読み込めませんでした",
					message,
					on_retry: move |_| ctx.load_youtube_playlists(),
				}
			},
			Remote::Ready(playlists) if playlists.is_empty() && more => rsx! {
				Loading { message: "プレイリストを読み込んでいます…" }
			},
			Remote::Ready(playlists) if playlists.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::playlist()} }
					h2 { "公開されているプレイリストはありません" }
					p { "非公開のプレイリストは表示できません。" }
				}
			},
			Remote::Ready(playlists) => rsx! {
				div { class: "soundcloud-section-head",
					h2 { class: "section-title",
						"プレイリスト（{playlists.len()}）"
						if more {
							span {
								class: "spinner soundcloud-more",
								title: if reloading { "最新のプレイリストを読み込んでいます" } else { "続きを読み込んでいます" },
							}
						}
					}
				}
				if let Some(message) = error {
					div { class: "soundcloud-note",
						span { "{message}" }
						button {
							class: "soundcloud-retry",
							onclick: move |_| ctx.load_youtube_playlists(),
							"再試行"
						}
					}
				}
				div { class: "card-grid soundcloud-grid",
					for playlist in playlists.iter().cloned() {
						PlaylistCard { key: "{playlist.id}", playlist }
					}
				}
			},
		}
	}
}

/// Asks for the address of a channel to add. `cancellable` when channels were added before, so
/// the form can be closed again.
#[component]
fn ChannelForm(cancellable: bool) -> Element {
	let ctx = use_ctx();
	let mut input = use_signal(String::new);
	let lookup = ctx.youtube.read().channel_lookup.clone();
	let busy = matches!(lookup, Remote::Loading(_));
	let text = input();
	let submit = move || ctx.find_youtube_channel(input.peek().clone());
	rsx! {
		if cancellable {
			ChannelSwitcher { shown: None, adding: true }
		}
		div { class: "empty-state compact soundcloud-account-form",
			div { class: "empty-icon", {icons::artist()} }
			h2 { "YouTube のチャンネルを追加" }
			p {
				"チャンネルの URL か @名前 を入力すると、そのチャンネルが公開しているプレイリストを表示します。ログインは不要です。"
			}
			div { class: "soundcloud-bar",
				label { class: "search-field soundcloud-field",
					{icons::video()}
					input {
						r#type: "url",
						placeholder: "https://www.youtube.com/@名前",
						"aria-label": "YouTube のチャンネルの URL",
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
					disabled: text.trim().is_empty() || busy,
					onclick: move |_| submit(),
					if busy {
						span { class: "spinner" }
					}
					span { "追加" }
				}
				if cancellable {
					button {
						class: "button secondary",
						onclick: move |_| ctx.show_adding_youtube_channel(false),
						"キャンセル"
					}
				}
			}
			if let Remote::Failed(message) = lookup {
				p { class: "soundcloud-error", role: "alert", "{message}" }
			}
		}
	}
}

/// The added channels to switch between, and a button that adds one.
#[component]
fn ChannelSwitcher(shown: Option<String>, adding: bool) -> Element {
	let ctx = use_ctx();
	let channels = use_memo(move || ctx.state.read().youtube_channels.clone());
	rsx! {
		div { class: "soundcloud-accounts", role: "tablist", "aria-label": "YouTube のチャンネル",
			for channel in channels.read().iter().cloned() {
				{
					let active = !adding && shown.as_deref() == Some(channel.id.as_str());
					let id = channel.id.clone();
					rsx! {
						button {
							key: "{channel.id}",
							class: if active { "soundcloud-account-chip active" } else { "soundcloud-account-chip" },
							role: "tab",
							"aria-selected": active,
							title: "{channel.url}",
							onclick: move |_| ctx.select_youtube_channel(&id),
							Avatar { url: channel.avatar_url.clone(), class: "tiny-avatar" }
							span { class: "ellipsis", "{channel.name}" }
						}
					}
				}
			}
			button {
				class: if adding { "soundcloud-account-chip add active" } else { "soundcloud-account-chip add" },
				"aria-pressed": adding,
				onclick: move |_| ctx.show_adding_youtube_channel(true),
				{icons::plus()}
				span { "チャンネルを追加" }
			}
		}
	}
}

/// The shown channel, with buttons to reload its playlists or remove it.
#[component]
fn ChannelBar(channel: YouTubeChannel, loading: bool) -> Element {
	let ctx = use_ctx();
	let id = channel.id.clone();
	rsx! {
		ChannelSwitcher { shown: Some(channel.id.clone()), adding: false }
		div { class: "soundcloud-account",
			Avatar { url: channel.avatar_url.clone(), class: "soundcloud-avatar" }
			div { class: "soundcloud-account-text",
				span { class: "soundcloud-account-name ellipsis", "{channel.name}" }
				span { class: "soundcloud-account-url ellipsis", "{channel.url}" }
			}
			button {
				class: "button secondary",
				disabled: loading,
				title: if loading { "最新の状態を読み込んでいます" } else { "最新の状態を読み込み直します" },
				onclick: move |_| ctx.load_youtube_playlists(),
				if loading {
					span { class: "spinner" }
				}
				span { "更新" }
			}
			button {
				class: "button secondary",
				title: "一覧から削除します。プレイリストは YouTube 上で変わりません",
				onclick: move |_| ctx.remove_youtube_channel(&id),
				{icons::trash()}
				span { "削除" }
			}
		}
	}
}

/// Buttons that play the playable ones of `tracks` in order or shuffled.
#[component]
fn PlayAll(tracks: Rc<Vec<YouTubeTrack>>) -> Element {
	let ctx = use_ctx();
	let (played, shuffled) = (Rc::clone(&tracks), Rc::clone(&tracks));
	rsx! {
		streaming::PlayAll {
			tracks,
			on_play: move |first| ctx.play_youtube(&played, first),
			on_shuffle: move |_| ctx.shuffle_youtube(&shuffled),
		}
	}
}

/// A playlist in a grid: opens its page, or plays it from the cover.
#[component]
fn PlaylistCard(playlist: YouTubePlaylist) -> Element {
	let ctx = use_ctx();
	let cover = playlist.cover_url().map(str::to_owned);
	let subtitle = match playlist.track_count {
		Some(count) => format!("{}・{count}本", playlist.owner),
		None => playlist.owner.clone(),
	};
	let (open, play) = (playlist.clone(), playlist.clone());
	rsx! {
		div { class: "album-card",
			div {
				class: "album-link",
				role: "button",
				tabindex: "0",
				title: "{playlist.title}",
				"aria-label": "プレイリスト「{playlist.title}」（{playlist.owner}）",
				onclick: move |_| ctx.open_youtube_playlist(&open),
				div { class: "album-cover",
					div { class: "artwork cover",
						if let Some(url) = cover {
							img { src: "{url}", alt: "", loading: "lazy", draggable: "false" }
						} else {
							div { class: "artwork-placeholder playlist", {icons::playlist()} }
						}
					}
				}
				div { class: "card-title ellipsis", "{playlist.title}" }
				div { class: "card-subtitle ellipsis", "{subtitle}" }
			}
			div { class: "album-cover-actions",
				button {
					class: "cover-play",
					title: "再生",
					"aria-label": "{playlist.title}を再生",
					onclick: move |_| ctx.load_youtube_playlist(play.id.clone(), Some(play.clone()), true),
					{icons::play()}
				}
			}
		}
	}
}

/// The page of a YouTube playlist.
#[component]
pub fn YouTubePlaylistPage(id: String) -> Element {
	let ctx = use_ctx();
	let effect_id = id.clone();
	use_effect(move || {
		let loaded = ctx
			.youtube
			.peek()
			.playlist
			.as_ref()
			.is_some_and(|p| p.id == effect_id && matches!(p.tracks, Remote::Loading(_) | Remote::Ready(_)));
		if !loaded {
			ctx.load_youtube_playlist(effect_id.clone(), None, false);
		}
	});
	let open = ctx.youtube.read().playlist.clone().filter(|p| p.id == id);
	let summary = open.as_ref().and_then(|p| p.summary.clone());
	let tracks = open.map_or(Remote::Idle, |p| p.tracks);
	let cover = summary.as_ref().and_then(|p| p.cover_url().map(str::to_owned));
	let meta = match (&tracks, &summary) {
		(Remote::Ready(tracks), _) => {
			let total: f64 = tracks.iter().map(|t| t.duration_secs.max(0.0)).sum();
			summary_line(tracks.len(), total)
		}
		(
			_,
			Some(YouTubePlaylist {
				track_count: Some(count),
				..
			}),
		) => summary_line(*count, 0.0),
		_ => String::new(),
	};

	rsx! {
		button {
			class: "back-link",
			onclick: move |_| ctx.navigate_back(Route::YouTube),
			{icons::chevron_left()}
			span { "YouTube" }
		}
		section { class: "detail-hero",
			div { class: "artwork hero-cover",
				if let Some(url) = cover {
					img { src: "{url}", alt: "", draggable: "false" }
				} else {
					div { class: "artwork-placeholder playlist", {icons::playlist()} }
				}
			}
			div { class: "hero-info",
				span { class: "eyebrow", "YouTube のプレイリスト" }
				if let Some(summary) = &summary {
					h1 { class: "hero-title", "{summary.title}" }
					span { class: "hero-artist plain", "{summary.owner}" }
				}
				p { class: "hero-meta", "{meta}" }
				div { class: "hero-actions",
					if let Remote::Ready(tracks) = &tracks {
						PlayAll { tracks: Rc::clone(tracks) }
					}
				}
			}
		}
		match tracks {
			Remote::Idle | Remote::Loading(_) => rsx! {
				Loading { message: "動画を読み込んでいます…" }
			},
			Remote::Failed(message) => rsx! {
				Failure {
					title: "プレイリストを読み込めませんでした",
					message,
					on_retry: move |_| ctx.load_youtube_playlist(id.clone(), None, false),
				}
			},
			Remote::Ready(tracks) if tracks.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::playlist()} }
					h2 { "このプレイリストには動画がありません" }
				}
			},
			Remote::Ready(tracks) => rsx! {
				YouTubeList { tracks }
			},
		}
	}
}

/// The found videos.
#[component]
fn YouTubeList(tracks: Rc<Vec<YouTubeTrack>>) -> Element {
	let ctx = use_ctx();
	let list = Rc::clone(&tracks);
	rsx! {
		StreamList { tracks, on_action: move |action| ctx.youtube_row_action(&list, action) }
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn channels_are_named_by_address_or_handle() {
		assert_eq!(
			channel_url("@YOASOBI").as_deref(),
			Some("https://www.youtube.com/@YOASOBI")
		);
		assert_eq!(
			channel_url(" https://www.youtube.com/@YOASOBI/videos ").as_deref(),
			Some("https://www.youtube.com/@YOASOBI")
		);
		assert_eq!(
			channel_url("https://www.youtube.com/watch?v=ZRtdQ81jPUQ"),
			None,
			"a video is no channel"
		);
		assert_eq!(channel_url("@"), None);
		assert_eq!(channel_url("YOASOBI"), None);
	}
}
