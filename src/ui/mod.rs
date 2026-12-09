//! Dioxus user interface.
//!
//! [`App`] is the root component. Shared state lives in [`app::Ctx`], which every component
//! obtains through [`app::use_ctx`].

mod app;
mod content;
mod icons;
mod modals;
mod now_playing;
mod player_bar;
mod queue_drawer;
mod sidebar;
mod widgets;

pub use app::App;

/// Global stylesheet, injected into the document head by the desktop entry point.
pub const STYLES: &str = include_str!("styles.css");
