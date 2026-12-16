//! Audio file discovery, metadata extraction, and playback.

pub mod engine;
pub mod metadata;
pub mod stream;

pub use engine::{
	AudioBackend, AudioCommand, AudioEngine, AudioSnapshot, AudioSource, NullAudioBackend, TrackFinished,
};
pub use metadata::{MetadataError, is_supported_audio_file, normalize_path, read_track_metadata, scan_paths};
pub use stream::{StreamFetcher, StreamProgress};
