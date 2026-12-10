//! Dioxus user interface.
//!
//! [`App`] is the root component. Shared state lives in [`app::Ctx`], which every component
//! obtains through [`app::use_ctx`].

mod app;
mod artist_images;
mod artwork_server;
mod content;
mod icons;
mod modals;
mod now_playing;
mod player_bar;
mod queue_drawer;
mod sidebar;
mod soundcloud;
mod streaming;
mod title_bar;
mod virtual_rows;
mod widgets;
mod youtube;

pub use app::App;
pub use title_bar::TITLEBAR_HEIGHT;

use crate::domain::ThemeMode;

/// Global stylesheet, injected into the document head by the desktop entry point.
pub const STYLES: &str = include_str!("styles.css");

/// Window and page background of a theme as RGBA (`--window-bg` in the stylesheet), which shows
/// behind the sidebar and around the main box.
///
/// Used before the first paint so that the window opens in the right color without a flash.
pub fn window_background(mode: ThemeMode) -> (u8, u8, u8, u8) {
	match mode {
		ThemeMode::Light => (242, 242, 247, 255),
		ThemeMode::Dark => (18, 18, 20, 255),
	}
}

/// Extra stylesheet that paints the page background of `mode` until the app has rendered.
pub fn initial_page_style(mode: ThemeMode) -> String {
	let (r, g, b, _) = window_background(mode);
	format!(
		"html, body {{ background: rgb({r}, {g}, {b}); color-scheme: {}; }}",
		mode.as_str()
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn initial_page_style_matches_the_theme_background() {
		assert_eq!(window_background(ThemeMode::Light), (242, 242, 247, 255));
		assert!(initial_page_style(ThemeMode::Dark).contains("rgb(18, 18, 20)"));
		assert!(initial_page_style(ThemeMode::Dark).contains("color-scheme: dark"));
		assert!(initial_page_style(ThemeMode::Light).contains("rgb(242, 242, 247)"));
	}

	#[test]
	fn window_background_is_the_window_color_of_the_stylesheet() {
		for mode in [ThemeMode::Light, ThemeMode::Dark] {
			let (r, g, b, _) = window_background(mode);
			let token = format!("--window-bg: #{r:02x}{g:02x}{b:02x};");
			assert!(STYLES.contains(&token), "{token} is missing from the stylesheet");
		}
	}
}
