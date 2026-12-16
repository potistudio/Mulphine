//! Downloads streamed tracks from the service they come from.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::soundcloud_stream::SoundCloudStreams;
use super::youtube_stream::YouTubeStreams;
use crate::audio::{AudioSource, StreamFetcher, StreamProgress};

/// Downloads SoundCloud tracks and YouTube videos, each to a cache folder of its own. Implements
/// [`StreamFetcher`].
pub struct Streams {
	soundcloud: SoundCloudStreams,
	youtube: YouTubeStreams,
}

impl Streams {
	/// Keeps the downloads in folders of `cache`, created when needed.
	pub fn new(cache: &Path) -> Self {
		Self {
			soundcloud: SoundCloudStreams::new(cache.join("soundcloud")),
			youtube: YouTubeStreams::new(cache.join("youtube")),
		}
	}
}

impl StreamFetcher for Streams {
	fn fetch(
		&self,
		source: &AudioSource,
		progress: &StreamProgress,
		cancelled: &AtomicBool,
	) -> Result<PathBuf, String> {
		match source {
			AudioSource::SoundCloud(_) => self.soundcloud.fetch(source, progress, cancelled),
			AudioSource::YouTube(_) => self.youtube.fetch(source, progress, cancelled),
			AudioSource::File(_) => Err("この曲はストリーミング再生に対応していません".to_owned()),
		}
	}
}
