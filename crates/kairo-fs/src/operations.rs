use std::{
	collections::BTreeMap,
	ffi::{CString, OsStr, OsString},
	fs::{self, DirBuilder, File, FileTimes, OpenOptions},
	io,
	os::fd::AsRawFd,
	os::unix::{
		ffi::OsStrExt,
		fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
	},
	path::{Component, Path, PathBuf},
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
};

use gio::{glib, prelude::*};

#[cfg(feature = "hatchzip")]
use crate::hatchzip;
use crate::{
	archive::{self, ArchiveFormat},
	undo::{Identity, UndoChange},
};

#[derive(Clone)]
pub struct ArchivePassword(zeroize::Zeroizing<String>);
impl From<String> for ArchivePassword {
	fn from(value: String) -> Self {
		Self(zeroize::Zeroizing::new(value))
	}
}
impl std::ops::Deref for ArchivePassword {
	type Target = str;
	fn deref(&self) -> &str {
		&self.0
	}
}
impl std::fmt::Debug for ArchivePassword {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("[redacted]")
	}
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
	Finished(String),
	Paused,
}
#[derive(Clone, Debug)]
pub enum Job {
	Create {
		folder: PathBuf,
		name: String,
		directory: bool,
	},
	Rename {
		source: PathBuf,
		name: String,
	},
	Transfer {
		sources: Vec<PathBuf>,
		folder: PathBuf,
		moving: bool,
	},
	Duplicate {
		sources: Vec<PathBuf>,
		folder: PathBuf,
	},
	Trash(Vec<PathBuf>),
	Delete(Vec<PathBuf>),
	SetPermissions {
		path: PathBuf,
		mode: u32,
	},
	Compress {
		sources: Vec<PathBuf>,
		archive: PathBuf,
		format: ArchiveFormat,
	},
	Extract {
		archive: PathBuf,
		destination: PathBuf,
		create_subfolder: bool,
	},
	ExtractAll {
		archives: Vec<PathBuf>,
		destination: PathBuf,
	},
	#[cfg(feature = "hatchzip")]
	HatchzipExtract {
		archive: PathBuf,
		destination: PathBuf,
		keep_archive: bool,
		replace_existing: bool,
		password: Option<ArchivePassword>,
	},
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
	Skip,
	KeepBoth,
	Replace,
	Cancel,
}
#[derive(Default)]
pub struct Progress {
	pub skipped: AtomicU64,
	pub paused: std::sync::atomic::AtomicBool,
	conflict: Option<Box<dyn Fn(PathBuf) -> Conflict + Send + Sync>>,
	pub(crate) notice: Mutex<Option<Notice>>,
	pub entry: Mutex<Option<PathBuf>>,
	pub initial_bytes: AtomicU64,
	pub completed: AtomicU64,
	pub bytes: AtomicU64,
	pub total_bytes: AtomicU64,
	undo: Option<Mutex<Vec<UndoChange>>>,
}

impl Progress {
	pub fn on_conflict(&mut self, handler: impl Fn(PathBuf) -> Conflict + Send + Sync + 'static) {
		self.conflict = Some(Box::new(handler));
	}
	pub(crate) fn checkpoint(&self, cancel: &gio::Cancellable) {
		while self.paused.load(Ordering::Relaxed) && !cancel.is_cancelled() {
			std::thread::sleep(std::time::Duration::from_millis(50));
		}
	}
	pub fn with_undo() -> Self {
		Self {
			undo: Some(Mutex::default()),
			..Self::default()
		}
	}

	pub fn take_undo(&self) -> Vec<UndoChange> {
		self
			.undo
			.as_ref()
			.and_then(|changes| {
				changes
					.lock()
					.ok()
					.map(|mut changes| std::mem::take(&mut *changes))
			})
			.unwrap_or_default()
	}

	fn record_undo(&self, change: impl FnOnce() -> Option<UndoChange>) {
		if let Some(changes) = &self.undo
			&& let Some(change) = change()
			&& let Ok(mut changes) = changes.lock()
		{
			changes.push(change);
		}
	}
}

#[derive(Clone, Debug)]
pub struct Outcome {
	pub notice: Option<Notice>,
	pub completed: u64,
	pub error: Option<String>,
	pub permission_denied: bool,
}

