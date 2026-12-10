//! Renders only the rows of a long list that are near the screen.
//!
//! Building every row made a page with a large library take hundreds of milliseconds to appear.
//! The rows of a list have a fixed height, so the list keeps its full height with padding in place
//! of the rows it leaves out, and the scroll bar and scroll position behave as if every row were
//! there. A small script watches the list's scroll container and asks for a new window of rows
//! once the rendered ones no longer cover the visible ones with some margin.

use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};

use dioxus::core::Task;
use dioxus::document::Eval;
use dioxus::prelude::*;

/// Rows rendered before the list has been measured, enough to fill a tall window.
const INITIAL_ROWS: usize = 40;
/// Rows rendered beyond each edge of the visible ones.
const OVERSCAN_ROWS: usize = 24;
/// A new window is requested once fewer rows than this remain rendered beyond an edge of the
/// visible ones.
const MARGIN_ROWS: usize = 8;

/// Reports `[start, end]`, the rows the list should render, whenever the rendered rows stop
/// covering the visible ones with a margin. Ends on any message from Rust, or once the list has
/// left the document, so its channel is released. `ID`, `PITCH`, `OVERSCAN`, and `MARGIN` are
/// declared in front of it.
const TRACKING_SCRIPT: &str = r#"
const list = document.getElementById(ID);
const scroller = list && list.closest(".scroll");
if (!scroller) return;
let requested = null;
let frame = 0;
let finish;
const finished = new Promise((resolve) => { finish = resolve; });
const measure = () => {
	frame = 0;
	if (!list.isConnected) {
		finish();
		return;
	}
	const count = Number(list.dataset.count) || 0;
	const top = scroller.getBoundingClientRect().top - list.getBoundingClientRect().top;
	const first = Math.floor(top / PITCH);
	const last = Math.ceil((top + scroller.clientHeight) / PITCH);
	const clamp = (row) => Math.min(Math.max(row, 0), count);
	const need = [clamp(first - MARGIN), clamp(last + MARGIN)];
	const covers = (rows) => rows !== null && rows[0] <= need[0] && need[1] <= rows[1];
	const rendered = [Number(list.dataset.start), Number(list.dataset.end)];
	if (need[0] >= need[1] || covers(rendered) || covers(requested)) return;
	requested = [clamp(first - OVERSCAN), clamp(last + OVERSCAN)];
	dioxus.send(requested);
};
const schedule = () => {
	if (frame === 0) frame = requestAnimationFrame(measure);
};
const observer = new ResizeObserver(schedule);
observer.observe(scroller);
for (const child of scroller.children) observer.observe(child);
observer.observe(list);
scroller.addEventListener("scroll", schedule, { passive: true });
measure();
await Promise.race([dioxus.recv(), finished]);
cancelAnimationFrame(frame);
observer.disconnect();
scroller.removeEventListener("scroll", schedule);
"#;

/// Which rows of a list to render.
///
/// Created by [`use_virtual_rows`] in the component that renders the rows, and handed to the
/// [`VirtualRowGroup`] that holds them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VirtualRows {
	/// Number in the DOM id of the rows' container.
	id: usize,
	/// Distance in pixels from the top of one row to the top of the next.
	pitch: f64,
	/// Rows last requested by the tracking script.
	window: Signal<Range<usize>>,
}

/// Creates the row window of a list whose rows are `pitch` pixels apart.
pub fn use_virtual_rows(pitch: f64) -> VirtualRows {
	use_hook(|| {
		static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
		VirtualRows {
			id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
			pitch,
			window: Signal::new(0..INITIAL_ROWS),
		}
	})
}

impl VirtualRows {
	/// Rows to render of a list of `len` rows, always including `pinned`. Subscribes the caller.
	pub fn range(&self, len: usize, pinned: Option<usize>) -> Range<usize> {
		rows_to_render(&self.window.read(), len, pinned)
	}

	fn element_id(&self) -> String {
		format!("virtual-rows-{}", self.id)
	}
}

/// The rows to render for a requested `window` of a list of `len` rows.
///
/// A window that reaches past the end of the list, as it does for a moment after the list got
/// shorter, is moved back to end with the list, the way the scroll position is clamped. The
/// `pinned` row is always included, so that a dragged row stays in the document until the drag
/// ends.
fn rows_to_render(window: &Range<usize>, len: usize, pinned: Option<usize>) -> Range<usize> {
	let mut end = window.end.min(len);
	let mut start = window.start.min(end.saturating_sub(window.len()));
	if let Some(row) = pinned.filter(|&row| row < len) {
		start = start.min(row);
		end = end.max(row + 1);
	}
	start..end
}

