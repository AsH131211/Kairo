//! GTK-independent filesystem services for Kairo.

mod archive;
mod device_copy;
#[cfg(feature = "hatchzip")]
mod hatchzip;
mod helper;
mod operations;
mod stats;
mod undo;

pub use archive::{ArchiveFormat, archive_stem, is_archive, unique_archive_path};
pub use device_copy::copy_files;
#[cfg(feature = "hatchzip")]
pub use hatchzip::{
	HATCHZIP_LARGE_THRESHOLD, HatchzipInspectError, HatchzipPlan, hatchzip_has_journal,
	hatchzip_inspect, hatchzip_restore, interrupted_archives, is_hatchzip_archive, verify_archive,
};
pub use helper::{
	AdminSession, AuthError, HelperEntry, default_sudo_binary, helper_main, serve_loop,
};
pub use operations::{
	ArchivePassword, Conflict, Job, Notice, Outcome, Progress, run, unique_copy_path,
};
pub use stats::{StatsProgress, StatsSnapshot, scan_stats};
pub use undo::{UndoChange, undo};

use gio::{glib, prelude::*};

pub async fn list(folder: &gio::File) -> Result<Vec<gio::FileInfo>, glib::Error> {
	let mut entries = Vec::new();
	list_batches(folder, |batch| entries.extend(batch)).await?;
	Ok(entries)
}

/// Yield the first screen promptly, then amortize GIO calls over larger batches.
pub async fn list_batches(
	folder: &gio::File,
	mut emit: impl FnMut(Vec<gio::FileInfo>),
) -> Result<(), glib::Error> {
	let enumerator = folder
        .enumerate_children_future(
            "time::modified-usec,standard::name,standard::display-name,standard::type,standard::is-hidden,standard::is-symlink,standard::size,standard::icon,standard::content-type,time::modified,trash::orig-path,trash::deletion-date",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::DEFAULT,
        )
        .await?;

	let mut size = 128;
	loop {
		let batch = enumerator
			.next_files_future(size, glib::Priority::DEFAULT)
			.await?;
		if batch.is_empty() {
			break;
		}
		emit(batch);
		size = 1024;
	}

	enumerator.close_future(glib::Priority::DEFAULT).await?;
	Ok(())
}
