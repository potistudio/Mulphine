//! On-disk persistence.

pub mod persistence;

pub use persistence::{
	LoadOutcome, PersistedState, SCHEMA_VERSION, StoragePaths, load_artist_images_from, load_artworks_from,
	load_state_from, load_theme_from, prune_unused_artist_images, prune_unused_artworks, reconcile_missing_tracks,
	save_artist_images_to, save_artworks_to, save_state_to,
};