pub async fn run(
	job: Job,
	cancel: gio::Cancellable,
	progress: std::sync::Arc<Progress>,
) -> Outcome {
	let worker_progress = progress.clone();
	let result = gio::spawn_blocking(move || execute(job, &cancel, &worker_progress)).await;

	Outcome {
		notice: progress.notice.lock().unwrap().take(),
		completed: progress.completed.load(Ordering::Relaxed),
		error: match &result {
			Ok(Ok(())) => None,
			Ok(Err(error)) => Some(error.message.clone()),
			Err(_) => Some("The file operation worker stopped unexpectedly".into()),
		},
		permission_denied: matches!(result, Ok(Err(error)) if error.permission_denied),
	}
}

pub(crate) fn run_blocking(job: Job) -> Outcome {
	let progress = Arc::new(Progress::default());
	let cancel = gio::Cancellable::new();
	let result = execute(job, &cancel, &progress);
	Outcome {
		notice: progress.notice.lock().unwrap().take(),
		completed: progress.completed.load(Ordering::Relaxed),
		error: result.as_ref().err().map(|e| e.message.clone()),
		permission_denied: matches!(result, Err(error) if error.permission_denied),
	}
}

pub fn unique_copy_path(folder: &Path, name: &OsStr, is_dir: bool) -> io::Result<PathBuf> {
	let (stem, ext) = split_copy_name(name, is_dir);
	for index in 1u32.. {
		let mut candidate_name = stem.clone();
		if index == 1 {
			candidate_name.push(" (Copy)");
		} else {
			candidate_name.push(format!(" (Copy {index})"));
		}
		candidate_name.push(&ext);
		let candidate = folder.join(&candidate_name);
		if path_available(&candidate)? {
			return Ok(candidate);
		}
	}
	unreachable!()
}

pub(crate) fn path_available(path: &Path) -> io::Result<bool> {
	match fs::symlink_metadata(path) {
		Ok(_) => Ok(false),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
		Err(error) => Err(error),
	}
}

fn split_copy_name(name: &OsStr, is_dir: bool) -> (OsString, OsString) {
	if is_dir {
		return (name.to_os_string(), OsString::new());
	}
	let Some(text) = name.to_str() else {
		return (name.to_os_string(), OsString::new());
	};
	for compound in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
		if text.len() > compound.len() && text.to_ascii_lowercase().ends_with(compound) {
			let split = text.len() - compound.len();
			return (
				OsString::from(&text[..split]),
				OsString::from(&text[split..]),
			);
		}
	}
	if let Some(dot) = text.rfind('.')
		&& dot > 0
		&& dot + 1 < text.len()
	{
		return (OsString::from(&text[..dot]), OsString::from(&text[dot..]));
	}
	(name.to_os_string(), OsString::new())
}

struct OpError {
	message: String,
	permission_denied: bool,
}

impl OpError {
	fn msg(message: impl Into<String>) -> Self {
		Self {
			message: message.into(),
			permission_denied: false,
		}
	}

	fn io(prefix: impl std::fmt::Display, error: io::Error) -> Self {
		let permission_denied = error.kind() == io::ErrorKind::PermissionDenied
			|| matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM));
		Self {
			message: format!("{prefix} · {error}"),
			permission_denied,
		}
	}

	fn glib(prefix: impl std::fmt::Display, error: glib::Error) -> Self {
		let permission_denied = error.matches(gio::IOErrorEnum::PermissionDenied);
		Self {
			message: format!("{prefix} · {error}"),
			permission_denied,
		}
	}

	fn from_str_error(message: String) -> Self {
		let lower = message.to_ascii_lowercase();
		let permission_denied = lower.contains("permission denied")
			|| lower.contains("operation not permitted")
			|| lower.contains("os error 13")
			|| lower.contains("os error 1)");
		Self {
			message,
			permission_denied,
		}
	}
}

