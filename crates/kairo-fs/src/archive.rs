use std::{
	ffi::OsStr,
	fs, io,
	os::unix::{
		fs::{MetadataExt, PermissionsExt},
		process::CommandExt,
	},
	path::{Component, Path, PathBuf},
	process::{Child, Command, Stdio},
	thread,
	time::Duration,
};

use gio::prelude::*;

use crate::operations::{
	Progress, mount_id, path_available, private_staging, remove_private_staging, rename_exclusive,
	rename_staged_entry,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
	Zip,
	Tar,
	TarGz,
	TarXz,
	TarBz2,
	TarZst,
	SevenZ,
}

impl ArchiveFormat {
	pub const ALL: &'static [Self] = &[
		Self::Zip,
		Self::TarGz,
		Self::TarXz,
		Self::TarZst,
		Self::TarBz2,
		Self::Tar,
		Self::SevenZ,
	];

	pub fn extension(self) -> &'static str {
		match self {
			Self::Zip => "zip",
			Self::Tar => "tar",
			Self::TarGz => "tar.gz",
			Self::TarXz => "tar.xz",
			Self::TarBz2 => "tar.bz2",
			Self::TarZst => "tar.zst",
			Self::SevenZ => "7z",
		}
	}

	pub fn label(self) -> &'static str {
		match self {
			Self::Zip => "ZIP archive (.zip)",
			Self::Tar => "TAR archive (.tar)",
			Self::TarGz => "TAR.GZ archive (.tar.gz)",
			Self::TarXz => "TAR.XZ archive (.tar.xz)",
			Self::TarBz2 => "TAR.BZ2 archive (.tar.bz2)",
			Self::TarZst => "TAR.ZST archive (.tar.zst)",
			Self::SevenZ => "7z archive (.7z)",
		}
	}

	pub fn key(self) -> &'static str {
		self.extension()
	}

	pub fn from_key(key: &str) -> Option<Self> {
		Self::ALL.iter().copied().find(|format| format.key() == key)
	}
}

const ARCHIVE_EXTENSIONS: &[&str] = &[
	".tar.gz",
	".tar.xz",
	".tar.bz2",
	".tar.zst",
	".tar.lzma",
	".tar.lz",
	".zip",
	".cbz",
	".tar",
	".tgz",
	".txz",
	".tbz2",
	".tbz",
	".tzst",
	".7z",
	".rar",
	".cbr",
	".iso",
	".cpio",
	".cab",
];

const ARCHIVE_MIME_TYPES: &[&str] = &[
	"application/zip",
	"application/x-zip-compressed",
	"application/x-tar",
	"application/x-compressed-tar",
	"application/x-xz-compressed-tar",
	"application/x-bzip-compressed-tar",
	"application/x-bzip2-compressed-tar",
	"application/x-zstd-compressed-tar",
	"application/x-7z-compressed",
	"application/vnd.rar",
	"application/x-rar",
	"application/x-rar-compressed",
	"application/x-cd-image",
	"application/x-cpio",
];

/// Returns true if the filename or content type identifies a supported archive.
pub fn is_archive(name: &OsStr, content_type: Option<&str>) -> bool {
	let lower = name.to_string_lossy().to_ascii_lowercase();
	if ARCHIVE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
		return true;
	}
	content_type.is_some_and(|mime| ARCHIVE_MIME_TYPES.contains(&mime))
}

/// Strips a recognized archive extension to propose a folder or archive stem.
pub fn archive_stem(name: &str) -> String {
	let lower = name.to_ascii_lowercase();
	for ext in ARCHIVE_EXTENSIONS {
		if lower.ends_with(ext) {
			let stem = &name[..name.len() - ext.len()];
			if !stem.is_empty() {
				return stem.to_owned();
			}
			return "Extracted".to_owned();
		}
	}
	Path::new(name)
		.file_stem()
		.and_then(|stem| stem.to_str())
		.filter(|stem| !stem.is_empty())
		.unwrap_or("Extracted")
		.to_owned()
}

/// Picks a non-colliding archive filename in `folder` for quick compression.
pub fn unique_archive_path(
	folder: &Path,
	stem: &str,
	format: ArchiveFormat,
) -> io::Result<PathBuf> {
	let ext = format.extension();
	let first = folder.join(format!("{stem}.{ext}"));
	if path_available(&first)? {
		return Ok(first);
	}
	for index in 2u32.. {
		let candidate = folder.join(format!("{stem} ({index}).{ext}"));
		if path_available(&candidate)? {
			return Ok(candidate);
		}
	}
	unreachable!()
}

