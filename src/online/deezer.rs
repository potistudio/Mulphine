//! Artist pictures from the Deezer catalog (<https://developers.deezer.com/api>), which needs no
//! API key.
//!
//! A wrong picture is worse than none, so a picture is only used when the catalog's artist is
//! certainly the tagged one:
//!
//! 1. An artist of the name search whose name equals the tagged name ([`match_key`]).
//! 2. Otherwise, for each album title of the artist, an album of a search for the name and the
//!    title, whose title equals the tagged title and whose artist is named like the tagged one or
//!    was found by the name search. This finds artists the catalog lists under another name, such
//!    as `米津玄師` under "Kenshi Yonezu", whose own albums keep the original spelling.

use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use super::{ArtistQuery, MAX_ALBUMS_PER_LOOKUP, match_key};
use crate::audio::metadata::process_artwork;
use crate::domain::ArtworkAsset;

const API_BASE: &str = "https://api.deezer.com";
/// Results requested per search.
const SEARCH_LIMIT: &str = "10";
/// Minimum pause between two API requests. Keeps the lookup of a whole library far below the
/// quota of 50 requests per 5 seconds.
const REQUEST_INTERVAL: Duration = Duration::from_millis(200);
/// How often a search is sent while the service reports an exceeded quota or is busy.
const BUSY_ATTEMPTS: u32 = 3;
/// Pause before such a search is sent again.
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Error code of an exceeded request quota.
const ERROR_QUOTA: i64 = 4;
/// Error code of a busy service.
const ERROR_BUSY: i64 = 700;
/// Time limit of one request, including the download of its body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest search response accepted, in bytes.
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
/// Largest picture accepted, in bytes.
const MAX_PICTURE_BYTES: u64 = 8 * 1024 * 1024;

/// Why a lookup could not be completed. Trying again later may succeed.
#[derive(Debug)]
pub enum LookupError {
	/// The request failed: no connection, a timeout, or an HTTP error status.
	Http(ureq::Error),
	/// The service answered with something other than the expected JSON.
	InvalidResponse(serde_json::Error),
	/// The service reported an error, such as an exceeded quota.
	Service { code: i64, message: String },
}

impl fmt::Display for LookupError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Http(err) => write!(f, "request failed: {err}"),
			Self::InvalidResponse(err) => write!(f, "unexpected response: {err}"),
			Self::Service { code, message } => write!(f, "service error {code}: {message}"),
		}
	}
}

impl std::error::Error for LookupError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(err) => Some(err),
			Self::InvalidResponse(err) => Some(err),
			Self::Service { .. } => None,
		}
	}
}

impl From<ureq::Error> for LookupError {
	fn from(err: ureq::Error) -> Self {
		Self::Http(err)
	}
}

/// One page of search results, or the error the service answered with (with HTTP status 200).
#[derive(Deserialize)]
struct SearchPage<T> {
	// A plain `default` would require `T: Default`.
	#[serde(default = "Vec::new")]
	data: Vec<T>,
	error: Option<ServiceError>,
}

#[derive(Deserialize)]
struct ServiceError {
	#[serde(default)]
	code: i64,
	#[serde(default)]
	message: String,
}

/// An artist of the catalog.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct CatalogArtist {
	id: u64,
	name: String,
	picture_big: Option<String>,
	picture_xl: Option<String>,
}

impl CatalogArtist {
	/// Address of the artist's picture, 500×500 pixels (enough for the stored size).
	///
	/// `None` for artists without a picture, whose addresses lack the image hash
	/// (`.../images/artist//500x500-...`), and for addresses that are not HTTPS.
	fn picture_url(&self) -> Option<&str> {
		[&self.picture_big, &self.picture_xl]
			.into_iter()
			.flatten()
			.map(String::as_str)
			.find(|url| url.starts_with("https://") && !url.contains("/artist//"))
	}
}

/// An album of the catalog.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct CatalogAlbum {
	title: String,
	artist: Option<CatalogArtist>,
}

