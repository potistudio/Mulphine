//! Runs [yt-dlp](https://github.com/yt-dlp/yt-dlp), which reads YouTube for the app.
//!
//! YouTube has no API that an app can use without a key, and the addresses of its audio change
//! with every version of its player. yt-dlp keeps up with those changes, so the app asks an
//! installed yt-dlp instead of reading YouTube itself: updating yt-dlp repairs YouTube when it
//! breaks. YouTube features are unavailable until yt-dlp is installed ([`YouTubeError::Missing`]).
//!
//! yt-dlp prints the JSON of each item on a line of its own. Its configuration files are ignored,
//! so that their options cannot change that output. Its warnings are read only to explain its
//! failures.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};

use serde::de::DeserializeOwned;

/// Environment variable that names the yt-dlp program to run, for installations outside the
/// usual folders.
const PROGRAM_VARIABLE: &str = "MULPHINE_YT_DLP";
/// Options given to every run.
const COMMON_ARGS: [&str; 5] = [
	"--ignore-config",
	"--no-progress",
	"--no-color",
	"--socket-timeout",
	"20",
];
/// Most bytes of yt-dlp's error output kept for the message of a failure.
const MAX_ERROR_BYTES: usize = 64 * 1024;

/// What yt-dlp's warnings say when it lacks the JavaScript runtime (Deno) that it runs YouTube's
/// checks with, in lower case.
const JS_RUNTIME: &str = "javascript runtime";

/// The yt-dlp program, once found.
static PROGRAM: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Why yt-dlp could not answer.
#[derive(Debug)]
pub enum YouTubeError {
	/// yt-dlp is not installed, or not where the app looks for it.
	Missing,
	/// yt-dlp could not be started or read.
	Io(io::Error),
	/// yt-dlp reported an error, with its message.
	Failed(String),
	/// yt-dlp printed something other than the expected JSON.
	InvalidResponse(serde_json::Error),
}

impl fmt::Display for YouTubeError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Missing => f.write_str("yt-dlp is not installed"),
			Self::Io(err) => write!(f, "yt-dlp could not run: {err}"),
			Self::Failed(message) => write!(f, "yt-dlp failed: {message}"),
			Self::InvalidResponse(err) => write!(f, "unexpected output of yt-dlp: {err}"),
		}
	}
}

impl std::error::Error for YouTubeError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(err) => Some(err),
			Self::InvalidResponse(err) => Some(err),
			Self::Missing | Self::Failed(_) => None,
		}
	}
}

impl YouTubeError {
	/// Message for the user, in the words of the app rather than those of yt-dlp where it can.
	pub fn user_message(&self) -> String {
		match self {
			Self::Missing => {
				"YouTube を使うには yt-dlp が必要です。yt-dlp をインストールしてから、もう一度お試しください".to_owned()
			}
			Self::Io(_) => "yt-dlp を実行できませんでした".to_owned(),
			Self::InvalidResponse(_) => "yt-dlp の応答を読み取れませんでした。yt-dlp を更新してみてください".to_owned(),
			Self::Failed(message) => describe_failure(message),
		}
	}
}

/// Message for the user about a failure that yt-dlp reported as `message`.
fn describe_failure(message: &str) -> String {
	let lower = message.to_ascii_lowercase();
	if lower.contains(JS_RUNTIME) {
		"yt-dlp が YouTube の確認を通過できませんでした。Deno をインストールし、yt-dlp を更新してください".to_owned()
	} else if lower.contains("private video") || lower.contains("video is private") {
		"この動画は非公開です".to_owned()
	} else if lower.contains("sign in to confirm your age") || lower.contains("age-restricted") {
		"年齢制限のある動画は再生できません".to_owned()
	} else if lower.contains("members-only") || lower.contains("join this channel") {
		"メンバー限定の動画は再生できません".to_owned()
	} else if lower.contains("video unavailable") || lower.contains("not available") || lower.contains("404") {
		"YouTube にこの動画が見つかりませんでした".to_owned()
	} else if lower.contains("unable to download") || lower.contains("timed out") || lower.contains("connection") {
		"YouTube に接続できませんでした。インターネット接続を確認してください".to_owned()
	} else {
		format!("YouTube から読み込めませんでした（{message}）。yt-dlp を更新すると直ることがあります")
	}
}

/// The message of the last error that yt-dlp wrote to `stderr`, without its prefixes.
fn error_message(stderr: &str) -> Option<String> {
	let line = stderr
		.lines()
		.rev()
		.find_map(|line| line.trim().strip_prefix("ERROR:"))?;
	// "[youtube] dQw4w9WgXcQ: Video unavailable" names the extractor and the item.
	let mut message = line.trim();
	if let Some(rest) = message.strip_prefix('[')
		&& let Some((_, after)) = rest.split_once(']')
	{
		message = after.trim_start();
		if let Some((item, after)) = message.split_once(": ")
			&& !item.contains(' ')
		{
			message = after;
		}
	}
	Some(message.trim().to_owned()).filter(|message| !message.is_empty())
}

