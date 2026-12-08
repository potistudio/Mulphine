//! Mulphine: a desktop music player.
//!
//! The crate is split into layers:
//!
//! - [`domain`]: pure data model (tracks, playlists, queue, theme).
//! - [`audio`]: metadata scanning and the playback engine.
//! - [`storage`]: JSON persistence of the library and settings.
//! - [`state`]: application state that ties the layers together for the UI.

pub mod audio;
pub mod domain;
pub mod state;
pub mod storage;