/// Picture of the first artist named `name` that has one.
fn pick_by_name<'a>(artists: &'a [CatalogArtist], name: &str) -> Option<&'a str> {
	let name = match_key(name);
	artists
		.iter()
		.filter(|artist| match_key(&artist.name) == name)
		.find_map(CatalogArtist::picture_url)
}

/// Picture of the artist of an album titled `title`, when that artist is named `name` or is one of
/// `known`, the results of the name search.
fn pick_by_album<'a>(albums: &'a [CatalogAlbum], known: &[CatalogArtist], name: &str, title: &str) -> Option<&'a str> {
	let (name, title) = (match_key(name), match_key(title));
	albums
		.iter()
		.filter(|album| match_key(&album.title) == title)
		.filter_map(|album| album.artist.as_ref())
		.filter(|artist| {
			match_key(&artist.name) == name || (artist.id != 0 && known.iter().any(|other| other.id == artist.id))
		})
		.find_map(CatalogArtist::picture_url)
}

/// Looks up artist pictures. One client serves every lookup, so that it can space the requests.
pub struct ArtistImageClient {
	agent: Agent,
	/// When the last API request was sent.
	last_request: Mutex<Option<Instant>>,
}

impl Default for ArtistImageClient {
	fn default() -> Self {
		Self::new()
	}
}

impl ArtistImageClient {
	/// Creates a client that trusts the root certificates of the operating system.
	pub fn new() -> Self {
		let tls = TlsConfig::builder()
			.provider(TlsProvider::NativeTls)
			.root_certs(RootCerts::PlatformVerifier)
			.build();
		let agent = Agent::config_builder()
			.tls_config(tls)
			.https_only(true)
			.timeout_global(Some(REQUEST_TIMEOUT))
			.build()
			.new_agent();
		Self {
			agent,
			last_request: Mutex::new(None),
		}
	}

	/// Looks up a picture of `artist`, ready to be shown.
	///
	/// Returns `Ok(None)` when the catalog has no picture that certainly shows this artist. Blocks
	/// for up to [`MAX_ALBUMS_PER_LOOKUP`] + 2 requests.
	pub fn look_up(&self, artist: &ArtistQuery) -> Result<Option<ArtworkAsset>, LookupError> {
		let Some(url) = self.find_picture(artist)? else {
			return Ok(None);
		};
		let mut response = self.agent.get(&url).call()?;
		let bytes = response
			.body_mut()
			.with_config()
			.limit(MAX_PICTURE_BYTES)
			.read_to_vec()?;
		// A picture that cannot be decoded does not get better by asking again.
		Ok(process_artwork(&bytes).ok().map(|(_, asset)| asset))
	}

	/// Address of a picture that certainly shows `artist` (see the module documentation).
	fn find_picture(&self, artist: &ArtistQuery) -> Result<Option<String>, LookupError> {
		let artists: Vec<CatalogArtist> = self.search("artist", &artist.name)?;
		if let Some(url) = pick_by_name(&artists, &artist.name) {
			return Ok(Some(url.to_owned()));
		}
		// Without candidates an album could only confirm an artist of the same name, which the
		// name search would have returned.
		if artists.is_empty() {
			return Ok(None);
		}
		for title in artist.albums.iter().take(MAX_ALBUMS_PER_LOOKUP) {
			let albums: Vec<CatalogAlbum> = self.search("album", &format!("{} {title}", artist.name))?;
			if let Some(url) = pick_by_album(&albums, &artists, &artist.name, title) {
				return Ok(Some(url.to_owned()));
			}
		}
		Ok(None)
	}

