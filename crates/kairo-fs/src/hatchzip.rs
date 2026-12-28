use std::{
	ffi::OsStr,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use gio::{glib, prelude::*};
use hatchzip_core::{
	archive::{PasswordNeeded, WrongPassword, storage::Reads},
	engine::{self, Progress as HzProgress, Run},
	replace::Choices,
	restore,
	session::{self, Output, State},
};

use crate::operations::Progress;

/// Default archive size threshold (256 MiB) where "Use HatchZip for Large Archives" prefers HatchZip.
pub const HATCHZIP_LARGE_THRESHOLD: u64 = 256 * 1024 * 1024;

const HATCHZIP_EXTENSIONS: &[&str] = &[
	#[cfg(feature = "rar")]
	".rar",
	".tar.gz",
	".tar.xz",
	".tar.bz2",
	".tar.zst",
	".tgz",
	".txz",
	".tbz2",
	".tbz",
	".tzst",
	".zip",
	".7z",
	".tar",
	".001",
	".z01",
];

#[derive(Clone, Debug)]
pub struct HatchzipPlan {
	pub primary: PathBuf,
	pub display_name: String,
	pub output: PathBuf,
	pub resuming: bool,
	pub finalizing: bool,
	pub keep_locked: bool,
	pub free: u64,
	pub needed_in_place: u64,
	pub needed_keep: u64,
	pub in_place_fits: bool,
	pub keep_fits: bool,
	pub free_after_in_place: u64,
	pub free_after_keep: u64,
	pub reclaims: bool,
	pub archive_kept_whole: bool,
	pub in_place_refusal: Option<String>,
	pub existing_conflicts: Vec<PathBuf>,
	pub total_size: u64,
	pub remaining_size: u64,
}

#[derive(Debug)]
pub enum HatchzipInspectError {
	PasswordNeeded,
	WrongPassword,
	Other(String),
}

pub fn is_hatchzip_archive(name: &OsStr) -> bool {
	let lower = name.to_string_lossy().to_ascii_lowercase();
	HATCHZIP_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

pub fn hatchzip_has_journal(archive: &Path) -> bool {
	ensure_state_dir();
	session::locate(archive).is_ok_and(|(_, paths)| paths.exists())
}

// Linux can lack both an absolute HOME and XDG_STATE_HOME.
fn ensure_state_dir() {
	if !session::has_state_dir() {
		session::set_state_dir(glib::user_data_dir().join("hatchzip"));
	}
}

pub fn hatchzip_inspect(
	archive: &Path,
	output: Option<&Path>,
	password: Option<&str>,
) -> Result<HatchzipPlan, HatchzipInspectError> {
	ensure_state_dir();
	let (primary, paths) =
		session::locate(archive).map_err(|err| HatchzipInspectError::Other(format!("{err:#}")))?;

	let out_arg = match output {
		Some(dir) => Output::Named(dir.to_path_buf()),
		None => Output::Default,
	};

	let reads = Arc::new(Reads::default());
	let state = session::open(&primary, &paths, out_arg, None, false, password, &reads)
		.map_err(classify_open_error)?;

	match state {
		State::Fresh(job, target_out) => {
			if let Err(err) = job.check_password() {
				return Err(classify_open_error(err));
			}
			let in_place_refusal = job.in_place_refusal();
			let plan_in_place = session::plan(&job, &target_out, false, 0, false)
				.map_err(|err| HatchzipInspectError::Other(format!("{err:#}")))?;
			let plan_keep = session::plan(&job, &target_out, false, 0, true)
				.map_err(|err| HatchzipInspectError::Other(format!("{err:#}")))?;
			let existing_conflicts = session::existing(&job, &target_out)
				.map_err(|err| HatchzipInspectError::Other(format!("{err:#}")))?;
			let total_size = job.remaining_size();
			Ok(HatchzipPlan {
				primary,
				display_name: session::display_name(&job),
				output: target_out,
				resuming: false,
				finalizing: false,
				keep_locked: false,
				free: plan_in_place.free,
				needed_in_place: plan_in_place.in_place_needs,
				needed_keep: plan_keep.normal_needs,
				in_place_fits: plan_in_place.in_place_fits(),
				keep_fits: plan_keep.normal_fits(),
				free_after_in_place: plan_in_place.free_after,
				free_after_keep: plan_keep.free_after,
				reclaims: plan_in_place.reclaims,
				archive_kept_whole: plan_in_place.archive_kept_whole,
				in_place_refusal,
				existing_conflicts,
				total_size,
				remaining_size: total_size,
			})
		}
		State::Resume(job, journal) => {
			if let Err(err) = job.check_password() {
				return Err(classify_open_error(err));
			}
			let plan = session::plan(&job, &journal.output, true, 0, journal.keep)
				.map_err(|err| HatchzipInspectError::Other(format!("{err:#}")))?;
			Ok(HatchzipPlan {
				primary,
				display_name: session::display_name(&job),
				output: journal.output,
				resuming: true,
				finalizing: false,
				keep_locked: journal.keep,
				free: plan.free,
				needed_in_place: plan.in_place_needs,
				needed_keep: plan.normal_needs,
				in_place_fits: plan.in_place_fits(),
				keep_fits: plan.normal_fits(),
				free_after_in_place: plan.free_after,
				free_after_keep: plan.free_after,
				reclaims: plan.reclaims,
				archive_kept_whole: plan.archive_kept_whole,
				in_place_refusal: None,
				existing_conflicts: Vec::new(),
				total_size: journal.total_size,
				remaining_size: job.remaining_size(),
			})
		}
		// The last unit was committed. No readable job remains to plan.
		State::Orphan(journal) => {
			let free = session::free_space(&journal.output)
				.map_err(|e| HatchzipInspectError::Other(format!("{e:#}")))?;
			Ok(HatchzipPlan {
				primary: primary.clone(),
				display_name: primary
					.file_name()
					.unwrap_or_default()
					.to_string_lossy()
					.into_owned(),
				output: journal.output,
				resuming: true,
				finalizing: true,
				keep_locked: journal.keep,
				free,
				needed_in_place: 0,
				needed_keep: 0,
				in_place_fits: true,
				keep_fits: true,
				free_after_in_place: free,
				free_after_keep: free,
				reclaims: false,
				archive_kept_whole: false,
				in_place_refusal: None,
				existing_conflicts: Vec::new(),
				total_size: journal.total_size,
				remaining_size: 0,
			})
		}
	}
}

pub(crate) fn extract(
	archive: &Path,
	destination: &Path,
	keep_archive: bool,
	replace_existing: bool,
	password: Option<&str>,
	cancel: &gio::Cancellable,
	progress: &Arc<Progress>,
) -> Result<(), String> {
	ensure_state_dir();
	let (primary, paths) = session::locate(archive).map_err(|err| format!("{err:#}"))?;
	let reads = Arc::new(Reads::default());
	let out_arg = Output::Named(destination.to_path_buf());
	let state = session::open(&primary, &paths, out_arg, None, true, password, &reads)
		.map_err(|err| format!("{err:#}"))?;

	let (job, journal) = match state {
		State::Orphan(mut journal) => {
			let done = engine::finish_orphaned(&mut journal, &paths).map_err(|err| format!("{err:#}"))?;
			progress.completed.fetch_add(1, Ordering::Relaxed);
			*progress.notice.lock().unwrap() = done.notice().map(crate::Notice::Finished);
			return Ok(());
		}
		State::Resume(job, journal) => {
			let keep =
				session::keeps_archive(&journal, keep_archive).map_err(|err| format!("{err:#}"))?;
			let plan =
				session::plan(&job, &journal.output, true, 0, keep).map_err(|err| format!("{err:#}"))?;
			if !plan.fits {
				return Err(format!(
					"Insufficient free space ({} free, {} needed)",
					glib::format_size(plan.free),
					glib::format_size(plan.needed)
				));
			}
			session::clear_uncommitted(&job, &journal.output).map_err(|err| format!("{err:#}"))?;
			(job, journal)
		}
		State::Fresh(job, out) => {
			job.check_password().map_err(|err| format!("{err:#}"))?;
			if !keep_archive && let Some(why) = job.in_place_refusal() {
				return Err(why);
			}
			let found = session::existing(&job, &out).map_err(|err| format!("{err:#}"))?;
			if !found.is_empty() && !replace_existing {
				return Err(format!(
					"{} already exists in destination",
					out.join(&found[0]).display()
				));
			}
			let plan =
				session::plan(&job, &out, false, 0, keep_archive).map_err(|err| format!("{err:#}"))?;
			if !plan.fits {
				return Err(format!(
					"Insufficient free space ({} free, {} needed)",
					glib::format_size(plan.free),
					glib::format_size(plan.needed)
				));
			}
			let choices = Choices {
				keep: Vec::new(),
				both: Vec::new(),
			};
			let replace = replace_existing.then_some(&choices);
			let journal = session::begin(&job, &paths, out, keep_archive, replace)
				.map_err(|err| format!("{err:#}"))?;
			(job, journal)
		}
	};

	let initial_done = journal.total_size.saturating_sub(job.remaining_size());
	progress
		.total_bytes
		.store(journal.total_size, Ordering::Relaxed);
	progress
		.initial_bytes
		.store(initial_done, Ordering::Relaxed);
	progress.bytes.store(initial_done, Ordering::Relaxed);

	let stop = Arc::new(AtomicBool::new(cancel.is_cancelled()));
	let stop_cb = stop.clone();
	let handler_id = cancel.connect_cancelled(move |_| {
		stop_cb.store(true, Ordering::Relaxed);
	});

	let prog_bytes = progress.clone();
	let entries = progress.clone();
	let run = Run {
		job,
		journal,
		paths,
		stop: &stop,
		progress: HzProgress {
			on_bytes: Box::new(move |n| {
				prog_bytes.bytes.fetch_add(n, Ordering::Relaxed);
			}),
			on_entry: Box::new(move |p| *entries.entry.lock().unwrap() = Some(p.to_owned())),
			on_commit: Box::new(|_| {}),
		},
		keep_free: 0,
	};

	let outcome = run.execute();
	if let Some(id) = handler_id {
		cancel.disconnect_cancelled(id);
	}

	match outcome {
		Ok(engine::Outcome::Finished(done)) => {
			progress.completed.fetch_add(1, Ordering::Relaxed);
			*progress.notice.lock().unwrap() = done.notice().map(crate::Notice::Finished);
			Ok(())
		}
		Ok(engine::Outcome::Paused) => {
			*progress.notice.lock().unwrap() = Some(crate::Notice::Paused);
			Ok(())
		}
		Err(err) => Err(format!("{err:#}")),
	}
}

pub fn hatchzip_restore(archive: &Path) -> Result<String, String> {
	ensure_state_dir();
	let restored = restore::restore(archive, None).map_err(|err| format!("{err:#}"))?;
	Ok(format!(
		"Restored {} ({} remaining entries)",
		restored.archive.display(),
		restored.entries
	))
}

fn classify_open_error(err: anyhow::Error) -> HatchzipInspectError {
	if err.chain().any(|c| c.is::<WrongPassword>()) {
		HatchzipInspectError::WrongPassword
	} else if err.chain().any(|c| c.is::<PasswordNeeded>()) {
		HatchzipInspectError::PasswordNeeded
	} else {
		HatchzipInspectError::Other(format!("{err:#}"))
	}
}

pub fn interrupted_archives() -> Vec<PathBuf> {
	ensure_state_dir();
	session::interrupted_archives()
}
pub fn verify_archive(archive: &Path, password: Option<&str>) -> Result<String, String> {
	ensure_state_dir();
	let (primary, paths) = session::locate(archive).map_err(|e| format!("{e:#}"))?;
	let State::Fresh(job, _) = session::open(
		&primary,
		&paths,
		Output::Default,
		None,
		false,
		password,
		&Arc::new(Reads::default()),
	)
	.map_err(|e| format!("{e:#}"))?
	else {
		return Err("Resume or restore this archive first".into());
	};
	let mut checks = vec!["Archive data"];
	if let Some(file) = session::find_checksum_file(&job.storage) {
		file
			.check(&job.storage, &|| false)
			.map_err(|e| format!("{e:#}"))?;
		checks.push("SHA-256");
	}
	if session::check_sfv(&job.storage, &|| false)
		.map_err(|e| format!("{e:#}"))?
		.is_some()
	{
		checks.push("SFV");
	}
	job.verify(&|_| {}).map_err(|e| format!("{e:#}"))?;
	Ok(format!("{} verified", checks.join(", ")))
}
#[cfg(test)]
mod tests {
	use std::fs;

	use super::*;
	use crate::{ArchiveFormat, Job, operations};

	#[test]
	fn job_debug_redacts_archive_password() {
		let job = Job::HatchzipExtract {
			archive: "a.zip".into(),
			destination: "out".into(),
			keep_archive: true,
			replace_existing: false,
			password: Some(String::from("example-secret").into()),
		};
		let log = format!("{job:?}");
		assert!(!log.contains("example-secret"));
		assert!(log.contains("[redacted]"));
		assert_eq!(
			is_hatchzip_archive(OsStr::new("archive.RAR")),
			cfg!(feature = "rar")
		);
	}
	#[test]
	fn pause_inspect_restore_and_resume_roundtrip() {
		let dir = std::env::temp_dir().join(format!(
			"kairo-hatchzip-unit-{}-{}",
			std::process::id(),
			glib::monotonic_time()
		));
		fs::create_dir_all(&dir).unwrap();
		let src = dir.join("note.txt");
		fs::write(&src, b"hatchzip-resume-restore").unwrap();
		let archive = dir.join("sample.zip");
		let compressed = operations::run_blocking(Job::Compress {
			sources: vec![src],
			archive: archive.clone(),
			format: ArchiveFormat::Zip,
		});
		assert_eq!(compressed.completed, 1, "{:?}", compressed.error);

		assert!(verify_archive(&archive, None).is_ok());
		let checksum = dir.join("sample.zip.sha256");
		fs::write(&checksum, format!("{}  sample.zip\n", "0".repeat(64))).unwrap();
		assert!(verify_archive(&archive, None).is_err());
		fs::remove_file(checksum).unwrap();
		// Cancel right as HatchZip enters Run::execute so a journal is created cleanly.
		let paused_cancel = gio::Cancellable::new();
		paused_cancel.cancel();
		let out_a = dir.join("out_restore");
		let progress = Arc::new(Progress::default());
		extract(
			&archive,
			&out_a,
			false,
			false,
			None,
			&paused_cancel,
			&progress,
		)
		.unwrap();
		assert_eq!(
			progress.notice.lock().unwrap().take(),
			Some(crate::Notice::Paused)
		);
		assert!(interrupted_archives().contains(&archive));
		assert!(hatchzip_has_journal(&archive));

		let plan = hatchzip_inspect(&archive, None, None).unwrap();
		assert!(plan.resuming);

		let restored = hatchzip_restore(&archive).unwrap();
		assert!(restored.contains("Restored"));
		assert!(!hatchzip_has_journal(&archive));
		assert!(archive.is_file());

		// Pause again and resume to completion via a fresh Cancellable.
		let out_b = dir.join("out_resume");
		extract(
			&archive,
			&out_b,
			false,
			false,
			None,
			&paused_cancel,
			&progress,
		)
		.unwrap();
		assert_eq!(
			progress.notice.lock().unwrap().take(),
			Some(crate::Notice::Paused)
		);
		assert!(interrupted_archives().contains(&archive));
		assert!(hatchzip_has_journal(&archive));

		extract(
			&archive,
			&out_b,
			false,
			false,
			None,
			&gio::Cancellable::new(),
			&progress,
		)
		.unwrap();
		assert!(!hatchzip_has_journal(&archive));
		assert!(!archive.exists());
		assert_eq!(
			progress.entry.lock().unwrap().as_deref(),
			Some(Path::new("note.txt"))
		);
		assert_eq!(
			fs::read(out_b.join("note.txt")).unwrap(),
			b"hatchzip-resume-restore"
		);

		let _ = fs::remove_dir_all(&dir);
	}
}