/// The tracking script of the container with DOM id `id`.
fn tracking_script(id: &str, pitch: f64) -> String {
	format!(
		"const ID = \"{id}\", PITCH = {pitch}, OVERSCAN = {OVERSCAN_ROWS}, MARGIN = {MARGIN_ROWS};{TRACKING_SCRIPT}"
	)
}

/// A running tracking script and the task applying what it reports.
struct Tracker {
	script: Eval,
	task: Task,
}

/// Starts tracking which rows of `rows` are visible. Call once its container is in the document.
fn track(rows: VirtualRows) -> Tracker {
	let mut script = document::eval(&tracking_script(&rows.element_id(), rows.pitch));
	let mut window = rows.window;
	let task = spawn(async move {
		while let Ok([start, end]) = script.recv::<[usize; 2]>().await {
			if *window.peek() != (start..end) {
				window.set(start..end);
			}
		}
	});
	Tracker { script, task }
}

/// Stops the tracking of `tracker`, if any.
fn stop(mut tracker: CopyValue<Option<Tracker>>) {
	if let Some(Tracker { script, task }) = tracker.take() {
		task.cancel();
		// Any message ends the script. It may have ended already, which is fine.
		let _ = script.send(());
	}
}

/// Container of the rendered rows of a list, with padding standing in for the rows above and
/// below them.
///
/// `children` must be the rows in `range`, as returned by [`VirtualRows::range`], each exactly
/// the pitch of `rows` tall, so that the padding keeps every row where it would be.
#[component]
pub fn VirtualRowGroup(
	rows: VirtualRows,
	len: usize,
	range: Range<usize>,
	class: &'static str,
	role: Option<&'static str>,
	children: Element,
) -> Element {
	let tracker = use_hook(|| CopyValue::new(None::<Tracker>));
	use_drop(move || stop(tracker));
	let top = range.start as f64 * rows.pitch;
	let bottom = len.saturating_sub(range.end) as f64 * rows.pitch;
	rsx! {
		div {
			id: rows.element_id(),
			class,
			role,
			style: "padding-top: {top}px; padding-bottom: {bottom}px;",
			"data-count": len,
			"data-start": range.start,
			"data-end": range.end,
			onmounted: move |_| {
				stop(tracker);
				let mut tracker = tracker;
				tracker.set(Some(track(rows)));
			},
			{children}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn renders_the_requested_rows_that_exist() {
		assert_eq!(rows_to_render(&(0..40), 1000, None), 0..40);
		assert_eq!(rows_to_render(&(500..560), 1000, None), 500..560);
		assert_eq!(rows_to_render(&(0..40), 10, None), 0..10);
		assert_eq!(rows_to_render(&(0..40), 0, None), 0..0);
	}

	#[test]
	fn a_window_past_the_end_moves_back_to_the_last_rows() {
		assert_eq!(rows_to_render(&(500..560), 530, None), 470..530);
		assert_eq!(rows_to_render(&(1000..1060), 10, None), 0..10);
		assert_eq!(rows_to_render(&(1000..1060), 0, None), 0..0);
	}

	#[test]
	fn the_pinned_row_is_always_rendered() {
		assert_eq!(rows_to_render(&(500..560), 1000, Some(3)), 3..560);
		assert_eq!(rows_to_render(&(500..560), 1000, Some(900)), 500..901);
		assert_eq!(rows_to_render(&(500..560), 1000, Some(520)), 500..560);
		assert_eq!(
			rows_to_render(&(0..40), 10, Some(12)),
			0..10,
			"a row past the end is ignored"
		);
	}

	#[test]
	fn the_script_knows_its_list_and_row_pitch() {
		let script = tracking_script("virtual-rows-7", 52.0);
		let declarations =
			format!("const ID = \"virtual-rows-7\", PITCH = 52, OVERSCAN = {OVERSCAN_ROWS}, MARGIN = {MARGIN_ROWS};\n");
		assert!(script.starts_with(&declarations), "{script}");
		assert!(tracking_script("virtual-rows-7", 46.5).contains("PITCH = 46.5,"));
	}
}
