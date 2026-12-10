//! Title bar drawn by the app in place of the native one.
//!
//! The sidebar and the pages run up to the top edge of the window. A transparent strip of
//! [`TITLEBAR_HEIGHT`] above every layer moves the window when dragged and maximizes or restores
//! it on a double click. macOS keeps its native window buttons, which float over the strip. On
//! Windows and Linux the window has no frame at all, so the app adds minimize, maximize, and close
//! buttons, and handles along the window edges that resize it.

use dioxus::desktop::tao::event::{Event, WindowEvent};
use dioxus::desktop::tao::window::ResizeDirection;
use dioxus::desktop::{DesktopContext, use_window, use_wry_event_handler};
use dioxus::prelude::*;

use super::app::use_ctx;
use super::icons;

/// Height of the title bar in logical pixels.
///
/// On macOS it matches the native title bar, so the window buttons stay centered in it; elsewhere
/// it is the height of the window buttons drawn by the app.
pub const TITLEBAR_HEIGHT: f64 = if cfg!(target_os = "macos") { 28.0 } else { 32.0 };

/// Whether the app draws the window buttons and resize handles, because the window has no frame.
const FRAMELESS: bool = !cfg!(target_os = "macos");

/// Resize handles along the window edges, by their `data-resize` name.
const RESIZE_HANDLES: [(&str, ResizeDirection); 8] = [
	("n", ResizeDirection::North),
	("ne", ResizeDirection::NorthEast),
	("e", ResizeDirection::East),
	("se", ResizeDirection::SouthEast),
	("s", ResizeDirection::South),
	("sw", ResizeDirection::SouthWest),
	("w", ResizeDirection::West),
	("nw", ResizeDirection::NorthWest),
];

/// Forwards presses on the title bar and the resize handles to the window.
///
/// The webview receives every mouse press, including the ones meant for the window:
/// - A press on the title bar moves the window; the second press of a double click maximizes or
///   restores it instead.
/// - A press on a resize handle resizes the window from that edge or corner.
/// - A press on a window button keeps the focus where it is, as on a native one.
const WINDOW_SCRIPT: &str = r#"
document.addEventListener("mousedown", (event) => {
	const target = event.target;
	if (event.button !== 0 || !(target instanceof Element)) return;
	const handle = target.closest("[data-resize]");
	if (handle) {
		event.preventDefault();
		dioxus.send("resize-" + handle.dataset.resize);
	} else if (target.closest(".titlebar")) {
		event.preventDefault();
		if (event.detail === 1) dioxus.send("drag");
		else if (event.detail === 2) dioxus.send("toggle-maximized");
	} else if (target.closest(".window-controls")) {
		event.preventDefault();
	}
});
"#;

/// A window action requested by [`WINDOW_SCRIPT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowCommand {
	/// Moves the window with the mouse until the button is released.
	Drag,
	/// Maximizes the window, or restores it when it is maximized.
	ToggleMaximized,
	/// Resizes the window from an edge or corner until the button is released.
	Resize(ResizeDirection),
}

impl WindowCommand {
	fn parse(message: &str) -> Option<Self> {
		match message {
			"drag" => Some(Self::Drag),
			"toggle-maximized" => Some(Self::ToggleMaximized),
			_ => {
				let name = message.strip_prefix("resize-")?;
				RESIZE_HANDLES
					.iter()
					.find(|(handle, _)| *handle == name)
					.map(|&(_, direction)| Self::Resize(direction))
			}
		}
	}
}

/// Installs [`WINDOW_SCRIPT`] and carries out the window actions it requests.
async fn run_window_commands(window: DesktopContext) {
	let mut eval = document::eval(WINDOW_SCRIPT);
	while let Ok(message) = eval.recv::<String>().await {
		match WindowCommand::parse(&message) {
			Some(WindowCommand::Drag) => window.drag(),
			// A full-screen window keeps its size.
			Some(WindowCommand::ToggleMaximized) if window.fullscreen().is_none() => window.toggle_maximized(),
			// Fails only where the window keeps its native frame, which shows no handles.
			Some(WindowCommand::Resize(direction)) => {
				let _ = window.drag_resize_window(direction);
			}
			_ => {}
		}
	}
}

