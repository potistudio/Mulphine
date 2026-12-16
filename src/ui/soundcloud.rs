//! The SoundCloud pages: searching SoundCloud, opening track and playlist addresses, the public
//! likes and playlists of an account, and playing, queueing, or saving what was found.
//!
//! Found tracks are played without entering the library until the user adds them (see
//! [`super::streaming`]).

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use dioxus::prelude::*;

use super::app::{Ctx, Route, ToastKind, use_ctx};
use super::icons;
use super::streaming::{self, Avatar, Failure, Loading, Remote, RowAction, StreamList};
use super::widgets::summary_line;
use crate::domain::{SoundCloudAccount, TrackId};
use crate::online::{
	AccountPlaylists, CachedAccount, LookupError, Opened, SoundCloudAccountCache, SoundCloudCatalog,
	SoundCloudPlaylist, SoundCloudTrack, is_soundcloud_url,
};
use crate::storage::StoragePaths;

/// What the SoundCloud pages show, kept while other pages are shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SoundCloudView {
	pub tab: SoundCloudTab,
	/// Text of the last search that was sent.
	pub query: String,
	/// Tracks found by the last search.
	pub results: Remote<Rc<Vec<SoundCloudTrack>>>,
	/// The lookup of a profile address typed on the likes or playlists tab.
	pub account_lookup: Remote<()>,
	/// The form that adds an account is shown, although an account is there already.
	pub adding_account: bool,
	/// What was loaded for each added account, by account id, kept while another account is
	/// shown so that switching back shows it at once. Each account starts from the copy kept on
	/// disk ([`SoundCloudAccountCache`]) and is loaded again once per run.
	accounts: HashMap<u64, AccountView>,
	/// The playlist opened last.
	pub playlist: Option<OpenPlaylist>,
	/// Identifies the latest load; answers of replaced loads are dropped.
	seq: u64,
}

impl SoundCloudView {
	/// What was loaded for the account `id`; nothing yet when it was never shown.
	pub fn account(&self, id: u64) -> AccountView {
		self.accounts.get(&id).cloned().unwrap_or_default()
	}

	/// Closes the form that adds an account.
	fn close_account_form(&mut self) {
		self.account_lookup = Remote::Idle;
		self.adding_account = false;
	}
}

/// The likes and playlists loaded for one SoundCloud account. Its loads keep going while another
/// account is shown.
///
/// The first load of a part shows what arrives as it arrives. A part already shown (kept on disk,
/// or loaded before) stays while it is loaded again and is replaced once the new load is complete.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountView {
	/// The copy kept on disk was read in this run.
	cache: CacheRead,
	/// Tracks the account liked: ready with the first page, then growing.
	pub likes: Remote<Rc<Vec<SoundCloudTrack>>>,
	/// A load of likes is on its way: later pages of the first load, or a reload.
	pub likes_more: bool,
	/// The shown likes are being loaded again.
	pub likes_reloading: bool,
	/// Why a load of likes stopped although some are shown, for the user.
	pub likes_error: Option<String>,
	/// The shown likes are all of them, so they can be kept on disk.
	likes_complete: bool,
	/// Identifies the load of likes in progress; pages of replaced loads are dropped.
	likes_seq: u64,
	/// Playlists the account made or liked.
	pub playlists: Remote<Rc<AccountPlaylists>>,
	/// The shown playlists are being loaded again.
	pub playlists_reloading: bool,
	/// Why loading the shown playlists again failed, for the user.
	pub playlists_error: Option<String>,
	/// Identifies the load of playlists in progress.
	playlists_seq: u64,
}

/// Whether the copy of an account kept on disk was read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CacheRead {
	#[default]
	Unread,
	Reading,
	Read,
}

/// A message from the thread that loads likes.
enum LikesPage {
	Tracks(Vec<SoundCloudTrack>),
	/// Every page arrived.
	Done,
	Failed(String),
}

/// Tabs of the SoundCloud page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SoundCloudTab {
	#[default]
	Search,
	Likes,
	Playlists,
}

/// A SoundCloud playlist shown on its page.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenPlaylist {
	pub id: u64,
	/// What is known of it: from the card that opened it until its tracks arrive.
	pub summary: Option<SoundCloudPlaylist>,
	pub tracks: Remote<Rc<Vec<SoundCloudTrack>>>,
}

/// The catalog shared by every request, so that the client id is fetched once.
pub(super) fn catalog() -> Arc<SoundCloudCatalog> {
	static CATALOG: OnceLock<Arc<SoundCloudCatalog>> = OnceLock::new();
	Arc::clone(CATALOG.get_or_init(|| Arc::new(SoundCloudCatalog::new())))
}

