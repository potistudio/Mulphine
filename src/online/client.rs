//! The client that looks up artist pictures, and the HTTP plumbing its sources share.

use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use super::ArtistQuery;
use super::deezer;
use super::soundcloud::SoundCloud;
use crate::audio::metadata::process_artwork;
use crate::domain::ArtworkAsset;

/// Minimum pause between two requests. Keeps the lookup of a whole library far below the quotas of
/// the sources (Deezer allows 50 requests per 5 seconds).
const REQUEST_INTERVAL: Duration = Duration::from_millis(200);
/// Time limit of one request, including the download of its body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest picture accepted, in bytes.
const MAX_PICTURE_BYTES: u64 = 8 * 1024 * 1024;

/// Answer of [`ArtistImageClient::look_up`].
#[derive(Clone, Debug, PartialEq)]
pub enum Lookup {
	/// A picture that certainly shows the artist, ready to be shown.
	Found(ArtworkAsset),
	/// No source has a picture that certainly shows the artist.
	Missing,
	/// Deezer has no such picture and SoundCloud could not be asked, so the answer is not final.
	Unfinished,
}

/// Why a lookup could not be completed. Trying again later may succeed.
#[derive(Debug)]
pub enum LookupError {
	/// The request failed: no connection, a timeout, or an HTTP error status.
	Http(ureq::Error),
	/// The service answered with something other than the expected JSON.
	InvalidResponse(serde_json::Error),
	/// The service reported an error, such as an exceeded quota.
	Service { code: i64, message: String },
	/// SoundCloud's pages no longer carry the client id of its web app.
	MissingClientId,
	/// SoundCloud is not asked for a while after it failed.
	Paused,
}

impl fmt::Display for LookupError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Http(err) => write!(f, "request failed: {err}"),
			Self::InvalidResponse(err) => write!(f, "unexpected response: {err}"),
			Self::Service { code, message } => write!(f, "service error {code}: {message}"),
			Self::MissingClientId => f.write_str("no client id found on SoundCloud"),
			Self::Paused => f.write_str("SoundCloud is paused after an error"),
		}
	}
}

impl std::error::Error for LookupError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(err) => Some(err),
			Self::InvalidResponse(err) => Some(err),
			Self::Service { .. } | Self::MissingClientId | Self::Paused => None,
		}
	}
}

impl From<ureq::Error> for LookupError {
	fn from(err: ureq::Error) -> Self {
		Self::Http(err)
	}
}

/// Looks up artist pictures on Deezer and SoundCloud. One client serves every lookup, so that it
/// can space the requests.
#[derive(Default)]
pub struct ArtistImageClient {
	http: Http,
	soundcloud: SoundCloud,
}

impl ArtistImageClient {
	/// Creates a client that trusts the root certificates of the operating system.
	pub fn new() -> Self {
		Self::default()
	}

	/// Looks up a picture of `artist`: on Deezer, then, when Deezer has none, on SoundCloud.
	///
	/// Blocks for a few requests. Fails when Deezer cannot be asked, which usually means that the
	/// computer is offline; trouble with SoundCloud only leaves the answer [`Lookup::Unfinished`].
	pub fn look_up(&self, artist: &ArtistQuery) -> Result<Lookup, LookupError> {
		if let Some(url) = deezer::find_picture(&self.http, artist)? {
			return self.download(&url);
		}
		match self.soundcloud.find_picture(&self.http, artist) {
			Ok(Some(url)) => self.download(&url),
			Ok(None) => Ok(Lookup::Missing),
			Err(_) => Ok(Lookup::Unfinished),
		}
	}

	fn download(&self, url: &str) -> Result<Lookup, LookupError> {
		let bytes = self.http.get(url, &[], MAX_PICTURE_BYTES)?;
		// A picture that cannot be decoded does not get better by asking again.
		Ok(process_artwork(&bytes).map_or(Lookup::Missing, |(_, asset)| Lookup::Found(asset)))
	}
}

/// Sends the requests of every source, spaced by [`REQUEST_INTERVAL`] unless created with
/// [`Http::unthrottled`].
pub(super) struct Http {
	agent: Agent,
	/// Minimum pause between two requests.
	interval: Duration,
	/// When the last request was sent.
	last_request: Mutex<Option<Instant>>,
}

impl Default for Http {
	fn default() -> Self {
		Self::with_interval(REQUEST_INTERVAL)
	}
}

impl Http {
	/// Sends requests without pausing between them, for requests the user is waiting for.
	pub(super) fn unthrottled() -> Self {
		Self::with_interval(Duration::ZERO)
	}

	fn with_interval(interval: Duration) -> Self {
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
			interval,
			last_request: Mutex::new(None),
		}
	}

	/// Sends a GET request for `url` with the `query` parameters and returns the body, which may
	/// not exceed `limit` bytes.
	pub(super) fn get(&self, url: &str, query: &[(&str, &str)], limit: u64) -> Result<Vec<u8>, LookupError> {
		self.get_with_headers(url, query, &[], limit)
	}

	/// Like [`Self::get`], with the request `headers`, such as `Range`.
	pub(super) fn get_with_headers(
		&self,
		url: &str,
		query: &[(&str, &str)],
		headers: &[(&str, &str)],
		limit: u64,
	) -> Result<Vec<u8>, LookupError> {
		self.wait_for_turn();
		let mut request = self.agent.get(url);
		for (key, value) in query {
			request = request.query(key, value);
		}
		for (name, value) in headers {
			request = request.header(*name, *value);
		}
		let mut response = request.call()?;
		Ok(response.body_mut().with_config().limit(limit).read_to_vec()?)
	}

	/// Waits until the interval has passed since the previous request.
	fn wait_for_turn(&self) {
		if self.interval.is_zero() {
			return;
		}
		let mut last = self.last_request.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(previous) = *last {
			let ready = previous + self.interval;
			let now = Instant::now();
			if ready > now {
				std::thread::sleep(ready - now);
			}
		}
		*last = Some(Instant::now());
	}
}
