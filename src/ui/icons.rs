//! Inline SVG icons in the spirit of SF Symbols.
//!
//! Every icon is drawn on a 24×24 grid and uses `currentColor`, so it follows the text color of
//! its container. Size is controlled with CSS through the `icon` class. The window buttons of
//! Windows and Linux are the exception: like the native ones, they are hairlines on a 10×10 grid.

use dioxus::prelude::*;

/// Shared `<svg>` wrapper. Outline icons use a round 1.8px stroke; filled icons use the fill.
#[component]
fn Svg(children: Element, #[props(default = false)] filled: bool) -> Element {
	rsx! {
		svg {
			class: "icon",
			view_box: "0 0 24 24",
			fill: if filled { "currentColor" } else { "none" },
			stroke: if filled { "none" } else { "currentColor" },
			stroke_width: "1.8",
			stroke_linecap: "round",
			stroke_linejoin: "round",
			"aria-hidden": "true",
			"focusable": "false",
			{children}
		}
	}
}

/// `<svg>` wrapper of the window buttons: 1px lines on a 10×10 grid, sharp when drawn at 10px.
#[component]
fn WindowButtonSvg(children: Element) -> Element {
	rsx! {
		svg {
			class: "icon",
			view_box: "0 0 10 10",
			fill: "none",
			stroke: "currentColor",
			stroke_width: "1",
			"aria-hidden": "true",
			"focusable": "false",
			{children}
		}
	}
}

pub fn play() -> Element {
	rsx! {
		Svg { filled: true,
			path { d: "M7.5 4.9v14.2a1.1 1.1 0 0 0 1.67.94l11.36-7.1a1.1 1.1 0 0 0 0-1.88L9.17 3.96A1.1 1.1 0 0 0 7.5 4.9Z" }
		}
	}
}

pub fn pause() -> Element {
	rsx! {
		Svg { filled: true,
			rect { x: "6", y: "4.5", width: "4.2", height: "15", rx: "1.2" }
			rect { x: "13.8", y: "4.5", width: "4.2", height: "15", rx: "1.2" }
		}
	}
}

pub fn prev() -> Element {
	rsx! {
		Svg { filled: true,
			path { d: "M11.2 6.3v11.4a.9.9 0 0 1-1.38.76L1.9 13.45a1.7 1.7 0 0 1 0-2.9l7.92-5.01a.9.9 0 0 1 1.38.76Z" }
			path { d: "M21.6 6.3v11.4a.9.9 0 0 1-1.38.76l-7.92-5.01a1.7 1.7 0 0 1 0-2.9l7.92-5.01a.9.9 0 0 1 1.38.76Z" }
		}
	}
}

pub fn next() -> Element {
	rsx! {
		Svg { filled: true,
			path { d: "M2.4 6.3v11.4a.9.9 0 0 0 1.38.76l7.92-5.01a1.7 1.7 0 0 0 0-2.9L3.78 5.54A.9.9 0 0 0 2.4 6.3Z" }
			path { d: "M12.8 6.3v11.4a.9.9 0 0 0 1.38.76l7.92-5.01a1.7 1.7 0 0 0 0-2.9l-7.92-5.01a.9.9 0 0 0-1.38.76Z" }
		}
	}
}

pub fn shuffle() -> Element {
	rsx! {
		Svg {
			path { d: "M3 7h3.2c1.6 0 3.1.8 4 2.1l3.6 5.8c.9 1.3 2.4 2.1 4 2.1H21" }
			path { d: "M3 17h3.2c1.6 0 3.1-.8 4-2.1l.5-.8" }
			path { d: "M13.3 9.9l.5-.8c.9-1.3 2.4-2.1 4-2.1H21" }
			path { d: "M18.5 4.5 21 7l-2.5 2.5" }
			path { d: "M18.5 14.5 21 17l-2.5 2.5" }
		}
	}
}

pub fn repeat() -> Element {
	rsx! {
		Svg {
			path { d: "M4 11.5V10a3 3 0 0 1 3-3h13" }
			path { d: "M17 4l3 3-3 3" }
			path { d: "M20 12.5V14a3 3 0 0 1-3 3H4" }
			path { d: "M7 20l-3-3 3-3" }
		}
	}
}

