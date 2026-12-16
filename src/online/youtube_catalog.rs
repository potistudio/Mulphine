//! Videos on YouTube: searching, opening video, playlist, and channel addresses, the public
//! playlists of channels, and artwork.
//!
//! Everything but artwork is read through yt-dlp ([`ytdlp`]), whose JSON describes each item
//! with the fields it found, so every field may be missing.

use serde::Deserialize;

use super::client::{Http, LookupError};
use super::ytdlp::{self, YouTubeError};
use crate::audio::metadata::{UNKNOWN_ARTIST, process_artwork};
use crate::domain::{
	ArtworkAsset, ArtworkId, Track, TrackId, TrackSource, YouTubeChannel, is_youtube_id, now_epoch_secs,
	sanitize_duration_secs,
};

/// Videos requested per search.
const SEARCH_LIMIT: usize = 40;
/// Playlists handed over at once while the playlists of a channel arrive.
const PLAYLISTS_PER_PAGE: usize = 50;
/// Largest artwork accepted, in bytes.
const MAX_ARTWORK_BYTES: u64 = 8 * 1024 * 1024;
/// Fields of a video that yt-dlp prints, as a template of its `--print` option.
const VIDEO_FIELDS: &str = "%(.{id,title,duration,channel,uploader,live_status,availability})j";
/// Fields of a playlist that yt-dlp prints for the playlists of a channel.
const PLAYLIST_FIELDS: &str = "%(.{id,title,thumbnails})j";
/// Titles that YouTube gives the videos of a playlist that cannot be watched any more.
const PLACEHOLDER_TITLES: [&str; 3] = ["[Private video]", "[Deleted video]", "[Unavailable video]"];
/// Suffix of the channels that YouTube makes for artists, as in "Artist - Topic".
const TOPIC_SUFFIX: &str = " - Topic";

/// A video found on YouTube, of which only the audio plays.
#[derive(Clone, Debug, PartialEq)]
pub struct YouTubeTrack {
	/// YouTube's id of the video ([`is_youtube_id`]).
	pub id: String,
	/// Address of the video's page.
	pub url: String,
	pub title: String,
	/// Name of the channel that uploaded it, without " - Topic".
	pub artist: String,
	/// Zero when unknown.
	pub duration_secs: f64,
	/// The audio can be played: the video is neither a live stream nor gone.
	pub playable: bool,
}

impl YouTubeTrack {
	/// Address of the video's picture in a size for lists (320×180).
	pub fn thumbnail_url(&self) -> String {
		format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", self.id)
	}

	/// A new track of this video, ready for [`crate::state::AppState`]. Its artwork is
	/// downloaded separately ([`YouTubeCatalog::artwork`]). Each video counts as an album of its
	/// own.
	pub fn to_track(&self) -> Track {
		Track {
			id: TrackId::random(),
			path: Default::default(),
			title: self.title.clone(),
			artist: self.artist.clone(),
			album: self.title.clone(),
			album_artist: Some(self.artist.clone()),
			track_number: None,
			disc_number: None,
			duration_secs: self.duration_secs,
			artwork_id: None,
			added_at: now_epoch_secs(),
			source: TrackSource::YouTube {
				id: self.id.clone(),
				url: self.url.clone(),
			},
		}
	}
}

/// A playlist on YouTube.
#[derive(Clone, Debug, PartialEq)]
pub struct YouTubePlaylist {
	/// YouTube's id of the playlist ([`is_playlist_id`]).
	pub id: String,
	/// Address of the playlist's page.
	pub url: String,
	pub title: String,
	/// Name of the channel that made it.
	pub owner: String,
	/// Videos in it, when known.
	pub track_count: Option<usize>,
	/// Address of its picture, if it has one.
	cover_url: Option<String>,
}

impl YouTubePlaylist {
	/// Address of the playlist's picture, if it has one.
	pub fn cover_url(&self) -> Option<&str> {
		self.cover_url.as_deref()
	}
}

