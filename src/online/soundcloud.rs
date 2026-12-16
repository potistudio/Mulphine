//! Artist pictures from SoundCloud, looked up through the API of its web app ([`soundcloud_api`]).
//!
//! That API is undocumented, so a change on SoundCloud's side can break the lookup. SoundCloud is
//! then paused for a while ([`PAUSE_AFTER_ERROR`]) and only Deezer keeps finding pictures.
//!
//! Anyone can open an account under any name, so a picture is used only when an account is named
//! like the tagged artist ([`match_key`]) and either is verified by SoundCloud or has uploaded
//! tracks titled like the artist's tracks in the library ([`MIN_MATCHING_TITLES`]).

use std::cmp::Reverse;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::client::{Http, LookupError};
use super::soundcloud_api::{self, Collection};
use super::{ArtistQuery, match_key};

/// Accounts requested per search.
const SEARCH_LIMIT: &str = "20";
/// Latest uploads of an account compared with the library.
const TRACKS_LIMIT: &str = "50";
/// Unverified accounts whose uploads are compared, the ones with the most followers first.
const MAX_CANDIDATES: usize = 3;
/// Track titles that an unverified account must share with the library, or every title when the
/// library has fewer.
const MIN_MATCHING_TITLES: usize = 2;
/// Shortest title, in characters, that counts when another title contains it rather than equals
/// it (as in "Artist - Title").
const MIN_CONTAINED_TITLE_CHARS: usize = 4;
/// How long SoundCloud is not asked after it failed.
const PAUSE_AFTER_ERROR: Duration = Duration::from_secs(30 * 60);

/// Looks up pictures on SoundCloud, one lookup at a time.
#[derive(Default)]
pub(super) struct SoundCloud {
	state: Mutex<State>,
}

#[derive(Default)]
struct State {
	/// SoundCloud is not asked until then.
	paused_until: Option<Instant>,
}

impl SoundCloud {
	/// Address of a picture that certainly shows `artist` (see the module documentation).
	///
	/// Sends up to [`MAX_CANDIDATES`] + 1 requests, and up to two more for a client id. After an
	/// error, fails with [`LookupError::Paused`] for [`PAUSE_AFTER_ERROR`] without asking.
	pub(super) fn find_picture(&self, http: &Http, artist: &ArtistQuery) -> Result<Option<String>, LookupError> {
		let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
		if state.paused_until.is_some_and(|until| Instant::now() < until) {
			return Err(LookupError::Paused);
		}
		let result = state.find_picture(http, artist);
		state.paused_until = result.is_err().then(|| Instant::now() + PAUSE_AFTER_ERROR);
		result
	}
}

impl State {
	fn find_picture(&mut self, http: &Http, artist: &ArtistQuery) -> Result<Option<String>, LookupError> {
		let users: Vec<User> = self.api(http, "search/users", &[("q", &artist.name), ("limit", SEARCH_LIMIT)])?;
		let candidates = candidates(&users, &artist.name);
		if let Some(user) = candidates.iter().find(|user| user.is_verified()) {
			return Ok(user.picture_url());
		}
		let needed = MIN_MATCHING_TITLES.min(artist.titles.len());
		if needed == 0 {
			return Ok(None);
		}
		for user in candidates.into_iter().filter(|user| user.id != 0).take(MAX_CANDIDATES) {
			let path = format!("users/{}/tracks", user.id);
			let tracks: Vec<UploadedTrack> = self.api(http, &path, &[("limit", TRACKS_LIMIT)])?;
			if matching_titles(&tracks, &artist.titles) >= needed {
				return Ok(user.picture_url());
			}
		}
		Ok(None)
	}

	/// Requests `path` of the API and returns the items of its `collection`.
	fn api<T: DeserializeOwned>(&self, http: &Http, path: &str, query: &[(&str, &str)]) -> Result<Vec<T>, LookupError> {
		soundcloud_api::api::<Collection<T>>(http, path, query).map(|page| page.collection)
	}
}

