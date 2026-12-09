//! Desktop entry point of Mulphine.

// Hide the console window of release builds on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use dioxus::desktop::{Config, LogicalSize, WindowBuilder};

fn main() {
	let window = WindowBuilder::new()
		.with_title("Mulphine")
		.with_inner_size(LogicalSize::new(1240.0, 800.0))
		.with_min_inner_size(LogicalSize::new(920.0, 620.0));

	let config = Config::new()
		.with_window(window)
		.with_menu(None)
		// On Windows the native file drop handler swallows HTML drag and drop, which the
		// playlist and queue reordering rely on.
		.with_disable_drag_drop_handler(true)
		.with_disable_context_menu(!cfg!(debug_assertions))
		.with_custom_head(format!("<style>{}</style>", mulphine::ui::STYLES));

	dioxus::LaunchBuilder::new().with_cfg(config).launch(mulphine::ui::App);
}
