//! Desktop entry point of Mulphine.

// Hide the console window of release builds on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::Path;

use dioxus::desktop::tao::window::Theme;
use dioxus::desktop::{Config, LogicalSize, WindowBuilder};
use mulphine::domain::{ThemeMode, now_epoch_secs};
use mulphine::storage::{StoragePaths, load_theme_from};
use mulphine::ui::{STYLES, TITLEBAR_HEIGHT, initial_page_style, window_background};

fn main() {
	install_crash_log();

	// Only the theme is read here; the library is loaded by the app itself.
	let theme = StoragePaths::default_location()
		.and_then(|paths| load_theme_from(&paths.state_file))
		.unwrap_or_default();
	let background = window_background(theme);
	let native_theme = match theme {
		ThemeMode::Light => Theme::Light,
		ThemeMode::Dark => Theme::Dark,
	};

	// The page draws the title bar itself, so it is added to the size of the content.
	let window = WindowBuilder::new()
		.with_title("Mulphine")
		.with_inner_size(LogicalSize::new(1240.0, 800.0 + TITLEBAR_HEIGHT))
		.with_min_inner_size(LogicalSize::new(920.0, 620.0 + TITLEBAR_HEIGHT))
		.with_theme(Some(native_theme))
		.with_background_color(background);
	let window = without_native_title_bar(window);

	let config = Config::new()
		.with_window(window)
		.with_menu(None)
		.with_background_color(background)
		// On Windows the native file drop handler swallows HTML drag and drop, which the
		// playlist and queue reordering rely on.
		.with_disable_drag_drop_handler(true)
		.with_disable_context_menu(!cfg!(debug_assertions))
		.with_custom_head(format!(
			"<style>{STYLES}</style><style>{}</style>",
			initial_page_style(theme)
		));

	dioxus::LaunchBuilder::new().with_cfg(config).launch(mulphine::ui::App);
}

/// Leaves the title bar to the page, which runs up to the top edge of the window.
///
/// macOS keeps its window buttons, over a transparent title bar.
#[cfg(target_os = "macos")]
fn without_native_title_bar(window: WindowBuilder) -> WindowBuilder {
	use dioxus::desktop::tao::platform::macos::WindowBuilderExtMacOS;

	window
		.with_titlebar_transparent(true)
		.with_title_hidden(true)
		.with_fullsize_content_view(true)
}

/// Leaves the title bar to the page, which runs up to the top edge of the window.
///
/// The window has no frame at all; the page adds the window buttons and resize handles.
#[cfg(not(target_os = "macos"))]
fn without_native_title_bar(window: WindowBuilder) -> WindowBuilder {
	window.with_decorations(false)
}

/// Appends every panic to the crash log, then runs the default hook.
///
/// Release builds on Windows have no console, so without the log a crash leaves no trace.
fn install_crash_log() {
	let Some(path) = StoragePaths::default_crash_log() else {
		return;
	};
	let default_hook = std::panic::take_hook();
	std::panic::set_hook(Box::new(move |info| {
		write_crash_entry(&path, info);
		default_hook(info);
	}));
}

fn write_crash_entry(path: &Path, info: &PanicHookInfo<'_>) {
	if let Some(parent) = path.parent() {
		let _ = fs::create_dir_all(parent);
	}
	let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
		return;
	};
	let thread = std::thread::current();
	let backtrace = std::backtrace::Backtrace::force_capture();
	// Writing the log must never panic inside the panic hook, so errors are ignored.
	let _ = writeln!(
		file,
		"[{}] Mulphine {} panicked on thread '{}': {info}\n{backtrace}\n",
		now_epoch_secs(),
		env!("CARGO_PKG_VERSION"),
		thread.name().unwrap_or("<unnamed>"),
	);
}