fn execute(job: Job, cancel: &gio::Cancellable, progress: &Arc<Progress>) -> Result<(), OpError> {
	let cancelled = || {
		progress.checkpoint(cancel);
		cancel
			.set_error_if_cancelled()
			.map_err(|error| OpError::msg(error.to_string()))
	};
	let completed = || {
		progress.completed.fetch_add(1, Ordering::Relaxed);
	};
	cancelled()?;

	match job {
		Job::Create {
			folder,
			name,
			directory,
		} => {
			let path = named_child(&folder, &name).map_err(|error| OpError::msg(error.to_string()))?;
			let result = if directory {
				fs::create_dir(&path)
			} else {
				OpenOptions::new()
					.write(true)
					.create_new(true)
					.open(&path)
					.map(drop)
			};
			result.map_err(|error| OpError::io(path.display(), error))?;
			progress.record_undo(|| UndoChange::created(path));
			completed();
		}
		Job::Rename { source, name } => {
			let folder = source
				.parent()
				.ok_or_else(|| OpError::msg("The root cannot be renamed"))?;
			let target = named_child(folder, &name).map_err(|error| OpError::msg(error.to_string()))?;
			if source != target {
				rename_entry(&source, &target).map_err(|error| OpError::io(target.display(), error))?;
				progress.record_undo(|| UndoChange::moved(source, target));
			}
			completed();
		}
		Job::Transfer {
			sources,
			folder,
			moving,
		} => {
			for source in sources {
				cancelled()?;
				let name = source
					.file_name()
					.ok_or_else(|| OpError::msg("The root cannot be transferred"))?;
				let mut target = folder.join(name);
				let mut backup = None;
				if let Some(resolve) = &progress.conflict
					&& let Ok(existing) = fs::symlink_metadata(&target)
				{
					let choice = resolve(target.clone());
					cancelled()?;
					match choice {
						Conflict::Cancel => return Err(OpError::msg("Transfer cancelled")),
						Conflict::Skip => {
							progress.skipped.fetch_add(1, Ordering::Relaxed);
							continue;
						}
						Conflict::KeepBoth => {
							target = unique_copy_path(
								&folder,
								name,
								fs::symlink_metadata(&source).is_ok_and(|m| m.is_dir()),
							)
							.map_err(|e| OpError::io(folder.display(), e))?;
						}
						Conflict::Replace => {
							let src =
								fs::symlink_metadata(&source).map_err(|e| OpError::io(source.display(), e))?;
							if (src.dev(), src.ino()) == (existing.dev(), existing.ino())
								|| (existing.is_dir()
									&& is_same_or_descendant(&target, source.parent().unwrap_or(&source))
										.map_err(OpError::msg)?)
								|| (src.is_dir()
									&& is_same_or_descendant(&source, &folder).map_err(OpError::msg)?)
							{
								return Err(OpError::msg(
									"Cannot replace an item with itself or its contents",
								));
							}
							let old = unique_copy_path(&folder, name, existing.is_dir())
								.map_err(|e| OpError::io(folder.display(), e))?;
							rename_exclusive(&target, &old).map_err(|e| OpError::io(target.display(), e))?;
							if !fs::symlink_metadata(&old)
								.is_ok_and(|m| (m.dev(), m.ino()) == (existing.dev(), existing.ino()))
							{
								let _ = rename_exclusive(&old, &target);
								return Err(OpError::msg(format!(
									"Destination changed during replacement · check {}",
									old.display()
								)));
							}
							backup = Some(old);
						}
					}
				}
				let transfer = (|| -> Result<(), OpError> {
					let description = || format!("{} → {}", source.display(), target.display());
					if moving {
						match rename_exclusive(&source, &target) {
							Ok(()) => {}
							Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
								move_across_mounts(&source, &target, cancel, progress)
									.map_err(|error| OpError::msg(format!("{} · {error}", description())))?;
							}
							Err(error) => return Err(OpError::io(description(), error)),
						}
					} else {
						copy(&source, &target, cancel, progress, false, |_| Ok(()))
							.map_err(|error| OpError::from_str_error(format!("{} · {error}", description())))?;
					}
					Ok(())
				})();
				if let Err(mut error) = transfer {
					if let Some(old) = backup
						&& let Err(e) = rename_exclusive(&old, &target)
					{
						error
							.message
							.push_str(&format!(" · Previous item kept at {} · {e}", old.display()));
					}
					return Err(error);
				}
				progress.record_undo(|| {
					let change = if moving {
						UndoChange::moved(source, target.clone())
					} else {
						UndoChange::created(target.clone())
					}?;
					if let Some(old) = backup {
						change.with_backup(old, target)
					} else {
						Some(change)
					}
				});
				completed();
			}
		}
		Job::Duplicate { sources, folder } => {
			for source in sources {
				cancelled()?;
				let name = source
					.file_name()
					.ok_or_else(|| OpError::msg("The root cannot be duplicated"))?;
				let is_dir = fs::symlink_metadata(&source)
					.map_err(|error| OpError::io(source.display(), error))?
					.file_type()
					.is_dir();
				let target = unique_copy_path(&folder, name, is_dir)
					.map_err(|error| OpError::io(folder.display(), error))?;
				copy(&source, &target, cancel, progress, false, |_| Ok(())).map_err(|error| {
					OpError::from_str_error(format!(
						"{} → {} · {error}",
						source.display(),
						target.display()
					))
				})?;
				progress.record_undo(|| UndoChange::created(target));
				completed();
			}
		}
		Job::Trash(sources) => {
			for source in sources {
				cancelled()?;
				let identity = progress
					.undo
					.as_ref()
					.and_then(|_| Identity::read(&source).ok());
				gio::File::for_path(&source)
					.trash(Some(cancel))
					.map_err(|error| OpError::glib(source.display(), error))?;
				progress.record_undo(|| identity.map(|identity| UndoChange::trashed(source, identity)));
				completed();
			}
		}
		Job::Delete(sources) => {
			for source in sources {
				cancelled()?;
				delete_entry(&source, cancel)
					.map_err(|error| OpError::from_str_error(format!("{} · {error}", source.display())))?;
				completed();
			}
		}
		Job::SetPermissions { path, mode } => {
			change_permissions(&path, mode).map_err(|error| OpError::io(path.display(), error))?;
			completed();
		}
		Job::Compress {
			sources,
			archive,
			format,
		} => {
			archive::compress(&sources, &archive, format, cancel, progress)
				.map_err(OpError::from_str_error)?;
			progress.record_undo(|| UndoChange::created(archive));
		}
		Job::Extract {
			archive,
			destination,
			create_subfolder,
		} => {
			archive::extract(&archive, &destination, create_subfolder, cancel, progress)
				.map_err(OpError::from_str_error)?;
		}
		Job::ExtractAll {
			archives,
			destination,
		} => {
			for archive in archives {
				cancelled()?;
				archive::extract(&archive, &destination, false, cancel, progress)
					.map_err(OpError::from_str_error)?;
			}
		}
		#[cfg(feature = "hatchzip")]
		Job::HatchzipExtract {
			archive,
			destination,
			keep_archive,
			replace_existing,
			password,
		} => {
			hatchzip::extract(
				&archive,
				&destination,
				keep_archive,
				replace_existing,
				password.as_deref(),
				cancel,
				progress,
			)
			.map_err(OpError::from_str_error)?;
		}
	}
	Ok(())
}

