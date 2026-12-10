//! Mulphine: a desktop music player.
//!
//! The crate is split into layers:
//!
//! - [`domain`]: pure data model (tracks, playlists, queue, theme).
//! - [`audio`]: metadata scanning and the playback engine.
//! - [`storage`]: JSON persistence of the library and settings.
//! - [`online`]: artist images looked up on the internet.
//! - [`state`]: application state that ties the layers together for the UI.
//! - [`ui`]: the Dioxus desktop user interface.

pub mod audio;
pub mod domain;
pub mod online;
pub mod state;
pub mod storage;
pub mod ui;
