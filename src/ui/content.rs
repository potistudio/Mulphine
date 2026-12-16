//! Main content area: library pages, detail pages, search results, and empty states.

use std::rc::Rc;
use std::time::Duration;

use dioxus::prelude::*;

use super::app::{Modal, Route, use_ctx};
use super::icons;
use super::soundcloud::{SoundCloudPage, SoundCloudPlaylistPage};
use super::virtual_rows::{VirtualRowGroup, use_virtual_rows};
use super::widgets::{
	ArtistArtwork, Artwork, ImportButton, ImportKind, PlaylistSlot, RowLead, TRACK_ROW_HEIGHT, TrackListHeader,
	TrackRow, TrackRows, summary_line, use_drag_state, use_playback_marker,
};
use super::youtube::{YouTubePage, YouTubePlaylistPage};
use crate::domain::{
	AlbumSummary, ArtistSummary, ArtworkId, PlaylistId, SortField, SortOrder, Track, TrackId, artist_key,
	contains_ignore_case, normalize_query,
};

/// Sort options of the song list, in display order.
const SORT_OPTIONS: [(SortField, &str); 5] = [
	(SortField::AddedAt, "追加日"),
	(SortField::Title, "曲名"),
	(SortField::Artist, "アーティスト"),
	(SortField::Album, "アルバム"),
	(SortField::Duration, "再生時間"),
];

/// Maximum number of albums shown in search results.
const SEARCH_ALBUM_LIMIT: usize = 12;
/// Pause in typing after which the search results are refreshed.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);

/// The scrollable content area. Changing page remounts it, which replays the enter transition
/// and resets the scroll position, unless the page was reached through a back link.
#[component]
pub fn Content() -> Element {
	let ctx = use_ctx();
	let route = ctx.route.read().clone();
	let query = ctx.search.read().trim().to_owned();
	let library_empty = use_memo(move || ctx.state.read().tracks.is_empty());
	let view_key = if query.is_empty() {
		format!("{route:?}")
	} else {
		"search".to_owned()
	};

	let restore_key = view_key.clone();

	rsx! {
		div {
			key: "{view_key}",
			class: "content scroll",
			"data-view": "{view_key}",
			onmounted: move |_| {
				if ctx.take_restore_scroll() {
					// JSON string literals are valid JavaScript string literals.
					if let Ok(view) = serde_json::to_string(&restore_key) {
						document::eval(&format!("window.mulphineRestoreScroll({view})"));
					}
				}
			},
			div { class: "view",
				if !query.is_empty() {
					SearchResults {}
				} else if library_empty() && !matches!(
					route,
					Route::PlaylistDetail(_)
						| Route::SoundCloud
						| Route::SoundCloudPlaylist(_)
						| Route::YouTube
						| Route::YouTubePlaylist(_)
				) {
					EmptyLibrary {}
				} else {
					{
						match route {
							Route::AllSongs => rsx! {
								AllSongs {}
							},
							Route::Albums => rsx! {
								Albums {}
							},
							Route::AlbumDetail(key) => rsx! {
								AlbumDetail { album: key }
							},
							Route::Artists => rsx! {
								Artists {}
							},
							Route::ArtistDetail(key) => rsx! {
								ArtistDetail { artist: key }
							},
							Route::PlaylistDetail(id) => rsx! {
								PlaylistDetail { id }
							},
							Route::SoundCloud => rsx! {
								SoundCloudPage {}
							},
							Route::SoundCloudPlaylist(id) => rsx! {
								SoundCloudPlaylistPage { id }
							},
							Route::YouTube => rsx! {
								YouTubePage {}
							},
							Route::YouTubePlaylist(id) => rsx! {
								YouTubePlaylistPage { id }
							},
						}
					}
				}
			}
		}
	}
}