fn change_permissions(path: &Path, mode: u32) -> io::Result<()> {
	// O_PATH pins the entry without requiring read access. Never follow the final symlink.
	let target = OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
		.open(path)?;
	if target.metadata()?.is_symlink() {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"Cannot change permissions of a symbolic link",
		));
	}
	let fd_path = PathBuf::from(format!("/proc/self/fd/{}", target.as_raw_fd()));
	fs::set_permissions(fd_path, fs::Permissions::from_mode(mode & 0o7777))
}

fn delete_entry(path: &Path, cancel: &gio::Cancellable) -> Result<(), String> {
	cancel
		.set_error_if_cancelled()
		.map_err(|error| error.to_string())?;
	let meta = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
	if meta.file_type().is_dir() {
		for entry in fs::read_dir(path).map_err(|error| error.to_string())? {
			let entry = entry.map_err(|error| error.to_string())?;
			delete_entry(&entry.path(), cancel)?;
		}
		fs::remove_dir(path).map_err(|error| error.to_string())?;
	} else {
		fs::remove_file(path).map_err(|error| error.to_string())?;
	}
	Ok(())
}

fn named_child(folder: &Path, name: &str) -> io::Result<PathBuf> {
	let path = Path::new(name);
	match path.components().next() {
		Some(Component::Normal(part)) if part == path.as_os_str() => Ok(folder.join(part)),
		_ => Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"Enter a single file name",
		)),
	}
}

pub(crate) fn rename_exclusive(source: &Path, target: &Path) -> io::Result<()> {
	match rename_noreplace(source, target) {
		Err(error) if no_replace_unsupported(&error) => link_then_unlink(source, target),
		result => result,
	}
}

// Linux requires write access to a directory itself when rename updates its parent.
pub(crate) fn rename_staged_entry(
	source: &Path,
	target: &Path,
	rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
	let error = match rename(source, target) {
		Err(error) if error.kind() == io::ErrorKind::PermissionDenied => error,
		result => return result,
	};
	let Ok(dir) = OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
		.open(source)
	else {
		return Err(error);
	};
	let original = dir.metadata()?.permissions();
	let mode = original.mode();
	if mode & 0o200 != 0 {
		return Err(error);
	}
	dir.set_permissions(fs::Permissions::from_mode(mode | 0o200))?;
	let result = rename(source, target);
	dir.set_permissions(original).map_err(|error| {
		let path = if result.is_ok() { target } else { source };
		io::Error::other(format!(
			"Could not restore permissions on {} · {error}",
			path.display()
		))
	})?;
	result
}

fn no_replace_unsupported(error: &io::Error) -> bool {
	matches!(
		error.raw_os_error(),
		Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
	)
}

