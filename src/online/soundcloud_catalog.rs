//! Tracks on SoundCloud: searching, opening track, playlist, and profile addresses, the public
//! likes and playlists of accounts, and artwork.
//!
//! The answers come from the API of SoundCloud's web app ([`soundcloud_api`]), whose objects are
//! undocumented, so every field may be missing.

use std::collections::HashMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::client::{Http, LookupError};
use super::soundcloud_api::{self, API_BASE, Collection, MAX_RESPONSE_BYTES};
use crate::audio::metadata::{UNKNOWN_ARTIST, process_artwork};
use crate::domain::{
	ArtworkAsset, ArtworkId, SoundCloudAccount, Track, TrackId, TrackSource, now_epoch_secs, sanitize_duration_secs,
};

/// Tracks requested per search.
const SEARCH_LIMIT: &str = "40";
/// Most tracks requested by id at once (the API's own limit is 50).
const TRACKS_PER_REQUEST: usize = 50;
/// Largest artwork accepted, in bytes.
const MAX_ARTWORK_BYTES: u64 = 8 * 1024 * 1024;
/// Items requested per page of likes and playlists.
const PAGE_LIMIT: &str = "50";

/// A track found on SoundCloud.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundCloudTrack {
	/// SoundCloud's numeric id of the track.
	pub id: u64,
	/// Address of the track's page.
	pub url: String,
	pub title: String,
	/// Artist credited by the publisher, or else the name of the account that uploaded it.
	pub artist: String,
	/// Album credited by the publisher.
	pub album: Option<String>,
	/// Length of what plays: only the preview for [`Self::preview_only`] tracks.
	pub duration_secs: f64,
	/// Address of the artwork (or the uploader's picture) in SoundCloud's 100×100 size.
	artwork_url: Option<String>,
	/// Only a preview can be played, usually because the track is reserved for subscribers.
	pub preview_only: bool,
	/// SoundCloud lets the track be played here at all.
	pub playable: bool,
}

impl SoundCloudTrack {
	/// Address of the artwork in a size for lists (100×100), if it has one.
	pub fn thumbnail_url(&self) -> Option<&str> {
		self.artwork_url.as_deref()
	}

	/// Address of the artwork in 500×500, the size stored with the track.
	pub fn large_artwork_url(&self) -> Option<String> {
		self.artwork_url.as_deref().map(|url| resized(url, "t500x500"))
	}

	/// A new track of this SoundCloud track, ready for [`crate::state::AppState`]. Its artwork is
	/// downloaded separately ([`SoundCloudCatalog::artwork`]).
	///
	/// Each track counts as an album of its own (titled after the publisher's album or the track)
	/// unless the publisher names the album.
	pub fn to_track(&self) -> Track {
		Track {
			id: TrackId::random(),
			path: Default::default(),
			title: self.title.clone(),
			artist: self.artist.clone(),
			album: self.album.clone().unwrap_or_else(|| self.title.clone()),
			album_artist: Some(self.artist.clone()),
			track_number: None,
			disc_number: None,
			duration_secs: self.duration_secs,
			artwork_id: None,
			added_at: now_epoch_secs(),
			source: TrackSource::SoundCloud {
				id: self.id,
				url: self.url.clone(),
				artwork_url: self.large_artwork_url(),
			},
		}
	}
}

/// A playlist or album on SoundCloud.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundCloudPlaylist {
	/// SoundCloud's numeric id of the playlist.
	pub id: u64,
	/// Address of the playlist's page.
	pub url: String,
	pub title: String,
	/// Name of the account that made it.
	pub owner: String,
	pub track_count: usize,
	pub duration_secs: f64,
	pub is_album: bool,
	/// Address of the artwork in SoundCloud's 100×100 size.
	artwork_url: Option<String>,
}

impl SoundCloudPlaylist {
	/// Address of the artwork in 500×500, sharp on cards and the playlist page, if it has one.
	pub fn cover_url(&self) -> Option<String> {
		self.artwork_url.as_deref().map(|url| resized(url, "t500x500"))
	}
}

/// The public playlists of an account.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountPlaylists {
	/// Playlists and albums the account made, the most recent first.
	pub own: Vec<SoundCloudPlaylist>,
	/// Playlists of others the account liked, the most recently liked first.
	pub liked: Vec<SoundCloudPlaylist>,
}

