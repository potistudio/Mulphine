//! Discovering audio files and reading their tags and embedded artwork.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat, ImageReader, Limits};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag};
use walkdir::WalkDir;

use crate::domain::{ArtworkAsset, ArtworkId, Track, TrackId, TrackSource, now_epoch_secs, sanitize_duration_secs};

/// File extensions (lowercase, without the dot) that can be imported.
pub const SUPPORTED_EXTENSIONS: &[&str] = &["mp3", "flac", "wav", "ogg", "m4a", "aac", "aiff", "aif"];

/// Title used when a file has neither a title tag nor a usable file name.
pub const UNKNOWN_TITLE: &str = "不明な曲";
/// Artist used when a file has no artist tag.
pub const UNKNOWN_ARTIST: &str = "不明なアーティスト";
/// Album used when a file has no album tag.
pub const UNKNOWN_ALBUM: &str = "不明なアルバム";

/// Accent color used when artwork has no sufficiently colorful pixels.
pub const FALLBACK_ACCENT_RGB: [u8; 3] = [250, 45, 72];

/// Longest edge, in pixels, of artwork stored in the library.
pub const ARTWORK_MAX_EDGE: u32 = 400;

/// Largest width or height of an embedded picture that is decoded at all.
pub const ARTWORK_DECODE_MAX_EDGE: u32 = 8192;
/// Most memory the image decoder may allocate for one embedded picture.
pub const ARTWORK_DECODE_MAX_ALLOC: u64 = 64 * 1024 * 1024;

/// Errors raised while reading a file's metadata or artwork.
#[derive(Debug)]
pub enum MetadataError {
	/// The file could not be opened or read.
	Io(std::io::Error),
	/// The file could not be parsed as a supported audio container.
	Tag(lofty::error::FileParseError),
	/// The embedded picture could not be decoded or re-encoded.
	Image(image::ImageError),
}

impl fmt::Display for MetadataError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(err) => write!(f, "I/O error: {err}"),
			Self::Tag(err) => write!(f, "unreadable audio file: {err}"),
			Self::Image(err) => write!(f, "unreadable artwork: {err}"),
		}
	}
}

impl std::error::Error for MetadataError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(err) => Some(err),
			Self::Tag(err) => Some(err),
			Self::Image(err) => Some(err),
		}
	}
}

impl From<std::io::Error> for MetadataError {
	fn from(err: std::io::Error) -> Self {
		Self::Io(err)
	}
}

impl From<lofty::error::FileParseError> for MetadataError {
	fn from(err: lofty::error::FileParseError) -> Self {
		Self::Tag(err)
	}
}

impl From<image::ImageError> for MetadataError {
	fn from(err: image::ImageError) -> Self {
		Self::Image(err)
	}
}

/// Returns `true` if the path has a supported audio extension (case-insensitive).
pub fn is_supported_audio_file(path: &Path) -> bool {
	path.extension()
		.and_then(|ext| ext.to_str())
		.is_some_and(|ext| SUPPORTED_EXTENSIONS.iter().any(|s| s.eq_ignore_ascii_case(ext)))
}

/// Resolves a path to an absolute, canonical form used to identify files in the library.
///
/// Falls back to the path as given when it cannot be canonicalized (e.g. it does not exist).
/// On Windows the `\\?\` verbatim prefix added by canonicalization is removed for plain drive
/// paths so that paths stay readable and comparable with user input.
pub fn normalize_path(path: &Path) -> PathBuf {
	let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
	strip_verbatim_prefix(canonical)
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
	if cfg!(windows)
		&& let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
	{
		let bytes = rest.as_bytes();
		if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
			return PathBuf::from(rest);
		}
	}
	path
}

/// Collects supported audio files from files and (recursively) directories.
///
/// Paths are normalized with [`normalize_path`], deduplicated, and returned in sorted order.
/// Unreadable entries and paths that do not exist are skipped.
pub fn scan_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
	let mut found = BTreeSet::new();
	for root in paths {
		for entry in WalkDir::new(root).follow_links(true).into_iter().filter_map(Result::ok) {
			if entry.file_type().is_file() && is_supported_audio_file(entry.path()) {
				found.insert(normalize_path(entry.path()));
			}
		}
	}
	found.into_iter().collect()
}