fn rename_noreplace(source: &Path, target: &Path) -> io::Result<()> {
	let source_c = CString::new(source.as_os_str().as_bytes())?;
	let target_c = CString::new(target.as_os_str().as_bytes())?;

	// Both pointers refer to live, nul-terminated paths for the duration of the call.
	let result = unsafe {
		libc::renameat2(
			libc::AT_FDCWD,
			source_c.as_ptr(),
			libc::AT_FDCWD,
			target_c.as_ptr(),
			libc::RENAME_NOREPLACE,
		)
	};
	if result == 0 {
		return Ok(());
	}
	Err(io::Error::last_os_error())
}

fn link_then_unlink(source: &Path, target: &Path) -> io::Result<()> {
	if !path_available(target)? {
		return Err(io::ErrorKind::AlreadyExists.into());
	}
	if fs::symlink_metadata(source)?.is_dir() {
		// A separate existence check and plain rename could replace an empty directory.
		return Err(io::Error::new(
			io::ErrorKind::Unsupported,
			"This filesystem cannot rename folders without risking an overwrite",
		));
	}
	let parent = source.parent().ok_or(io::ErrorKind::InvalidInput)?;
	let staging = private_staging(parent, "rename")?;
	let pinned = staging.join("pinned");
	let retired = staging.join("original");
	// Pin the source inode and check hard-link support before touching the original name.
	if let Err(error) = fs::hard_link(source, &pinned).and_then(|()| fs::rename(source, &retired)) {
		let _ = remove_private_staging(&staging);
		return Err(error);
	}

	let publish = (|| {
		let expected = fs::symlink_metadata(&pinned)?;
		let actual = fs::symlink_metadata(&retired)?;
		if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
			return Err(io::Error::other("The source changed during the rename"));
		}
		// link(2) publishes exclusively, including when a target appeared after the first check.
		fs::hard_link(&retired, target)
	})();
	if let Err(error) = publish {
		if let Err(restore) = fs::hard_link(&retired, source) {
			return Err(io::Error::other(format!(
				"{error} · could not restore {} · retained in {} · {restore}",
				source.display(),
				staging.display()
			)));
		}
		let _ = remove_private_staging(&staging);
		return Err(error);
	}

	remove_private_staging(&staging).map_err(|error| {
		io::Error::other(format!(
			"Renamed to {} · could not clean up {} · {error}",
			target.display(),
			staging.display()
		))
	})
}

pub(crate) fn rename_entry(source: &Path, target: &Path) -> io::Result<()> {
	let error = match rename_exclusive(source, target) {
		Ok(()) => return Ok(()),
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => error,
		Err(error) => return Err(error),
	};
	let parent = source.parent().ok_or(io::ErrorKind::InvalidInput)?;
	let old = fs::symlink_metadata(source)?;
	let new = fs::symlink_metadata(target)?;
	if (old.dev(), old.ino()) != (new.dev(), new.ino()) {
		return Err(error);
	}
	// An actual second directory entry can be a hard link, and must never be replaced.
	for entry in fs::read_dir(parent)? {
		if Some(entry?.file_name().as_os_str()) == target.file_name() {
			return Err(error);
		}
	}
	let staging = private_staging(parent, "rename")?;
	let payload = staging.join("payload");
	if let Err(error) = rename_exclusive(source, &payload) {
		let _ = fs::remove_dir(&staging);
		return Err(error);
	}
	match rename_exclusive(&payload, target) {
		Ok(()) => {
			let _ = fs::remove_dir(&staging);
			Ok(())
		}
		Err(error) => {
			restore_staged_source(&staging, &payload, source)?;
			Err(error)
		}
	}
}

pub(crate) fn private_staging(parent: &Path, purpose: &str) -> io::Result<PathBuf> {
	let staging = parent.join(format!(".kairo-{purpose}-{}", glib::uuid_string_random()));
	DirBuilder::new().mode(0o700).create(&staging)?;
	Ok(staging)
}

/// Remove only a private staging tree. Archived or copied directory modes can make it unwritable.
pub(crate) fn remove_private_staging(staging: &Path) -> io::Result<()> {
	match fs::remove_dir_all(staging) {
		Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
			make_staged_dirs_writable(staging)?;
			fs::remove_dir_all(staging)
		}
		result => result,
	}
}

fn make_staged_dirs_writable(path: &Path) -> io::Result<()> {
	let meta = fs::symlink_metadata(path)?;
	if meta.is_dir() {
		fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
		for entry in fs::read_dir(path)? {
			make_staged_dirs_writable(&entry?.path())?;
		}
	}
	Ok(())
}