/// What a SoundCloud address leads to.
#[derive(Clone, Debug, PartialEq)]
pub enum Opened {
	/// A track, or the tracks of a playlist or album, in order.
	Tracks(Vec<SoundCloudTrack>),
	/// The profile of an account.
	Account(SoundCloudAccount),
}

/// The address of a SoundCloud image (which ends in `-large.jpg`, its 100×100 size) in `size`.
fn resized(url: &str, size: &str) -> String {
	url.replacen("-large.", &format!("-{size}."), 1)
}

/// Returns `true` when `text` is the address of something on SoundCloud, such as a track or a
/// playlist, rather than search terms.
pub fn is_soundcloud_url(text: &str) -> bool {
	let text = text.trim();
	let rest = text
		.strip_prefix("https://")
		.or_else(|| text.strip_prefix("http://"))
		.unwrap_or(text);
	let host = rest
		.split(['/', '?', '#'])
		.next()
		.unwrap_or_default()
		.to_ascii_lowercase();
	matches!(
		host.as_str(),
		"soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
	) && rest.len() > host.len() + 1
}

/// Searches and opens tracks on SoundCloud. Requests are sent right away: the user waits for them.
pub struct SoundCloudCatalog {
	http: Http,
}

impl Default for SoundCloudCatalog {
	fn default() -> Self {
		Self {
			http: Http::unthrottled(),
		}
	}
}

impl SoundCloudCatalog {
	/// Creates a catalog that trusts the root certificates of the operating system.
	pub fn new() -> Self {
		Self::default()
	}

	/// Tracks that match `query`, the best matches first. Blocks for one or a few requests.
	pub fn search(&self, query: &str) -> Result<Vec<SoundCloudTrack>, LookupError> {
		let page: Collection<ApiTrack> = soundcloud_api::api(
			&self.http,
			"search/tracks",
			&[("q", query.trim()), ("limit", SEARCH_LIMIT)],
		)?;
		Ok(page
			.collection
			.iter()
			.filter_map(ApiTrack::to_soundcloud_track)
			.collect())
	}

	/// The track, playlist, album, or account at `url`. Addresses of anything else yield no
	/// tracks.
	pub fn open_url(&self, url: &str) -> Result<Opened, LookupError> {
		let url = url.trim();
		let url = if url.starts_with("http") {
			url.to_owned()
		} else {
			format!("https://{url}")
		};
		let resolved: Resolved = soundcloud_api::api(&self.http, "resolve", &[("url", &url)])?;
		Ok(match resolved.kind.as_str() {
			"track" => Opened::Tracks(resolved.track.to_soundcloud_track().into_iter().collect()),
			"playlist" => Opened::Tracks(self.complete(resolved.tracks)?),
			"user" => match resolved.to_account() {
				Some(account) => Opened::Account(account),
				None => Opened::Tracks(Vec::new()),
			},
			_ => Opened::Tracks(Vec::new()),
		})
	}

	/// Every track the account `account_id` liked, the most recently liked first, handed to
	/// `page` a page at a time as they arrive. Stops early when `page` returns `false`.
	pub fn liked_tracks(
		&self,
		account_id: u64,
		mut page: impl FnMut(Vec<SoundCloudTrack>) -> bool,
	) -> Result<(), LookupError> {
		self.pages(&format!("users/{account_id}/track_likes"), |likes: Vec<TrackLike>| {
			page(
				likes
					.iter()
					.filter_map(|like| like.track.as_ref()?.to_soundcloud_track())
					.collect(),
			)
		})
	}

	/// Every public playlist the account `account_id` made or liked.
	pub fn playlists(&self, account_id: u64) -> Result<AccountPlaylists, LookupError> {
		let mut playlists = AccountPlaylists::default();
		self.pages(&format!("users/{account_id}/playlists"), |own: Vec<ApiPlaylist>| {
			playlists
				.own
				.extend(own.iter().filter_map(ApiPlaylist::to_soundcloud_playlist));
			true
		})?;
		self.pages(
			&format!("users/{account_id}/playlist_likes"),
			|liked: Vec<PlaylistLike>| {
				playlists.liked.extend(
					liked
						.iter()
						.filter_map(|like| like.playlist.as_ref()?.to_soundcloud_playlist()),
				);
				true
			},
		)?;
		Ok(playlists)
	}

