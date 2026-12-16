//! Requests to the API of SoundCloud's web app (`api-v2`), with the client id that SoundCloud's
//! pages hand to that app.
//!
//! That API is undocumented, so a change on SoundCloud's side can break every feature built on
//! it. The client id is fetched once and shared by every caller until the API rejects it.

use std::sync::{Mutex, PoisonError};

use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::client::{Http, LookupError};

/// Pages whose data carries the client id, tried in order.
const SITE_PAGES: [&str; 2] = ["https://soundcloud.com/", "https://soundcloud.com/discover"];
/// Name of the script variable that holds the data of a page.
const HYDRATION_VARIABLE: &str = "window.__sc_hydration";
pub(super) const API_BASE: &str = "https://api-v2.soundcloud.com";
/// Largest page accepted, in bytes.
const MAX_PAGE_BYTES: u64 = 4 * 1024 * 1024;
/// Largest API response accepted, in bytes.
pub(super) const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

/// The client id of the web app, once fetched.
static CLIENT_ID: Mutex<Option<String>> = Mutex::new(None);

/// Requests `path` of the API (such as `search/users`) and parses its JSON answer.
pub(super) fn api<T: DeserializeOwned>(http: &Http, path: &str, query: &[(&str, &str)]) -> Result<T, LookupError> {
	get_json(http, &format!("{API_BASE}/{path}"), query, MAX_RESPONSE_BYTES)
}

/// Requests `url`, an address of the API, with the client id and parses its JSON answer.
///
/// Fetches the client id first when it is not known, and again when the API rejects the known one.
pub(super) fn get_json<T: DeserializeOwned>(
	http: &Http,
	url: &str,
	query: &[(&str, &str)],
	limit: u64,
) -> Result<T, LookupError> {
	loop {
		let known = CLIENT_ID.lock().unwrap_or_else(PoisonError::into_inner).clone();
		let (client_id, fresh) = match known {
			Some(id) => (id, false),
			None => {
				let id = fetch_client_id(http)?;
				*CLIENT_ID.lock().unwrap_or_else(PoisonError::into_inner) = Some(id.clone());
				(id, true)
			}
		};
		let mut params = query.to_vec();
		params.push(("client_id", &client_id));
		match http.get(url, &params, limit) {
			// SoundCloud replaces the client id from time to time.
			Err(LookupError::Http(ureq::Error::StatusCode(401 | 403))) if !fresh => {
				let mut stored = CLIENT_ID.lock().unwrap_or_else(PoisonError::into_inner);
				// Another request may have replaced it already.
				if stored.as_deref() == Some(client_id.as_str()) {
					*stored = None;
				}
			}
			result => return serde_json::from_slice(&result?).map_err(LookupError::InvalidResponse),
		}
	}
}

/// A page of API results.
#[derive(Deserialize)]
pub(super) struct Collection<T> {
	// A plain `default` would require `T: Default`.
	#[serde(default = "Vec::new")]
	pub(super) collection: Vec<T>,
	/// Address of the next page, if there is one.
	#[serde(default)]
	pub(super) next_href: Option<String>,
}

/// Fetches the client id of the web app from one of [`SITE_PAGES`].
fn fetch_client_id(http: &Http) -> Result<String, LookupError> {
	for page in SITE_PAGES {
		let html = http.get(page, &[], MAX_PAGE_BYTES)?;
		if let Some(id) = client_id_in(&String::from_utf8_lossy(&html)) {
			return Ok(id);
		}
	}
	Err(LookupError::MissingClientId)
}

/// The client id in the data of a page: the `id` of its `apiClient` entry.
fn client_id_in(html: &str) -> Option<String> {
	let start = html.find(HYDRATION_VARIABLE)? + HYDRATION_VARIABLE.len();
	let data = html[start..].trim_start().strip_prefix('=')?;
	// The data is followed by the rest of the script, so only its first value is read.
	let entries: Vec<Hydratable> = serde_json::Deserializer::from_str(data).into_iter().next()?.ok()?;
	entries
		.into_iter()
		.filter(|entry| entry.hydratable == "apiClient")
		.find_map(|entry| entry.data.get("id")?.as_str().map(str::to_owned))
		.filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// One entry of a page's data.
#[derive(Deserialize)]
struct Hydratable {
	#[serde(default)]
	hydratable: String,
	#[serde(default)]
	data: serde_json::Value,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_client_id_is_read_from_the_page_data() {
		let id = "0123456789abcdefABCDEF0123456789";
		let html = format!(
			r#"<script>window.__sc_hydration = [{{"hydratable":"anonymousId","data":"1-2-3"}},
			{{"hydratable":"apiClient","data":{{"id":"{id}","isExpiring":false}}}},
			{{"hydratable":"user","data":{{"id":183}}}}];</script><script src="x.js"></script>"#
		);
		assert_eq!(client_id_in(&html).as_deref(), Some(id));

		assert_eq!(client_id_in("<html>no data</html>"), None);
		let without_client = r#"<script>window.__sc_hydration = [{"hydratable":"features","data":{}}];</script>"#;
		assert_eq!(client_id_in(without_client), None);
		let odd_id = r#"<script>window.__sc_hydration = [{"hydratable":"apiClient","data":{"id":"short"}}];</script>"#;
		assert_eq!(client_id_in(odd_id), None);
	}
}