/// "Play" and "Shuffle" buttons for a list of tracks.
#[component]
fn PlayButtons(
	ids: Vec<TrackId>,
	#[props(default = "再生".to_owned(), into)] play_label: String,
	#[props(default = "シャッフル".to_owned(), into)] shuffle_label: String,
) -> Element {
	let ctx = use_ctx();
	let disabled = ids.is_empty();
	let shuffle_ids = ids.clone();
	rsx! {
		button {
			class: "button primary",
			disabled,
			onclick: move |_| ctx.play_all(&ids),
			{icons::play()}
			span { "{play_label}" }
		}
		button {
			class: "button secondary",
			disabled,
			onclick: move |_| ctx.shuffle_all(&shuffle_ids),
			{icons::shuffle()}
			span { "{shuffle_label}" }
		}
	}
}

/// Back link shown above detail pages.
#[component]
fn BackLink(label: String, to: Route) -> Element {
	let ctx = use_ctx();
	rsx! {
		button {
			class: "back-link",
			onclick: move |_| ctx.navigate_back(to.clone()),
			{icons::chevron_left()}
			span { "{label}" }
		}
	}
}

/// Rows of a plain (non-reorderable) track list that plays `tracks` as its context.
///
/// Re-renders only when the list itself, the current track, or the rows near the screen change;
/// the rows share the tracks instead of copying them, and only those near the screen are rendered.
#[component]
fn TrackList(
	tracks: TrackRows,
	#[props(default = true)] show_album: bool,
	#[props(default)] numbered: bool,
) -> Element {
	let ctx = use_ctx();
	let marker = use_playback_marker();
	let (current, playing) = marker();
	let ids = use_memo(use_reactive!(|tracks| Rc::new(tracks.ids())));
	let rows = use_virtual_rows(TRACK_ROW_HEIGHT);
	let len = tracks.len();
	let range = rows.range(len, None);
	rsx! {
		div { class: "track-table", role: "table", "aria-rowcount": len + 1,
			TrackListHeader { show_album }
			VirtualRowGroup {
				rows,
				len,
				range: range.clone(),
				class: "track-rows",
				role: "rowgroup",
				for (index , track) in tracks.iter().enumerate().skip(range.start).take(range.len()) {
					TrackRow {
						key: "{track.id.0}",
						lead: if numbered { RowLead::Number(track.track_number.map_or(index + 1, |n| n as usize)) } else { RowLead::Artwork },
						show_album,
						is_current: current == Some(track.id),
						is_playing: playing && current == Some(track.id),
						stripe: index % 2 == 0,
						row_index: index + 2,
						on_play: move |_| ctx.play_list(&ids.read(), index),
						track: Rc::clone(track),
					}
				}
			}
		}
	}
}

/// Every song in the library.
#[component]
fn AllSongs() -> Element {
	let ctx = use_ctx();
	let sort = use_memo(move || {
		let state = ctx.state.read();
		(state.sort_field, state.sort_order)
	});
	let (sort_field, sort_order) = sort();
	// The sorted list is shared by the whole app and rebuilt only when the library or the sort
	// settings change, so playback, queue, and volume changes never sort or copy it again.
	let tracks = (ctx.library)();
	let summary = use_memo(move || {
		let tracks = ctx.library.read();
		let total: f64 = tracks.iter().map(|t| t.duration_secs.max(0.0)).sum();
		summary_line(tracks.len(), total)
	});
	let ids = tracks.ids();

	rsx! {
		header { class: "page-header",
			div { class: "page-heading",
				h1 { class: "page-title", "すべての曲" }
				p { class: "page-subtitle", "{summary}" }
			}
			div { class: "page-actions",
				PlayButtons { ids, play_label: "すべて再生", shuffle_label: "シャッフル再生" }
			}
		}
		div { class: "sort-bar", role: "group", "aria-label": "並べ替え",
			span { class: "sort-label", "並べ替え" }
			for (field , label) in SORT_OPTIONS {
				button {
					class: if field == sort_field { "sort-pill active" } else { "sort-pill" },
					"aria-pressed": field == sort_field,
					onclick: move |_| ctx.update(|s| s.set_sort(field)),
					span { "{label}" }
					if field == sort_field {
						span { class: "sort-direction",
							if sort_order == SortOrder::Asc {
								{icons::arrow_up()}
							} else {
								{icons::arrow_down()}
							}
						}
					}
				}
			}
		}
		TrackList { tracks }
	}
}