fn restore_staged_source(staging: &Path, payload: &Path, source: &Path) -> io::Result<()> {
	rename_exclusive(payload, source).map_err(|error| {
		io::Error::other(format!(
			"Could not restore {} · original data is in {} · {error}",
			source.display(),
			payload.display()
		))
	})?;
	let _ = fs::remove_dir(staging);
	Ok(())
}

pub(crate) fn mount_id(path: &Path) -> io::Result<u64> {
	let path = CString::new(path.as_os_str().as_bytes())?;
	let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
	// The path and output buffer remain valid for the call.
	if unsafe {
		libc::statx(
			libc::AT_FDCWD,
			path.as_ptr(),
			libc::AT_SYMLINK_NOFOLLOW,
			libc::STATX_MNT_ID,
			stat.as_mut_ptr(),
		)
	} != 0
	{
		return Err(io::Error::last_os_error());
	}
	let stat = unsafe { stat.assume_init() };
	if stat.stx_mask & libc::STATX_MNT_ID == 0 {
		return Err(io::Error::new(
			io::ErrorKind::Unsupported,
			"Could not identify the filesystem mount",
		));
	}
	Ok(stat.stx_mnt_id)
}

#[derive(PartialEq, Eq)]
pub(crate) struct MoveEntry {
	device: u64,
	inode: u64,
	mode: u32,
	size: u64,
	modified: (i64, i64),
	changed: Option<(i64, i64)>,
}

pub(crate) fn snapshot_move_source(
	root: &Path,
	mount: u64,
	cancel: &gio::Cancellable,
	retired: bool,
) -> Result<BTreeMap<PathBuf, MoveEntry>, String> {
	let mut entries = BTreeMap::new();
	let mut pending = vec![PathBuf::new()];
	while let Some(relative) = pending.pop() {
		cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())?;
		let path = if relative.as_os_str().is_empty() {
			root.to_path_buf()
		} else {
			root.join(&relative)
		};
		let meta = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
		if mount_id(&path).map_err(|error| error.to_string())? != mount {
			return Err(format!("Cannot move a mounted entry · {}", path.display()));
		}
		if meta.is_dir() {
			for entry in fs::read_dir(&path).map_err(|error| error.to_string())? {
				pending.push(relative.join(entry.map_err(|error| error.to_string())?.file_name()));
			}
		}
		let is_root = relative.as_os_str().is_empty();
		entries.insert(
			relative,
			MoveEntry {
				device: meta.dev(),
				inode: meta.ino(),
				mode: meta.mode(),
				size: meta.size(),
				modified: (meta.mtime(), meta.mtime_nsec()),
				// Retiring the source with rename updates ctime on the root entry.
				changed: (!is_root || !retired).then(|| (meta.ctime(), meta.ctime_nsec())),
			},
		);
	}
	Ok(entries)
}

pub(crate) fn move_across_mounts(
	source: &Path,
	target: &Path,
	cancel: &gio::Cancellable,
	progress: &Progress,
) -> Result<(), String> {
	let parent = source.parent().ok_or("The source has no parent")?;
	let mount = mount_id(&fs::canonicalize(parent).map_err(|error| error.to_string())?)
		.map_err(|error| error.to_string())?;
	match path_available(target) {
		Ok(true) => {}
		Ok(false) => return Err("The destination already exists".into()),
		Err(error) => return Err(error.to_string()),
	}
	let mut original = snapshot_move_source(source, mount, cancel, false)?;
	let staging = private_staging(parent, "move").map_err(|error| error.to_string())?;
	let payload = staging.join("payload");

	let mut published = None;
	let result = copy(source, target, cancel, progress, true, |staged| {
		sync_copied_tree(staged, cancel).map_err(|error| error.to_string())?;
		verify_copy(source, staged, cancel, progress)
			.map_err(|e| format!("Verifying {} · {e}", target.display()))?;
		let target_mount = mount_id(staged).map_err(|e| e.to_string())?;
		published = Some((
			target_mount,
			snapshot_move_source(staged, target_mount, cancel, true)?,
		));
		if original != snapshot_move_source(source, mount, cancel, false)? {
			return Err("The source changed while it was being copied".into());
		}
		Ok(())
	});
	if let Err(error) = result {
		let _ = fs::remove_dir(&staging);
		return Err(error);
	}

	if let Err(error) = target
		.parent()
		.ok_or(io::ErrorKind::InvalidInput.into())
		.and_then(File::open)
		.and_then(|dir| dir.sync_all())
	{
		let _ = fs::remove_dir(&staging);
		return Err(format!(
			"Copied to {} and kept the original because the destination could not be synced · {error}",
			target.display()
		));
	}

	// Publication is the commit point. Never remove the destination on a cleanup failure.
	if let Err(error) = rename_staged_entry(source, &payload, |old, new| fs::rename(old, new)) {
		let _ = fs::remove_dir(&staging);
		return Err(format!(
			"Copied to {} but could not retire the original · {error}",
			target.display()
		));
	}
	let cleanup_cancel = gio::Cancellable::new();
	original
		.get_mut(Path::new(""))
		.expect("source snapshot has a root")
		.changed = None;
	if !snapshot_move_source(&payload, mount, &cleanup_cancel, true)
		.is_ok_and(|current| current == original)
	{
		restore_staged_source(&staging, &payload, source).map_err(|error| error.to_string())?;
		return Err(
			"Copied to the destination and kept the original because it changed during the move".into(),
		);
	}
	let (target_mount, expected) = published.expect("copy validated before publication");
	if !snapshot_move_source(target, target_mount, cancel, true)
		.is_ok_and(|snapshot| snapshot == expected)
	{
		restore_staged_source(&staging, &payload, source).map_err(|e| e.to_string())?;
		return Err("Destination changed or transfer cancelled · original kept".into());
	}
	// The source is already backed by a synced destination. Remove the private original,
	// including user-owned read-only directories that need their mode relaxed to unlink children.
	remove_private_staging(&staging).map_err(|error| {
		format!(
			"Copied to {} but could not clean up the original · remaining data is in {} · {error}",
			target.display(),
			staging.display()
		)
	})
}