/// Folders searched for yt-dlp besides those on `PATH`, which apps started from the desktop often
/// lack: those of package managers.
fn extra_dirs() -> Vec<PathBuf> {
	let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
	let mut dirs = Vec::new();
	if cfg!(windows) {
		if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
			dirs.push(local.join("Microsoft").join("WinGet").join("Links"));
		}
		if let Some(home) = &home {
			dirs.push(home.join("scoop").join("shims"));
		}
		if let Some(data) = std::env::var_os("ProgramData").map(PathBuf::from) {
			dirs.push(data.join("chocolatey").join("bin"));
		}
	} else {
		dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/snap/bin"].map(PathBuf::from));
		if let Some(home) = &home {
			dirs.push(home.join(".local").join("bin"));
			dirs.push(home.join("bin"));
		}
	}
	dirs
}

/// The folders on `PATH`, then [`extra_dirs`].
fn search_dirs() -> Vec<PathBuf> {
	let path = std::env::var_os("PATH").unwrap_or_default();
	std::env::split_paths(&path).chain(extra_dirs()).collect()
}

/// The yt-dlp program: the one named by [`PROGRAM_VARIABLE`], or else the first one in
/// [`search_dirs`]. A program that was found is remembered; a missing one is looked for again on
/// the next run, so that installing yt-dlp needs no restart.
fn program() -> Option<PathBuf> {
	let mut known = PROGRAM.lock().unwrap_or_else(PoisonError::into_inner);
	if let Some(program) = known.as_ref().filter(|program| program.is_file()) {
		return Some(program.clone());
	}
	let name = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
	let found = std::env::var_os(PROGRAM_VARIABLE)
		.map(PathBuf::from)
		.filter(|program| program.is_file())
		.or_else(|| {
			search_dirs()
				.into_iter()
				.map(|dir| dir.join(name))
				.find(|program| program.is_file())
		});
	known.clone_from(&found);
	found
}

/// `PATH` for yt-dlp: its own folder and [`search_dirs`], so that it finds the JavaScript runtime
/// (such as Deno) that it needs for YouTube even when the app was started from the desktop.
fn child_path(program: &Path) -> OsString {
	let dirs = program.parent().map(Path::to_owned).into_iter().chain(search_dirs());
	std::env::join_paths(dirs).unwrap_or_default()
}

/// Returns `true` when yt-dlp is installed where the app looks for it.
pub fn is_installed() -> bool {
	program().is_some()
}

/// Runs yt-dlp with `args` and hands each line it prints to `line`, until it ends or `line`
/// returns `false`, which stops it.
///
/// Fails with the error yt-dlp reported when it fails, even after some lines.
pub(super) fn run(args: &[&str], mut line: impl FnMut(&str) -> bool) -> Result<(), YouTubeError> {
	let program = program().ok_or(YouTubeError::Missing)?;
	let mut command = Command::new(&program);
	command
		.args(COMMON_ARGS)
		.args(args)
		.env("PATH", child_path(&program))
		// Python would otherwise print in the encoding of the system's locale.
		.env("PYTHONIOENCODING", "utf-8")
		.env("PYTHONUTF8", "1")
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		/// Keeps yt-dlp from opening a console window.
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		command.creation_flags(CREATE_NO_WINDOW);
	}
	let mut child = command.spawn().map_err(|err| match err.kind() {
		io::ErrorKind::NotFound => YouTubeError::Missing,
		_ => YouTubeError::Io(err),
	})?;
	let stderr = child
		.stderr
		.take()
		.map(|stderr| std::thread::spawn(move || tail(stderr)));
	let read = read_lines(&mut child, &mut line);
	let stopped = !matches!(read, Ok(false));
	if stopped {
		let _ = child.kill();
	}
	let status = child.wait().map_err(YouTubeError::Io)?;
	read.map_err(YouTubeError::Io)?;
	let stderr = stderr.and_then(|thread| thread.join().ok()).unwrap_or_default();
	if stopped || status.success() {
		return Ok(());
	}
	let mut message = error_message(&stderr).unwrap_or_else(|| format!("exit status {status}"));
	// Without a JavaScript runtime, yt-dlp only warns and then misses the formats.
	if stderr.to_ascii_lowercase().contains(JS_RUNTIME) {
		message.push_str(&format!(" ({JS_RUNTIME})"));
	}
	Err(YouTubeError::Failed(message))
}