/// Album card in a grid.
///
/// The link to the album and the play button are siblings, so neither interactive element is
/// nested inside the other.
#[component]
fn AlbumCard(album: AlbumSummary) -> Element {
	let ctx = use_ctx();
	let route = Route::AlbumDetail(album.key.clone());
	let ids = album.track_ids.clone();
	rsx! {
		div { class: "album-card",
			div {
				class: "album-link",
				role: "button",
				tabindex: "0",
				title: "{album.title}",
				"aria-label": "{album.title}（{album.artist}）",
				onclick: move |_| ctx.navigate(route.clone()),
				div { class: "album-cover",
					Artwork { artwork_id: album.artwork_id.clone(), class: "cover" }
				}
				div { class: "card-title ellipsis", "{album.title}" }
				div { class: "card-subtitle ellipsis", "{album.artist}" }
			}
			div { class: "album-cover-actions",
				button {
					class: "cover-play",
					title: "再生",
					"aria-label": "{album.title}を再生",
					onclick: move |_| ctx.play_all(&ids),
					{icons::play()}
				}
			}
		}
	}
}

/// Grid of every album.
#[component]
fn Albums() -> Element {
	let ctx = use_ctx();
	let albums = ctx.albums;
	let count = albums.read().len();
	rsx! {
		header { class: "page-header",
			div { class: "page-heading",
				h1 { class: "page-title", "アルバム" }
				p { class: "page-subtitle", "{count}枚" }
			}
		}
		div { class: "card-grid",
			for album in albums.read().iter().cloned() {
				AlbumCard { key: "{album.key}", album }
			}
		}
	}
}

/// Looks up `ids` in the library. Tracks never change once imported, so reading the state
/// without subscribing is enough: the caller re-renders through the library memos.
fn library_tracks(ctx: super::app::Ctx, ids: &[TrackId]) -> Vec<Rc<Track>> {
	let state = ctx.state.peek();
	ids.iter()
		.filter_map(|id| state.tracks.get(id))
		.map(|t| Rc::new(t.clone()))
		.collect()
}

/// One album with its track list.
#[component]
fn AlbumDetail(album: String) -> Element {
	let ctx = use_ctx();
	let found = use_memo(use_reactive!(|album| {
		ctx.albums.read().iter().find(|a| a.key == album).map(|summary| {
			let tracks = TrackRows::new(library_tracks(ctx, &summary.track_ids));
			(summary.clone(), tracks)
		})
	}));
	let found = found();
	let Some((summary, tracks)) = found else {
		return rsx! {
			NotFound { message: "このアルバムはライブラリにありません", back: Route::Albums, back_label: "アルバム" }
		};
	};
	let artist_route = Route::ArtistDetail(artist_key(
		tracks.first().map_or(summary.artist.as_str(), |t| t.artist.as_str()),
	));
	let meta = summary_line(tracks.len(), summary.total_duration_secs);

	rsx! {
		BackLink { label: "アルバム", to: Route::Albums }
		section { class: "detail-hero",
			Artwork { artwork_id: summary.artwork_id.clone(), class: "hero-cover" }
			div { class: "hero-info",
				span { class: "eyebrow", "アルバム" }
				h1 { class: "hero-title", "{summary.title}" }
				if summary.various_artists {
					span { class: "hero-artist plain", "{summary.artist}" }
				} else {
					button {
						class: "hero-artist link",
						onclick: move |_| ctx.navigate(artist_route.clone()),
						"{summary.artist}"
					}
				}
				p { class: "hero-meta", "{meta}" }
				div { class: "hero-actions",
					PlayButtons { ids: summary.track_ids.clone() }
				}
			}
		}
		TrackList { tracks, show_album: false, numbered: true }
	}
}