fn verify_copy(
	source: &Path,
	target: &Path,
	cancel: &gio::Cancellable,
	progress: &Progress,
) -> io::Result<()> {
	use std::io::Read;
	let mismatch = || io::Error::other("Copied data differs from the original");
	let mut pending = vec![(source.to_owned(), target.to_owned())];
	let mut a = vec![0; 256 * 1024];
	let mut b = vec![0; a.len()];
	while let Some((src, dst)) = pending.pop() {
		progress.checkpoint(cancel);
		if cancel.is_cancelled() {
			return Err(io::Error::other("Verification cancelled"));
		}
		let from = fs::symlink_metadata(&src)?;
		let to = fs::symlink_metadata(&dst)?;
		if from.file_type() != to.file_type() {
			return Err(mismatch());
		}
		if from.is_dir() {
			for item in fs::read_dir(src)? {
				let item = item?;
				pending.push((item.path(), dst.join(item.file_name())));
			}
		} else if from.is_symlink() {
			if fs::read_link(src)? != fs::read_link(dst)? {
				return Err(mismatch());
			}
		} else {
			if !from.is_file() || from.len() != to.len() {
				return Err(mismatch());
			}
			let open = |p| {
				OpenOptions::new()
					.read(true)
					.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
					.open(p)
			};
			let mut left = open(src)?;
			let mut right = open(dst)?;
			loop {
				progress.checkpoint(cancel);
				if cancel.is_cancelled() {
					return Err(io::Error::other("Verification cancelled"));
				}
				let n = left.read(&mut a)?;
				if n == 0 {
					break;
				}
				right.read_exact(&mut b[..n])?;
				if a[..n] != b[..n] {
					return Err(mismatch());
				}
			}
		}
	}
	Ok(())
}
fn sync_copied_tree(path: &Path, cancel: &gio::Cancellable) -> io::Result<()> {
	if cancel.is_cancelled() {
		return Err(io::Error::other("Operation was cancelled"));
	}
	let meta = fs::symlink_metadata(path)?;
	if meta.is_symlink() {
		return Ok(());
	}
	if meta.is_dir() {
		for entry in fs::read_dir(path)? {
			sync_copied_tree(&entry?.path(), cancel)?;
		}
	}
	File::open(path)?.sync_all()
}

fn copy(
	source: &Path,
	target: &Path,
	cancel: &gio::Cancellable,
	progress: &Progress,
	moving: bool,
	before_publish: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
	let meta = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
	let kind = meta.file_type();
	if !kind.is_symlink() && !kind.is_file() && !kind.is_dir() {
		return Err("Copy supports files, folders, and symbolic links".into());
	}

	let folder = target.parent().ok_or("The destination has no parent")?;
	if kind.is_dir() && is_same_or_descendant(source, folder)? {
		return Err("Cannot copy a folder into itself".into());
	}

	let staging = private_staging(folder, "copy").map_err(|error| error.to_string())?;
	let staged = staging.join("payload");

	progress.total_bytes.store(0, Ordering::Relaxed);
	progress.bytes.store(0, Ordering::Relaxed);
	let result = if kind.is_dir() {
		copy_dir_tree(
			source,
			&staged,
			cancel,
			progress,
			moving,
			&mut BTreeMap::new(),
		)
	} else {
		copy_leaf(source, &staged, cancel, progress, moving)
	}
	.and_then(|()| before_publish(&staged))
	.and_then(|()| {
		cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())
	})
	.and_then(|()| {
		rename_staged_entry(&staged, target, rename_exclusive).map_err(|error| error.to_string())
	});

	if let Err(error) = remove_private_staging(&staging) {
		eprintln!(
			"Kairo could not remove staging directory {}: {error}",
			staging.display()
		);
	}

	result
}

