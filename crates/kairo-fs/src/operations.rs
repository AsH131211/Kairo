use std::{
	ffi::{CString, OsStr, OsString},
	fs::{self, DirBuilder, OpenOptions},
	io,
	os::unix::{
		ffi::OsStrExt,
		fs::{DirBuilderExt, PermissionsExt, symlink},
	},
	path::{Component, Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use gio::{glib, prelude::*};

use crate::archive::{self, ArchiveFormat};
#[cfg(feature = "hatchzip")]
use crate::hatchzip;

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
		password: Option<String>,
	},
}

#[derive(Default)]
pub struct Progress {
	pub completed: AtomicU64,
	pub bytes: AtomicU64,
	pub total_bytes: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct Outcome {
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
		completed: progress.completed.load(Ordering::Relaxed),
		error: result.as_ref().err().map(|e| e.message.clone()),
		permission_denied: matches!(result, Err(error) if error.permission_denied),
	}
}

pub fn unique_copy_path(folder: &Path, name: &OsStr, is_dir: bool) -> PathBuf {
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
		if fs::symlink_metadata(&candidate).is_err() {
			return candidate;
		}
	}
	unreachable!()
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
			completed();
		}
		Job::Rename { source, name } => {
			let folder = source
				.parent()
				.ok_or_else(|| OpError::msg("The root cannot be renamed"))?;
			let target = named_child(folder, &name).map_err(|error| OpError::msg(error.to_string()))?;
			if source != target {
				rename_exclusive(&source, &target).map_err(|error| OpError::io(target.display(), error))?;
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
				let target = folder.join(name);

				if moving {
					rename_exclusive(&source, &target).map_err(|error| {
						OpError::io(
							format!("{} → {}", source.display(), target.display()),
							error,
						)
					})?;
				} else {
					copy(&source, &target, cancel, progress).map_err(|error| {
						OpError::from_str_error(format!(
							"{} → {} · {error}",
							source.display(),
							target.display()
						))
					})?;
				}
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
				let target = unique_copy_path(&folder, name, is_dir);
				copy(&source, &target, cancel, progress).map_err(|error| {
					OpError::from_str_error(format!(
						"{} → {} · {error}",
						source.display(),
						target.display()
					))
				})?;
				completed();
			}
		}
		Job::Trash(sources) => {
			for source in sources {
				cancelled()?;
				gio::File::for_path(&source)
					.trash(Some(cancel))
					.map_err(|error| OpError::glib(source.display(), error))?;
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
			let meta = fs::symlink_metadata(&path).map_err(|error| OpError::io(path.display(), error))?;
			if meta.file_type().is_symlink() {
				return Err(OpError::msg("Cannot change permissions of a symbolic link"));
			}
			fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o7777))
				.map_err(|error| OpError::io(path.display(), error))?;
			completed();
		}
		Job::Compress {
			sources,
			archive,
			format,
		} => {
			archive::compress(&sources, &archive, format, cancel, progress)
				.map_err(OpError::from_str_error)?;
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
	let source = CString::new(source.as_os_str().as_bytes())?;
	let target = CString::new(target.as_os_str().as_bytes())?;

	// Both pointers refer to live, nul-terminated paths for the duration of the call.
	let result = unsafe {
		libc::renameat2(
			libc::AT_FDCWD,
			source.as_ptr(),
			libc::AT_FDCWD,
			target.as_ptr(),
			libc::RENAME_NOREPLACE,
		)
	};
	if result == -1 {
		Err(io::Error::last_os_error())
	} else {
		Ok(())
	}
}

fn copy(
	source: &Path,
	target: &Path,
	cancel: &gio::Cancellable,
	progress: &Progress,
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

	let staging = folder.join(format!(".kairo-copy-{}", glib::uuid_string_random()));
	DirBuilder::new()
		.mode(0o700)
		.create(&staging)
		.map_err(|error| error.to_string())?;
	let staged = staging.join("payload");

	progress.total_bytes.store(0, Ordering::Relaxed);
	progress.bytes.store(0, Ordering::Relaxed);
	let result = if kind.is_dir() {
		copy_dir_tree(source, &staged, cancel, progress)
	} else {
		copy_leaf(source, &staged, cancel, progress)
	}
	.and_then(|()| {
		cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())
	})
	.and_then(|()| rename_exclusive(&staged, target).map_err(|error| error.to_string()));

	if fs::symlink_metadata(&staged).is_ok() {
		let _ = delete_entry(&staged, &gio::Cancellable::new());
	}
	if let Err(error) = fs::remove_dir(&staging) {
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
) -> Result<(), String> {
	let meta = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
	if meta.file_type().is_symlink() {
		let link_target = fs::read_link(source).map_err(|error| error.to_string())?;
		return symlink(link_target, staged).map_err(|error| error.to_string());
	}
	gio::File::for_path(source)
		.copy(
			&gio::File::for_path(staged),
			gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
			Some(cancel),
			Some(&mut |bytes: i64, total: i64| {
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
			copy_dir_tree(&src_child, &dst_child, cancel, progress)?;
		} else if child_type.is_file() || child_type.is_symlink() {
			copy_leaf(&src_child, &dst_child, cancel, progress)?;
		} else {
			return Err(format!("Cannot copy special file {}", src_child.display()));
		}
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
