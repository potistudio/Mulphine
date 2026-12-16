//! The likes and playlists of SoundCloud accounts, kept on disk between runs so that they show at
//! once on the next start while they are loaded again.
//!
//! Each account has a file of its own (`<id>.json`). The files can be loaded again from
//! SoundCloud, so a missing, unreadable, or outdated one is ignored.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use super::soundcloud_catalog::{AccountPlaylists, SoundCloudTrack};
use crate::storage::persistence::write_atomic;

/// Format of the files. Files of another version are ignored.
const VERSION: u32 = 1;

/// What is kept of one account. Each part is left out when it was not loaded completely.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedAccount {
	/// Tracks the account liked, the most recent first.
	pub likes: Option<Vec<SoundCloudTrack>>,
	pub playlists: Option<AccountPlaylists>,
}

/// A file as written: the account with its format version.
#[derive(Serialize, Deserialize)]
struct CacheFile {
	version: u32,
	#[serde(flatten)]
	account: CachedAccount,
}

/// The folder of cached accounts.
///
/// Writes run on blocking threads, which may finish out of order. Each write carries a
/// generation ([`Self::generation`]) taken when its contents were chosen, and a write older than
/// the last one done for the account is skipped, so an older snapshot never replaces a newer one
/// and a removed account is not written back.
#[derive(Debug)]
pub struct SoundCloudAccountCache {
	dir: PathBuf,
	/// Generation of the last write or removal done for each account.
	done: Mutex<HashMap<u64, u64>>,
	next: AtomicU64,
}

impl SoundCloudAccountCache {
	pub fn new(dir: PathBuf) -> Self {
		Self {
			dir,
			done: Mutex::new(HashMap::new()),
			next: AtomicU64::new(1),
		}
	}

	/// A generation for a write or removal, later than every one handed out before.
	pub fn generation(&self) -> u64 {
		self.next.fetch_add(1, Ordering::Relaxed)
	}

	fn path(&self, account: u64) -> PathBuf {
		self.dir.join(format!("{account}.json"))
	}

	/// What was kept of `account`, if anything usable was.
	pub fn load(&self, account: u64) -> Option<CachedAccount> {
		let bytes = fs::read(self.path(account)).ok()?;
		let file: CacheFile = serde_json::from_slice(&bytes).ok()?;
		(file.version == VERSION).then_some(file.account)
	}

	/// Keeps `cached` for `account`, unless a later `generation` was written or removed already.
	/// Returns whether it was written.
	pub fn save(&self, account: u64, generation: u64, cached: CachedAccount) -> io::Result<bool> {
		self.after(account, generation, || {
			let file = CacheFile {
				version: VERSION,
				account: cached,
			};
			let json = serde_json::to_vec(&file).map_err(io::Error::other)?;
			write_atomic(&self.path(account), &json)
		})
	}

	/// Forgets `account`, unless a later `generation` was written already.
	pub fn remove(&self, account: u64, generation: u64) -> io::Result<()> {
		self.after(account, generation, || match fs::remove_file(self.path(account)) {
			Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
			_ => Ok(()),
		})
		.map(drop)
	}

	/// Runs `change` for `account` unless a later generation ran already. Changes of one account
	/// never overlap.
	fn after(&self, account: u64, generation: u64, change: impl FnOnce() -> io::Result<()>) -> io::Result<bool> {
		let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
		if done.get(&account).is_some_and(|&last| last > generation) {
			return Ok(false);
		}
		change()?;
		done.insert(account, generation);
		Ok(true)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn track(id: u64, title: &str) -> SoundCloudTrack {
		serde_json::from_value(serde_json::json!({
			"id": id,
			"url": format!("https://soundcloud.com/a/{id}"),
			"title": title,
			"artist": "A",
			"album": null,
			"duration_secs": 60.0,
			"artwork_url": "https://i1.sndcdn.com/artworks-x-large.jpg",
			"preview_only": false,
			"playable": true,
		}))
		.unwrap()
	}

	fn likes(titles: &[&str]) -> CachedAccount {
		CachedAccount {
			likes: Some(titles.iter().enumerate().map(|(i, t)| track(i as u64, t)).collect()),
			playlists: None,
		}
	}

	#[test]
	fn accounts_are_kept_between_runs() {
		let dir = tempfile::tempdir().unwrap();
		let cache = SoundCloudAccountCache::new(dir.path().join("accounts"));
		assert_eq!(cache.load(7), None, "nothing kept yet");

		let kept = CachedAccount {
			playlists: Some(AccountPlaylists::default()),
			..likes(&["One", "Two"])
		};
		assert!(cache.save(7, cache.generation(), kept.clone()).unwrap());
		let next_run = SoundCloudAccountCache::new(dir.path().join("accounts"));
		assert_eq!(next_run.load(7), Some(kept));
		assert_eq!(next_run.load(8), None, "accounts are kept apart");
	}

	#[test]
	fn an_older_snapshot_never_replaces_a_newer_one() {
		let dir = tempfile::tempdir().unwrap();
		let cache = SoundCloudAccountCache::new(dir.path().to_owned());
		let older = cache.generation();
		let newer = cache.generation();
		assert!(cache.save(7, newer, likes(&["New"])).unwrap());
		assert!(
			!cache.save(7, older, likes(&["Old"])).unwrap(),
			"finished last, but chosen first"
		);
		assert_eq!(cache.load(7), Some(likes(&["New"])));
	}

	#[test]
	fn a_removed_account_is_not_written_back() {
		let dir = tempfile::tempdir().unwrap();
		let cache = SoundCloudAccountCache::new(dir.path().to_owned());
		let before = cache.generation();
		cache.save(7, cache.generation(), likes(&["One"])).unwrap();
		cache.remove(7, cache.generation()).unwrap();
		assert_eq!(cache.load(7), None);
		assert!(
			!cache.save(7, before, likes(&["One"])).unwrap(),
			"chosen before the removal"
		);
		assert_eq!(cache.load(7), None);
		cache.remove(7, cache.generation()).unwrap();
	}

	#[test]
	fn unusable_files_are_ignored() {
		let dir = tempfile::tempdir().unwrap();
		let cache = SoundCloudAccountCache::new(dir.path().to_owned());
		fs::write(dir.path().join("1.json"), b"{not json").unwrap();
		fs::write(dir.path().join("2.json"), br#"{"version":999,"likes":[]}"#).unwrap();
		assert_eq!(cache.load(1), None);
		assert_eq!(cache.load(2), None, "written by another version");
	}
}