/// Returns the trimmed value when it is non-empty.
fn non_empty(value: Option<impl AsRef<str>>) -> Option<String> {
	value.map(|v| v.as_ref().trim().to_owned()).filter(|v| !v.is_empty())
}

/// Returns the first value produced by `get` over `tags`, in priority order.
fn first_text(tags: &[&Tag], get: impl Fn(&Tag) -> Option<String>) -> Option<String> {
	tags.iter().find_map(|tag| get(tag))
}

/// Picks the front cover if present, otherwise the first picture of any tag.
fn select_picture<'a>(tags: &[&'a Tag]) -> Option<&'a Picture> {
	let pictures = || tags.iter().flat_map(|tag| tag.pictures());
	pictures()
		.find(|p| p.pic_type() == PictureType::CoverFront)
		.or_else(|| pictures().next())
}

/// Reads the tags, duration, and embedded artwork of an audio file.
///
/// Missing tags fall back to the file stem and the `UNKNOWN_*` placeholders. A broken embedded
/// picture is ignored rather than failing the whole import. The returned track gets a fresh id,
/// a normalized path, and the current time as `added_at`.
pub fn read_track_metadata(path: &Path) -> Result<(Track, Option<(ArtworkId, ArtworkAsset)>), MetadataError> {
	let tagged = Probe::open(path)?.guess_file_type()?.read()?;
	let duration_secs = tagged.properties().duration().as_secs_f64();

	// The primary tag carries the most complete data; other tags only fill gaps.
	let primary_type = tagged.primary_tag().map(Tag::tag_type);
	let mut tags: Vec<&Tag> = tagged.tags().iter().collect();
	tags.sort_by_key(|tag| Some(tag.tag_type()) != primary_type);

	let stem_title = non_empty(path.file_stem().map(|s| s.to_string_lossy()));
	let title = first_text(&tags, |t| non_empty(t.title()))
		.or(stem_title)
		.unwrap_or_else(|| UNKNOWN_TITLE.to_owned());
	let artist = first_text(&tags, |t| non_empty(t.artist())).unwrap_or_else(|| UNKNOWN_ARTIST.to_owned());
	let album = first_text(&tags, |t| non_empty(t.album())).unwrap_or_else(|| UNKNOWN_ALBUM.to_owned());
	let album_artist = first_text(&tags, |t| non_empty(t.get_string(ItemKey::AlbumArtist)));
	let track_number = tags.iter().find_map(|t| t.track());
	let disc_number = tags.iter().find_map(|t| t.disk());

	// A broken embedded picture should not prevent the track from being imported.
	let artwork = select_picture(&tags).and_then(|picture| process_artwork(picture.data()).ok());

	let track = Track {
		id: TrackId::random(),
		path: normalize_path(path),
		title,
		artist,
		album,
		album_artist,
		track_number,
		disc_number,
		duration_secs: sanitize_duration_secs(duration_secs),
		artwork_id: artwork.as_ref().map(|(id, _)| id.clone()),
		added_at: now_epoch_secs(),
		source: TrackSource::File,
	};
	Ok((track, artwork))
}

/// 64-bit FNV-1a hash of `data`, as 16 lowercase hex digits.
pub fn fnv1a_hex(data: &[u8]) -> String {
	const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
	const PRIME: u64 = 0x0000_0100_0000_01b3;
	let hash = data
		.iter()
		.fold(OFFSET_BASIS, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(PRIME));
	format!("{hash:016x}")
}

/// Decodes an embedded picture, refusing images larger than [`ARTWORK_DECODE_MAX_EDGE`] or
/// needing more than [`ARTWORK_DECODE_MAX_ALLOC`] bytes, so a hostile tag cannot exhaust memory.
pub fn decode_artwork(data: &[u8]) -> Result<DynamicImage, MetadataError> {
	let mut limits = Limits::default();
	limits.max_image_width = Some(ARTWORK_DECODE_MAX_EDGE);
	limits.max_image_height = Some(ARTWORK_DECODE_MAX_EDGE);
	limits.max_alloc = Some(ARTWORK_DECODE_MAX_ALLOC);
	let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
	reader.limits(limits);
	Ok(reader.decode()?)
}

