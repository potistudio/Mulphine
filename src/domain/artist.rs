//! Artists: the key that identifies them, and their images looked up online.

use serde::{Deserialize, Serialize};

use super::ArtworkAsset;

/// How long a lookup that found no image is trusted before the artist is looked up again: 30 days.
pub const ARTIST_IMAGE_RETRY_SECS: u64 = 30 * 24 * 60 * 60;

/// Identifies an artist. Track artists that differ only in case belong to the same artist.
///
/// Groups [`super::artist_summaries`], identifies artist pages, and keys the artist images.
pub fn artist_key(name: &str) -> String {
	name.to_lowercase()
}

/// Outcome of looking up an artist's image online.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ArtistImage {
	/// The image, or `None` when the lookup found none.
	pub asset: Option<ArtworkAsset>,
	/// Time of the lookup, in seconds since the Unix epoch.
	pub checked_at: u64,
}

impl ArtistImage {
	/// Returns `true` when the artist should be looked up again at `now`.
	///
	/// A found image is kept for good. A lookup that found nothing is repeated once it is
	/// [`ARTIST_IMAGE_RETRY_SECS`] old, or at once if the clock went back since.
	pub fn is_stale(&self, now: u64) -> bool {
		self.asset.is_none() && (now < self.checked_at || now - self.checked_at >= ARTIST_IMAGE_RETRY_SECS)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn keys_are_case_insensitive() {
		assert_eq!(artist_key("Aimer"), "aimer");
		assert_eq!(artist_key("YOASOBI"), artist_key("yoasobi"));
		assert_eq!(artist_key("米津玄師"), "米津玄師");
	}

	#[test]
	fn only_missing_images_go_stale() {
		let checked_at = 1_000_000;
		let missing = ArtistImage {
			asset: None,
			checked_at,
		};
		assert!(!missing.is_stale(checked_at));
		assert!(!missing.is_stale(checked_at + ARTIST_IMAGE_RETRY_SECS - 1));
		assert!(missing.is_stale(checked_at + ARTIST_IMAGE_RETRY_SECS));
		assert!(
			missing.is_stale(checked_at - 1),
			"a clock that went back retries at once"
		);

		let found = ArtistImage {
			asset: Some(ArtworkAsset {
				data_uri: "data:image/jpeg;base64,AAAA".into(),
				accent_rgb: [1, 2, 3],
			}),
			checked_at,
		};
		assert!(!found.is_stale(checked_at + 10 * ARTIST_IMAGE_RETRY_SECS));
		assert!(!found.is_stale(0));
	}
}
