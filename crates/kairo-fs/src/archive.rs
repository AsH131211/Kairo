use std::{
	ffi::OsStr,
	fs::{self, DirBuilder},
	io,
	os::unix::fs::DirBuilderExt,
	path::{Component, Path, PathBuf},
	process::{Command, Stdio},
	thread,
	time::Duration,
};

use gio::{glib, prelude::*};

use crate::operations::{Progress, rename_exclusive};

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
pub fn unique_archive_path(folder: &Path, stem: &str, format: ArchiveFormat) -> PathBuf {
	let ext = format.extension();
	let first = folder.join(format!("{stem}.{ext}"));
	if fs::symlink_metadata(&first).is_err() {
		return first;
	}
	for index in 2u32.. {
		let candidate = folder.join(format!("{stem} ({index}).{ext}"));
		if fs::symlink_metadata(&candidate).is_err() {
			return candidate;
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

	let staging_parent = if create_subfolder {
		match fs::symlink_metadata(destination) {
			Ok(_) => return Err(format!("{} already exists", destination.display())),
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(format!("{} · {error}", destination.display())),
		}
		destination
			.parent()
			.ok_or("Destination folder has no parent")?
	} else {
		let dest_meta =
			fs::metadata(destination).map_err(|error| format!("{} · {error}", destination.display()))?;
		if !dest_meta.is_dir() {
			return Err(format!("{} is not a folder", destination.display()));
		}
		destination
	};

	let staging = create_staging(staging_parent, "extract")?;
	let result = (|| -> Result<(), String> {
		let mut extracted = false;
		let mut last_error = None;

		let mut bsdtar = Command::new("bsdtar");
		bsdtar
			.arg("-x")
			.arg("--no-same-owner")
			.arg("--no-same-permissions")
			.arg("-f")
			.arg(archive)
			.arg("-C")
			.arg(&staging);
		match run_cancellable(bsdtar, cancel) {
			Ok(output) if output.status.success() => extracted = true,
			Ok(output) => {
				last_error = Some(command_error("Extraction failed", &output.stderr));
			}
			Err(SpawnOrRun::NotFound) => {}
			Err(SpawnOrRun::Failed(msg)) => return Err(msg),
		}

		if !extracted {
			clear_dir_contents(&staging)?;
			if let Some(fallback) = build_fallback_extract(archive, &staging) {
				match run_cancellable(fallback, cancel) {
					Ok(output) if output.status.success() => extracted = true,
					Ok(output) => {
						if last_error.is_none() {
							last_error = Some(command_error("Extraction failed", &output.stderr));
						}
					}
					Err(SpawnOrRun::NotFound) => {}
					Err(SpawnOrRun::Failed(msg)) => return Err(msg),
				}
			}
		}

		if !extracted {
			return Err(last_error.unwrap_or_else(|| {
				"No extraction tool found (install libarchive/bsdtar or unzip/tar/7z)".into()
			}));
		}

		cancel
			.set_error_if_cancelled()
			.map_err(|error| error.to_string())?;
		validate_extracted_tree(&staging, &staging)?;

		if create_subfolder {
			use std::os::unix::fs::PermissionsExt;
			let _ = fs::set_permissions(&staging, fs::Permissions::from_mode(0o755));
			rename_exclusive(&staging, destination)
				.map_err(|error| format!("{} · {error}", destination.display()))?;
		} else {
			let mut entries = Vec::new();
			for entry in fs::read_dir(&staging).map_err(|error| error.to_string())? {
				let entry = entry.map_err(|error| error.to_string())?;
				let name = entry.file_name();
				let target = destination.join(&name);
				if fs::symlink_metadata(&target).is_ok() {
					return Err(format!("{} already exists", target.display()));
				}
				entries.push((entry.path(), target));
			}
			for (staged_entry, target) in entries {
				cancel
					.set_error_if_cancelled()
					.map_err(|error| error.to_string())?;
				rename_exclusive(&staged_entry, &target)
					.map_err(|error| format!("{} · {error}", target.display()))?;
			}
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

fn build_fallback_extract(archive: &Path, staging: &Path) -> Option<Command> {
	let lower = archive.to_string_lossy().to_ascii_lowercase();
	if lower.ends_with(".zip") || lower.ends_with(".cbz") {
		let mut cmd = Command::new("unzip");
		cmd.arg("-q").arg("-n").arg(archive).arg("-d").arg(staging);
		Some(cmd)
	} else if lower.ends_with(".7z")
		|| lower.ends_with(".rar")
		|| lower.ends_with(".cbr")
		|| lower.ends_with(".cab")
	{
		let mut cmd = Command::new("7z");
		let mut out = std::ffi::OsString::from("-o");
		out.push(staging.as_os_str());
		cmd.arg("x").arg("-y").arg(out).arg("--").arg(archive);
		Some(cmd)
	} else {
		let mut cmd = Command::new("tar");
		cmd.arg("-xf").arg(archive).arg("-C").arg(staging);
		Some(cmd)
	}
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
			if !symlink_stays_inside(root, current, &target) {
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
	let staging = parent.join(format!(".kairo-{purpose}-{}", glib::uuid_string_random()));
	DirBuilder::new()
		.mode(0o700)
		.create(&staging)
		.map_err(|error| format!("{} · {error}", staging.display()))?;
	Ok(staging)
}

fn clear_dir_contents(dir: &Path) -> Result<(), String> {
	for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
		let entry = entry.map_err(|error| error.to_string())?;
		let path = entry.path();
		let meta = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
		if meta.is_dir() {
			fs::remove_dir_all(&path).map_err(|error| error.to_string())?;
		} else {
			fs::remove_file(&path).map_err(|error| error.to_string())?;
		}
	}
	Ok(())
}

fn cleanup_staging(staging: &Path) {
	if fs::symlink_metadata(staging).is_ok() {
		let _ = fs::remove_dir_all(staging);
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

fn run_cancellable(mut cmd: Command, cancel: &gio::Cancellable) -> Result<CmdOutput, SpawnOrRun> {
	cmd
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
			let _ = child.kill();
			let _ = child.wait();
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
				let _ = child.kill();
				let _ = child.wait();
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