fn copy_leaf(
	source: &Path,
	staged: &Path,
	cancel: &gio::Cancellable,
	progress: &Progress,
	moving: bool,
) -> Result<(), String> {
	let meta = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
	if meta.file_type().is_symlink() {
		let link_target = fs::read_link(source).map_err(|error| error.to_string())?;
		return symlink(link_target, staged).map_err(|error| error.to_string());
	}
	*progress.entry.lock().unwrap() = Some(source.to_owned());
	progress.checkpoint(cancel);
	let mut flags = gio::FileCopyFlags::NOFOLLOW_SYMLINKS;
	if moving {
		flags |= gio::FileCopyFlags::ALL_METADATA;
	}
	gio::File::for_path(source)
		.copy(
			&gio::File::for_path(staged),
			flags,
			Some(cancel),
			Some(&mut |bytes: i64, total: i64| {
				progress.checkpoint(cancel);
				progress.bytes.store(bytes.max(0) as u64, Ordering::Relaxed);
				progress
					.total_bytes
					.store(total.max(0) as u64, Ordering::Relaxed);
			}),
		)
		.map_err(|error| error.to_string())
}

fn copy_dir_tree(
	source: &Path,
	target: &Path,
	cancel: &gio::Cancellable,
	progress: &Progress,
	moving: bool,
	hard_links: &mut BTreeMap<(u64, u64), PathBuf>,
) -> Result<(), String> {
	cancel
		.set_error_if_cancelled()
		.map_err(|error| error.to_string())?;
	let meta = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
	DirBuilder::new()
		.mode(0o700)
		.create(target)
		.map_err(|error| error.to_string())?;

	for entry in fs::read_dir(source).map_err(|error| error.to_string())? {
		cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())?;
		let entry = entry.map_err(|error| error.to_string())?;
		let src_child = entry.path();
		let dst_child = target.join(entry.file_name());
		let child_meta = fs::symlink_metadata(&src_child).map_err(|error| error.to_string())?;
		let child_type = child_meta.file_type();
		if child_type.is_dir() {
			copy_dir_tree(&src_child, &dst_child, cancel, progress, moving, hard_links)?;
		} else if child_type.is_file() || child_type.is_symlink() {
			if moving && child_type.is_file() && child_meta.nlink() > 1 {
				let identity = (child_meta.dev(), child_meta.ino());
				if let Some(first_copy) = hard_links.get(&identity) {
					// A destination without hard links still receives a complete copy of each file.
					match fs::hard_link(first_copy, &dst_child) {
						Ok(()) => continue,
						Err(error)
							if matches!(
								error.raw_os_error(),
								Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EPERM)
							) => {}
						Err(error) => return Err(error.to_string()),
					}
				} else {
					hard_links.insert(identity, dst_child.clone());
				}
			}
			copy_leaf(&src_child, &dst_child, cancel, progress, moving)?;
		} else {
			return Err(format!("Cannot copy special file {}", src_child.display()));
		}
	}

	if moving {
		let times = FileTimes::new()
			.set_accessed(meta.accessed().map_err(|error| error.to_string())?)
			.set_modified(meta.modified().map_err(|error| error.to_string())?);
		File::open(target)
			.and_then(|dir| dir.set_times(times))
			.map_err(|error| error.to_string())?;
	}

	let mode = meta.permissions().mode() & 0o7777;
	fs::set_permissions(target, fs::Permissions::from_mode(mode))
		.map_err(|error| error.to_string())?;
	Ok(())
}

fn is_same_or_descendant(source: &Path, dest_parent: &Path) -> Result<bool, String> {
	let canonical_src = fs::canonicalize(source).map_err(|error| error.to_string())?;
	let canonical_dst = fs::canonicalize(dest_parent).map_err(|error| error.to_string())?;
	Ok(canonical_dst == canonical_src || canonical_dst.starts_with(&canonical_src))
}