/// Accounts named `name` that have a picture, the ones with the most followers first.
fn candidates<'a>(users: &'a [User], name: &str) -> Vec<&'a User> {
	let name = match_key(name);
	let mut candidates: Vec<&User> = users
		.iter()
		.filter(|user| {
			user.username
				.as_deref()
				.is_some_and(|username| match_key(username) == name)
		})
		.filter(|user| user.picture_url().is_some())
		.collect();
	candidates.sort_by_key(|user| Reverse(user.followers_count.unwrap_or(0)));
	candidates
}

/// How many of the library's `titles` an upload is titled like: with the same title, or with a
/// title that contains it, such as "Artist - Title (Official Audio)".
fn matching_titles(tracks: &[UploadedTrack], titles: &[String]) -> usize {
	let uploaded: Vec<String> = tracks
		.iter()
		.filter_map(|track| track.title.as_deref())
		.map(match_key)
		.collect();
	titles
		.iter()
		.map(|title| match_key(title))
		.filter(|title| {
			let containable = title.chars().count() >= MIN_CONTAINED_TITLE_CHARS;
			uploaded
				.iter()
				.any(|upload| upload == title || (containable && upload.contains(title.as_str())))
		})
		.count()
}

/// A SoundCloud account. The API is undocumented, so every field may be missing or `null`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct User {
	id: u64,
	username: Option<String>,
	avatar_url: Option<String>,
	followers_count: Option<u64>,
	verified: Option<bool>,
	badges: Option<Badges>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Badges {
	verified: Option<bool>,
}

impl User {
	fn is_verified(&self) -> bool {
		self.verified == Some(true) || self.badges.as_ref().is_some_and(|badges| badges.verified == Some(true))
	}

	/// Address of the account's picture in 500×500 pixels (enough for the stored size).
	///
	/// `None` for accounts that kept the default picture, and for addresses that are not HTTPS.
	fn picture_url(&self) -> Option<String> {
		let url = self.avatar_url.as_deref()?;
		(url.starts_with("https://") && !url.contains("default_avatar"))
			.then(|| url.replacen("-large.", "-t500x500.", 1))
	}
}

/// A track uploaded to SoundCloud.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct UploadedTrack {
	title: Option<String>,
}

#[cfg(test)]
mod tests {
	use super::*;

	const AVATAR: &str = "https://i1.sndcdn.com/avatars-000012778523-59quu3-large.jpg";
	const AVATAR_500: &str = "https://i1.sndcdn.com/avatars-000012778523-59quu3-t500x500.jpg";

	fn user(id: u64, name: &str, followers: u64, verified: bool) -> User {
		User {
			id,
			username: Some(name.to_owned()),
			avatar_url: Some(AVATAR.to_owned()),
			followers_count: Some(followers),
			verified: Some(verified),
			badges: None,
		}
	}

	fn uploads(titles: &[&str]) -> Vec<UploadedTrack> {
		titles
			.iter()
			.map(|&title| UploadedTrack {
				title: Some(title.to_owned()),
			})
			.collect()
	}

	fn titles(titles: &[&str]) -> Vec<String> {
		titles.iter().map(|&title| title.to_owned()).collect()
	}