/// The likes and playlists of accounts kept on disk, in the cache folder.
fn account_cache() -> Arc<SoundCloudAccountCache> {
	static CACHE: OnceLock<Arc<SoundCloudAccountCache>> = OnceLock::new();
	Arc::clone(CACHE.get_or_init(|| {
		let dir = StoragePaths::default_cache_dir().unwrap_or_else(std::env::temp_dir);
		Arc::new(SoundCloudAccountCache::new(dir.join("soundcloud-accounts")))
	}))
}

/// Message for the user about a failed request, with `not_found` for a missing item.
fn request_error(err: &LookupError, not_found: &str) -> String {
	match err {
		LookupError::Http(ureq::Error::StatusCode(404)) => not_found.to_owned(),
		LookupError::Http(_) => "SoundCloud に接続できませんでした。インターネット接続を確認してください".to_owned(),
		_ => "SoundCloud の応答を読み取れませんでした".to_owned(),
	}
}

impl Ctx {
	/// Loads something into `slot` of the SoundCloud view: runs `fetch` on a blocking thread and
	/// stores what `finish` makes of its result. A later load of the same slot replaces this one.
	fn load_soundcloud<T, U, S>(
		self,
		slot: S,
		not_found: &'static str,
		fetch: impl FnOnce(&SoundCloudCatalog) -> Result<T, LookupError> + Send + 'static,
		finish: impl FnOnce(Self, T) -> Remote<U> + 'static,
	) where
		T: Send + 'static,
		U: Clone + 'static,
		S: for<'a> Fn(&'a mut SoundCloudView) -> Option<&'a mut Remote<U>> + Copy + 'static,
	{
		let mut view = self.soundcloud;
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
				Ok(Err(err)) => Remote::Failed(request_error(&err, not_found)),
				Err(_) => Remote::Failed("SoundCloud との通信中に問題が発生しました".to_owned()),
			};
			let mut view = view.write();
			if let Some(target) = slot(&mut view)
				&& matches!(target, Remote::Loading(s) if *s == seq)
			{
				*target = outcome;
			}
		});
	}

	/// Searches SoundCloud for `query`, or opens it when it is the address of a track, playlist,
	/// or account.
	pub fn search_soundcloud(self, query: String) {
		let query = query.trim().to_owned();
		if query.is_empty() {
			return;
		}
		let mut view = self.soundcloud;
		view.write().query.clone_from(&query);
		self.load_soundcloud(
			|v| Some(&mut v.results),
			"URL の曲やプレイリストが見つかりませんでした",
			move |catalog| {
				if is_soundcloud_url(&query) {
					catalog.open_url(&query)
				} else {
					catalog.search(&query).map(Opened::Tracks)
				}
			},
			|ctx, opened| match opened {
				Opened::Tracks(tracks) => Remote::Ready(Rc::new(tracks)),
				Opened::Account(account) => {
					ctx.choose_soundcloud_account(account, SoundCloudTab::Likes);
					Remote::Idle
				}
			},
		);
	}

	/// Shows the SoundCloud tab `tab`, loading what it shows when needed.
	pub fn show_soundcloud_tab(self, tab: SoundCloudTab) {
		let mut view = self.soundcloud;
		if view.peek().tab != tab {
			view.write().tab = tab;
		}
		let Some(id) = self.state.peek().soundcloud_account().map(|a| a.id) else {
			return;
		};
		let loaded = view.peek().account(id);
		match loaded.cache {
			CacheRead::Unread => return self.read_soundcloud_cache(id),
			CacheRead::Reading => return,
			CacheRead::Read => {}
		}
		match tab {
			SoundCloudTab::Likes if matches!(loaded.likes, Remote::Idle) => self.load_soundcloud_likes(),
			SoundCloudTab::Playlists if matches!(loaded.playlists, Remote::Idle) => {
				self.load_soundcloud_playlists();
			}
			_ => {}
		}
	}

	/// Looks up the account at the profile address `url` and shows its likes or playlists.
	pub fn find_soundcloud_account(self, url: String) {
		let url = url.trim().to_owned();
		if url.is_empty() {
			return;
		}
		let tab = self.soundcloud.peek().tab;
		self.load_soundcloud(
			|v| Some(&mut v.account_lookup),
			"このアドレスのアカウントが見つかりませんでした",
			move |catalog| {
				if is_soundcloud_url(&url) {
					catalog.open_url(&url).map(Some)
				} else {
					Ok(None)
				}
			},
			move |ctx, opened| match opened {
				Some(Opened::Account(account)) => {
					ctx.choose_soundcloud_account(account, tab);
					Remote::Idle
				}
				_ => Remote::Failed(
					"SoundCloud のプロフィールの URL（https://soundcloud.com/ユーザー名）を入力してください".to_owned(),
				),
			},
		);
	}

	/// Adds `account` (or refreshes it, when it was added before) and shows it on `tab`.
	fn choose_soundcloud_account(self, account: SoundCloudAccount, tab: SoundCloudTab) {
		let name = account.username.clone();
		let id = account.id;
		self.update(|s| s.add_soundcloud_account(account));
		{
			// Added again: show the copy on disk and load it again.
			let mut view = self.soundcloud;
			view.write().accounts.remove(&id);
		}
		self.show_soundcloud_account(tab);
		self.toast(ToastKind::Info, format!("{name} のいいねとプレイリストを表示します"));
	}

	/// Shows the added SoundCloud account `id`.
	pub fn select_soundcloud_account(self, id: u64) {
		let shown = self.state.peek().soundcloud_account().map(|a| a.id);
		if shown == Some(id) {
			self.show_adding_soundcloud_account(false);
			return;
		}
		if self.update(|s| s.select_soundcloud_account(id)) {
			let tab = self.soundcloud.peek().tab;
			self.show_soundcloud_account(tab);
		}
	}

	/// Removes the SoundCloud account `id`, showing another one when it was shown.
	pub fn remove_soundcloud_account(self, id: u64) {
		self.update(|s| s.remove_soundcloud_account(id));
		let tab = {
			// Its loads in progress stop once their results have nowhere to go.
			let mut view = self.soundcloud;
			let mut view = view.write();
			view.accounts.remove(&id);
			view.tab
		};
		let cache = account_cache();
		let generation = cache.generation();
		tokio::task::spawn_blocking(move || {
			if let Err(err) = cache.remove(id, generation) {
				eprintln!("SoundCloud のアカウントのキャッシュを削除できませんでした: {err}");
			}
		});
		self.show_soundcloud_account(tab);
	}

	/// Shows or hides the form that adds a SoundCloud account.
	pub fn show_adding_soundcloud_account(self, adding: bool) {
		let mut view = self.soundcloud;
		let mut view = view.write();
		view.adding_account = adding;
		view.account_lookup = Remote::Idle;
	}

	/// Shows `tab` for the account that is now shown, loading it unless it was loaded before.
	fn show_soundcloud_account(self, tab: SoundCloudTab) {
		{
			let mut view = self.soundcloud;
			view.write().close_account_form();
		}
		self.show_soundcloud_tab(tab);
	}

	/// Shows what was kept on disk of the account `id`, then loads the kept parts again and the
	/// shown tab's part if nothing of it was kept.
	fn read_soundcloud_cache(self, id: u64) {
		let mut view = self.soundcloud;
		view.write().accounts.entry(id).or_default().cache = CacheRead::Reading;
		Self::spawn_in_app(async move {
			let cache = account_cache();
			let cached = tokio::task::spawn_blocking(move || cache.load(id)).await;
			let CachedAccount { likes, playlists } = cached.ok().flatten().unwrap_or_default();
			let (has_likes, has_playlists) = {
				let mut view = view.write();
				let Some(loaded) = view.accounts.get_mut(&id).filter(|l| l.cache == CacheRead::Reading) else {
					return;
				};
				loaded.cache = CacheRead::Read;
				// A load the user started meanwhile wins over the kept copy.
				let has_likes = matches!(loaded.likes, Remote::Idle) && likes.is_some();
				if let (true, Some(likes)) = (has_likes, likes) {
					loaded.likes = Remote::Ready(Rc::new(likes));
					loaded.likes_complete = true;
				}
				let has_playlists = matches!(loaded.playlists, Remote::Idle) && playlists.is_some();
				if let (true, Some(playlists)) = (has_playlists, playlists) {
					loaded.playlists = Remote::Ready(Rc::new(playlists));
				}
				(has_likes, has_playlists)
			};
			if has_likes {
				self.load_likes_of(id);
			}
			if has_playlists {
				self.load_playlists_of(id);
			}
			let tab = view.peek().tab;
			self.show_soundcloud_tab(tab);
		});
	}

	/// Keeps what is loaded of the account `id` on disk: its likes when all of them are shown, and
	/// its playlists.
	fn save_soundcloud_cache(self, id: u64) {
		let cached = {
			let view = self.soundcloud.peek();
			let Some(loaded) = view.accounts.get(&id) else {
				return;
			};
			CachedAccount {
				likes: match &loaded.likes {
					Remote::Ready(tracks) if loaded.likes_complete => Some(tracks.to_vec()),
					_ => None,
				},
				playlists: match &loaded.playlists {
					Remote::Ready(playlists) => Some(AccountPlaylists::clone(playlists)),
					_ => None,
				},
			}
		};
		let cache = account_cache();
		let generation = cache.generation();
		tokio::task::spawn_blocking(move || {
			if let Err(err) = cache.save(id, generation, cached) {
				eprintln!("SoundCloud のアカウントをキャッシュに保存できませんでした: {err}");
			}
		});
	}

	/// Loads the tracks the shown account liked.
	pub fn load_soundcloud_likes(self) {
		if let Some(id) = self.state.peek().soundcloud_account().map(|a| a.id) {
			self.load_likes_of(id);
		}
	}

	/// Loads the tracks the account `id` liked. The first load shows them from the first page on
	/// and adds the later pages as they arrive; a reload replaces the shown ones once complete.
	fn load_likes_of(self, id: u64) {
		let mut view = self.soundcloud;
		let (seq, reloading) = {
			let mut view = view.write();
			view.seq = view.seq.wrapping_add(1);
			let seq = view.seq;
			let loaded = view.accounts.entry(id).or_default();
			let reloading = matches!(loaded.likes, Remote::Ready(_));
			if !reloading {
				loaded.likes = Remote::Loading(seq);
				loaded.likes_complete = false;
			}
			loaded.likes_seq = seq;
			loaded.likes_more = true;
			loaded.likes_reloading = reloading;
			loaded.likes_error = None;
			(seq, reloading)
		};
		Self::spawn_in_app(async move {
			let (sender, mut pages) = tokio::sync::mpsc::unbounded_channel();
			let catalog = catalog();
			tokio::task::spawn_blocking(move || {
				// Sending fails once the load was replaced, which stops it.
				let result = catalog.liked_tracks(id, |page| sender.send(LikesPage::Tracks(page)).is_ok());
				let _ = sender.send(match result {
					Ok(()) => LikesPage::Done,
					Err(err) => LikesPage::Failed(request_error(&err, "アカウントが見つかりませんでした")),
				});
			});
			let mut fresh = Vec::new();
			let mut outcome = Err("いいねを読み込めませんでした".to_owned());
			let is_current = move || view.peek().accounts.get(&id).is_some_and(|l| l.likes_seq == seq);
			while let Some(page) = pages.recv().await {
				// Dropping `pages` stops a load that was replaced or whose account was removed.
				if !is_current() {
					return;
				}
				match page {
					LikesPage::Tracks(page) if reloading => fresh.extend(page),
					LikesPage::Tracks(page) => {
						let mut view = view.write();
						if let Some(loaded) = view.accounts.get_mut(&id) {
							match &mut loaded.likes {
								Remote::Ready(tracks) => Rc::make_mut(tracks).extend(page),
								likes => *likes = Remote::Ready(Rc::new(page)),
							}
						}
					}
					LikesPage::Done => outcome = Ok(()),
					LikesPage::Failed(message) => outcome = Err(message),
				}
			}
			{
				let mut view = view.write();
				let Some(loaded) = view.accounts.get_mut(&id).filter(|l| l.likes_seq == seq) else {
					return;
				};
				loaded.likes_more = false;
				loaded.likes_reloading = false;
				match (outcome, &mut loaded.likes) {
					(Ok(()), likes) => {
						if reloading {
							*likes = Remote::Ready(Rc::new(fresh));
						} else if matches!(likes, Remote::Loading(_)) {
							*likes = Remote::Ready(Rc::default());
						}
						loaded.likes_complete = true;
					}
					(Err(message), Remote::Ready(_)) if reloading => {
						loaded.likes_error = Some(format!("最新のいいねを読み込めませんでした：{message}"));
					}
					(Err(message), Remote::Ready(tracks)) => {
						loaded.likes_error =
							Some(format!("{} 曲より先を読み込めませんでした：{message}", tracks.len()));
					}
					(Err(message), likes) => *likes = Remote::Failed(message),
				}
				if !loaded.likes_complete {
					return;
				}
			}
			self.save_soundcloud_cache(id);
		});
	}

	/// Loads the playlists the shown account made or liked.
	pub fn load_soundcloud_playlists(self) {
		if let Some(id) = self.state.peek().soundcloud_account().map(|a| a.id) {
			self.load_playlists_of(id);
		}
	}

	/// Loads the playlists the account `id` made or liked. Shown playlists stay until the new
	/// ones arrive.
	fn load_playlists_of(self, id: u64) {
		let mut view = self.soundcloud;
		let (seq, reloading) = {
			let mut view = view.write();
			view.seq = view.seq.wrapping_add(1);
			let seq = view.seq;
			let loaded = view.accounts.entry(id).or_default();
			let reloading = matches!(loaded.playlists, Remote::Ready(_));
			if !reloading {
				loaded.playlists = Remote::Loading(seq);
			}
			loaded.playlists_seq = seq;
			loaded.playlists_reloading = reloading;
			loaded.playlists_error = None;
			(seq, reloading)
		};
		Self::spawn_in_app(async move {
			let catalog = catalog();
			let result = tokio::task::spawn_blocking(move || catalog.playlists(id)).await;
			{
				let mut view = view.write();
				let Some(loaded) = view.accounts.get_mut(&id).filter(|l| l.playlists_seq == seq) else {
					return;
				};
				loaded.playlists_reloading = false;
				let message = match result {
					Ok(Ok(playlists)) => {
						loaded.playlists = Remote::Ready(Rc::new(playlists));
						None
					}
					Ok(Err(err)) => Some(request_error(&err, "アカウントが見つかりませんでした")),
					Err(_) => Some("SoundCloud との通信中に問題が発生しました".to_owned()),
				};
				if let Some(message) = message {
					if reloading {
						loaded.playlists_error = Some(format!("最新のプレイリストを読み込めませんでした：{message}"));
					} else {
						loaded.playlists = Remote::Failed(message);
					}
					return;
				}
			}
			self.save_soundcloud_cache(id);
		});
	}

	/// Opens the page of the SoundCloud playlist `playlist`.
	pub fn open_soundcloud_playlist(self, playlist: &SoundCloudPlaylist) {
		self.load_soundcloud_playlist(playlist.id, Some(playlist.clone()), false);
		self.navigate(Route::SoundCloudPlaylist(playlist.id));
	}

	/// Loads the tracks of the SoundCloud playlist `id`, and plays them once loaded when `play`.
	pub fn load_soundcloud_playlist(self, id: u64, summary: Option<SoundCloudPlaylist>, play: bool) {
		{
			let mut view = self.soundcloud;
			let mut view = view.write();
			match view.playlist.as_mut() {
				Some(open) if open.id == id => {
					if summary.is_some() {
						open.summary = summary;
					}
				}
				_ => {
					view.playlist = Some(OpenPlaylist {
						id,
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
					self.play_soundcloud(&tracks, 0);
				}
				return;
			}
		}
		self.load_soundcloud(
			|v| Some(&mut v.playlist.as_mut()?.tracks),
			"プレイリストが見つかりませんでした",
			move |catalog| catalog.playlist(id),
			move |ctx, (summary, tracks)| {
				let mut view = ctx.soundcloud;
				if let Some(open) = view.write().playlist.as_mut().filter(|p| p.id == id) {
					open.summary = Some(summary);
				}
				if play {
					ctx.play_soundcloud(&tracks, 0);
				}
				Remote::Ready(Rc::new(tracks))
			},
		);
	}

	/// Adds the playable ones of `tracks` as streams and returns their ids, in order.
	fn soundcloud_ids(self, tracks: &[SoundCloudTrack]) -> Vec<TrackId> {
		let playable = tracks
			.iter()
			.filter(|t| t.playable)
			.map(SoundCloudTrack::to_track)
			.collect();
		self.mutate(|s| s.add_stream_tracks(playable))
	}

	/// Plays the playable ones of `tracks`, starting at `tracks[index]`.
	pub fn play_soundcloud(self, tracks: &[SoundCloudTrack], index: usize) {
		if !tracks.get(index).is_some_and(|t| t.playable) {
			return;
		}
		// Position among the playable tracks, which are the ones queued.
		let start = tracks[..index].iter().filter(|t| t.playable).count();
		let ids = self.soundcloud_ids(tracks);
		self.play_list(&ids, start);
	}

	/// Plays the playable ones of `tracks` in random order.
	pub fn shuffle_soundcloud(self, tracks: &[SoundCloudTrack]) {
		let ids = self.soundcloud_ids(tracks);
		self.shuffle_all(&ids);
	}

	/// Queues `track` right after the current track (`next`), or at the end of the manual queue.
	pub fn queue_soundcloud(self, track: &SoundCloudTrack, next: bool) {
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

	/// Adds `track` to the library.
	pub fn save_soundcloud(self, track: &SoundCloudTrack) {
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

	/// Does what a row of a list of SoundCloud tracks asks for.
	fn soundcloud_row_action(self, tracks: &[SoundCloudTrack], action: RowAction) {
		match action {
			RowAction::Play(index) => self.play_soundcloud(tracks, index),
			RowAction::Queue(index, next) => {
				if let Some(track) = tracks.get(index) {
					self.queue_soundcloud(track, next);
				}
			}
			RowAction::Save(index) => {
				if let Some(track) = tracks.get(index) {
					self.save_soundcloud(track);
				}
			}
		}
	}
}

/// The SoundCloud page: search, and the likes and playlists of the chosen account.
#[component]
pub fn SoundCloudPage() -> Element {
	let ctx = use_ctx();
	let tab = ctx.soundcloud.read().tab;
	let subtitle = match tab {
		SoundCloudTab::Search => "曲を検索するか、曲やプレイリストの URL を貼り付けて再生できます",
		SoundCloudTab::Likes | SoundCloudTab::Playlists => "アカウントが公開しているいいねとプレイリストを再生できます",
	};
	let tabs = [
		(SoundCloudTab::Search, "検索"),
		(SoundCloudTab::Likes, "いいね"),
		(SoundCloudTab::Playlists, "プレイリスト"),
	];

	rsx! {
		header { class: "page-header",
			div { class: "page-heading",
				h1 { class: "page-title", "SoundCloud" }
				p { class: "page-subtitle", "{subtitle}" }
			}
		}
		div { class: "sort-bar soundcloud-tabs", role: "tablist", "aria-label": "SoundCloud の表示",
			for (value , label) in tabs {
				button {
					class: if value == tab { "sort-pill active" } else { "sort-pill" },
					role: "tab",
					"aria-selected": value == tab,
					onclick: move |_| ctx.show_soundcloud_tab(value),
					"{label}"
				}
			}
		}
		match tab {
			SoundCloudTab::Search => rsx! {
				SearchTab {}
			},
			SoundCloudTab::Likes => rsx! {
				LikesTab {}
			},
			SoundCloudTab::Playlists => rsx! {
				PlaylistsTab {}
			},
		}
	}
}

/// Search box and the tracks found.
#[component]
fn SearchTab() -> Element {
	let ctx = use_ctx();
	let mut input = use_signal(|| ctx.soundcloud.peek().query.clone());
	let (results, query) = {
		let view = ctx.soundcloud.read();
		(view.results.clone(), view.query.clone())
	};
	let searching = matches!(results, Remote::Loading(_));
	let text = input();
	let submit = move || ctx.search_soundcloud(input.peek().clone());

	rsx! {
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
		match results {
			Remote::Idle => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::cloud()} }
					h2 { "SoundCloud の曲を聴く" }
					p {
						"見つけた曲はライブラリに追加しなくても再生でき、＋ボタンでライブラリに追加できます。プロフィールの URL を開くと、そのアカウントのいいねとプレイリストを表示します。"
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
					on_retry: move |_| ctx.search_soundcloud(query.clone()),
				}
			},
			Remote::Ready(tracks) if tracks.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::search()} }
					h2 { "曲が見つかりませんでした" }
					p { "別のキーワードや URL を試してみてください。" }
				}
			},
			Remote::Ready(tracks) => rsx! {
				h2 { class: "section-title", "曲（{tracks.len()}）" }
				SoundCloudList { tracks }
			},
		}
	}
}