/// Decodes an embedded picture and turns it into a library artwork asset.
///
/// The image is shrunk (keeping its aspect ratio) to fit [`ARTWORK_MAX_EDGE`], re-encoded as
/// JPEG (PNG when it has an alpha channel), and keyed by the FNV-1a hash of the original bytes.
pub fn process_artwork(data: &[u8]) -> Result<(ArtworkId, ArtworkAsset), MetadataError> {
	let resized = resize_artwork(decode_artwork(data)?);
	let accent_rgb = dominant_accent_rgb(&resized);

	let mut encoded = Cursor::new(Vec::new());
	let mime = if resized.color().has_alpha() {
		resized.write_to(&mut encoded, ImageFormat::Png)?;
		"image/png"
	} else {
		let rgb = DynamicImage::ImageRgb8(resized.into_rgb8());
		image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 88).encode_image(&rgb)?;
		"image/jpeg"
	};
	let data_uri = format!("data:{mime};base64,{}", BASE64.encode(encoded.into_inner()));
	Ok((
		ArtworkId(fnv1a_hex(data)),
		ArtworkAsset {
			data_uri: data_uri.into(),
			accent_rgb,
		},
	))
}

/// Shrinks an image to fit within [`ARTWORK_MAX_EDGE`] on both sides. Smaller images are returned unchanged.
pub fn resize_artwork(image: DynamicImage) -> DynamicImage {
	let (width, height) = image.dimensions();
	if width <= ARTWORK_MAX_EDGE && height <= ARTWORK_MAX_EDGE {
		image
	} else {
		image.resize(ARTWORK_MAX_EDGE, ARTWORK_MAX_EDGE, FilterType::Triangle)
	}
}

/// Extracts a vivid representative color from an image.
///
/// Pixels are grouped into hue buckets and weighted by saturation and by how close their
/// lightness is to the midpoint, so greys, near-blacks, and near-whites contribute little.
/// The average color of the heaviest bucket is returned, or [`FALLBACK_ACCENT_RGB`] when the
/// image has no meaningfully colorful pixels.
pub fn dominant_accent_rgb(image: &DynamicImage) -> [u8; 3] {
	const BUCKETS: usize = 24;
	// Weight a pixel must contribute on average for the image to be considered colorful.
	const MIN_AVERAGE_WEIGHT: f64 = 0.04;

	let thumbnail = image.thumbnail(64, 64).to_rgba8();
	let mut weights = [0.0f64; BUCKETS];
	let mut sums = [[0.0f64; 3]; BUCKETS];
	let mut pixels = 0usize;

	for pixel in thumbnail.pixels() {
		let [r, g, b, a] = pixel.0;
		if a < 128 {
			continue;
		}
		pixels += 1;
		let (rf, gf, bf) = (f64::from(r) / 255.0, f64::from(g) / 255.0, f64::from(b) / 255.0);
		let max = rf.max(gf).max(bf);
		let min = rf.min(gf).min(bf);
		let delta = max - min;
		let lightness = (max + min) / 2.0;
		if delta < 1e-6 {
			continue;
		}
		let saturation = delta / (1.0 - (2.0 * lightness - 1.0).abs()).max(1e-6);
		// Hue in 0.0..1.0 using the standard HSL sector formula.
		let sector = if max == rf {
			((gf - bf) / delta).rem_euclid(6.0)
		} else if max == gf {
			(bf - rf) / delta + 2.0
		} else {
			(rf - gf) / delta + 4.0
		};
		let hue = sector / 6.0;
		// Peaks at mid lightness, zero at pure black / white.
		let mid_tone = 1.0 - (2.0 * lightness - 1.0).abs();
		let weight = saturation * saturation * mid_tone;
		let bucket = ((hue * BUCKETS as f64) as usize).min(BUCKETS - 1);
		weights[bucket] += weight;
		for (sum, channel) in sums[bucket].iter_mut().zip([rf, gf, bf]) {
			*sum += channel * weight;
		}
	}

	let Some((best, &weight)) = weights.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)) else {
		return FALLBACK_ACCENT_RGB;
	};
	if pixels == 0 || weight / (pixels as f64) < MIN_AVERAGE_WEIGHT {
		return FALLBACK_ACCENT_RGB;
	}
	sums[best].map(|sum| ((sum / weight) * 255.0).round().clamp(0.0, 255.0) as u8)
}