	/// The playlist `playlist_id` and its tracks, in order.
	pub fn playlist(&self, playlist_id: u64) -> Result<(SoundCloudPlaylist, Vec<SoundCloudTrack>), LookupError> {
		let playlist: ApiPlaylist = soundcloud_api::api(&self.http, &format!("playlists/{playlist_id}"), &[])?;
		let summary = playlist
			.to_soundcloud_playlist()
			.ok_or(LookupError::Http(ureq::Error::StatusCode(404)))?;
		Ok((summary, self.complete(playlist.tracks)?))
	}

	/// Hands every page of the paged list at `path` to `each`, until the last page or until
	/// `each` returns `false`.
	fn pages<T: DeserializeOwned>(&self, path: &str, mut each: impl FnMut(Vec<T>) -> bool) -> Result<(), LookupError> {
		let mut page: Collection<T> = soundcloud_api::api(&self.http, path, &[("limit", PAGE_LIMIT)])?;
		loop {
			let empty = page.collection.is_empty();
			if !each(page.collection) {
				return Ok(());
			}
			// The client id goes only to the API itself.
			match page.next_href {
				Some(next) if !empty && next.starts_with(&format!("{API_BASE}/")) => {
					page = soundcloud_api::get_json(&self.http, &next, &[], MAX_RESPONSE_BYTES)?;
				}
				_ => return Ok(()),
			}
		}
	}

	/// The playlist tracks `tracks` in full: the API sends only the ids of most of them.
	fn complete(&self, tracks: Vec<ApiTrack>) -> Result<Vec<SoundCloudTrack>, LookupError> {
		let missing: Vec<u64> = tracks.iter().filter(|t| t.title.is_none()).map(|t| t.id).collect();
		let mut fetched: HashMap<u64, ApiTrack> = HashMap::new();
		for ids in missing.chunks(TRACKS_PER_REQUEST) {
			let ids = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
			let page: Vec<ApiTrack> = soundcloud_api::api(&self.http, "tracks", &[("ids", &ids)])?;
			fetched.extend(page.into_iter().map(|t| (t.id, t)));
		}
		Ok(tracks
			.iter()
			.filter_map(|t| match t.title {
				Some(_) => t.to_soundcloud_track(),
				None => fetched.get(&t.id)?.to_soundcloud_track(),
			})
			.collect())
	}

	/// Downloads the artwork of SoundCloud's track `id` in the size stored with tracks, from
	/// `artwork_url` when known. `None` when the track has none or it cannot be decoded.
	pub fn artwork(
		&self,
		id: u64,
		artwork_url: Option<&str>,
	) -> Result<Option<(ArtworkId, ArtworkAsset)>, LookupError> {
		let url = match artwork_url {
			Some(url) => Some(url.to_owned()),
			// Tracks saved before the address was kept ask SoundCloud for it.
			None => {
				let track: ApiTrack = soundcloud_api::api(&self.http, &format!("tracks/{id}"), &[])?;
				track.to_soundcloud_track().and_then(|t| t.large_artwork_url())
			}
		};
		let Some(url) = url else {
			return Ok(None);
		};
		let bytes = self.http.get(&url, &[], MAX_ARTWORK_BYTES)?;
		Ok(process_artwork(&bytes).ok())
	}
}

/// Answer of `resolve`: a track, a playlist (with its tracks), an account, or anything else.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Resolved {
	kind: String,
	tracks: Vec<ApiTrack>,
	/// Name of an account.
	username: Option<String>,
	/// Picture of an account.
	avatar_url: Option<String>,
	#[serde(flatten)]
	track: ApiTrack,
}

impl Resolved {
	/// The account it describes, when it is one with an id and a name.
	fn to_account(&self) -> Option<SoundCloudAccount> {
		let username = non_blank(self.username.as_deref())?;
		let id = self.track.id;
		if id == 0 {
			return None;
		}
		Some(SoundCloudAccount {
			id,
			username: username.to_owned(),
			url: self
				.track
				.permalink_url
				.clone()
				.unwrap_or_else(|| format!("https://api.soundcloud.com/users/{id}")),
			avatar_url: self.avatar_url.clone().filter(|url| is_custom_image(url)),
		})
	}
}