/// The chosen account, as `use_memo` so that only a change of it re-renders.
fn use_account() -> Memo<Option<SoundCloudAccount>> {
	let ctx = use_ctx();
	use_memo(move || ctx.state.read().soundcloud_account().cloned())
}

/// The tracks the chosen account liked.
#[component]
fn LikesTab() -> Element {
	let ctx = use_ctx();
	let Some(account) = use_account()() else {
		return rsx! {
			AccountForm { cancellable: false }
		};
	};
	if ctx.soundcloud.read().adding_account {
		return rsx! {
			AccountForm { cancellable: true }
		};
	}
	let AccountView {
		likes,
		likes_more: more,
		likes_reloading: reloading,
		likes_error: error,
		..
	} = ctx.soundcloud.read().account(account.id);
	rsx! {
		AccountBar {
			account,
			loading: more || matches!(likes, Remote::Loading(_)),
			on_reload: move |_| ctx.load_soundcloud_likes(),
		}
		match likes {
			Remote::Idle | Remote::Loading(_) => rsx! {
				Loading { message: "いいねした曲を読み込んでいます…" }
			},
			// The first pages may hold only removed tracks.
			Remote::Ready(tracks) if tracks.is_empty() && more => rsx! {
				Loading { message: "いいねした曲を読み込んでいます…" }
			},
			Remote::Failed(message) => rsx! {
				Failure {
					title: "いいねを読み込めませんでした",
					message,
					on_retry: move |_| ctx.load_soundcloud_likes(),
				}
			},
			Remote::Ready(tracks) if tracks.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::music_note()} }
					h2 { "公開されているいいねはありません" }
					p { "いいねを非公開にしているアカウントの曲は表示できません。" }
				}
			},
			Remote::Ready(tracks) => rsx! {
				div { class: "soundcloud-section-head",
					h2 { class: "section-title",
						"いいねした曲（{tracks.len()}）"
						if more {
							span {
								class: "spinner soundcloud-more",
								title: if reloading { "最新のいいねを読み込んでいます" } else { "続きを読み込んでいます" },
							}
						}
					}
					PlayAll { tracks: Rc::clone(&tracks) }
				}
				if let Some(message) = error {
					div { class: "soundcloud-note",
						span { "{message}" }
						button {
							class: "soundcloud-retry",
							onclick: move |_| ctx.load_soundcloud_likes(),
							"再試行"
						}
					}
				}
				SoundCloudList { tracks }
			},
		}
	}
}