	/// Searches the catalog for `kind` (`artist` or `album`), sending the search again while the
	/// service reports an exceeded quota or is busy.
	fn search<T: DeserializeOwned>(&self, kind: &str, query: &str) -> Result<Vec<T>, LookupError> {
		let url = format!("{API_BASE}/search/{kind}");
		let mut attempt = 1;
		loop {
			self.wait_for_turn();
			let mut response = self
				.agent
				.get(&url)
				.query("q", query)
				.query("limit", SEARCH_LIMIT)
				.call()?;
			let body = response
				.body_mut()
				.with_config()
				.limit(MAX_RESPONSE_BYTES)
				.read_to_vec()?;
			let page: SearchPage<T> = serde_json::from_slice(&body).map_err(LookupError::InvalidResponse)?;
			let Some(error) = page.error else {
				return Ok(page.data);
			};
			if attempt >= BUSY_ATTEMPTS || !matches!(error.code, ERROR_QUOTA | ERROR_BUSY) {
				return Err(LookupError::Service {
					code: error.code,
					message: error.message,
				});
			}
			attempt += 1;
			std::thread::sleep(BUSY_RETRY_DELAY);
		}
	}

	/// Waits until [`REQUEST_INTERVAL`] has passed since the previous API request.
	fn wait_for_turn(&self) {
		let mut last = self.last_request.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(previous) = *last {
			let ready = previous + REQUEST_INTERVAL;
			let now = Instant::now();
			if ready > now {
				std::thread::sleep(ready - now);
			}
		}
		*last = Some(Instant::now());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const PICTURE: &str =
		"https://cdn-images.dzcdn.net/images/artist/0123456789abcdef0123456789abcdef/500x500-000000-80-0-0.jpg";
	const OTHER_PICTURE: &str =
		"https://cdn-images.dzcdn.net/images/artist/fedcba9876543210fedcba9876543210/500x500-000000-80-0-0.jpg";
	const NO_PICTURE: &str = "https://cdn-images.dzcdn.net/images/artist//500x500-000000-80-0-0.jpg";

	fn artist(id: u64, name: &str, picture: &str) -> CatalogArtist {
		CatalogArtist {
			id,
			name: name.to_owned(),
			picture_big: Some(picture.to_owned()),
			picture_xl: None,
		}
	}

	fn album(title: &str, artist: CatalogArtist) -> CatalogAlbum {
		CatalogAlbum {
			title: title.to_owned(),
			artist: Some(artist),
		}
	}

	#[test]
	fn parses_search_results_and_service_errors() {
		let json = format!(
			r#"{{"data":[{{"id":108153772,"name":"YOASOBI","link":"https://www.deezer.com/artist/108153772",
			"picture_big":"{PICTURE}","nb_fan":132117,"type":"artist"}}],"total":29,"next":"..."}}"#
		);
		let page: SearchPage<CatalogArtist> = serde_json::from_str(&json).unwrap();
		assert!(page.error.is_none());
		assert_eq!(page.data, [artist(108_153_772, "YOASOBI", PICTURE)]);

		let json = r#"{"data":[{"title":"STRAY SHEEP","artist":{"id":5289039,"name":"米津玄師"}}]}"#;
		let page: SearchPage<CatalogAlbum> = serde_json::from_str(json).unwrap();
		assert_eq!(page.data[0].artist.as_ref().map(|a| a.id), Some(5_289_039));

		let json = r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#;
		let page: SearchPage<CatalogArtist> = serde_json::from_str(json).unwrap();
		assert!(page.data.is_empty());
		assert_eq!(page.error.map(|e| e.code), Some(ERROR_QUOTA));
	}

	#[test]
	fn picture_urls_skip_placeholders_and_plain_http() {
		assert_eq!(artist(1, "A", PICTURE).picture_url(), Some(PICTURE));
		assert_eq!(artist(1, "A", NO_PICTURE).picture_url(), None);
		let insecure = PICTURE.replacen("https://", "http://", 1);
		assert_eq!(artist(1, "A", &insecure).picture_url(), None);
		assert_eq!(CatalogArtist::default().picture_url(), None);

		let xl_only = CatalogArtist {
			picture_big: None,
			picture_xl: Some(PICTURE.to_owned()),
			..artist(1, "A", NO_PICTURE)
		};
		assert_eq!(xl_only.picture_url(), Some(PICTURE));
	}

	#[test]
	fn name_matches_take_the_first_exact_name_with_a_picture() {
		let results = [
			artist(108_153_772, "YOASOBI", PICTURE),
			artist(69_128_312, "Eve", OTHER_PICTURE),
			artist(80_224_652, "YOASOBI", OTHER_PICTURE),
		];
		assert_eq!(pick_by_name(&results, "YOASOBI"), Some(PICTURE));
		assert_eq!(pick_by_name(&results, "ＹＯＡＳＯＢＩ"), Some(PICTURE));
		assert_eq!(pick_by_name(&results, "eve"), Some(OTHER_PICTURE));
		assert_eq!(pick_by_name(&results, "Ado"), None, "no exact name");

		// A same-named entry without a picture is no match, and another artist is never taken.
		let romanized = [
			artist(5_289_039, "Kenshi Yonezu", PICTURE),
			artist(7_232_650, "米津玄師", NO_PICTURE),
		];
		assert_eq!(pick_by_name(&romanized, "米津玄師"), None);
	}

	#[test]
	fn album_matches_need_the_title_and_a_confirmed_artist() {
		let known = [artist(211_217, "Hikaru Utada", PICTURE)];

		// The album's artist was found by the name search.
		let albums = [album("BADモード", artist(211_217, "UTADA HIKARU", PICTURE))];
		assert_eq!(
			pick_by_album(&albums, &known, "宇多田ヒカル", "BADモード"),
			Some(PICTURE)
		);
		assert_eq!(pick_by_album(&albums, &[], "宇多田ヒカル", "BADモード"), None);
		assert_eq!(pick_by_album(&albums, &known, "宇多田ヒカル", "BAD Mode"), None);

		// The album's artist carries the tagged name.
		let albums = [album("STRAY SHEEP", artist(5_289_039, "米津玄師", OTHER_PICTURE))];
		assert_eq!(
			pick_by_album(&albums, &known, "米津玄師", "Stray Sheep"),
			Some(OTHER_PICTURE)
		);

		// An unrelated album that only shares the title is never used.
		let albums = [album("Greatest Hits", artist(1, "Someone Else", PICTURE))];
		assert_eq!(pick_by_album(&albums, &known, "Local Band", "Greatest Hits"), None);

		// Unknown ids (0) never confirm a match, and a confirmed artist needs a picture.
		let unknown_ids = [album("Record", artist(0, "Other", PICTURE))];
		assert_eq!(
			pick_by_album(&unknown_ids, &[artist(0, "X", PICTURE)], "Band", "Record"),
			None
		);
		let no_picture = [album("Record", artist(211_217, "UTADA HIKARU", NO_PICTURE))];
		assert_eq!(pick_by_album(&no_picture, &known, "宇多田ヒカル", "Record"), None);
	}

	/// Run with `cargo test -- --ignored` to check the lookup against the live service.
	#[test]
	#[ignore = "sends requests to api.deezer.com"]
	fn looks_up_artists_in_the_live_catalog() {
		let client = ArtistImageClient::new();
		let query = |name: &str, albums: &[&str]| ArtistQuery {
			key: name.to_lowercase(),
			name: name.to_owned(),
			albums: albums.iter().map(|&title| title.to_owned()).collect(),
		};
		let found = client.look_up(&query("YOASOBI", &[])).unwrap().expect("found by name");
		assert!(found.data_uri.starts_with("data:image/jpeg;base64,"));
		assert!(
			client.look_up(&query("米津玄師", &["STRAY SHEEP"])).unwrap().is_some(),
			"confirmed by an album"
		);
		assert!(
			client
				.look_up(&query("Zqxv Nonexistent Artist 4821", &["Nothing"]))
				.unwrap()
				.is_none()
		);
	}
}