pub fn repeat_one() -> Element {
	rsx! {
		Svg {
			path { d: "M4 11.5V10a3 3 0 0 1 3-3h13" }
			path { d: "M17 4l3 3-3 3" }
			path { d: "M20 12.5V14a3 3 0 0 1-3 3H4" }
			path { d: "M7 20l-3-3 3-3" }
			path { d: "M11.2 10.6 12.6 9.8v4.6", stroke_width: "1.6" }
		}
	}
}

pub fn volume_high() -> Element {
	rsx! {
		Svg {
			path {
				d: "M4 9.5h2.8L11 6v12l-4.2-3.5H4a.9.9 0 0 1-.9-.9v-3.2a.9.9 0 0 1 .9-.9Z",
				fill: "currentColor",
			}
			path { d: "M14.5 9.2a4 4 0 0 1 0 5.6" }
			path { d: "M17.3 6.6a7.6 7.6 0 0 1 0 10.8" }
		}
	}
}

pub fn volume_low() -> Element {
	rsx! {
		Svg {
			path {
				d: "M4 9.5h2.8L11 6v12l-4.2-3.5H4a.9.9 0 0 1-.9-.9v-3.2a.9.9 0 0 1 .9-.9Z",
				fill: "currentColor",
			}
			path { d: "M14.5 9.2a4 4 0 0 1 0 5.6" }
		}
	}
}

pub fn volume_mute() -> Element {
	rsx! {
		Svg {
			path {
				d: "M4 9.5h2.8L11 6v12l-4.2-3.5H4a.9.9 0 0 1-.9-.9v-3.2a.9.9 0 0 1 .9-.9Z",
				fill: "currentColor",
			}
			path { d: "M15 9.5l5 5" }
			path { d: "M20 9.5l-5 5" }
		}
	}
}

pub fn queue() -> Element {
	rsx! {
		Svg {
			path { d: "M4 6h11" }
			path { d: "M4 11h11" }
			path { d: "M4 16h6" }
			path { d: "M14 14.2v5.6l5-2.8-5-2.8Z", fill: "currentColor" }
		}
	}
}

/// "Play Next": insert right after the current track.
pub fn play_next() -> Element {
	rsx! {
		Svg {
			path { d: "M10 6h10" }
			path { d: "M10 12h10" }
			path { d: "M10 18h10" }
			path { d: "M3.5 3.8v4.4L7.4 6 3.5 3.8Z", fill: "currentColor" }
		}
	}
}

/// "Add to Queue": append at the end.
pub fn play_last() -> Element {
	rsx! {
		Svg {
			path { d: "M10 6h10" }
			path { d: "M10 12h10" }
			path { d: "M10 18h10" }
			path { d: "M3.5 15.8v4.4L7.4 18l-3.9-2.2Z", fill: "currentColor" }
		}
	}
}

pub fn playlist() -> Element {
	rsx! {
		Svg {
			path { d: "M4 6.5h10" }
			path { d: "M4 11h10" }
			path { d: "M4 15.5h6" }
			path { d: "M18 16.6V6.2l3 .9" }
			circle { cx: "16.2", cy: "16.8", r: "1.9" }
		}
	}
}

pub fn music_note() -> Element {
	rsx! {
		Svg {
			path { d: "M9 17.5V6.6a1 1 0 0 1 .77-.97l8.5-2.05a1 1 0 0 1 1.23.97V15" }
			path { d: "M9 9.2l10.5-2.5" }
			circle { cx: "6.6", cy: "17.6", r: "2.4" }
			circle { cx: "17.1", cy: "15.1", r: "2.4" }
		}
	}
}

pub fn album() -> Element {
	rsx! {
		Svg {
			rect { x: "3.5", y: "3.5", width: "17", height: "17", rx: "3" }
			circle { cx: "12", cy: "12", r: "4.2" }
			circle { cx: "12", cy: "12", r: "1", fill: "currentColor" }
		}
	}
}

