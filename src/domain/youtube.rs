//! YouTube channels whose public playlists are shown.

use serde::{Deserialize, Serialize};

/// A YouTube channel, chosen by its address. Only what it shows publicly is read, so no sign-in
/// is needed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct YouTubeChannel {
	/// YouTube's id of the channel (`UC` and 22 more characters).
	pub id: String,
	pub name: String,
	/// Address of the channel's page.
	pub url: String,
	/// Address of the channel's picture.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub avatar_url: Option<String>,
}

/// Returns `true` when `id` has the form of YouTube's id of a video: 11 letters, digits, `-`, or
/// `_`. Such an id is safe in a file name and an address.
pub fn is_youtube_id(id: &str) -> bool {
	id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn video_ids_have_eleven_safe_characters() {
		assert!(is_youtube_id("ZRtdQ81jPUQ"));
		assert!(is_youtube_id("a-b_c012345"));
		for id in [
			"",
			"ZRtdQ81jPU",
			"ZRtdQ81jPUQx",
			"../etc/pass",
			"ZRtdQ81jPU/",
			"ＺRtdQ81jPU",
		] {
			assert!(!is_youtube_id(id), "{id}");
		}
	}
}