/// The playlists the chosen account made or liked.
#[component]
fn PlaylistsTab() -> Element {
	let ctx = use_ctx();
	let Some(account) = use_account()() else {
		return rsx! {
			AccountForm { cancellable: false }
		};
	};
	if ctx.soundcloud.read().adding_account {
		return rsx! {
			AccountForm { cancellable: true }
		};
	}
	let AccountView {
		playlists,
		playlists_reloading: reloading,
		playlists_error: error,
		..
	} = ctx.soundcloud.read().account(account.id);
	rsx! {
		AccountBar {
			account,
			loading: reloading || matches!(playlists, Remote::Loading(_)),
			on_reload: move |_| ctx.load_soundcloud_playlists(),
		}
		if let Some(message) = error {
			div { class: "soundcloud-note",
				span { "{message}" }
				button {
					class: "soundcloud-retry",
					onclick: move |_| ctx.load_soundcloud_playlists(),
					"再試行"
				}
			}
		}
		match playlists {
			Remote::Idle | Remote::Loading(_) => rsx! {
				Loading { message: "プレイリストを読み込んでいます…" }
			},
			Remote::Failed(message) => rsx! {
				Failure {
					title: "プレイリストを読み込めませんでした",
					message,
					on_retry: move |_| ctx.load_soundcloud_playlists(),
				}
			},
			Remote::Ready(playlists) if playlists.own.is_empty() && playlists.liked.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::playlist()} }
					h2 { "公開されているプレイリストはありません" }
					p { "非公開のプレイリストは表示できません。" }
				}
			},
			Remote::Ready(playlists) => rsx! {
				if !playlists.own.is_empty() {
					h2 { class: "section-title", "作成したプレイリスト（{playlists.own.len()}）" }
					div { class: "card-grid soundcloud-grid",
						for playlist in playlists.own.iter().cloned() {
							PlaylistCard { key: "{playlist.id}", playlist }
						}
					}
				}
				if !playlists.liked.is_empty() {
					h2 { class: "section-title", "いいねしたプレイリスト（{playlists.liked.len()}）" }
					div { class: "card-grid soundcloud-grid",
						for playlist in playlists.liked.iter().cloned() {
							PlaylistCard { key: "{playlist.id}", playlist }
						}
					}
				}
			},
		}
	}
}