pub(crate) fn compress(
	sources: &[PathBuf],
	archive: &Path,
	format: ArchiveFormat,
	cancel: &gio::Cancellable,
	progress: &Progress,
) -> Result<(), String> {
	if sources.is_empty() {
		return Err("Select at least one item to compress".into());
	}
	match fs::symlink_metadata(archive) {
		Ok(_) => return Err(format!("{} already exists", archive.display())),
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => return Err(format!("{} · {error}", archive.display())),
	}

	let parent = sources[0]
		.parent()
		.ok_or("Root paths cannot be compressed")?;
	let mut names = Vec::with_capacity(sources.len());
	for source in sources {
		if source.parent() != Some(parent) {
			return Err("All compressed items must share the same folder".into());
		}
		let name = source
			.file_name()
			.ok_or("Root paths cannot be compressed")?;
		names.push(name.to_os_string());
	}

	let archive_dir = archive
		.parent()
		.ok_or("The destination archive has no parent folder")?;
	let staging = create_staging(archive_dir, "compress")?;
	let staged = staging.join(format!("archive.{}", format.extension()));

	let result = (|| -> Result<(), String> {
		let bsdtar = build_bsdtar_compress(&staged, parent, &names, format);
		let status = match run_cancellable(bsdtar, cancel) {
			Ok(output) => Ok(output),
			Err(SpawnOrRun::NotFound) => {
				let fallback = build_fallback_compress(&staged, parent, &names, format)?;
				match run_cancellable(fallback, cancel) {
					Ok(output) => Ok(output),
					Err(SpawnOrRun::NotFound) => {
						Err("No archive tool found (install libarchive/bsdtar or zip/tar/7z)".into())
					}
					Err(SpawnOrRun::Failed(msg)) => Err(msg),
				}
			}
			Err(SpawnOrRun::Failed(msg)) => Err(msg),
		}?;

		if !status.status.success() {
			return Err(command_error("Compression failed", &status.stderr));
		}
		cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())?;
		rename_exclusive(&staged, archive)
			.map_err(|error| format!("{} · {error}", archive.display()))?;
		progress
			.completed
			.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		Ok(())
	})();

	cleanup_staging(&staging);
	result
}

pub(crate) fn extract(
	archive: &Path,
	destination: &Path,
	create_subfolder: bool,
	cancel: &gio::Cancellable,
	progress: &Progress,
) -> Result<(), String> {
	let meta = fs::metadata(archive).map_err(|error| format!("{} · {error}", archive.display()))?;
	if !meta.is_file() {
		return Err(format!("{} is not a regular file", archive.display()));
	}

	let destination = if create_subfolder {
		match fs::symlink_metadata(destination) {
			Ok(_) => return Err(format!("{} already exists", destination.display())),
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(format!("{} · {error}", destination.display())),
		}
		let parent = destination
			.parent()
			.ok_or("Destination folder has no parent")?;
		fs::canonicalize(parent)
			.map_err(|error| format!("{} · {error}", parent.display()))?
			.join(
				destination
					.file_name()
					.ok_or("Destination folder has no name")?,
			)
	} else {
		let dest_meta =
			fs::metadata(destination).map_err(|error| format!("{} · {error}", destination.display()))?;
		if !dest_meta.is_dir() {
			return Err(format!("{} is not a folder", destination.display()));
		}
		fs::canonicalize(destination).map_err(|error| format!("{} · {error}", destination.display()))?
	};

	let staging = if create_subfolder {
		create_staging(
			destination
				.parent()
				.ok_or("Destination folder has no parent")?,
			"extract",
		)?
	} else {
		// A mount root or a directory with an unwritable parent needs local staging.
		let device = fs::metadata(&destination)
			.map_err(|error| error.to_string())?
			.dev();
		let mount = mount_id(&destination).ok();
		let sibling = destination.parent().filter(|parent| {
			// Btrfs subvolumes can have separate rename domains under one mount.
			fs::metadata(parent).is_ok_and(|meta| meta.dev() == device)
				&& mount.is_some_and(|id| mount_id(parent).ok() == Some(id))
		});
		sibling
			.and_then(|parent| create_staging(parent, "extract").ok())
			.map_or_else(|| create_staging(&destination, "extract"), Ok)?
	};
	let payload = staging.join("payload");
	let result = (|| -> Result<(), String> {
		fs::create_dir(&payload).map_err(|error| error.to_string())?;
		let mut bsdtar = Command::new("bsdtar");
		// bsdtar checks each pathname for symlink traversal before writing entries.
		bsdtar
			.env_remove("TAR_READER_OPTIONS")
			.env_remove("TAR_WRITER_OPTIONS")
			.arg("-x")
			.arg("--no-same-owner")
			.arg("--no-same-permissions")
			.arg("-f")
			.arg(archive)
			.arg("-C")
			.arg(&payload);
		match run_cancellable(bsdtar, cancel) {
			Ok(output) if output.status.success() => {}
			Ok(output) => return Err(command_error("Extraction failed", &output.stderr)),
			Err(SpawnOrRun::NotFound) => {
				return Err("Install bsdtar (libarchive) to extract archives safely".into());
			}
			Err(SpawnOrRun::Failed(msg)) => return Err(msg),
		}

		cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())?;
		validate_extracted_tree(&payload, &payload)?;

		if create_subfolder {
			fs::set_permissions(&payload, fs::Permissions::from_mode(0o755))
				.map_err(|error| error.to_string())?;
			rename_exclusive(&payload, &destination)
				.map_err(|error| format!("{} · {error}", destination.display()))?;
		} else {
			publish_extracted_entries(&payload, &destination, cancel, publish_staged_entry)?;
		}

		progress
			.completed
			.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		Ok(())
	})();

	cleanup_staging(&staging);
	result
}

