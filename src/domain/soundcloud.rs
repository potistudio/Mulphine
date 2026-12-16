//! SoundCloud accounts whose public likes and playlists are shown.

use serde::{Deserialize, Serialize};

/// A SoundCloud account, chosen by its profile address. Only what it shows publicly is read, so
/// no sign-in is needed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SoundCloudAccount {
	/// SoundCloud's numeric id of the account.
	pub id: u64,
	pub username: String,
	/// Address of the profile page.
	pub url: String,
	/// Address of the profile picture in SoundCloud's 100×100 size.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub avatar_url: Option<String>,
}