/// Number of colors [`artwork_gradient_rgb`] takes from an image.
pub const ARTWORK_GRADIENT_STOPS: usize = 3;

/// Average colors of an image's vertical strips, from left to right.
///
/// Unlike [`dominant_accent_rgb`], every visible pixel counts, greys and dark or light tones
/// included, so that a gradient through these colors looks like the image itself. Mostly
/// transparent pixels are skipped; a strip with none left takes the average of the whole image.
/// Returns `None` when no pixel is visible.
pub fn artwork_gradient_rgb(image: &DynamicImage) -> Option<[[u8; 3]; ARTWORK_GRADIENT_STOPS]> {
	let thumbnail = image.thumbnail(48, 48).to_rgba8();
	let width = thumbnail.width() as usize;
	let mut sums = [[0u64; 3]; ARTWORK_GRADIENT_STOPS];
	let mut counts = [0u64; ARTWORK_GRADIENT_STOPS];

	for (x, _, pixel) in thumbnail.enumerate_pixels() {
		let [r, g, b, a] = pixel.0;
		if a < 128 {
			continue;
		}
		let strip = x as usize * ARTWORK_GRADIENT_STOPS / width;
		counts[strip] += 1;
		for (sum, channel) in sums[strip].iter_mut().zip([r, g, b]) {
			*sum += u64::from(channel);
		}
	}

	let total = counts.iter().sum::<u64>();
	if total == 0 {
		return None;
	}
	let overall: [u64; 3] = std::array::from_fn(|channel| sums.iter().map(|sum| sum[channel]).sum());
	let average = |sum: [u64; 3], count: u64| sum.map(|channel| ((channel + count / 2) / count) as u8);
	Some(std::array::from_fn(|strip| match counts[strip] {
		0 => average(overall, total),
		count => average(sums[strip], count),
	}))
}

#[cfg(test)]
pub(crate) mod tests {
	use std::fs;

	use image::{ImageBuffer, Rgb, Rgba};

	use super::*;

	/// Writes a minimal 16-bit mono PCM WAV file of silence.
	pub(crate) fn write_test_wav(path: &Path, seconds: f64) {
		let sample_rate: u32 = 8000;
		let samples = (f64::from(sample_rate) * seconds) as u32;
		let data_len = samples * 2;
		let mut bytes = Vec::with_capacity(44 + data_len as usize);
		bytes.extend_from_slice(b"RIFF");
		bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
		bytes.extend_from_slice(b"WAVEfmt ");
		bytes.extend_from_slice(&16u32.to_le_bytes());
		bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
		bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
		bytes.extend_from_slice(&sample_rate.to_le_bytes());
		bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
		bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
		bytes.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
		bytes.extend_from_slice(b"data");
		bytes.extend_from_slice(&data_len.to_le_bytes());
		bytes.resize(44 + data_len as usize, 0);
		fs::write(path, bytes).unwrap();
	}

	fn png_bytes(image: DynamicImage) -> Vec<u8> {
		let mut out = Cursor::new(Vec::new());
		image.write_to(&mut out, ImageFormat::Png).unwrap();
		out.into_inner()
	}

	#[test]
	fn supported_extensions_are_case_insensitive() {
		assert!(is_supported_audio_file(Path::new("a/b/song.MP3")));
		assert!(is_supported_audio_file(Path::new("song.Flac")));
		assert!(is_supported_audio_file(Path::new("song.aif")));
		assert!(!is_supported_audio_file(Path::new("cover.jpg")));
		assert!(!is_supported_audio_file(Path::new("noext")));
	}

	#[test]
	fn scan_paths_walks_dedupes_and_sorts() {
		let dir = tempfile::tempdir().unwrap();
		let nested = dir.path().join("nested");
		fs::create_dir(&nested).unwrap();
		write_test_wav(&dir.path().join("b.wav"), 0.1);
		write_test_wav(&nested.join("a.WAV"), 0.1);
		fs::write(dir.path().join("notes.txt"), "x").unwrap();

		let explicit = dir.path().join("b.wav");
		let found = scan_paths(&[dir.path().to_path_buf(), explicit, dir.path().join("missing")]);
		assert_eq!(found.len(), 2);
		let mut sorted = found.clone();
		sorted.sort();
		assert_eq!(found, sorted);
		assert!(found.iter().all(|p| p.is_absolute() && p.exists()));
		assert!(
			found
				.iter()
				.any(|p| p.ends_with("nested/a.WAV") || p.ends_with(r"nested\a.WAV"))
		);
	}