/// A like of a track, as `track_likes` lists them.
#[derive(Deserialize, Default)]
#[serde(default)]
struct TrackLike {
	track: Option<ApiTrack>,
}

/// A like of a playlist, as `playlist_likes` lists them.
#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistLike {
	playlist: Option<ApiPlaylist>,
}

/// A playlist or album of the API.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct ApiPlaylist {
	id: u64,
	title: Option<String>,
	permalink_url: Option<String>,
	artwork_url: Option<String>,
	/// Length in milliseconds of all its tracks.
	duration: Option<u64>,
	track_count: Option<usize>,
	is_album: Option<bool>,
	user: Option<ApiUser>,
	/// Its tracks, most of them with only their id. Missing from likes.
	tracks: Vec<ApiTrack>,
}

impl ApiPlaylist {
	/// The playlist as shown to the user, or `None` when it lacks an id or a title.
	fn to_soundcloud_playlist(&self) -> Option<SoundCloudPlaylist> {
		let title = non_blank(self.title.as_deref())?;
		if self.id == 0 {
			return None;
		}
		// Like SoundCloud, a playlist without artwork of its own shows that of its first track.
		let artwork_url = self
			.artwork_url
			.clone()
			.or_else(|| self.tracks.first()?.artwork_url.clone())
			.filter(|url| is_custom_image(url));
		Some(SoundCloudPlaylist {
			id: self.id,
			url: self
				.permalink_url
				.clone()
				.unwrap_or_else(|| format!("https://api.soundcloud.com/playlists/{}", self.id)),
			title: title.to_owned(),
			owner: non_blank(self.user.as_ref().and_then(|u| u.username.as_deref()))
				.unwrap_or(UNKNOWN_ARTIST)
				.to_owned(),
			track_count: self.track_count.unwrap_or(self.tracks.len()),
			duration_secs: sanitize_duration_secs(self.duration.unwrap_or_default() as f64 / 1000.0),
			is_album: self.is_album == Some(true),
			artwork_url,
		})
	}
}

/// Returns `true` for the address of an image someone uploaded, not SoundCloud's placeholder.
fn is_custom_image(url: &str) -> bool {
	url.starts_with("https://") && !url.contains("default_avatar")
}

/// A track of the API.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub(super) struct ApiTrack {
	pub(super) id: u64,
	title: Option<String>,
	permalink_url: Option<String>,
	artwork_url: Option<String>,
	/// Length in milliseconds of what plays.
	duration: Option<u64>,
	streamable: Option<bool>,
	/// `ALLOW`, `MONETIZE`, `SNIP` (preview only), or `BLOCK`.
	policy: Option<String>,
	user: Option<ApiUser>,
	publisher_metadata: Option<PublisherMetadata>,
	pub(super) media: Option<Media>,
	/// Lets the stream addresses of this track be requested.
	pub(super) track_authorization: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct ApiUser {
	username: Option<String>,
	avatar_url: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct PublisherMetadata {
	artist: Option<String>,
	album_title: Option<String>,
}

/// The encodings a track can be streamed in.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub(super) struct Media {
	pub(super) transcodings: Vec<Transcoding>,
}

/// One encoding of a track. `url` answers with the address of the stream itself.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub(super) struct Transcoding {
	pub(super) url: Option<String>,
	pub(super) preset: Option<String>,
	/// Only a preview of the track.
	pub(super) snipped: Option<bool>,
	pub(super) format: Option<Format>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub(super) struct Format {
	/// `progressive`, `hls`, or an encrypted kind.
	pub(super) protocol: Option<String>,
	pub(super) mime_type: Option<String>,
}

/// Returns the text if it holds more than white space.
fn non_blank(text: Option<&str>) -> Option<&str> {
	text.map(str::trim).filter(|text| !text.is_empty())
}