fn build_bsdtar_compress(
	staged: &Path,
	parent: &Path,
	names: &[std::ffi::OsString],
	format: ArchiveFormat,
) -> Command {
	let mut cmd = Command::new("bsdtar");
	cmd.arg("-cf").arg(staged);
	match format {
		ArchiveFormat::Zip => {
			cmd.arg("--format").arg("zip");
		}
		ArchiveFormat::Tar => {
			cmd.arg("--format").arg("pax");
		}
		ArchiveFormat::TarGz => {
			cmd.arg("-z");
		}
		ArchiveFormat::TarXz => {
			cmd.arg("-J");
		}
		ArchiveFormat::TarBz2 => {
			cmd.arg("-j");
		}
		ArchiveFormat::TarZst => {
			cmd.arg("--zstd");
		}
		ArchiveFormat::SevenZ => {
			cmd.arg("--format").arg("7zip");
		}
	}
	cmd.arg("-C").arg(parent).arg("--").args(names);
	cmd
}

fn build_fallback_compress(
	staged: &Path,
	parent: &Path,
	names: &[std::ffi::OsString],
	format: ArchiveFormat,
) -> Result<Command, String> {
	let safe_names: Vec<PathBuf> = names
		.iter()
		.map(|name| {
			if name.to_string_lossy().starts_with('-') {
				Path::new(".").join(name)
			} else {
				PathBuf::from(name)
			}
		})
		.collect();

	let mut cmd = match format {
		ArchiveFormat::Zip => {
			let mut cmd = Command::new("zip");
			cmd.arg("-r").arg("-q").arg(staged).args(&safe_names);
			cmd
		}
		ArchiveFormat::SevenZ => {
			let mut cmd = Command::new("7z");
			cmd.arg("a").arg("-y").arg(staged).args(&safe_names);
			cmd
		}
		ArchiveFormat::Tar
		| ArchiveFormat::TarGz
		| ArchiveFormat::TarXz
		| ArchiveFormat::TarBz2
		| ArchiveFormat::TarZst => {
			let mut cmd = Command::new("tar");
			cmd.arg("-cf").arg(staged);
			match format {
				ArchiveFormat::Tar => {}
				ArchiveFormat::TarGz => {
					cmd.arg("-z");
				}
				ArchiveFormat::TarXz => {
					cmd.arg("-J");
				}
				ArchiveFormat::TarBz2 => {
					cmd.arg("-j");
				}
				ArchiveFormat::TarZst => {
					cmd.arg("--zstd");
				}
				_ => unreachable!(),
			}
			cmd.arg("--").args(names);
			cmd
		}
	};
	cmd.current_dir(parent);
	Ok(cmd)
}

fn publish_staged_entry(source: &Path, target: &Path) -> io::Result<()> {
	rename_staged_entry(source, target, rename_exclusive)
}