/// What a YouTube address leads to.
#[derive(Clone, Debug, PartialEq)]
pub enum Opened {
	/// A video, or the videos of a playlist, in order.
	Tracks(Vec<YouTubeTrack>),
	/// A channel.
	Channel(YouTubeChannel),
}

/// A YouTube address, by what it leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum YouTubeUrl {
	/// A video, by its id.
	Video(String),
	/// A playlist, by its id.
	Playlist(String),
	/// A channel, by the address of its page.
	Channel(String),
}

/// Returns `true` when `id` has the form of YouTube's id of a playlist: letters, digits, `-`, and
/// `_`.
pub fn is_playlist_id(id: &str) -> bool {
	(2..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Returns `true` when `id` has the form of YouTube's id of a channel: `UC` and 22 more letters,
/// digits, `-`, or `_`.
fn is_channel_id(id: &str) -> bool {
	id.len() == 24 && id.starts_with("UC") && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Returns `true` when `text` is the address of a video, playlist, or channel on YouTube rather
/// than search terms.
pub fn is_youtube_url(text: &str) -> bool {
	parse_youtube_url(text).is_some()
}

/// What `text` leads to when it is the address of a video, playlist, or channel on YouTube
/// (youtube.com, music.youtube.com, or youtu.be).
pub fn parse_youtube_url(text: &str) -> Option<YouTubeUrl> {
	let text = text.trim();
	let rest = text
		.strip_prefix("https://")
		.or_else(|| text.strip_prefix("http://"))
		.unwrap_or(text);
	let (host, rest) = rest.split_once('/').unwrap_or((rest, ""));
	let host = host.to_ascii_lowercase();
	let rest = rest.split('#').next().unwrap_or_default();
	let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
	let param = |name: &str| {
		query
			.split('&')
			.filter_map(|pair| pair.split_once('='))
			.find(|(key, _)| *key == name)
			.map(|(_, value)| value.to_owned())
	};
	let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
	let video = |id: &str| is_youtube_id(id).then(|| YouTubeUrl::Video(id.to_owned()));
	if host == "youtu.be" {
		return video(segments.first()?);
	}
	if !matches!(
		host.as_str(),
		"youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
	) {
		return None;
	}
	match segments.as_slice() {
		["watch"] => match param("v") {
			Some(id) => video(&id),
			None => param("list").filter(|id| is_playlist_id(id)).map(YouTubeUrl::Playlist),
		},
		["playlist"] => param("list").filter(|id| is_playlist_id(id)).map(YouTubeUrl::Playlist),
		["shorts" | "live" | "embed" | "v", id, ..] => video(id),
		["channel", id, ..] if is_channel_id(id) => {
			Some(YouTubeUrl::Channel(format!("https://www.youtube.com/channel/{id}")))
		}
		[handle, ..] if handle.len() > 1 && handle.starts_with('@') => {
			Some(YouTubeUrl::Channel(format!("https://www.youtube.com/{handle}")))
		}
		["c" | "user", name, ..] if !name.starts_with('-') => Some(YouTubeUrl::Channel(format!(
			"https://www.youtube.com/{}/{name}",
			segments[0]
		))),
		_ => None,
	}
}

/// Address of the page of the video `id`.
pub(super) fn video_url(id: &str) -> String {
	format!("https://www.youtube.com/watch?v={id}")
}

/// Searches and opens videos on YouTube. Each call runs yt-dlp and waits for it.
pub struct YouTubeCatalog {
	http: Http,
}

impl Default for YouTubeCatalog {
	fn default() -> Self {
		Self {
			http: Http::unthrottled(),
		}
	}
}

impl YouTubeCatalog {
	/// Creates a catalog that trusts the root certificates of the operating system.
	pub fn new() -> Self {
		Self::default()
	}

	/// Videos that match `query`, the best matches first.
	pub fn search(&self, query: &str) -> Result<Vec<YouTubeTrack>, YouTubeError> {
		let search = format!("ytsearch{SEARCH_LIMIT}:{}", query.trim());
		let mut found = Vec::new();
		ytdlp::run_json(
			&["--flat-playlist", "--print", VIDEO_FIELDS, "--", &search],
			|entry: Entry| {
				found.extend(entry.to_youtube_track());
				true
			},
		)?;
		Ok(found)
	}

	/// The video, playlist, or channel at `url`. Addresses of anything else yield no videos.
	pub fn open_url(&self, url: &str) -> Result<Opened, YouTubeError> {
		Ok(match parse_youtube_url(url) {
			Some(YouTubeUrl::Video(id)) => Opened::Tracks(self.video(&id)?.into_iter().collect()),
			Some(YouTubeUrl::Playlist(id)) => Opened::Tracks(self.playlist(&id)?.1),
			Some(YouTubeUrl::Channel(url)) => Opened::Channel(self.channel(&url)?),
			None => Opened::Tracks(Vec::new()),
		})
	}

	/// The video `id`, or `None` when it cannot be shown.
	fn video(&self, id: &str) -> Result<Option<YouTubeTrack>, YouTubeError> {
		let entry: Entry = ytdlp::run_one(&[
			"--no-playlist",
			// Videos without audio the player can decode are still described.
			"--ignore-no-formats-error",
			"--print",
			VIDEO_FIELDS,
			"--",
			&video_url(id),
		])?;
		Ok(entry.to_youtube_track())
	}

	/// The channel at `url`, the address of its page.
	pub fn channel(&self, url: &str) -> Result<YouTubeChannel, YouTubeError> {
		let tab: Tab = ytdlp::run_one(&["--flat-playlist", "--playlist-items", "0", "-J", "--", url])?;
		tab.to_channel()
			.ok_or_else(|| YouTubeError::Failed("no channel at this address".to_owned()))
	}

	/// Every public playlist of the channel `channel`, the most recent first, handed to `page` a
	/// few at a time as they arrive. Stops early when `page` returns `false`.
	pub fn channel_playlists(
		&self,
		channel: &YouTubeChannel,
		mut page: impl FnMut(Vec<YouTubePlaylist>) -> bool,
	) -> Result<(), YouTubeError> {
		if !is_channel_id(&channel.id) {
			return Err(YouTubeError::Failed("not a channel id".to_owned()));
		}
		let url = format!("https://www.youtube.com/channel/{}/playlists", channel.id);
		let mut pending = Vec::new();
		let mut more = true;
		ytdlp::run_json(
			// Lazily, so that the playlists arrive while later pages are read.
			&[
				"--flat-playlist",
				"--lazy-playlist",
				"--print",
				PLAYLIST_FIELDS,
				"--",
				&url,
			],
			|entry: Entry| {
				pending.extend(entry.to_playlist(&channel.name));
				if pending.len() >= PLAYLISTS_PER_PAGE {
					more = page(std::mem::take(&mut pending));
				}
				more
			},
		)?;
		if more && !pending.is_empty() {
			page(pending);
		}
		Ok(())
	}

	/// The playlist `id` and its videos, in order.
	pub fn playlist(&self, id: &str) -> Result<(YouTubePlaylist, Vec<YouTubeTrack>), YouTubeError> {
		if !is_playlist_id(id) {
			return Err(YouTubeError::Failed("not a playlist id".to_owned()));
		}
		let url = format!("https://www.youtube.com/playlist?list={id}");
		let tab: Tab = ytdlp::run_one(&["--flat-playlist", "-J", "--", &url])?;
		let tracks: Vec<YouTubeTrack> = tab.entries.iter().filter_map(Entry::to_youtube_track).collect();
		let owner = non_blank(tab.channel.as_deref().or(tab.uploader.as_deref())).unwrap_or(UNKNOWN_ARTIST);
		let summary = YouTubePlaylist {
			id: id.to_owned(),
			url,
			title: non_blank(tab.title.as_deref()).unwrap_or(id).to_owned(),
			owner: owner.to_owned(),
			track_count: Some(tab.playlist_count.unwrap_or(tracks.len())),
			cover_url: best_thumbnail(&tab.thumbnails).or_else(|| tracks.first().map(YouTubeTrack::thumbnail_url)),
		};
		Ok((summary, tracks))
	}

	/// Downloads the picture of the video `id` in the largest size YouTube has of it. `None` when
	/// it has none or it cannot be decoded.
	pub fn artwork(&self, id: &str) -> Result<Option<(ArtworkId, ArtworkAsset)>, LookupError> {
		if !is_youtube_id(id) {
			return Ok(None);
		}
		// Not every video has the large size; the smaller one is not letterboxed like others.
		for size in ["maxresdefault", "mqdefault"] {
			let url = format!("https://i.ytimg.com/vi/{id}/{size}.jpg");
			match self.http.get(&url, &[], MAX_ARTWORK_BYTES) {
				Ok(bytes) => return Ok(process_artwork(&bytes).ok()),
				Err(LookupError::Http(ureq::Error::StatusCode(404))) => {}
				Err(err) => return Err(err),
			}
		}
		Ok(None)
	}
}

/// Returns the text if it holds more than white space.
fn non_blank(text: Option<&str>) -> Option<&str> {
	text.map(str::trim).filter(|text| !text.is_empty())
}

/// Address of the largest of `thumbnails` served over HTTPS.
fn best_thumbnail(thumbnails: &[Thumbnail]) -> Option<String> {
	thumbnails
		.iter()
		.filter(|t| t.url.starts_with("https://"))
		.max_by_key(|t| t.width.unwrap_or(0))
		.map(|t| t.url.clone())
}

/// A video or playlist as yt-dlp describes it.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Entry {
	id: Option<String>,
	title: Option<String>,
	/// Seconds.
	duration: Option<f64>,
	channel: Option<String>,
	uploader: Option<String>,
	/// `not_live`, `is_live`, `is_upcoming`, `was_live`, or `post_live`.
	live_status: Option<String>,
	/// `public`, `unlisted`, `private`, `needs_auth`, `subscriber_only`, or `premium_only`.
	availability: Option<String>,
	thumbnails: Vec<Thumbnail>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Thumbnail {
	url: String,
	width: Option<u32>,
	height: Option<u32>,
	/// yt-dlp's name of the picture, such as `avatar_uncropped` for a channel's picture.
	id: Option<String>,
}

impl Entry {
	/// The video as shown to the user, or `None` when it lacks a valid id or a title.
	fn to_youtube_track(&self) -> Option<YouTubeTrack> {
		let id = self.id.as_deref().filter(|id| is_youtube_id(id))?;
		let title = non_blank(self.title.as_deref())?;
		let channel = non_blank(self.channel.as_deref()).or_else(|| non_blank(self.uploader.as_deref()));
		let artist = channel
			.map(|name| name.strip_suffix(TOPIC_SUFFIX).unwrap_or(name))
			.unwrap_or(UNKNOWN_ARTIST);
		let live = matches!(self.live_status.as_deref(), Some("is_live" | "is_upcoming"));
		let restricted = matches!(
			self.availability.as_deref(),
			Some("private" | "needs_auth" | "subscriber_only" | "premium_only")
		);
		Some(YouTubeTrack {
			id: id.to_owned(),
			url: video_url(id),
			title: title.to_owned(),
			artist: artist.to_owned(),
			duration_secs: sanitize_duration_secs(self.duration.unwrap_or_default()),
			playable: !live && !restricted && !PLACEHOLDER_TITLES.contains(&title),
		})
	}

	/// The playlist of `owner` as shown to the user, or `None` when it lacks a valid id or a title.
	fn to_playlist(&self, owner: &str) -> Option<YouTubePlaylist> {
		let id = self.id.as_deref().filter(|id| is_playlist_id(id))?;
		Some(YouTubePlaylist {
			id: id.to_owned(),
			url: format!("https://www.youtube.com/playlist?list={id}"),
			title: non_blank(self.title.as_deref())?.to_owned(),
			owner: owner.to_owned(),
			track_count: None,
			cover_url: best_thumbnail(&self.thumbnails),
		})
	}
}

/// A channel or playlist page as yt-dlp describes it.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Tab {
	title: Option<String>,
	channel: Option<String>,
	channel_id: Option<String>,
	channel_url: Option<String>,
	uploader: Option<String>,
	/// Address of the channel by its handle (`https://www.youtube.com/@name`).
	uploader_url: Option<String>,
	playlist_count: Option<usize>,
	thumbnails: Vec<Thumbnail>,
	entries: Vec<Entry>,
}

impl Tab {
	/// The channel it belongs to, when it names one with an id.
	fn to_channel(&self) -> Option<YouTubeChannel> {
		let id = self.channel_id.as_deref().filter(|id| is_channel_id(id))?;
		let name = non_blank(self.channel.as_deref())
			.or_else(|| non_blank(self.uploader.as_deref()))
			.unwrap_or(id);
		let url = [self.uploader_url.as_deref(), self.channel_url.as_deref()]
			.into_iter()
			.flatten()
			.find(|url| url.starts_with("https://www.youtube.com/"))
			.map_or_else(|| format!("https://www.youtube.com/channel/{id}"), str::to_owned);
		// The picture is square; the banners are wide.
		let avatar_url = self
			.thumbnails
			.iter()
			.filter(|t| t.url.starts_with("https://"))
			.filter(|t| t.width.is_some() && t.width == t.height)
			.max_by_key(|t| t.width)
			.or_else(|| {
				self.thumbnails
					.iter()
					.find(|t| t.id.as_deref() == Some("avatar_uncropped") && t.url.starts_with("https://"))
			})
			.map(|t| t.url.clone());
		Some(YouTubeChannel {
			id: id.to_owned(),
			name: name.to_owned(),
			url,
			avatar_url,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A video as `--print VIDEO_FIELDS` describes a search result.
	const VIDEO_JSON: &str = r#"{"id": "ZRtdQ81jPUQ", "title": "YOASOBI「アイドル」 Official Music Video",
		"duration": 226, "channel": "YOASOBI", "uploader": "YOASOBI", "live_status": null, "availability": null}"#;

	fn entry(json: &str) -> Entry {
		serde_json::from_str(json).unwrap()
	}

	#[test]
	fn videos_become_tracks_of_the_library() {
		let found = entry(VIDEO_JSON).to_youtube_track().unwrap();
		assert_eq!(found.id, "ZRtdQ81jPUQ");
		assert_eq!(found.title, "YOASOBI「アイドル」 Official Music Video");
		assert_eq!(found.artist, "YOASOBI");
		assert_eq!(found.url, "https://www.youtube.com/watch?v=ZRtdQ81jPUQ");
		assert!((found.duration_secs - 226.0).abs() < 1e-9);
		assert!(found.playable);
		assert_eq!(
			found.thumbnail_url(),
			"https://i.ytimg.com/vi/ZRtdQ81jPUQ/mqdefault.jpg"
		);

		let track = found.to_track();
		assert_eq!(track.album, found.title, "a video is an album of its own");
		assert_eq!(track.album_artist.as_deref(), Some("YOASOBI"));
		assert_eq!(
			track.remote_id(),
			Some(crate::domain::RemoteId::YouTube("ZRtdQ81jPUQ".into()))
		);
		assert_eq!(track.path, std::path::PathBuf::new());
	}

	#[test]
	fn topic_channels_are_named_after_the_artist() {
		let found = entry(r#"{"id":"m9SMT5ipbxk","title":"アイドル","channel":"YOASOBI - Topic"}"#)
			.to_youtube_track()
			.unwrap();
		assert_eq!(found.artist, "YOASOBI");
		let unnamed = entry(r#"{"id":"m9SMT5ipbxk","title":"T","channel":" ","uploader":null}"#)
			.to_youtube_track()
			.unwrap();
		assert_eq!(unnamed.artist, UNKNOWN_ARTIST);
		assert_eq!(unnamed.duration_secs, 0.0, "an unknown length is zero");
	}

	#[test]
	fn live_gone_and_restricted_videos_are_not_playable() {
		for json in [
			r#"{"id":"ZRtdQ81jPUQ","title":"Live","live_status":"is_live"}"#,
			r#"{"id":"ZRtdQ81jPUQ","title":"Soon","live_status":"is_upcoming"}"#,
			r#"{"id":"ZRtdQ81jPUQ","title":"[Private video]"}"#,
			r#"{"id":"ZRtdQ81jPUQ","title":"[Deleted video]"}"#,
			r#"{"id":"ZRtdQ81jPUQ","title":"Members","availability":"subscriber_only"}"#,
		] {
			assert!(!entry(json).to_youtube_track().unwrap().playable, "{json}");
		}
		assert!(
			entry(r#"{"id":"ZRtdQ81jPUQ","title":"Was live","live_status":"was_live"}"#)
				.to_youtube_track()
				.unwrap()
				.playable
		);
		assert_eq!(entry(r#"{"id":"../../etc/xx","title":"T"}"#).to_youtube_track(), None);
		assert_eq!(entry(r#"{"id":"ZRtdQ81jPUQ","title":" "}"#).to_youtube_track(), None);
	}

	#[test]
	fn addresses_are_told_from_search_terms() {
		let video = |id: &str| Some(YouTubeUrl::Video(id.to_owned()));
		assert_eq!(
			parse_youtube_url("https://www.youtube.com/watch?v=ZRtdQ81jPUQ"),
			video("ZRtdQ81jPUQ")
		);
		assert_eq!(
			parse_youtube_url(" https://music.youtube.com/watch?v=m9SMT5ipbxk&list=RDAMVM ")
				.as_ref()
				.and_then(|url| match url {
					YouTubeUrl::Video(id) => Some(id.as_str()),
					_ => None,
				}),
			Some("m9SMT5ipbxk"),
			"a video in a playlist is the video"
		);
		assert_eq!(parse_youtube_url("youtu.be/ZRtdQ81jPUQ?si=abc"), video("ZRtdQ81jPUQ"));
		assert_eq!(
			parse_youtube_url("https://youtube.com/shorts/ZRtdQ81jPUQ"),
			video("ZRtdQ81jPUQ")
		);
		assert_eq!(
			parse_youtube_url("http://m.youtube.com/live/ZRtdQ81jPUQ?feature=x"),
			video("ZRtdQ81jPUQ")
		);
		assert_eq!(
			parse_youtube_url("https://www.youtube.com/playlist?list=PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI"),
			Some(YouTubeUrl::Playlist("PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI".to_owned()))
		);
		assert_eq!(
			parse_youtube_url("https://www.youtube.com/@YOASOBI/playlists"),
			Some(YouTubeUrl::Channel("https://www.youtube.com/@YOASOBI".to_owned()))
		);
		assert_eq!(
			parse_youtube_url("youtube.com/channel/UCvpredjG93ifbCP1Y77JyFA"),
			Some(YouTubeUrl::Channel(
				"https://www.youtube.com/channel/UCvpredjG93ifbCP1Y77JyFA".to_owned()
			))
		);
		assert_eq!(
			parse_youtube_url("https://www.youtube.com/user/someone"),
			Some(YouTubeUrl::Channel("https://www.youtube.com/user/someone".to_owned()))
		);
		for text in [
			"yoasobi idol",
			"https://www.youtube.com/",
			"https://www.youtube.com/watch?v=short",
			"https://www.youtube.com/results?search_query=x",
			"https://example.com/watch?v=ZRtdQ81jPUQ",
			"https://www.youtube.com.evil.example/watch?v=ZRtdQ81jPUQ",
			"https://www.youtube.com/playlist?list=bad%20id",
			"https://www.youtube.com/channel/notachannel",
			"https://www.youtube.com/@",
		] {
			assert!(!is_youtube_url(text), "{text}");
		}
	}

	#[test]
	fn playlists_of_a_channel_are_read_from_their_entries() {
		let playlist = entry(
			r#"{"id":"PLWU5kjwmlTYB32vSsTihR87F_HMBUdn-a","title":"colore","thumbnails":[
			{"url":"https://i.ytimg.com/vi/BW6D7RjnNnA/hqdefault.jpg?sqp=x","height":270,"width":480},
			{"url":"https://i.ytimg.com/vi/BW6D7RjnNnA/mqdefault.jpg","height":94,"width":168}]}"#,
		)
		.to_playlist("YOASOBI")
		.unwrap();
		assert_eq!(playlist.title, "colore");
		assert_eq!(playlist.owner, "YOASOBI");
		assert_eq!(
			playlist.url,
			"https://www.youtube.com/playlist?list=PLWU5kjwmlTYB32vSsTihR87F_HMBUdn-a"
		);
		assert_eq!(
			playlist.cover_url(),
			Some("https://i.ytimg.com/vi/BW6D7RjnNnA/hqdefault.jpg?sqp=x"),
			"the largest picture"
		);
		assert_eq!(entry(r#"{"id":"PL x","title":"T"}"#).to_playlist("A"), None);
	}

	#[test]
	fn channels_are_read_from_their_page() {
		let tab: Tab = serde_json::from_str(
			r#"{"id":"@YouTube","channel":"YouTube","channel_id":"UCBR8-60-B28hp2BmDPdntcQ",
			"channel_url":"https://www.youtube.com/channel/UCBR8-60-B28hp2BmDPdntcQ",
			"uploader_url":"https://www.youtube.com/@YouTube","thumbnails":[
			{"url":"https://yt3.googleusercontent.com/banner=w1060","height":175,"width":1060,"id":"0"},
			{"url":"https://yt3.googleusercontent.com/banner=s0","id":"banner_uncropped"},
			{"url":"https://yt3.googleusercontent.com/avatar=s900","height":900,"width":900,"id":"7"},
			{"url":"https://yt3.googleusercontent.com/avatar=s0","id":"avatar_uncropped"}],"entries":[]}"#,
		)
		.unwrap();
		assert_eq!(
			tab.to_channel(),
			Some(YouTubeChannel {
				id: "UCBR8-60-B28hp2BmDPdntcQ".to_owned(),
				name: "YouTube".to_owned(),
				url: "https://www.youtube.com/@YouTube".to_owned(),
				avatar_url: Some("https://yt3.googleusercontent.com/avatar=s900".to_owned()),
			})
		);
		assert_eq!(Tab::default().to_channel(), None);
	}

	/// Run with `cargo test -- --ignored youtube_catalog` to check against YouTube with the
	/// installed yt-dlp.
	#[test]
	#[ignore = "runs yt-dlp, which sends requests to youtube.com"]
	fn youtube_catalog_finds_videos_in_the_live_service() {
		let catalog = YouTubeCatalog::new();
		let found = catalog.search("YOASOBI アイドル").unwrap();
		assert!(
			found.len() > 10 && found.iter().any(|t| t.playable && t.duration_secs > 60.0),
			"{found:?}"
		);

		let Opened::Tracks(video) = catalog.open_url("https://youtu.be/ZRtdQ81jPUQ").unwrap() else {
			panic!("a video address opens tracks");
		};
		assert_eq!(video.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["ZRtdQ81jPUQ"]);
		assert!(video[0].duration_secs > 200.0, "{video:?}");

		let (summary, tracks) = catalog.playlist("PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI").unwrap();
		assert!(
			!summary.title.is_empty() && tracks.len() > 50,
			"{summary:?}: {}",
			tracks.len()
		);

		let Opened::Channel(channel) = catalog.open_url("https://www.youtube.com/@YouTube").unwrap() else {
			panic!("a channel address opens the channel");
		};
		assert_eq!(channel.id, "UCBR8-60-B28hp2BmDPdntcQ");
		assert!(channel.avatar_url.is_some());
		let mut pages = Vec::new();
		catalog
			.channel_playlists(&channel, |page| {
				pages.push(page.len());
				pages.len() < 3
			})
			.unwrap();
		assert_eq!(pages, [PLAYLISTS_PER_PAGE; 3], "stops when asked to");

		assert!(catalog.artwork("ZRtdQ81jPUQ").unwrap().is_some());
	}
}
