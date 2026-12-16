//! What the downloads of streamed tracks share: their cache folders, and downloading the parts of
//! a track a few at a time while writing them in order.
//!
//! A download is written to a partial file ([`part_path`]) that is renamed once complete, so a
//! cached file is always whole. Each cache keeps the most recently played tracks up to its size
//! limit ([`evict`]).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// Parts downloaded at the same time.
pub(super) const PARALLEL_PARTS: usize = 8;
/// Most parts downloaded ahead of the one being written, which bounds the memory in use.
pub(super) const PARTS_AHEAD: usize = 16;
/// Partial downloads older than this are left over from a crash and deleted.
const STALE_PART_AGE: Duration = Duration::from_secs(60 * 60);
/// Extension of downloads that are not finished yet.
const PART_EXTENSION: &str = "part";
/// Error of a download stopped by its caller.
pub(super) const CANCELLED: &str = "曲のダウンロードを中止しました";

/// Keeps partial file names unique within the process.
static PART_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A fresh partial file in `dir` for the download of `name`, unique among the downloads of every
/// process.
pub(super) fn part_path(dir: &Path, name: &str) -> PathBuf {
	let sequence = PART_SEQUENCE.fetch_add(1, Ordering::Relaxed);
	dir.join(format!("{name}-{}-{sequence}.{PART_EXTENSION}", std::process::id()))
}

/// Renames the complete download `part` to `path`, or deletes `part` when `written` failed.
pub(super) fn complete(part: &Path, path: &Path, written: Result<(), String>) -> Result<(), String> {
	let result = written.and_then(|()| fs::rename(part, path).map_err(|err| cache_error(&err)));
	if result.is_err() {
		let _ = fs::remove_file(part);
	}
	result
}

/// Marks the cached `path` as played now, so that [`evict`] keeps it longest.
pub(super) fn touch(path: &Path) {
	if let Ok(file) = File::options().write(true).open(path) {
		let _ = file.set_modified(SystemTime::now());
	}
}

/// Message for the user about a cache folder that cannot be written.
pub(super) fn cache_error(err: &io::Error) -> String {
	format!("ダウンロードした曲を保存できませんでした: {err}")
}

/// Deletes the least recently played tracks in `dir` beyond `max_bytes`, and partial downloads
/// left over from a crash. `keep` stays even when it alone exceeds the limit.
pub(super) fn evict(dir: &Path, max_bytes: u64, keep: &Path) {
	let Ok(entries) = fs::read_dir(dir) else {
		return;
	};
	let now = SystemTime::now();
	let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
	for entry in entries.flatten() {
		let path = entry.path();
		let Ok(metadata) = entry.metadata() else {
			continue;
		};
		if !metadata.is_file() {
			continue;
		}
		let modified = metadata.modified().unwrap_or(now);
		if path.extension().is_some_and(|ext| ext == PART_EXTENSION) {
			if now.duration_since(modified).is_ok_and(|age| age > STALE_PART_AGE) {
				let _ = fs::remove_file(&path);
			}
			continue;
		}
		files.push((modified, metadata.len(), path));
	}
	files.sort_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
	let mut total = 0_u64;
	for (_, size, path) in files {
		total = total.saturating_add(size);
		if total > max_bytes && path != keep {
			let _ = fs::remove_file(&path);
		}
	}
}

/// Progress shared by the threads of [`download_in_order`].
struct Progress {
	/// Next index to download.
	next: usize,
	/// Index of the next item to write.
	written: usize,
	/// Downloaded items that wait for the ones before them.
	done: BTreeMap<usize, Vec<u8>>,
	/// The first error, a message for the user.
	error: Option<String>,
	/// Set when the download stops early.
	stopped: bool,
}