	#[test]
	fn read_track_metadata_falls_back_without_tags() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("My Song.wav");
		write_test_wav(&path, 0.5);

		let (track, artwork) = read_track_metadata(&path).unwrap();
		assert_eq!(track.title, "My Song");
		assert_eq!(track.artist, UNKNOWN_ARTIST);
		assert_eq!(track.album, UNKNOWN_ALBUM);
		assert_eq!(track.album_artist, None);
		assert!(
			(track.duration_secs - 0.5).abs() < 0.05,
			"duration was {}",
			track.duration_secs
		);
		assert_eq!(track.path, normalize_path(&path));
		assert!(artwork.is_none());
	}

	#[test]
	fn read_track_metadata_rejects_non_audio() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("fake.mp3");
		fs::write(&path, b"definitely not audio").unwrap();
		assert!(read_track_metadata(&path).is_err());
		assert!(read_track_metadata(&dir.path().join("missing.mp3")).is_err());
	}

	#[test]
	fn artwork_is_resized_and_encoded() {
		let image = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(800, 600, Rgb([220, 30, 40])));
		let bytes = png_bytes(image);
		let (id, asset) = process_artwork(&bytes).unwrap();
		assert_eq!(id, ArtworkId(fnv1a_hex(&bytes)));
		let encoded = asset
			.data_uri
			.strip_prefix("data:image/jpeg;base64,")
			.expect("JPEG data URI");
		let decoded = image::load_from_memory(&BASE64.decode(encoded).unwrap()).unwrap();
		assert_eq!(decoded.dimensions(), (400, 300));
		let [r, g, b] = asset.accent_rgb;
		assert!(r > 180 && g < 80 && b < 80, "accent was {:?}", asset.accent_rgb);
	}

	#[test]
	fn artwork_with_alpha_stays_png_and_small_images_are_not_upscaled() {
		let image = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(50, 40, Rgba([10, 200, 60, 200])));
		let (_, asset) = process_artwork(&png_bytes(image)).unwrap();
		let encoded = asset
			.data_uri
			.strip_prefix("data:image/png;base64,")
			.expect("PNG data URI");
		let decoded = image::load_from_memory(&BASE64.decode(encoded).unwrap()).unwrap();
		assert_eq!(decoded.dimensions(), (50, 40));
	}

	#[test]
	fn accent_prefers_vivid_pixels_over_grey() {
		// Mostly grey with a vivid blue stripe: the stripe wins.
		let image = ImageBuffer::from_fn(100, 100, |x, _| {
			if x < 20 {
				Rgb([20, 90, 240])
			} else {
				Rgb([128, 128, 128])
			}
		});
		let [r, g, b] = dominant_accent_rgb(&DynamicImage::ImageRgb8(image));
		assert!(b > 200 && r < 60 && g < 120, "accent was {:?}", [r, g, b]);

		let grey = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(32, 32, Rgb([120, 120, 120])));
		assert_eq!(dominant_accent_rgb(&grey), FALLBACK_ACCENT_RGB);
		let black = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(32, 32, Rgb([0, 0, 0])));
		assert_eq!(dominant_accent_rgb(&black), FALLBACK_ACCENT_RGB);
	}

	#[test]
	fn gradient_follows_the_image_from_left_to_right() {
		let image = ImageBuffer::from_fn(96, 96, |x, _| match x {
			0..32 => Rgb([200, 30, 40]),
			32..64 => Rgb([30, 180, 60]),
			_ => Rgb([20, 60, 220]),
		});
		assert_eq!(
			artwork_gradient_rgb(&DynamicImage::ImageRgb8(image)),
			Some([[200, 30, 40], [30, 180, 60], [20, 60, 220]])
		);
	}

	#[test]
	fn gradient_keeps_greys_and_dark_tones() {
		// The accent falls back to a stock color for these; the gradient keeps the image's own.
		let grey = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(96, 96, Rgb([120, 120, 120])));
		assert_eq!(artwork_gradient_rgb(&grey), Some([[120, 120, 120]; 3]));
		let black = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(96, 96, Rgb([0, 0, 0])));
		assert_eq!(artwork_gradient_rgb(&black), Some([[0, 0, 0]; 3]));
	}

	#[test]
	fn gradient_skips_transparent_pixels() {
		let clear = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(96, 96, Rgba([230, 20, 60, 0])));
		assert_eq!(artwork_gradient_rgb(&clear), None);
		// A strip with nothing visible takes the color of the rest of the image.
		let image = ImageBuffer::from_fn(96, 96, |x, _| {
			if x < 32 {
				Rgba([0, 0, 0, 0])
			} else {
				Rgba([40, 90, 160, 255])
			}
		});
		assert_eq!(
			artwork_gradient_rgb(&DynamicImage::ImageRgba8(image)),
			Some([[40, 90, 160]; 3])
		);
	}

	#[test]
	fn fnv1a_matches_reference_vectors() {
		assert_eq!(fnv1a_hex(b""), "cbf29ce484222325");
		assert_eq!(fnv1a_hex(b"a"), "af63dc4c8601ec8c");
	}

	#[test]
	fn broken_artwork_is_an_error() {
		assert!(matches!(process_artwork(b"not an image"), Err(MetadataError::Image(_))));
	}

	#[test]
	fn transparent_pixels_fall_back_to_the_default_accent() {
		let clear = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(48, 48, Rgba([230, 20, 60, 0])));
		assert_eq!(dominant_accent_rgb(&clear), FALLBACK_ACCENT_RGB);
		// A colored image with one transparent pixel still contributes the visible pixels.
		let mut mixed = ImageBuffer::from_pixel(48, 48, Rgba([230, 20, 60, 255]));
		mixed.put_pixel(0, 0, Rgba([0, 255, 0, 0]));
		let [r, g, b] = dominant_accent_rgb(&DynamicImage::ImageRgba8(mixed));
		assert!(r > 180 && g < 80 && b < 90, "accent was {:?}", [r, g, b]);
	}

	#[test]
	fn front_cover_is_preferred_over_other_pictures() {
		use lofty::tag::TagType;

		let back = Picture::unchecked(vec![2, 2]).pic_type(PictureType::CoverBack).build();
		let front = Picture::unchecked(vec![1, 1]).pic_type(PictureType::CoverFront).build();
		let mut tag = Tag::new(TagType::Ape);
		tag.push_picture(back.clone());
		tag.push_picture(front);
		assert_eq!(select_picture(&[&tag]).map(Picture::data), Some(&[1, 1][..]));

		// Without a front cover, the first picture of any type is used.
		let mut only_back = Tag::new(TagType::Ape);
		only_back.push_picture(back);
		assert_eq!(select_picture(&[&only_back]).map(Picture::data), Some(&[2, 2][..]));
		assert!(select_picture(&[]).is_none());
	}

	#[test]
	fn tall_artwork_is_scaled_to_fit_the_size_limit() {
		let image = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(100, 800, Rgb([10, 120, 220])));
		let (_, asset) = process_artwork(&png_bytes(image)).unwrap();
		let encoded = asset
			.data_uri
			.strip_prefix("data:image/jpeg;base64,")
			.expect("JPEG data URI");
		let decoded = image::load_from_memory(&BASE64.decode(encoded).unwrap()).unwrap();
		assert_eq!(decoded.dimensions(), (50, ARTWORK_MAX_EDGE));
	}

	#[test]
	fn oversized_artwork_is_rejected_before_decoding() {
		let wide = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(ARTWORK_DECODE_MAX_EDGE + 1, 1, Rgb([1, 2, 3])));
		assert!(matches!(
			process_artwork(&png_bytes(wide)),
			Err(MetadataError::Image(_))
		));
		let tall = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(1, ARTWORK_DECODE_MAX_EDGE + 1, Rgb([1, 2, 3])));
		assert!(matches!(
			process_artwork(&png_bytes(tall)),
			Err(MetadataError::Image(_))
		));
	}
}
