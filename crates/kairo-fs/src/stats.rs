use std::{
	fs,
	os::unix::fs::MetadataExt,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

use gio::prelude::*;

#[derive(Default)]
pub struct StatsProgress {
	pub files: AtomicU64,
	pub folders: AtomicU64,
	pub symlinks: AtomicU64,
	pub total_bytes: AtomicU64,
	pub allocated_bytes: AtomicU64,
	pub unreadable: AtomicU64,
	pub done: AtomicBool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
	pub files: u64,
	pub folders: u64,
	pub symlinks: u64,
	pub total_bytes: u64,
	pub allocated_bytes: u64,
	pub unreadable: u64,
	pub done: bool,
}

impl StatsProgress {
	pub fn snapshot(&self) -> StatsSnapshot {
		let done = self.done.load(Ordering::Acquire);
		StatsSnapshot {
			files: self.files.load(Ordering::Relaxed),
			folders: self.folders.load(Ordering::Relaxed),
			symlinks: self.symlinks.load(Ordering::Relaxed),
			total_bytes: self.total_bytes.load(Ordering::Relaxed),
			allocated_bytes: self.allocated_bytes.load(Ordering::Relaxed),
			unreadable: self.unreadable.load(Ordering::Relaxed),
			done,
		}
	}
}

/// Scans `paths` recursively without following symlinks, updating `progress` until complete or cancelled.
pub fn scan_stats(
	paths: Vec<PathBuf>,
	cancel: &gio::Cancellable,
	progress: &Arc<StatsProgress>,
	include_roots_in_counts: bool,
) {
	for path in paths {
		if cancel.is_cancelled() {
			break;
		}
		walk(&path, cancel, progress, include_roots_in_counts);
	}
	progress
		.done
		.store(!cancel.is_cancelled(), Ordering::Release);
}

fn walk(path: &Path, cancel: &gio::Cancellable, progress: &StatsProgress, count_dir: bool) {
	if cancel.is_cancelled() {
		return;
	}
	let Ok(meta) = fs::symlink_metadata(path) else {
		progress.unreadable.fetch_add(1, Ordering::Relaxed);
		return;
	};
	let file_type = meta.file_type();
	if file_type.is_symlink() {
		progress.symlinks.fetch_add(1, Ordering::Relaxed);
		progress
			.total_bytes
			.fetch_add(meta.len(), Ordering::Relaxed);
		progress
			.allocated_bytes
			.fetch_add(meta.blocks().saturating_mul(512), Ordering::Relaxed);
		return;
	}
	if file_type.is_dir() {
		if count_dir {
			progress.folders.fetch_add(1, Ordering::Relaxed);
		}
		progress
			.allocated_bytes
			.fetch_add(meta.blocks().saturating_mul(512), Ordering::Relaxed);
		let Ok(entries) = fs::read_dir(path) else {
			progress.unreadable.fetch_add(1, Ordering::Relaxed);
			return;
		};
		for entry in entries {
			if cancel.is_cancelled() {
				return;
			}
			match entry {
				Ok(entry) => walk(&entry.path(), cancel, progress, true),
				Err(_) => {
					progress.unreadable.fetch_add(1, Ordering::Relaxed);
				}
			}
		}
	} else {
		progress.files.fetch_add(1, Ordering::Relaxed);
		progress
			.total_bytes
			.fetch_add(meta.len(), Ordering::Relaxed);
		progress
			.allocated_bytes
			.fetch_add(meta.blocks().saturating_mul(512), Ordering::Relaxed);
	}
}