/// Artist card in a grid.
#[component]
fn ArtistCard(artist: ArtistSummary) -> Element {
	let ctx = use_ctx();
	let route = Route::ArtistDetail(artist_key(&artist.name));
	let meta = format!("{}枚のアルバム・{}曲", artist.album_count, artist.track_ids.len());
	rsx! {
		div {
			class: "artist-card",
			role: "button",
			tabindex: "0",
			title: "{artist.name}",
			onclick: move |_| ctx.navigate(route.clone()),
			ArtistArtwork {
				name: artist.name.clone(),
				artwork_id: artist.artwork_id.clone(),
				class: "round",
			}
			div { class: "card-title ellipsis", "{artist.name}" }
			div { class: "card-subtitle ellipsis", "{meta}" }
		}
	}
}

/// Grid of every artist.
#[component]
fn Artists() -> Element {
	let ctx = use_ctx();
	let artists = ctx.artists;
	let count = artists.read().len();
	rsx! {
		header { class: "page-header",
			div { class: "page-heading",
				h1 { class: "page-title", "アーティスト" }
				p { class: "page-subtitle", "{count}組" }
			}
		}
		div { class: "card-grid artists",
			for artist in artists.read().iter().cloned() {
				ArtistCard { key: "{artist_key(&artist.name)}", artist }
			}
		}
	}
}

/// Tracks of one album inside an artist page.
#[derive(Clone, Debug, PartialEq)]
struct AlbumGroup {
	title: String,
	artwork_id: Option<ArtworkId>,
	route: Route,
	tracks: Vec<Rc<Track>>,
	/// Position of the first track in the artist's play order.
	offset: usize,
}

/// One artist, with tracks grouped by album.
#[component]
fn ArtistDetail(artist: String) -> Element {
	let ctx = use_ctx();
	let marker = use_playback_marker();
	let (current, playing) = marker();
	let found = use_memo(use_reactive!(|artist| {
		ctx.artists
			.read()
			.iter()
			.find(|a| artist_key(&a.name) == artist)
			.map(|summary| {
				let tracks = TrackRows::new(library_tracks(ctx, &summary.track_ids));
				(summary.clone(), tracks)
			})
	}));
	let Some((summary, tracks)) = found() else {
		return rsx! {
			NotFound { message: "このアーティストはライブラリにありません", back: Route::Artists, back_label: "アーティスト" }
		};
	};

	let mut groups: Vec<AlbumGroup> = Vec::new();
	for (index, track) in tracks.iter().enumerate() {
		let key = track.album_key();
		match groups.last_mut() {
			Some(group) if group.route == Route::AlbumDetail(key.clone()) => {
				if group.artwork_id.is_none() {
					group.artwork_id.clone_from(&track.artwork_id);
				}
				group.tracks.push(Rc::clone(track));
			}
			_ => groups.push(AlbumGroup {
				title: track.album.clone(),
				artwork_id: track.artwork_id.clone(),
				route: Route::AlbumDetail(key),
				tracks: vec![Rc::clone(track)],
				offset: index,
			}),
		}
	}
	let total: f64 = tracks.iter().map(|t| t.duration_secs.max(0.0)).sum();
	let meta = format!(
		"{}枚のアルバム・{}",
		summary.album_count,
		summary_line(tracks.len(), total)
	);
	let ids: Rc<Vec<TrackId>> = Rc::new(summary.track_ids.clone());

	rsx! {
		BackLink { label: "アーティスト", to: Route::Artists }
		section { class: "detail-hero",
			ArtistArtwork {
				name: summary.name.clone(),
				artwork_id: summary.artwork_id.clone(),
				class: "hero-cover round",
			}
			div { class: "hero-info",
				span { class: "eyebrow", "アーティスト" }
				h1 { class: "hero-title", "{summary.name}" }
				p { class: "hero-meta", "{meta}" }
				div { class: "hero-actions",
					PlayButtons { ids: summary.track_ids.clone() }
				}
			}
		}
		for group in groups {
			section { key: "{group.title}-{group.offset}", class: "album-group",
				div { class: "album-group-header",
					Artwork { artwork_id: group.artwork_id.clone(), class: "group-cover" }
					button {
						class: "album-group-title link",
						onclick: {
							let route = group.route.clone();
							move |_| ctx.navigate(route.clone())
						},
						"{group.title}"
					}
				}
				div { class: "track-table", role: "table",
					for (index , track) in group.tracks.iter().enumerate() {
						TrackRow {
							key: "{track.id.0}",
							lead: RowLead::Number(track.track_number.map_or(index + 1, |n| n as usize)),
							show_album: false,
							is_current: current == Some(track.id),
							is_playing: playing && current == Some(track.id),
							stripe: index % 2 == 1,
							on_play: {
								let ids = Rc::clone(&ids);
								let position = group.offset + index;
								move |_| ctx.play_list(&ids, position)
							},
							track: Rc::clone(track),
						}
					}
				}
			}
		}
	}
}