fn publish_extracted_entries(
	payload: &Path,
	destination: &Path,
	cancel: &gio::Cancellable,
	publish: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), String> {
	let mut entries = Vec::new();
	for entry in fs::read_dir(payload).map_err(|error| error.to_string())? {
		let entry = entry.map_err(|error| error.to_string())?;
		let target = destination.join(entry.file_name());
		match path_available(&target) {
			Ok(true) => {}
			Ok(false) => return Err(format!("{} already exists", target.display())),
			Err(error) => return Err(format!("{} · {error}", target.display())),
		}
		entries.push((entry.path(), target));
	}

	let mut published: Vec<(&Path, &Path, _)> = Vec::new();
	for (source, target) in &entries {
		let result = cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())
			.and_then(|()| {
				publish(source, target).map_err(|error| format!("{} · {error}", target.display()))
			});
		if let Err(mut error) = result {
			for (previous_source, previous_target, identity) in published.into_iter().rev() {
				let current = fs::symlink_metadata(previous_target)
					.ok()
					.map(published_identity);
				if current.is_none() {
					continue;
				}
				if current != identity {
					error.push_str(&format!(
						" · Kept {} because it changed during extraction",
						previous_target.display()
					));
				} else if let Err(rollback) = publish_staged_entry(previous_target, previous_source) {
					error.push_str(&format!(
						" · Could not roll back {} · {rollback}",
						previous_target.display()
					));
				}
			}
			return Err(error);
		}
		let identity = fs::symlink_metadata(target).ok().map(published_identity);
		published.push((source.as_path(), target.as_path(), identity));
	}
	Ok(())
}

fn published_identity(meta: fs::Metadata) -> (u64, u64, u64, u32, i64, i64) {
	(
		meta.dev(),
		meta.ino(),
		meta.len(),
		meta.mode(),
		meta.mtime(),
		meta.mtime_nsec(),
	)
}

/// Ensures extracted symlinks cannot escape the staging root and rejects special device/FIFO nodes.
fn validate_extracted_tree(root: &Path, current: &Path) -> Result<(), String> {
	for entry in fs::read_dir(current).map_err(|error| error.to_string())? {
		let entry = entry.map_err(|error| error.to_string())?;
		let path = entry.path();
		let meta = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
		let file_type = meta.file_type();
		if file_type.is_symlink() {
			let target = fs::read_link(&path).map_err(|error| error.to_string())?;
			if !symlink_stays_inside(root, current, &target)
				|| !fs::canonicalize(&path).is_ok_and(|resolved| resolved.starts_with(root))
			{
				return Err(format!(
					"Blocked unsafe symlink {} → {}",
					path.file_name().unwrap_or_default().to_string_lossy(),
					target.display()
				));
			}
		} else if file_type.is_dir() {
			validate_extracted_tree(root, &path)?;
		} else if !file_type.is_file() {
			return Err(format!(
				"Blocked unsupported special file {}",
				path.file_name().unwrap_or_default().to_string_lossy()
			));
		}
	}
	Ok(())
}

fn symlink_stays_inside(root: &Path, link_dir: &Path, target: &Path) -> bool {
	if target.is_absolute() {
		return false;
	}
	let Ok(rel_dir) = link_dir.strip_prefix(root) else {
		return false;
	};
	let mut depth: usize = rel_dir
		.components()
		.filter(|component| matches!(component, Component::Normal(_)))
		.count();
	for component in target.components() {
		match component {
			Component::CurDir => {}
			Component::Normal(_) => depth += 1,
			Component::ParentDir => {
				if depth == 0 {
					return false;
				}
				depth -= 1;
			}
			Component::RootDir | Component::Prefix(_) => return false,
		}
	}
	true
}

fn create_staging(parent: &Path, purpose: &str) -> Result<PathBuf, String> {
	private_staging(parent, purpose).map_err(|error| format!("{} · {error}", parent.display()))
}

fn cleanup_staging(staging: &Path) {
	if let Err(error) = remove_private_staging(staging) {
		eprintln!(
			"Kairo could not remove staging directory {}: {error}",
			staging.display()
		);
	}
}

enum SpawnOrRun {
	NotFound,
	Failed(String),
}

struct CmdOutput {
	status: std::process::ExitStatus,
	stderr: String,
}

fn stop_archive_command(child: &mut Child) {
	// Compressor/filter children share this private process group and may hold stderr open.
	// The child is still unreaped here, so its process-group ID cannot have been reused.
	if let Ok(pid) = i32::try_from(child.id()) {
		unsafe { libc::kill(-pid, libc::SIGKILL) };
	}
	let _ = child.kill();
	let _ = child.wait();
}

