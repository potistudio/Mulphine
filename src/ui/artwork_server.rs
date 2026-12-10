//! Serves the library artwork to the webview by URL.
//!
//! An `<img>` that carries its artwork inline as a `data:` URI makes every page send its images
//! along with it: the song list sent the same album cover once per track, tens of megabytes on
//! every navigation. With [`artwork_url`]s a page stays small, and the webview loads each artwork
//! once and reuses it.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use dioxus::desktop::use_asset_handler;
use dioxus::desktop::wry::http::{Response, StatusCode, header};
use dioxus::prelude::*;

use super::app::Ctx;
use crate::domain::{ArtworkAsset, ArtworkId};

/// First segment of artwork URLs, and the name of their asset handler.
const ROUTE: &str = "artwork";

/// Artwork ids are content hashes, so the image behind an artwork URL never changes.
const CACHE_FOREVER: &str = "public, max-age=31536000, immutable";

/// URL of the artwork `id`, answered by [`use_artwork_server`].
pub fn artwork_url(id: &ArtworkId) -> String {
	format!("/{ROUTE}/{}", encode_segment(&id.0))
}

/// Answers the webview's requests for [`artwork_url`]s from the artwork cache of the state.
pub fn use_artwork_server(ctx: Ctx) {
	use_asset_handler(ROUTE, move |request, responder| {
		let asset = requested_id(request.uri().path()).and_then(|id| ctx.state.peek().artworks.get(&id).cloned());
		responder.respond(artwork_response(asset.as_ref()));
	});
}

/// The image of `asset`, or 404 when the artwork is missing or unreadable.
fn artwork_response(asset: Option<&ArtworkAsset>) -> Response<Vec<u8>> {
	asset
		.and_then(|asset| decode_data_uri(&asset.data_uri))
		.and_then(|(mime, bytes)| {
			Response::builder()
				.header(header::CONTENT_TYPE, mime)
				.header(header::CACHE_CONTROL, CACHE_FOREVER)
				.body(bytes)
				.ok()
		})
		.unwrap_or_else(|| {
			let mut response = Response::new(Vec::new());
			*response.status_mut() = StatusCode::NOT_FOUND;
			response
		})
}

/// Splits a base64 `data:` URI into its media type and decoded content.
fn decode_data_uri(uri: &str) -> Option<(&str, Vec<u8>)> {
	let (media_type, data) = uri.strip_prefix("data:")?.split_once(',')?;
	let mime = media_type.strip_suffix(";base64")?;
	Some((mime, BASE64.decode(data).ok()?))
}

/// The artwork id requested by a path such as `/artwork/<id>`.
fn requested_id(path: &str) -> Option<ArtworkId> {
	let segment = path.strip_prefix('/')?.strip_prefix(ROUTE)?.strip_prefix('/')?;
	decode_segment(segment).map(ArtworkId)
}

/// Percent-encodes everything but the unreserved characters of RFC 3986, so that any id fits in
/// one path segment. Hash ids are left as they are.
fn encode_segment(text: &str) -> String {
	const HEX: &[u8; 16] = b"0123456789ABCDEF";
	let mut encoded = String::with_capacity(text.len());
	for byte in text.bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
			encoded.push(char::from(byte));
		} else {
			encoded.push('%');
			encoded.push(char::from(HEX[usize::from(byte >> 4)]));
			encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
		}
	}
	encoded
}

/// Reverses [`encode_segment`]. Returns `None` for a malformed escape or text that is not UTF-8.
fn decode_segment(segment: &str) -> Option<String> {
	let bytes = segment.as_bytes();
	let mut decoded = Vec::with_capacity(bytes.len());
	let mut index = 0;
	while let Some(&byte) = bytes.get(index) {
		if byte == b'%' {
			let high = hex_digit(*bytes.get(index + 1)?)?;
			let low = hex_digit(*bytes.get(index + 2)?)?;
			decoded.push((high << 4) | low);
			index += 3;
		} else {
			decoded.push(byte);
			index += 1;
		}
	}
	String::from_utf8(decoded).ok()
}

fn hex_digit(byte: u8) -> Option<u8> {
	match byte {
		b'0'..=b'9' => Some(byte - b'0'),
		b'a'..=b'f' => Some(byte - b'a' + 10),
		b'A'..=b'F' => Some(byte - b'A' + 10),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use super::*;

	fn asset(data_uri: &str) -> ArtworkAsset {
		ArtworkAsset {
			data_uri: Arc::from(data_uri),
			accent_rgb: [0, 0, 0],
		}
	}

	#[test]
	fn artwork_urls_lead_back_to_their_id() {
		let hash = ArtworkId("00c0ffee".to_owned());
		assert_eq!(artwork_url(&hash), "/artwork/00c0ffee", "hash ids need no escaping");
		for id in ["00c0ffee", "a/b?c#d e%", "ジャケット", ""] {
			let id = ArtworkId(id.to_owned());
			assert_eq!(requested_id(&artwork_url(&id)), Some(id));
		}
	}

	#[test]
	fn other_paths_and_malformed_escapes_are_not_artwork() {
		assert_eq!(requested_id("/assets/cover.png"), None);
		assert_eq!(requested_id("/artworks/00c0ffee"), None);
		assert_eq!(requested_id("/artwork"), None);
		assert_eq!(requested_id("/artwork/%4"), None, "cut-off escape");
		assert_eq!(requested_id("/artwork/%zz"), None, "not hex");
		assert_eq!(requested_id("/artwork/%FF"), None, "not UTF-8");
	}

	#[test]
	fn artwork_is_served_with_its_type_and_cached_for_good() {
		let response = artwork_response(Some(&asset("data:image/png;base64,AQID")));
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
		assert_eq!(response.headers()[header::CACHE_CONTROL], CACHE_FOREVER);
		assert_eq!(response.body(), &[1, 2, 3]);
	}

	#[test]
	fn missing_or_unreadable_artwork_is_not_found() {
		let unreadable = [
			"",
			"data:image/png,AQID",
			"data:image/png;base64,not base64",
			"data:image/p\nng;base64,AQID",
		];
		let broken = unreadable.map(asset);
		for asset in std::iter::once(None).chain(broken.iter().map(Some)) {
			let response = artwork_response(asset);
			assert_eq!(response.status(), StatusCode::NOT_FOUND, "{asset:?}");
			assert!(response.body().is_empty());
		}
	}
}