/// Up to four distinct artworks of a playlist, shown as a 2×2 collage.
#[component]
fn PlaylistMosaic(artworks: Vec<ArtworkId>) -> Element {
	rsx! {
		if artworks.len() >= 4 {
			div { class: "artwork hero-cover mosaic",
				for id in artworks.into_iter().take(4) {
					Artwork { key: "{id.0}", artwork_id: Some(id), class: "tile" }
				}
			}
		} else if let Some(first) = artworks.into_iter().next() {
			Artwork { artwork_id: Some(first), class: "hero-cover" }
		} else {
			div { class: "artwork hero-cover",
				div { class: "artwork-placeholder playlist", {icons::playlist()} }
			}
		}
	}
}

/// A playlist with reorderable tracks.
#[component]
fn PlaylistDetail(id: PlaylistId) -> Element {
	let ctx = use_ctx();
	let drag = use_drag_state();
	let rows = use_virtual_rows(TRACK_ROW_HEIGHT);
	let found = {
		let state = ctx.state.read();
		state.playlists.get(id).map(|playlist| {
			let tracks: Vec<Rc<Track>> = playlist
				.track_ids
				.iter()
				.filter_map(|track_id| state.tracks.get(track_id))
				.map(|t| Rc::new(t.clone()))
				.collect();
			(
				playlist.name.clone(),
				playlist.description.clone(),
				tracks,
				state.queue.current,
				state.is_playing,
			)
		})
	};
	let Some((name, description, tracks, current, playing)) = found else {
		return rsx! {
			NotFound { message: "このプレイリストは見つかりません", back: Route::AllSongs, back_label: "すべての曲" }
		};
	};

	let mut artworks: Vec<ArtworkId> = Vec::new();
	for artwork_id in tracks.iter().filter_map(|t| t.artwork_id.as_ref()) {
		if !artworks.contains(artwork_id) {
			artworks.push(artwork_id.clone());
			if artworks.len() == 4 {
				break;
			}
		}
	}
	let total: f64 = tracks.iter().map(|t| t.duration_secs.max(0.0)).sum();
	let meta = summary_line(tracks.len(), total);
	let ids: Vec<TrackId> = tracks.iter().map(|t| t.id).collect();
	let shared_ids = Rc::new(ids.clone());
	let len = tracks.len();
	let dnd_active = drag.active();
	// The dragged row stays rendered while it is scrolled away, or the drag would lose its source.
	let range = rows.range(len, (drag.from)());
	let edit_label = format!("プレイリスト「{name}」を編集");

	rsx! {
		section { class: "detail-hero",
			PlaylistMosaic { artworks }
			div { class: "hero-info",
				span { class: "eyebrow", "プレイリスト" }
				h1 { class: "hero-title",
					button {
						class: "hero-edit editable",
						title: "クリックして編集",
						"aria-label": edit_label,
						onclick: move |_| ctx.open_modal(Modal::EditPlaylist(id)),
						"{name}"
					}
				}
				if description.is_empty() {
					button {
						class: "hero-description placeholder",
						onclick: move |_| ctx.open_modal(Modal::EditPlaylist(id)),
						"説明を追加"
					}
				} else {
					button {
						class: "hero-description",
						title: "クリックして説明を編集",
						onclick: move |_| ctx.open_modal(Modal::EditPlaylist(id)),
						"{description}"
					}
				}
				p { class: "hero-meta", "{meta}" }
				div { class: "hero-actions",
					PlayButtons { ids }
					button {
						class: "button secondary",
						onclick: move |_| ctx.open_modal(Modal::AddSongs(id)),
						{icons::plus()}
						span { "曲を追加" }
					}
					button {
						class: "button icon-only",
						title: "編集",
						"aria-label": "プレイリストを編集",
						onclick: move |_| ctx.open_modal(Modal::EditPlaylist(id)),
						{icons::edit()}
					}
					button {
						class: "button icon-only danger",
						title: "削除",
						"aria-label": "プレイリストを削除",
						onclick: move |_| ctx.open_modal(Modal::DeletePlaylist(id)),
						{icons::trash()}
					}
				}
			}
		}
		if tracks.is_empty() {
			div { class: "empty-state compact",
				div { class: "empty-icon", {icons::playlist()} }
				h2 { "このプレイリストには曲がありません" }
				p { "ライブラリから曲を選んで追加しましょう。" }
				button {
					class: "button primary",
					onclick: move |_| ctx.open_modal(Modal::AddSongs(id)),
					{icons::plus()}
					span { "曲を追加" }
				}
			}
		} else {
			div {
				class: if dnd_active { "track-table dnd-active" } else { "track-table" },
				role: "table",
				"aria-label": "{name}の曲",
				"aria-rowcount": len + 1,
				TrackListHeader { reorderable: true }
				VirtualRowGroup {
					rows,
					len,
					range: range.clone(),
					class: "track-rows",
					role: "rowgroup",
					for (index , track) in tracks.into_iter().enumerate().skip(range.start).take(range.len()) {
						TrackRow {
							key: "{track.id.0}",
							lead: RowLead::Artwork,
							is_current: current == Some(track.id),
							is_playing: playing && current == Some(track.id),
							stripe: index % 2 == 0,
							row_index: index + 2,
							slot: PlaylistSlot {
								playlist_id: id,
								index,
								len,
								drag,
							},
							drop_edge: drag.edge(index),
							dragging: drag.is_dragging(index),
							on_play: {
								let ids = Rc::clone(&shared_ids);
								move |_| ctx.play_list(&ids, index)
							},
							track,
						}
					}
				}
			}
		}
	}
}