impl ApiTrack {
	/// The track as shown to the user, or `None` when it lacks an id or a title.
	fn to_soundcloud_track(&self) -> Option<SoundCloudTrack> {
		let title = non_blank(self.title.as_deref())?;
		if self.id == 0 {
			return None;
		}
		let user = self.user.as_ref();
		let publisher = self.publisher_metadata.as_ref();
		let artist = non_blank(publisher.and_then(|p| p.artist.as_deref()))
			.or_else(|| non_blank(user.and_then(|u| u.username.as_deref())))
			.unwrap_or(UNKNOWN_ARTIST);
		let artwork_url = [self.artwork_url.as_deref(), user.and_then(|u| u.avatar_url.as_deref())]
			.into_iter()
			.flatten()
			.find(|url| is_custom_image(url))
			.map(str::to_owned);
		let transcodings = self.media.as_ref().map_or(&[][..], |m| &m.transcodings);
		let playable_kinds: Vec<&Transcoding> = transcodings.iter().filter(|t| t.stream_kind().is_some()).collect();
		let policy = self.policy.as_deref().unwrap_or_default();
		Some(SoundCloudTrack {
			id: self.id,
			url: self
				.permalink_url
				.clone()
				.unwrap_or_else(|| format!("https://api.soundcloud.com/tracks/{}", self.id)),
			title: title.to_owned(),
			artist: artist.to_owned(),
			album: non_blank(publisher.and_then(|p| p.album_title.as_deref())).map(str::to_owned),
			duration_secs: sanitize_duration_secs(self.duration.unwrap_or_default() as f64 / 1000.0),
			artwork_url,
			preview_only: policy == "SNIP"
				|| (!playable_kinds.is_empty() && playable_kinds.iter().all(|t| t.snipped == Some(true))),
			playable: self.streamable != Some(false) && policy != "BLOCK" && !playable_kinds.is_empty(),
		})
	}
}

/// How the audio of a [`Transcoding`] is delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamKind {
	/// One file.
	Progressive,
	/// An HLS playlist of segments that form one file when joined.
	Hls,
}

/// Audio formats the player can decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Codec {
	/// AAC in (fragmented) MP4.
	Aac,
	Mp3,
}

impl Codec {
	/// File extension of the downloaded audio.
	pub(super) fn extension(self) -> &'static str {
		match self {
			Self::Aac => "m4a",
			Self::Mp3 => "mp3",
		}
	}
}

impl Transcoding {
	/// How the audio is delivered and encoded, or `None` when the player cannot play it: it is
	/// encrypted, adaptive (a playlist of playlists), or Opus, which the decoder lacks.
	pub(super) fn stream_kind(&self) -> Option<(StreamKind, Codec)> {
		self.url.as_ref()?;
		let format = self.format.as_ref()?;
		let kind = match format.protocol.as_deref()? {
			"progressive" => StreamKind::Progressive,
			"hls" => StreamKind::Hls,
			_ => return None,
		};
		let mime = format.mime_type.as_deref()?.to_ascii_lowercase();
		let codec = if mime.starts_with("audio/mp4") {
			Codec::Aac
		} else if mime.starts_with("audio/mpeg") && !mime.contains("url") {
			Codec::Mp3
		} else {
			return None;
		};
		Some((kind, codec))
	}

	/// Ordering key of the encodings: full tracks first, then AAC at the highest bit rate, then
	/// MP3. Smaller is better.
	pub(super) fn rank(&self) -> Option<(bool, Codec, u32)> {
		let (_, codec) = self.stream_kind()?;
		let bit_rate = self
			.preset
			.as_deref()
			.and_then(|preset| preset.rsplit('_').next())
			.and_then(|rate| rate.strip_suffix('k'))
			.and_then(|rate| rate.parse::<u32>().ok())
			.unwrap_or(0);
		Some((self.snipped == Some(true), codec, u32::MAX - bit_rate))
	}
}

#[cfg(test)]
pub(super) mod tests {
	use super::*;

