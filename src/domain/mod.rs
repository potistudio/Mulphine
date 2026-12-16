//! Pure domain model: tracks, artists, playlists, the playback queue, streaming accounts, and
//! appearance settings.
//!
//! Nothing in this module performs I/O, so everything here is unit-testable in isolation.

pub mod artist;
pub mod playlist;
pub mod queue;
pub mod soundcloud;
pub mod theme;
pub mod track;
pub mod youtube;

use std::time::{SystemTime, UNIX_EPOCH};

pub use artist::{ARTIST_IMAGE_RETRY_SECS, ARTIST_LOOKUP_VERSION, ArtistImage, artist_key};
pub use playlist::{Playlist, PlaylistError, PlaylistId, PlaylistStore};
pub use queue::{PlaybackQueue, PreviousAction, RepeatMode};
pub use soundcloud::SoundCloudAccount;
pub use theme::ThemeMode;
pub use track::{
	AlbumSummary, ArtistSummary, ArtworkAsset, ArtworkId, MAX_DURATION_SECS, RemoteId, SortField, SortOrder, Track,
	TrackId, TrackSource, VARIOUS_ARTISTS, album_summaries, artist_summaries, contains_ignore_case, format_duration,
	normalize_query, sanitize_duration_secs, sorted_tracks,
};
pub use youtube::{YouTubeChannel, is_youtube_id};

/// Current time in seconds since the Unix epoch (0 if the system clock is before 1970).
pub fn now_epoch_secs() -> u64 {
	SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