fn run_cancellable(mut cmd: Command, cancel: &gio::Cancellable) -> Result<CmdOutput, SpawnOrRun> {
	cmd
		.process_group(0)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped());
	let mut child = match cmd.spawn() {
		Ok(child) => child,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(SpawnOrRun::NotFound),
		Err(error) => return Err(SpawnOrRun::Failed(error.to_string())),
	};

	let stderr_pipe = child.stderr.take();
	let stderr_thread = thread::spawn(move || {
		let mut text = String::new();
		if let Some(mut pipe) = stderr_pipe {
			use std::io::Read;
			let _ = pipe.read_to_string(&mut text);
		}
		text
	});

	let status = loop {
		if cancel.is_cancelled() {
			stop_archive_command(&mut child);
			let _ = stderr_thread.join();
			let msg = cancel
				.set_error_if_cancelled()
				.err()
				.map(|error| error.to_string())
				.unwrap_or_else(|| "Operation was cancelled".into());
			return Err(SpawnOrRun::Failed(msg));
		}
		match child.try_wait() {
			Ok(Some(status)) => break status,
			Ok(None) => thread::sleep(Duration::from_millis(40)),
			Err(error) => {
				stop_archive_command(&mut child);
				let _ = stderr_thread.join();
				return Err(SpawnOrRun::Failed(error.to_string()));
			}
		}
	};

	let stderr = stderr_thread.join().unwrap_or_default();
	Ok(CmdOutput { status, stderr })
}

fn command_error(prefix: &str, stderr: &str) -> String {
	let detail = stderr
		.lines()
		.rev()
		.find(|line| !line.trim().is_empty())
		.unwrap_or("")
		.trim();
	if detail.is_empty() {
		prefix.to_owned()
	} else {
		format!("{prefix} · {detail}")
	}
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::symlink_stays_inside;

	#[test]
	fn archive_cancellation_terminates_filter_processes() {
		use super::{private_staging, run_cancellable};
		use gio::prelude::*;
		use std::{
			fs,
			process::Command,
			sync::mpsc,
			thread,
			time::{Duration, Instant},
		};
		let root = private_staging(&std::env::temp_dir(), "test").unwrap();
		let ready = root.join("ready");
		let mut command = Command::new("/bin/sh");
		command
			.current_dir(&root)
			.args(["-c", "sleep 5 & : > ready; wait"]);
		let cancel = gio::Cancellable::new();
		let worker_cancel = cancel.clone();
		let (done, result) = mpsc::channel();
		thread::spawn(move || {
			let _ = done.send(run_cancellable(command, &worker_cancel).is_err());
		});
		let deadline = Instant::now() + Duration::from_secs(2);
		while !ready.exists() {
			assert!(
				Instant::now() < deadline,
				"mock archive command did not start"
			);
			thread::sleep(Duration::from_millis(5));
		}
		cancel.cancel();
		assert!(result.recv_timeout(Duration::from_secs(2)).unwrap());
		fs::remove_dir_all(root).unwrap();
	}

	#[test]
	fn extraction_rolls_back_when_a_destination_appears_during_publish() {
		use super::{private_staging, publish_extracted_entries, rename_exclusive};
		use std::{cell::Cell, fs};
		let root = private_staging(&std::env::temp_dir(), "test").unwrap();
		let payload = root.join("payload");
		let output = root.join("output");
		fs::create_dir(&payload).unwrap();
		fs::create_dir(&output).unwrap();
		fs::write(payload.join("one"), b"one").unwrap();
		fs::write(payload.join("two"), b"two").unwrap();
		let calls = Cell::new(0);
		let conflict = std::cell::RefCell::new(None);
		let result = publish_extracted_entries(
			&payload,
			&output,
			&gio::Cancellable::new(),
			|source, target| {
				let index = calls.get();
				calls.set(index + 1);
				if index == 1 {
					fs::write(target, b"newly created by another writer")?;
					conflict.replace(Some(target.to_path_buf()));
				}
				rename_exclusive(source, target)
			},
		);
		assert!(result.is_err());
		assert_eq!(calls.get(), 2);
		assert_eq!(fs::read_dir(&output).unwrap().count(), 1);
		assert_eq!(
			fs::read(conflict.take().unwrap()).unwrap(),
			b"newly created by another writer"
		);
		assert_eq!(fs::read(payload.join("one")).unwrap(), b"one");
		assert_eq!(fs::read(payload.join("two")).unwrap(), b"two");
		fs::remove_dir_all(root).unwrap();
	}

	#[test]
	fn symlink_escape_check_blocks_traversal_and_absolute_targets() {
		let root = Path::new("/tmp/extract-root");
		let sub = Path::new("/tmp/extract-root/a/b");

		assert!(!symlink_stays_inside(root, root, Path::new("/etc/passwd")));
		assert!(!symlink_stays_inside(root, root, Path::new("../escape")));
		assert!(!symlink_stays_inside(
			root,
			sub,
			Path::new("../../../escape")
		));
		assert!(symlink_stays_inside(root, sub, Path::new("../sibling.txt")));
		assert!(symlink_stays_inside(root, sub, Path::new("../../top.txt")));
		assert!(symlink_stays_inside(root, root, Path::new("dir/file.txt")));
	}
}