/// Asks for the profile address of an account to add. `cancellable` when accounts were added
/// before, so the form can be closed again.
#[component]
fn AccountForm(cancellable: bool) -> Element {
	let ctx = use_ctx();
	let mut input = use_signal(String::new);
	let lookup = ctx.soundcloud.read().account_lookup.clone();
	let busy = matches!(lookup, Remote::Loading(_));
	let text = input();
	let submit = move || ctx.find_soundcloud_account(input.peek().clone());
	rsx! {
		if cancellable {
			AccountSwitcher { shown: None, adding: true }
		}
		div { class: "empty-state compact soundcloud-account-form",
			div { class: "empty-icon", {icons::artist()} }
			h2 { "SoundCloud のアカウントを追加" }
			p {
				"プロフィールの URL を入力すると、そのアカウントが公開しているいいねとプレイリストを表示します。ログインは不要です。"
			}
			div { class: "soundcloud-bar",
				label { class: "search-field soundcloud-field",
					{icons::cloud()}
					input {
						r#type: "url",
						placeholder: "https://soundcloud.com/ユーザー名",
						"aria-label": "SoundCloud のプロフィールの URL",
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
						onclick: move |_| ctx.show_adding_soundcloud_account(false),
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

/// The added accounts to switch between, and a button that adds one.
#[component]
fn AccountSwitcher(shown: Option<u64>, adding: bool) -> Element {
	let ctx = use_ctx();
	let accounts = use_memo(move || ctx.state.read().soundcloud_accounts.clone());
	rsx! {
		div { class: "soundcloud-accounts", role: "tablist", "aria-label": "SoundCloud のアカウント",
			for account in accounts.read().iter().cloned() {
				button {
					key: "{account.id}",
					class: if !adding && shown == Some(account.id) { "soundcloud-account-chip active" } else { "soundcloud-account-chip" },
					role: "tab",
					"aria-selected": !adding && shown == Some(account.id),
					title: "{account.url}",
					onclick: move |_| ctx.select_soundcloud_account(account.id),
					Avatar { url: account.avatar_url.clone(), class: "tiny-avatar" }
					span { class: "ellipsis", "{account.username}" }
				}
			}
			button {
				class: if adding { "soundcloud-account-chip add active" } else { "soundcloud-account-chip add" },
				"aria-pressed": adding,
				onclick: move |_| ctx.show_adding_soundcloud_account(true),
				{icons::plus()}
				span { "アカウントを追加" }
			}
		}
	}
}

/// The shown account, with buttons to reload what is shown or remove the account.
#[component]
fn AccountBar(account: SoundCloudAccount, loading: bool, on_reload: EventHandler<()>) -> Element {
	let ctx = use_ctx();
	let id = account.id;
	rsx! {
		AccountSwitcher { shown: Some(id), adding: false }
		div { class: "soundcloud-account",
			Avatar { url: account.avatar_url.clone(), class: "soundcloud-avatar" }
			div { class: "soundcloud-account-text",
				span { class: "soundcloud-account-name ellipsis", "{account.username}" }
				span { class: "soundcloud-account-url ellipsis", "{account.url}" }
			}
			button {
				class: "button secondary",
				disabled: loading,
				title: if loading { "最新の状態を読み込んでいます" } else { "最新の状態を読み込み直します" },
				onclick: move |_| on_reload.call(()),
				if loading {
					span { class: "spinner" }
				}
				span { "更新" }
			}
			button {
				class: "button secondary",
				title: "一覧から削除します。いいねやプレイリストは SoundCloud 上で変わりません",
				onclick: move |_| ctx.remove_soundcloud_account(id),
				{icons::trash()}
				span { "削除" }
			}
		}
	}
}

/// Buttons that play the playable ones of `tracks` in order or shuffled.
#[component]
fn PlayAll(tracks: Rc<Vec<SoundCloudTrack>>) -> Element {
	let ctx = use_ctx();
	let (played, shuffled) = (Rc::clone(&tracks), Rc::clone(&tracks));
	rsx! {
		streaming::PlayAll {
			tracks,
			on_play: move |first| ctx.play_soundcloud(&played, first),
			on_shuffle: move |_| ctx.shuffle_soundcloud(&shuffled),
		}
	}
}

/// A playlist in a grid: opens its page, or plays it from the cover.
#[component]
fn PlaylistCard(playlist: SoundCloudPlaylist) -> Element {
	let ctx = use_ctx();
	let cover = playlist.cover_url();
	let kind = if playlist.is_album {
		"アルバム"
	} else {
		"プレイリスト"
	};
	let subtitle = format!("{}・{}曲", playlist.owner, playlist.track_count);
	let (open, play) = (playlist.clone(), playlist.clone());
	rsx! {
		div { class: "album-card",
			div {
				class: "album-link",
				role: "button",
				tabindex: "0",
				title: "{playlist.title}",
				"aria-label": "{kind}「{playlist.title}」（{playlist.owner}）",
				onclick: move |_| ctx.open_soundcloud_playlist(&open),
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
					onclick: move |_| ctx.load_soundcloud_playlist(play.id, Some(play.clone()), true),
					{icons::play()}
				}
			}
		}
	}
}

/// The page of a SoundCloud playlist.
#[component]
pub fn SoundCloudPlaylistPage(id: u64) -> Element {
	let ctx = use_ctx();
	use_effect(move || {
		let loaded = ctx
			.soundcloud
			.peek()
			.playlist
			.as_ref()
			.is_some_and(|p| p.id == id && matches!(p.tracks, Remote::Loading(_) | Remote::Ready(_)));
		if !loaded {
			ctx.load_soundcloud_playlist(id, None, false);
		}
	});
	let open = ctx.soundcloud.read().playlist.clone().filter(|p| p.id == id);
	let summary = open.as_ref().and_then(|p| p.summary.clone());
	let tracks = open.map_or(Remote::Idle, |p| p.tracks);
	let kind = match &summary {
		Some(p) if p.is_album => "SoundCloud のアルバム",
		_ => "SoundCloud のプレイリスト",
	};
	let cover = summary.as_ref().and_then(SoundCloudPlaylist::cover_url);
	let meta = match (&tracks, &summary) {
		(Remote::Ready(tracks), _) => {
			let total: f64 = tracks.iter().map(|t| t.duration_secs.max(0.0)).sum();
			summary_line(tracks.len(), total)
		}
		(_, Some(p)) => summary_line(p.track_count, p.duration_secs),
		_ => String::new(),
	};

	rsx! {
		button {
			class: "back-link",
			onclick: move |_| ctx.navigate_back(Route::SoundCloud),
			{icons::chevron_left()}
			span { "SoundCloud" }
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
				span { class: "eyebrow", "{kind}" }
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
				Loading { message: "曲を読み込んでいます…" }
			},
			Remote::Failed(message) => rsx! {
				Failure {
					title: "プレイリストを読み込めませんでした",
					message,
					on_retry: move |_| ctx.load_soundcloud_playlist(id, None, false),
				}
			},
			Remote::Ready(tracks) if tracks.is_empty() => rsx! {
				div { class: "empty-state compact",
					div { class: "empty-icon", {icons::playlist()} }
					h2 { "このプレイリストには曲がありません" }
				}
			},
			Remote::Ready(tracks) => rsx! {
				SoundCloudList { tracks }
			},
		}
	}
}

/// The found tracks.
#[component]
fn SoundCloudList(tracks: Rc<Vec<SoundCloudTrack>>) -> Element {
	let ctx = use_ctx();
	let list = Rc::clone(&tracks);
	rsx! {
		StreamList { tracks, on_action: move |action| ctx.soundcloud_row_action(&list, action) }
	}
}