/// Search results across title, artist, and album.
///
/// The results follow the search field after a short pause in typing ([`SEARCH_DEBOUNCE`]), so
/// fast typing does not filter the whole library on every keystroke.
#[component]
fn SearchResults() -> Element {
	let ctx = use_ctx();
	let mut applied = use_signal(|| ctx.search.peek().trim().to_owned());
	let mut generation = use_hook(|| CopyValue::new(0_u64));
	use_effect(move || {
		let query = ctx.search.read().trim().to_owned();
		let token = {
			let mut value = generation.write();
			*value = value.wrapping_add(1);
			*value
		};
		if *applied.peek() == query {
			return;
		}
		spawn(async move {
			tokio::time::sleep(SEARCH_DEBOUNCE).await;
			// A later keystroke superseded this one.
			if *generation.peek() == token {
				applied.set(query);
			}
		});
	});
	let results = use_memo(move || {
		// Lowercased once for the whole library instead of once per track.
		let needle = normalize_query(&applied.read());
		let tracks: Vec<Rc<Track>> = ctx
			.library
			.read()
			.iter()
			.filter(|t| t.matches_query_lower(&needle))
			.cloned()
			.collect();
		let albums: Vec<AlbumSummary> = ctx
			.albums
			.read()
			.iter()
			.filter(|a| contains_ignore_case(&a.title, &needle) || contains_ignore_case(&a.artist, &needle))
			.take(SEARCH_ALBUM_LIMIT)
			.cloned()
			.collect();
		(TrackRows::new(tracks), albums)
	});
	let (tracks, albums) = results();
	let query = applied();
	let song_count = tracks.len();

	rsx! {
		header { class: "page-header",
			div { class: "page-heading",
				h1 { class: "page-title", "検索結果" }
				p { class: "page-subtitle", "「{query}」" }
			}
		}
		if tracks.is_empty() && albums.is_empty() {
			div { class: "empty-state compact",
				div { class: "empty-icon", {icons::search()} }
				h2 { "一致する項目はありません" }
				p { "別のキーワードで検索してみてください。" }
				button {
					class: "button secondary",
					onclick: move |_| {
						let mut search = ctx.search;
						search.set(String::new());
					},
					span { "検索をクリア" }
				}
			}
		} else {
			if !albums.is_empty() {
				h2 { class: "section-title", "アルバム" }
				div { class: "card-grid compact",
					for album in albums {
						AlbumCard { key: "{album.key}", album }
					}
				}
			}
			if !tracks.is_empty() {
				h2 { class: "section-title", "曲（{song_count}）" }
				TrackList { tracks }
			}
		}
	}
}