/// Downloads `items` with [`PARALLEL_PARTS`] threads and hands them to `write` in order, with
/// their index.
///
/// Stops at the first error, or with [`CANCELLED`] once `cancelled` is set.
pub(super) fn download_in_order<T: Sync>(
	items: &[T],
	cancelled: &AtomicBool,
	get: impl Fn(usize) -> Result<Vec<u8>, String> + Sync,
	mut write: impl FnMut(usize, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
	let progress = Mutex::new(Progress {
		next: 0,
		written: 0,
		done: BTreeMap::new(),
		error: None,
		stopped: false,
	});
	let changed = Condvar::new();
	let lock = || progress.lock().unwrap_or_else(PoisonError::into_inner);
	let stop = || {
		lock().stopped = true;
		changed.notify_all();
	};
	std::thread::scope(|scope| {
		for _ in 0..PARALLEL_PARTS.min(items.len()) {
			scope.spawn(|| {
				loop {
					let index = {
						let mut state = changed
							.wait_while(lock(), |p| {
								!p.stopped
									&& p.error.is_none()
									&& p.next < items.len()
									&& p.next >= p.written + PARTS_AHEAD
							})
							.unwrap_or_else(PoisonError::into_inner);
						if state.stopped || state.error.is_some() || state.next >= items.len() {
							return;
						}
						state.next += 1;
						state.next - 1
					};
					let result = if cancelled.load(Ordering::Relaxed) {
						Err(CANCELLED.to_owned())
					} else {
						get(index)
					};
					let mut state = lock();
					match result {
						Ok(bytes) => {
							state.done.insert(index, bytes);
						}
						Err(err) => {
							state.error.get_or_insert(err);
						}
					}
					drop(state);
					changed.notify_all();
				}
			});
		}

		let outcome = (|| {
			for index in 0..items.len() {
				let bytes = {
					let mut state = changed
						.wait_while(lock(), |p| p.error.is_none() && !p.done.contains_key(&index))
						.unwrap_or_else(PoisonError::into_inner);
					if let Some(err) = state.error.take() {
						return Err(err);
					}
					state.written = index + 1;
					state.done.remove(&index).unwrap_or_default()
				};
				changed.notify_all();
				write(index, &bytes)?;
			}
			Ok(())
		})();
		stop();
		outcome
	})
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::AtomicUsize;

	use super::*;

	#[test]
	fn parts_are_written_in_order() {
		let items: Vec<usize> = (0..40).collect();
		let mut out = Vec::new();
		let result = download_in_order(
			&items,
			&AtomicBool::new(false),
			|index| {
				// Later parts finish first.
				std::thread::sleep(Duration::from_millis((40 - index as u64) % 7));
				Ok(vec![index as u8])
			},
			|index, bytes| {
				assert_eq!(bytes, [index as u8]);
				out.extend_from_slice(bytes);
				Ok(())
			},
		);
		assert_eq!(result, Ok(()));
		assert_eq!(out, (0..40).map(|i| i as u8).collect::<Vec<_>>());
	}

	#[test]
	fn a_failed_or_cancelled_download_stops_early() {
		let items: Vec<usize> = (0..100).collect();
		let requests = AtomicUsize::new(0);
		let result = download_in_order(
			&items,
			&AtomicBool::new(false),
			|index| {
				requests.fetch_add(1, Ordering::Relaxed);
				if index == 3 {
					Err("not found".to_owned())
				} else {
					Ok(vec![0])
				}
			},
			|_, _| Ok(()),
		);
		assert_eq!(result, Err("not found".to_owned()));
		assert!(
			requests.load(Ordering::Relaxed) <= 3 + PARTS_AHEAD + PARALLEL_PARTS,
			"no part far beyond the failure is requested"
		);

		let cancelled = AtomicBool::new(true);
		let result = download_in_order(&items, &cancelled, |_| Ok(vec![0]), |_, _| Ok(()));
		assert_eq!(result, Err(CANCELLED.to_owned()));

		let result = download_in_order(
			&items,
			&AtomicBool::new(false),
			|_| Ok(vec![0]),
			|_, _| Err("disk full".into()),
		);
		assert_eq!(result, Err("disk full".to_owned()), "a failed write stops the threads");
	}

	#[test]
	fn the_cache_keeps_the_most_recent_tracks_and_drops_stale_parts() {
		let dir = tempfile::tempdir().unwrap();
		let now = SystemTime::now();
		let write = |name: &str, len: usize, age_secs: u64| {
			let path = dir.path().join(name);
			fs::write(&path, vec![0; len]).unwrap();
			let file = File::options().write(true).open(&path).unwrap();
			file.set_modified(now - Duration::from_secs(age_secs)).unwrap();
			path
		};
		let newest = write("1.m4a", 4, 0);
		let middle = write("2.mp3", 4, 10);
		let oldest = write("3.m4a", 4, 20);
		let stale_part = write("4.m4a-1-1.part", 4, 2 * 60 * 60);
		let fresh_part = write("5.m4a-1-2.part", 4, 0);

		evict(dir.path(), 10, &newest);
		assert!(newest.exists() && middle.exists());
		assert!(!oldest.exists(), "beyond the limit");
		assert!(!stale_part.exists(), "left over from a crash");
		assert!(fresh_part.exists(), "may still be downloading");

		let huge = write("6.m4a", 50, 0);
		evict(dir.path(), 10, &huge);
		assert!(huge.exists(), "the track just downloaded stays");
	}

	#[test]
	fn partial_files_are_unique_and_renamed_when_complete() {
		let dir = tempfile::tempdir().unwrap();
		let (first, second) = (part_path(dir.path(), "1.m4a"), part_path(dir.path(), "1.m4a"));
		assert_ne!(first, second);
		assert!(first.extension().is_some_and(|ext| ext == PART_EXTENSION));

		let path = dir.path().join("1.m4a");
		fs::write(&first, b"audio").unwrap();
		assert_eq!(complete(&first, &path, Ok(())), Ok(()));
		assert_eq!(fs::read(&path).unwrap(), b"audio");
		assert!(!first.exists());

		fs::write(&second, b"half").unwrap();
		assert!(complete(&second, &dir.path().join("2.m4a"), Err("failed".into())).is_err());
		assert!(!second.exists(), "a failed download leaves nothing behind");
	}
}