pub fn artist() -> Element {
	rsx! {
		Svg {
			path { d: "M12 3.8a4 4 0 0 1 4 4V9a4 4 0 0 1-8 0V7.8a4 4 0 0 1 4-4Z" }
			path { d: "M5 20.2c.8-3.3 3.6-5.4 7-5.4s6.2 2.1 7 5.4" }
		}
	}
}

pub fn search() -> Element {
	rsx! {
		Svg {
			circle { cx: "10.8", cy: "10.8", r: "6.3" }
			path { d: "M15.5 15.5 20 20" }
		}
	}
}

pub fn plus() -> Element {
	rsx! {
		Svg {
			path { d: "M12 5v14" }
			path { d: "M5 12h14" }
		}
	}
}

pub fn trash() -> Element {
	rsx! {
		Svg {
			path { d: "M4.5 7h15" }
			path { d: "M9.5 7V5.2a1 1 0 0 1 1-1h3a1 1 0 0 1 1 1V7" }
			path { d: "M6.5 7l.9 12.1a1.6 1.6 0 0 0 1.6 1.5h6a1.6 1.6 0 0 0 1.6-1.5L17.5 7" }
			path { d: "M10.2 10.8v6" }
			path { d: "M13.8 10.8v6" }
		}
	}
}

pub fn edit() -> Element {
	rsx! {
		Svg {
			path { d: "M15.6 4.6a2 2 0 0 1 2.83 0l1 1a2 2 0 0 1 0 2.83L9.4 18.47 5 19.5l1.03-4.4L15.6 4.6Z" }
			path { d: "M13.8 6.4l3.8 3.8" }
		}
	}
}

pub fn sun() -> Element {
	rsx! {
		Svg {
			circle { cx: "12", cy: "12", r: "3.8" }
			path { d: "M12 2.8v1.8" }
			path { d: "M12 19.4v1.8" }
			path { d: "M2.8 12h1.8" }
			path { d: "M19.4 12h1.8" }
			path { d: "M5.5 5.5l1.3 1.3" }
			path { d: "M17.2 17.2l1.3 1.3" }
			path { d: "M5.5 18.5l1.3-1.3" }
			path { d: "M17.2 6.8l1.3-1.3" }
		}
	}
}

pub fn moon() -> Element {
	rsx! {
		Svg {
			path { d: "M19.6 14.6A8 8 0 0 1 9.4 4.4a8 8 0 1 0 10.2 10.2Z" }
		}
	}
}

pub fn expand() -> Element {
	rsx! {
		Svg {
			path { d: "M14 4h6v6" }
			path { d: "M20 4l-6.5 6.5" }
			path { d: "M10 20H4v-6" }
			path { d: "M4 20l6.5-6.5" }
		}
	}
}

pub fn chevron_down() -> Element {
	rsx! {
		Svg {
			path { d: "M6 9.5l6 6 6-6" }
		}
	}
}

pub fn chevron_left() -> Element {
	rsx! {
		Svg {
			path { d: "M14.5 6l-6 6 6 6" }
		}
	}
}

pub fn close() -> Element {
	rsx! {
		Svg {
			path { d: "M6.5 6.5l11 11" }
			path { d: "M17.5 6.5l-11 11" }
		}
	}
}

/// Exclamation mark, used for error notifications.
pub fn alert_circle() -> Element {
	rsx! {
		Svg {
			path { d: "M12 6.5v7" }
			path { d: "M12 17.3v.2" }
		}
	}
}

pub fn check() -> Element {
	rsx! {
		Svg {
			path { d: "M5 12.5l4.5 4.5L19 7.5" }
		}
	}
}

pub fn grip() -> Element {
	rsx! {
		Svg { filled: true,
			circle { cx: "9", cy: "6.5", r: "1.4" }
			circle { cx: "15", cy: "6.5", r: "1.4" }
			circle { cx: "9", cy: "12", r: "1.4" }
			circle { cx: "15", cy: "12", r: "1.4" }
			circle { cx: "9", cy: "17.5", r: "1.4" }
			circle { cx: "15", cy: "17.5", r: "1.4" }
		}
	}
}