/// Shown when a detail page refers to something that no longer exists.
#[component]
fn NotFound(message: String, back: Route, back_label: String) -> Element {
	rsx! {
		BackLink { label: back_label, to: back }
		div { class: "empty-state compact",
			div { class: "empty-icon", {icons::disc()} }
			h2 { "{message}" }
		}
	}
}

/// Welcome card shown while the library is empty.
#[component]
fn EmptyLibrary() -> Element {
	let ctx = use_ctx();
	let importing = (ctx.importing)();
	rsx! {
		div { class: "empty-state welcome",
			div { class: "welcome-card",
				div { class: "welcome-icon", {icons::music_note()} }
				h1 { "Mulphine へようこそ" }
				p {
					"お手持ちの音楽ファイルを追加して、"
					br {}
					"あなただけのライブラリを作りましょう。"
				}
				div { class: "welcome-actions",
					ImportButton {
						kind: ImportKind::Files,
						class: "button primary large",
						disabled: importing,
						{icons::file_audio()}
						span { "ファイルを追加" }
					}
					ImportButton {
						kind: ImportKind::Folders,
						class: "button secondary large",
						disabled: importing,
						{icons::folder()}
						span { "フォルダを追加" }
					}
					button {
						class: "button secondary large",
						onclick: move |_| ctx.navigate(Route::SoundCloud),
						{icons::cloud()}
						span { "SoundCloud で探す" }
					}
					button {
						class: "button secondary large",
						onclick: move |_| ctx.navigate(Route::YouTube),
						{icons::video()}
						span { "YouTube で探す" }
					}
				}
				if importing {
					p { class: "welcome-hint loading",
						span { class: "spinner" }
						"読み込み中…"
					}
				} else {
					p {
						class: "welcome-hint",
						"MP3・AAC・ALAC（M4A）・FLAC・WAV・AIFF・Ogg Vorbis に対応しています。"
					}
				}
			}
		}
	}
}