	/// A track as `search/tracks` describes it (shortened).
	pub(crate) const TRACK_JSON: &str = r#"{"id":293,"kind":"track","title":"Flickermood",
		"permalink_url":"https://soundcloud.com/forss/flickermood",
		"artwork_url":"https://i1.sndcdn.com/artworks-000067273316-smsiqx-large.jpg",
		"duration":213886,"full_duration":213890,"streamable":true,"policy":"ALLOW",
		"track_authorization":"token",
		"publisher_metadata":{"id":293,"artist":"Forss","album_title":null},
		"user":{"id":183,"username":"Forss","avatar_url":"https://i1.sndcdn.com/avatars-1-large.jpg"},
		"media":{"transcodings":[
			{"url":"https://api-v2.soundcloud.com/media/soundcloud:tracks:293/a/stream/hls","preset":"aac_160k",
			"snipped":false,"format":{"protocol":"hls","mime_type":"audio/mp4; codecs=\"mp4a.40.2\""}},
			{"url":"https://api-v2.soundcloud.com/media/soundcloud:tracks:293/b/stream/hls","preset":"aac_96k",
			"snipped":false,"format":{"protocol":"hls","mime_type":"audio/mp4; codecs=\"mp4a.40.2\""}},
			{"url":"https://api-v2.soundcloud.com/media/soundcloud:tracks:293/c/stream/hls","preset":"abr_sq",
			"snipped":false,"format":{"protocol":"hls","mime_type":"audio/mpegurl"}}]}}"#;

	fn transcoding(protocol: &str, mime: &str, preset: &str, snipped: bool) -> Transcoding {
		Transcoding {
			url: Some("https://example.com/stream".into()),
			preset: Some(preset.into()),
			snipped: Some(snipped),
			format: Some(Format {
				protocol: Some(protocol.into()),
				mime_type: Some(mime.into()),
			}),
		}
	}

	#[test]
	fn api_tracks_become_tracks_of_the_library() {
		let api: ApiTrack = serde_json::from_str(TRACK_JSON).unwrap();
		let found = api.to_soundcloud_track().unwrap();
		assert_eq!(found.id, 293);
		assert_eq!(found.title, "Flickermood");
		assert_eq!(found.artist, "Forss");
		assert_eq!(found.album, None);
		assert!((found.duration_secs - 213.886).abs() < 1e-9);
		assert!(found.playable && !found.preview_only);
		assert_eq!(
			found.large_artwork_url().as_deref(),
			Some("https://i1.sndcdn.com/artworks-000067273316-smsiqx-t500x500.jpg")
		);

		let track = found.to_track();
		assert_eq!(
			track.album, "Flickermood",
			"a track without album is an album of its own"
		);
		assert_eq!(track.album_artist.as_deref(), Some("Forss"));
		assert_eq!(track.soundcloud_id(), Some(293));
		assert_eq!(track.path, std::path::PathBuf::new());
		assert!(
			matches!(&track.source, TrackSource::SoundCloud { artwork_url: Some(url), .. } if url.ends_with("-t500x500.jpg")),
			"the artwork can be downloaded later: {:?}",
			track.source
		);
	}

	#[test]
	fn missing_fields_fall_back_or_skip_the_track() {
		let bare: ApiTrack =
			serde_json::from_str(r#"{"id":5,"title":"  Song ","user":{"username":"uploader"}}"#).unwrap();
		let found = bare.to_soundcloud_track().unwrap();
		assert_eq!(found.title, "Song");
		assert_eq!(found.artist, "uploader");
		assert_eq!(found.thumbnail_url(), None);
		assert!(!found.playable, "no encoding the player can decode");

		let untitled: ApiTrack = serde_json::from_str(r#"{"id":5,"kind":"track"}"#).unwrap();
		assert_eq!(untitled.to_soundcloud_track(), None);
		let avatar_only: ApiTrack = serde_json::from_str(
			r#"{"id":6,"title":"T","artwork_url":null,"user":{"avatar_url":"https://i1.sndcdn.com/avatars-9-large.jpg"}}"#,
		)
		.unwrap();
		assert!(
			avatar_only
				.to_soundcloud_track()
				.unwrap()
				.thumbnail_url()
				.is_some_and(|url| url.contains("avatars-9")),
			"the uploader's picture stands in for missing artwork"
		);
	}

	#[test]
	fn previews_and_blocked_tracks_are_marked() {
		let mut api: ApiTrack = serde_json::from_str(TRACK_JSON).unwrap();
		api.policy = Some("SNIP".into());
		assert!(api.to_soundcloud_track().unwrap().preview_only);
		api.policy = Some("BLOCK".into());
		assert!(!api.to_soundcloud_track().unwrap().playable);
		api.policy = None;
		api.streamable = Some(false);
		assert!(!api.to_soundcloud_track().unwrap().playable);
	}

	#[test]
	fn only_decodable_encodings_are_ranked_full_aac_first() {
		let aac160 = transcoding("hls", "audio/mp4; codecs=\"mp4a.40.2\"", "aac_160k", false);
		let aac96 = transcoding("hls", "audio/mp4; codecs=\"mp4a.40.2\"", "aac_96k", false);
		let mp3 = transcoding("progressive", "audio/mpeg", "mp3_1_0", false);
		let preview = transcoding("hls", "audio/mp4", "aac_160k", true);
		assert_eq!(aac160.stream_kind(), Some((StreamKind::Hls, Codec::Aac)));
		assert_eq!(mp3.stream_kind(), Some((StreamKind::Progressive, Codec::Mp3)));
		let mut ranked = [&preview, &mp3, &aac96, &aac160];
		ranked.sort_by_key(|t| t.rank());
		assert_eq!(ranked, [&aac160, &aac96, &mp3, &preview]);

		for unplayable in [
			transcoding("hls", "audio/mpegurl", "abr_sq", false),
			transcoding("hls", "audio/ogg; codecs=\"opus\"", "opus_0_0", false),
			transcoding("ctr-encrypted-hls", "audio/mp4", "aac_160k", false),
			Transcoding::default(),
		] {
			assert_eq!(unplayable.stream_kind(), None, "{unplayable:?}");
		}
	}

	#[test]
	fn soundcloud_addresses_are_told_from_search_terms() {
		for url in [
			"https://soundcloud.com/forss/flickermood",
			"soundcloud.com/forss/sets/soulhack",
			"  https://m.soundcloud.com/forss/flickermood?si=1 ",
			"http://www.SoundCloud.com/forss",
		] {
			assert!(is_soundcloud_url(url), "{url}");
		}
		for text in [
			"forss flickermood",
			"https://soundcloud.com/",
			"https://example.com/soundcloud.com/x",
			"soundcloud",
		] {
			assert!(!is_soundcloud_url(text), "{text}");
		}
	}

	#[test]
	fn resolved_playlists_list_their_tracks() {
		let json =
			format!(r#"{{"kind":"playlist","id":9,"title":"Set","tracks":[{TRACK_JSON},{{"id":77,"kind":"track"}}]}}"#);
		let resolved: Resolved = serde_json::from_str(&json).unwrap();
		assert_eq!(resolved.kind, "playlist");
		assert_eq!(resolved.tracks.len(), 2);
		assert_eq!(resolved.tracks[1].title, None, "only the id of later tracks is sent");

		let resolved: Resolved = serde_json::from_str(TRACK_JSON).unwrap();
		assert_eq!(resolved.kind, "track");
		assert_eq!(resolved.track.id, 293);
		assert_eq!(resolved.to_account(), None, "a track is no account");
	}

	#[test]
	fn resolved_profiles_are_accounts() {
		let resolved: Resolved = serde_json::from_str(
			r#"{"kind":"user","id":183,"username":"Forss","permalink_url":"https://soundcloud.com/forss",
			"avatar_url":"https://i1.sndcdn.com/avatars-1-large.jpg","likes_count":288}"#,
		)
		.unwrap();
		assert_eq!(
			resolved.to_account(),
			Some(SoundCloudAccount {
				id: 183,
				username: "Forss".to_owned(),
				url: "https://soundcloud.com/forss".to_owned(),
				avatar_url: Some("https://i1.sndcdn.com/avatars-1-large.jpg".to_owned()),
			})
		);
		let placeholder: Resolved = serde_json::from_str(
			r#"{"kind":"user","id":5,"username":"x","avatar_url":"https://a1.sndcdn.com/images/default_avatar_large.png"}"#,
		)
		.unwrap();
		assert_eq!(placeholder.to_account().unwrap().avatar_url, None);
	}

	#[test]
	fn liked_tracks_and_playlists_are_read_from_their_pages() {
		let json = format!(
			r#"{{"collection":[{{"created_at":"2020-01-01T00:00:00Z","kind":"like","track":{TRACK_JSON}}},
			{{"kind":"like","track":null}}],
			"next_href":"https://api-v2.soundcloud.com/users/183/track_likes?offset=x&limit=200"}}"#
		);
		let page: Collection<TrackLike> = serde_json::from_str(&json).unwrap();
		assert_eq!(page.collection.len(), 2);
		assert!(page.next_href.is_some());
		let tracks: Vec<SoundCloudTrack> = page
			.collection
			.iter()
			.filter_map(|like| like.track.as_ref()?.to_soundcloud_track())
			.collect();
		assert_eq!(
			tracks.iter().map(|t| t.id).collect::<Vec<_>>(),
			[293],
			"removed tracks are skipped"
		);

		let own: ApiPlaylist = serde_json::from_str(&format!(
			r#"{{"kind":"playlist","id":9,"title":"Set","artwork_url":null,"duration":61000,"track_count":2,
			"is_album":true,"user":{{"username":"Forss"}},"permalink_url":"https://soundcloud.com/forss/sets/set",
			"tracks":[{TRACK_JSON},{{"id":77,"kind":"track"}}]}}"#
		))
		.unwrap();
		let playlist = own.to_soundcloud_playlist().unwrap();
		assert_eq!(playlist.title, "Set");
		assert_eq!(playlist.owner, "Forss");
		assert_eq!((playlist.track_count, playlist.is_album), (2, true));
		assert!((playlist.duration_secs - 61.0).abs() < 1e-9);
		assert_eq!(
			playlist.cover_url().as_deref(),
			Some("https://i1.sndcdn.com/artworks-000067273316-smsiqx-t500x500.jpg"),
			"the first track's artwork stands in for missing artwork"
		);

		let liked: PlaylistLike = serde_json::from_str(
			r#"{"kind":"like","playlist":{"id":10,"title":"Liked","track_count":50,
			"artwork_url":"https://i1.sndcdn.com/artworks-2-large.jpg","user":{"username":"Other"}}}"#,
		)
		.unwrap();
		let liked = liked.playlist.unwrap().to_soundcloud_playlist().unwrap();
		assert_eq!((liked.track_count, liked.is_album), (50, false));
		assert_eq!(
			liked.cover_url().as_deref(),
			Some("https://i1.sndcdn.com/artworks-2-t500x500.jpg")
		);
	}

	/// Run with `cargo test -- --ignored soundcloud_catalog` to check against the live service.
	#[test]
	#[ignore = "sends requests to soundcloud.com"]
	fn soundcloud_catalog_finds_tracks_in_the_live_service() {
		let catalog = SoundCloudCatalog::new();
		let found = catalog.search("forss flickermood").unwrap();
		assert!(found.iter().any(|t| t.id == 293 && t.playable), "{found:?}");
		let Opened::Tracks(opened) = catalog.open_url("https://soundcloud.com/forss/flickermood").unwrap() else {
			panic!("a track address opens tracks");
		};
		assert_eq!(opened.iter().map(|t| t.id).collect::<Vec<_>>(), [293]);
		let Opened::Tracks(playlist) = catalog.open_url("https://soundcloud.com/forss/sets/soulhack").unwrap() else {
			panic!("a playlist address opens tracks");
		};
		assert!(playlist.len() > 5, "later tracks are completed: {}", playlist.len());
		assert!(
			catalog
				.artwork(293, opened[0].large_artwork_url().as_deref())
				.unwrap()
				.is_some()
		);
		assert!(
			catalog.artwork(293, None).unwrap().is_some(),
			"the address is looked up"
		);

		let Opened::Account(account) = catalog.open_url("https://soundcloud.com/forss").unwrap() else {
			panic!("a profile address opens the account");
		};
		assert_eq!((account.id, account.username.as_str()), (183, "Forss"));
		let mut pages = Vec::new();
		catalog
			.liked_tracks(account.id, |page| {
				pages.push(page.len());
				true
			})
			.unwrap();
		assert!(pages.len() > 3, "every page is read: {pages:?}");
		assert!(pages.iter().sum::<usize>() > 150, "{pages:?}");
		let mut first = 0;
		catalog
			.liked_tracks(account.id, |page| {
				first += 1;
				page.is_empty()
			})
			.unwrap();
		assert_eq!(first, 1, "stops when asked to");
		let playlists = catalog.playlists(account.id).unwrap();
		assert!(
			!playlists.own.is_empty() && !playlists.liked.is_empty(),
			"{playlists:?}"
		);
		let (summary, tracks) = catalog.playlist(playlists.liked[0].id).unwrap();
		assert_eq!(summary.id, playlists.liked[0].id);
		assert!(tracks.len() > 5 && tracks.iter().all(|t| !t.title.is_empty()));
	}
}