/// The last [`MAX_ERROR_BYTES`] of `output`, read to its end so that the program writing it never
/// waits for a full pipe.
fn tail(mut output: impl Read) -> String {
	let mut text = Vec::new();
	let mut buffer = [0; 8192];
	loop {
		match output.read(&mut buffer) {
			Ok(0) => break,
			Ok(read) => {
				text.extend_from_slice(&buffer[..read]);
				if text.len() > 2 * MAX_ERROR_BYTES {
					text.drain(..text.len() - MAX_ERROR_BYTES);
				}
			}
			Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
			Err(_) => break,
		}
	}
	let start = text.len().saturating_sub(MAX_ERROR_BYTES);
	String::from_utf8_lossy(&text[start..]).into_owned()
}

/// Hands the lines of `child`'s output to `line`. Returns `true` when `line` asked to stop.
fn read_lines(child: &mut Child, line: &mut impl FnMut(&str) -> bool) -> io::Result<bool> {
	let Some(stdout) = child.stdout.take() else {
		return Ok(false);
	};
	for text in BufReader::new(stdout).lines() {
		let text = text?;
		let text = text.trim();
		if !text.is_empty() && !line(text) {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Runs yt-dlp with `args` and parses each line it prints as a `T`, handing them to `each` until
/// it returns `false`.
pub(super) fn run_json<T: DeserializeOwned>(
	args: &[&str],
	mut each: impl FnMut(T) -> bool,
) -> Result<(), YouTubeError> {
	let mut invalid = None;
	run(args, |line| match serde_json::from_str(line) {
		Ok(value) => each(value),
		Err(err) => {
			invalid = Some(err);
			false
		}
	})?;
	invalid.map_or(Ok(()), |err| Err(YouTubeError::InvalidResponse(err)))
}

/// Runs yt-dlp with `args` and parses the first line it prints as a `T`.
pub(super) fn run_one<T: DeserializeOwned>(args: &[&str]) -> Result<T, YouTubeError> {
	let mut value = None;
	run_json(args, |first| {
		value = Some(first);
		false
	})?;
	value.ok_or_else(|| YouTubeError::Failed("yt-dlp printed nothing".to_owned()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn error_messages_lose_their_prefixes() {
		let stderr = "[youtube] Extracting URL: https://www.youtube.com/watch?v=xxxxxxxxxxx\n\
			ERROR: [youtube] xxxxxxxxxxx: Video unavailable. This video is private\n";
		assert_eq!(
			error_message(stderr).as_deref(),
			Some("Video unavailable. This video is private")
		);
		assert_eq!(
			error_message("ERROR: [youtube:tab] @nobody/playlists: Unable to download API page: HTTP Error 404")
				.as_deref(),
			Some("Unable to download API page: HTTP Error 404")
		);
		assert_eq!(
			error_message("ERROR: Unsupported URL: https://example.com").as_deref(),
			Some("Unsupported URL: https://example.com")
		);
		assert_eq!(error_message("WARNING: something\n"), None);
		assert_eq!(error_message("ERROR:   \n"), None);
	}

	#[test]
	fn the_end_of_long_error_output_is_kept() {
		let long = format!("{}ERROR: the end", "x".repeat(5 * MAX_ERROR_BYTES));
		let kept = tail(long.as_bytes());
		assert_eq!(kept.len(), MAX_ERROR_BYTES);
		assert!(kept.ends_with("ERROR: the end"));
		assert_eq!(tail(&b"short"[..]), "short");
	}

	#[test]
	fn failures_are_explained_to_the_user() {
		assert_eq!(
			describe_failure("Video unavailable. This video is private"),
			"この動画は非公開です"
		);
		assert!(describe_failure("Sign in to confirm your age.").contains("年齢制限"));
		assert!(describe_failure("Video unavailable").contains("見つかりません"));
		assert!(describe_failure("No supported JavaScript runtime could be found").contains("Deno"));
		assert!(describe_failure("Unable to download webpage: timed out").contains("接続"));
		let unknown = describe_failure("Something new");
		assert!(
			unknown.contains("Something new") && unknown.contains("更新"),
			"{unknown}"
		);
		assert!(YouTubeError::Missing.user_message().contains("yt-dlp"));
	}

	#[test]
	fn yt_dlp_also_finds_programs_beside_it() {
		let program = Path::new(if cfg!(windows) {
			r"C:\tools\yt-dlp.exe"
		} else {
			"/opt/tools/yt-dlp"
		});
		let path = child_path(program);
		let first = std::env::split_paths(&path).next();
		assert_eq!(first.as_deref(), program.parent());
	}

	/// Run with `cargo test -- --ignored youtube` to check against an installed yt-dlp.
	#[test]
	#[ignore = "runs yt-dlp"]
	fn youtube_runs_the_installed_yt_dlp() {
		assert!(is_installed());
		let mut lines = Vec::new();
		run(&["--version"], |line| {
			lines.push(line.to_owned());
			true
		})
		.unwrap();
		assert_eq!(lines.len(), 1, "{lines:?}");
		let err = run(&["--", "https://example.invalid/nothing"], |_| true).unwrap_err();
		assert!(matches!(err, YouTubeError::Failed(_)), "{err:?}");
	}
}