pub fn folder() -> Element {
	rsx! {
		Svg {
			path { d: "M3.5 7.2a1.7 1.7 0 0 1 1.7-1.7h4.1l2 2.2h7.5a1.7 1.7 0 0 1 1.7 1.7v8.4a1.7 1.7 0 0 1-1.7 1.7H5.2a1.7 1.7 0 0 1-1.7-1.7V7.2Z" }
			path { d: "M3.5 10h17" }
		}
	}
}

pub fn file_audio() -> Element {
	rsx! {
		Svg {
			path { d: "M14 3.5H7.2a1.7 1.7 0 0 0-1.7 1.7v13.6a1.7 1.7 0 0 0 1.7 1.7h9.6a1.7 1.7 0 0 0 1.7-1.7V8l-4.5-4.5Z" }
			path { d: "M14 3.5V8h4.5" }
			path { d: "M11 16.6v-5l3.5-.9" }
			circle { cx: "9.7", cy: "16.7", r: "1.3" }
		}
	}
}

pub fn more_horiz() -> Element {
	rsx! {
		Svg { filled: true,
			circle { cx: "5.5", cy: "12", r: "1.7" }
			circle { cx: "12", cy: "12", r: "1.7" }
			circle { cx: "18.5", cy: "12", r: "1.7" }
		}
	}
}

pub fn arrow_up() -> Element {
	rsx! {
		Svg {
			path { d: "M12 19V5.5" }
			path { d: "M6.5 11 12 5.5l5.5 5.5" }
		}
	}
}

pub fn arrow_down() -> Element {
	rsx! {
		Svg {
			path { d: "M12 5v13.5" }
			path { d: "M6.5 13 12 18.5l5.5-5.5" }
		}
	}
}

pub fn clock() -> Element {
	rsx! {
		Svg {
			circle { cx: "12", cy: "12", r: "8.2" }
			path { d: "M12 7.5V12l3 2" }
		}
	}
}

/// Streaming from SoundCloud.
pub fn cloud() -> Element {
	rsx! {
		Svg {
			path { d: "M7 18.5h10.25a4.25 4.25 0 0 0 .6-8.46A6 6 0 0 0 6.3 10.6 4 4 0 0 0 7 18.5Z" }
		}
	}
}

/// A video: a screen with a play mark.
pub fn video() -> Element {
	rsx! {
		Svg {
			rect { x: "3", y: "5.5", width: "18", height: "13", rx: "3.5" }
			path { d: "M10.4 9.6v4.8l4.2-2.4-4.2-2.4Z" }
		}
	}
}

/// Placeholder used where a track or album has no artwork.
pub fn disc() -> Element {
	rsx! {
		Svg {
			circle { cx: "12", cy: "12", r: "8.6" }
			circle { cx: "12", cy: "12", r: "2.6" }
			path { d: "M12 5.6a6.4 6.4 0 0 1 6.4 6.4", stroke_width: "1.2", opacity: "0.6" }
		}
	}
}

pub fn window_minimize() -> Element {
	rsx! {
		WindowButtonSvg {
			path { d: "M0 5.5h10" }
		}
	}
}

pub fn window_maximize() -> Element {
	rsx! {
		WindowButtonSvg {
			rect { x: "0.5", y: "0.5", width: "9", height: "9", rx: "1" }
		}
	}
}

/// Two overlapping windows, shown in place of [`window_maximize`] while the window is maximized.
pub fn window_restore() -> Element {
	rsx! {
		WindowButtonSvg {
			rect { x: "0.5", y: "2.5", width: "7", height: "7", rx: "1" }
			path { d: "M2.5 2.5v-1a1 1 0 0 1 1-1h5a1 1 0 0 1 1 1v5a1 1 0 0 1-1 1h-1" }
		}
	}
}

pub fn window_close() -> Element {
	rsx! {
		WindowButtonSvg {
			path { d: "M0.5 0.5l9 9M9.5 0.5l-9 9" }
		}
	}
}