	#[test]
	fn parses_accounts_and_tracks() {
		let json = format!(
			r#"{{"collection":[{{"id":183,"username":"Forss","avatar_url":"{AVATAR}","followers_count":132093,
			"verified":true,"badges":{{"pro":false,"verified":true}},"kind":"user"}},
			{{"id":7,"username":"Other","avatar_url":null,"followers_count":null,"verified":null}}],
			"total_results":2,"next_href":null}}"#
		);
		let page: Collection<User> = serde_json::from_str(&json).unwrap();
		assert_eq!(page.collection.len(), 2);
		assert!(page.collection[0].is_verified());
		assert_eq!(
			page.collection[1],
			User {
				id: 7,
				username: Some("Other".into()),
				..User::default()
			}
		);

		let json = r#"{"collection":[{"id":1,"title":"Flickermood","user":{"id":183}}]}"#;
		let page: Collection<UploadedTrack> = serde_json::from_str(json).unwrap();
		assert_eq!(page.collection, uploads(&["Flickermood"]));
	}

	#[test]
	fn pictures_are_enlarged_and_default_pictures_skipped() {
		assert_eq!(user(1, "A", 0, false).picture_url().as_deref(), Some(AVATAR_500));
		let default = User {
			avatar_url: Some("https://a1.sndcdn.com/images/default_avatar_large.png".into()),
			..user(1, "A", 0, false)
		};
		assert_eq!(default.picture_url(), None);
		let insecure = User {
			avatar_url: Some(AVATAR.replacen("https://", "http://", 1)),
			..user(1, "A", 0, false)
		};
		assert_eq!(insecure.picture_url(), None);
		assert_eq!(User::default().picture_url(), None);
	}

	#[test]
	fn candidates_are_named_like_the_artist_most_followed_first() {
		let users = [
			user(1, "ＹＯＡＳＯＢＩ", 10, false),
			user(2, "YOASOBI fan", 1_000, false),
			user(3, "yoasobi", 500, true),
			User {
				avatar_url: None,
				..user(4, "YOASOBI", 9_999, false)
			},
		];
		let ids: Vec<u64> = candidates(&users, "YOASOBI").iter().map(|user| user.id).collect();
		assert_eq!(ids, [3, 1], "other names and accounts without pictures are left out");

		let badge_only = User {
			verified: None,
			badges: Some(Badges { verified: Some(true) }),
			..user(5, "A", 0, false)
		};
		assert!(badge_only.is_verified());
		assert!(!user(6, "A", 0, false).is_verified());
	}

	#[test]
	fn uploads_confirm_titles_they_equal_or_contain() {
		let tracks = uploads(&["夜に駆ける", "YOASOBI - アイドル (Official Audio)", "Intro"]);
		assert_eq!(matching_titles(&tracks, &titles(&["夜に駆ける"])), 1);
		assert_eq!(matching_titles(&tracks, &titles(&["アイドル", "群青"])), 1);
		assert_eq!(matching_titles(&tracks, &titles(&["intro"])), 1, "equal titles count");
		assert_eq!(
			matching_titles(&tracks, &titles(&["Int"])),
			0,
			"short titles must be equal"
		);
		assert_eq!(matching_titles(&tracks, &titles(&["Another Song"])), 0);
		assert_eq!(matching_titles(&[], &titles(&["夜に駆ける"])), 0);
	}

	/// Run with `cargo test -- --ignored soundcloud` to check the lookup against the live service.
	#[test]
	#[ignore = "sends requests to soundcloud.com"]
	fn soundcloud_finds_artists_in_the_live_service() {
		let http = Http::default();
		let soundcloud = SoundCloud::default();
		let query = |name: &str, titles: &[&str]| ArtistQuery {
			key: name.to_lowercase(),
			name: name.to_owned(),
			albums: Vec::new(),
			titles: titles.iter().map(|&title| title.to_owned()).collect(),
		};
		// The account of SoundCloud's founder is verified.
		let found = soundcloud.find_picture(&http, &query("Forss", &[])).unwrap();
		assert!(
			found.is_some_and(|url| url.contains("-t500x500.")),
			"found by a verified name"
		);

		let state = soundcloud.state.lock().unwrap();
		let tracks: Vec<UploadedTrack> = state
			.api(&http, "users/183/tracks", &[("limit", TRACKS_LIMIT)])
			.unwrap();
		assert_eq!(
			matching_titles(&tracks, &titles(&["Flickermood"])),
			1,
			"uploads are listed"
		);
		drop(state);

		let missing = query("Zqxv Nonexistent Artist 4821", &["Nothing"]);
		assert_eq!(soundcloud.find_picture(&http, &missing).unwrap(), None);
	}
}