/// The title bar strip, plus the window buttons and resize handles of a frameless window.
#[component]
pub fn TitleBar() -> Element {
	let window = use_window();
	use_hook(move || spawn(run_window_commands(window)));
	rsx! {
		div { class: "titlebar", "aria-hidden": "true" }
		if FRAMELESS {
			WindowControls {}
		}
	}
}

/// Minimize, maximize / restore, and close buttons, and the resize handles, which only a window
/// that is not maximized has.
#[component]
fn WindowControls() -> Element {
	let ctx = use_ctx();
	let window = use_window();
	let mut maximized = use_signal({
		let window = window.clone();
		move || window.is_maximized()
	});
	// The window is also maximized by the OS (snapping, keyboard shortcuts), so the state is read
	// back after every resize.
	use_wry_event_handler({
		let window = window.clone();
		move |event, _| {
			if let Event::WindowEvent {
				event: WindowEvent::Resized(_),
				..
			} = event
			{
				let now = window.is_maximized();
				if *maximized.peek() != now {
					maximized.set(now);
				}
			}
		}
	});
	let is_maximized = maximized();
	let maximize_label = if is_maximized { "元に戻す" } else { "最大化" };

	rsx! {
		div { class: "window-controls",
			button {
				class: "window-control",
				tabindex: "-1",
				title: "最小化",
				"aria-label": "最小化",
				onclick: {
					let window = window.clone();
					move |_| window.set_minimized(true)
				},
				{icons::window_minimize()}
			}
			button {
				class: "window-control",
				tabindex: "-1",
				title: maximize_label,
				"aria-label": maximize_label,
				onclick: {
					let window = window.clone();
					move |_| window.toggle_maximized()
				},
				if is_maximized {
					{icons::window_restore()}
				} else {
					{icons::window_maximize()}
				}
			}
			button {
				class: "window-control close",
				tabindex: "-1",
				title: "閉じる",
				"aria-label": "閉じる",
				onclick: {
					let window = window.clone();
					move |_| {
						// Unlike the native close button, this one sends no close request, which
						// is where the app saves before the window goes away.
						ctx.save_before_close();
						window.close();
					}
				},
				{icons::window_close()}
			}
		}
		if !is_maximized {
			div { class: "window-resize", "aria-hidden": "true",
				for (name , _) in RESIZE_HANDLES {
					div { key: "{name}", "data-resize": name }
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn window_commands_are_parsed_from_script_messages() {
		assert_eq!(WindowCommand::parse("drag"), Some(WindowCommand::Drag));
		assert_eq!(
			WindowCommand::parse("toggle-maximized"),
			Some(WindowCommand::ToggleMaximized)
		);
		assert_eq!(
			WindowCommand::parse("resize-n"),
			Some(WindowCommand::Resize(ResizeDirection::North))
		);
		assert_eq!(
			WindowCommand::parse("resize-sw"),
			Some(WindowCommand::Resize(ResizeDirection::SouthWest))
		);
		assert_eq!(WindowCommand::parse("resize-"), None);
		assert_eq!(WindowCommand::parse("resize-up"), None);
		assert_eq!(WindowCommand::parse("close"), None);
	}

	#[test]
	fn every_resize_handle_has_its_own_name_and_direction() {
		for (i, &(name, direction)) in RESIZE_HANDLES.iter().enumerate() {
			assert_eq!(
				WindowCommand::parse(&format!("resize-{name}")),
				Some(WindowCommand::Resize(direction))
			);
			for &(other_name, other_direction) in &RESIZE_HANDLES[i + 1..] {
				assert_ne!(name, other_name);
				assert_ne!(direction, other_direction);
			}
		}
	}
}
