//! Background lookup of artist images.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use dioxus::prelude::*;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use super::app::Ctx;
use crate::domain::{ArtistImage, now_epoch_secs};
use crate::online::{ArtistImageClient, Lookup, pending_lookups};

/// Lookups that may fail in a row before the fetcher assumes it is offline and pauses.
const MAX_FAILURES_IN_A_ROW: usize = 3;
/// Pause before failed lookups are tried again.
const RETRY_DELAY: Duration = Duration::from_secs(10 * 60);
/// Longest time found images stay unsaved while many lookups run.
const SAVE_INTERVAL: Duration = Duration::from_secs(20);

/// Looks up the images of the library's artists one at a time, whenever it is woken (after the
/// library changed) and [`RETRY_DELAY`] after lookups failed.
pub async fn run_artist_image_fetcher(ctx: Ctx, mut wake: UnboundedReceiver<()>) {
	let client = Arc::new(ArtistImageClient::new());
	// Artists whose lookup failed. They wait for the retry instead of being tried on every wake.
	let mut failed: HashSet<String> = HashSet::new();
	// Artists whose lookup could not ask every source. They are looked up again on the next launch.
	let mut unfinished: HashSet<String> = HashSet::new();
	let mut retry_at: Option<Instant> = None;
	loop {
		let open = match retry_at {
			Some(deadline) => tokio::select! {
				message = wake.recv() => message.is_some(),
				() = tokio::time::sleep_until(deadline) => {
					failed.clear();
					retry_at = None;
					true
				}
			},
			None => wake.recv().await.is_some(),
		};
		if !open {
			return;
		}
		while wake.try_recv().is_ok() {}
		look_up_pending(ctx, &client, &mut failed, &mut unfinished).await;
		if !failed.is_empty() && retry_at.is_none() {
			retry_at = Some(Instant::now() + RETRY_DELAY);
		}
	}
}

/// Looks up every artist that needs it, until all are done or lookups keep failing.
async fn look_up_pending(
	ctx: Ctx,
	client: &Arc<ArtistImageClient>,
	failed: &mut HashSet<String>,
	unfinished: &mut HashSet<String>,
) {
	let pending = {
		let skip: HashSet<String> = failed.union(unfinished).cloned().collect();
		let state = ctx.state.peek();
		let artists = ctx.artists.peek();
		let images = ctx.artist_images.peek();
		pending_lookups(&artists, &state.tracks, &images, &skip, now_epoch_secs())
	};
	let mut failures_in_a_row = 0;
	let mut last_save = Instant::now();
	for query in pending {
		let key = query.key.clone();
		let worker = Arc::clone(client);
		match tokio::task::spawn_blocking(move || worker.look_up(&query)).await {
			Ok(Ok(lookup)) => {
				failures_in_a_row = 0;
				let asset = match lookup {
					Lookup::Found(asset) => Some(asset),
					Lookup::Missing => None,
					// The stored outcome, if any, stays until a later launch finishes the lookup.
					Lookup::Unfinished => {
						unfinished.insert(key);
						continue;
					}
				};
				ctx.record_artist_image(key, ArtistImage::new(asset, now_epoch_secs()));
			}
			// No connection, a service error, or a panic: the artist is tried again later.
			Ok(Err(_)) | Err(_) => {
				failed.insert(key);
				failures_in_a_row += 1;
				if failures_in_a_row >= MAX_FAILURES_IN_A_ROW {
					break;
				}
			}
		}
		if last_save.elapsed() >= SAVE_INTERVAL {
			ctx.save_artist_images();
			last_save = Instant::now();
		}
	}
	ctx.save_artist_images();
}
