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
	hatchzip_inspect, hatchzip_restore, is_hatchzip_archive,
};
pub use helper::{
	AdminSession, AuthError, HelperEntry, default_sudo_binary, helper_main, serve_loop,
};
pub use operations::{Job, Outcome, Progress, run, unique_copy_path};
pub use stats::{StatsProgress, StatsSnapshot, scan_stats};
pub use undo::{UndoChange, undo};

use gio::{glib, prelude::*};

pub async fn list(folder: &gio::File) -> Result<Vec<gio::FileInfo>, glib::Error> {
	let enumerator = folder
        .enumerate_children_future(
            "standard::name,standard::display-name,standard::type,standard::is-hidden,standard::is-symlink,standard::size,standard::icon,standard::content-type,time::modified,trash::orig-path,trash::deletion-date",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::DEFAULT,
        )
        .await?;

	let mut entries = Vec::new();
	loop {
		let batch = enumerator
			.next_files_future(256, glib::Priority::DEFAULT)
			.await?;
		if batch.is_empty() {
			break;
		}
		entries.extend(batch);
	}

	enumerator.close_future(glib::Priority::DEFAULT).await?;
	Ok(entries)
}
