//! The one line the front ends may show after a run that freed a lot of
//! space, asking for support. It never touches the network: the line is
//! decided from the bytes freed and a timestamp in the state folder, and the
//! link only opens when the person clicks it.
//!
//! The numbers and pages here mirror `site/support.json`, which the website
//! reads too; a test keeps the two the same.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// A run has to free at least this much before the line is shown.
pub const MIN_FREED: u64 = 5_000_000_000;

/// The line is shown at most once in this many days, across the app and the
/// command line.
pub const EVERY_DAYS: u64 = 30;

const EVERY_SECS: u64 = EVERY_DAYS * 24 * 60 * 60;

const PAGE_EN: &str = "https://hatchzip.dev/sponsor.html";
const PAGE_ZH: &str = "https://hatchzip.dev/zh-sponsor.html";

/// The sponsor page for a language tag or locale (`zh_CN`, `zh-Hant`,
/// `en_US.UTF-8`, `""`), marked with where the visit came from so the site's
/// analytics can tell the app's line from other links.
pub fn page(language: &str, source: &str) -> String {
	let base = if language.to_ascii_lowercase().starts_with("zh") {
		PAGE_ZH
	} else {
		PAGE_EN
	};
	format!("{base}?utm_source={source}")
}

/// Whether a run that freed `freed` bytes earns the line, when it was last
/// shown at `last` (Unix seconds) and it is `now`. A clock set back counts
/// as not yet due.
pub fn due(freed: u64, last: Option<u64>, now: u64) -> bool {
	freed >= min_freed() && last.is_none_or(|t| now >= t && now - t >= EVERY_SECS)
}

fn file() -> Option<PathBuf> {
	// The same switch that keeps the tests' extraction records away from
	// the person running them keeps this one away too.
	if cfg!(debug_assertions)
		&& let Some(d) = std::env::var_os("HATCHZIP_STATE_DIR")
	{
		return Some(PathBuf::from(d).join("support-shown"));
	}
	Some(crate::chosen::state_dir()?.join("support-shown"))
}

/// [`MIN_FREED`], which debug builds let the tests lower, since they can't
/// extract 5 GB to see the line.
fn min_freed() -> u64 {
	if cfg!(debug_assertions)
		&& let Some(min) = std::env::var("HATCHZIP_SUPPORT_MIN")
			.ok()
			.and_then(|v| v.parse().ok())
	{
		return min;
	}
	MIN_FREED
}

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| d.as_secs())
}

/// Decides whether to show the line after a run that freed `freed` bytes,
/// and if so records that it was shown, so the next one waits
/// [`EVERY_DAYS`]. Without a state folder, or when the record can't be
/// written, the line is not shown: better silent than shown on every run.
pub fn claim(freed: u64) -> bool {
	// The common case reads nothing from disk.
	if freed < min_freed() {
		return false;
	}
	let Some(file) = file() else {
		return false;
	};
	let last = std::fs::read_to_string(&file)
		.ok()
		.and_then(|s| s.trim().parse().ok());
	let now = now();
	if !due(freed, last, now) {
		return false;
	}
	if let Some(dir) = file.parent() {
		let _ = std::fs::create_dir_all(dir);
	}
	std::fs::write(&file, now.to_string()).is_ok()
}
