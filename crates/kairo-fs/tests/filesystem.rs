use std::{
	ffi::OsString,
	fs,
	os::unix::{
		ffi::OsStringExt,
		fs::{PermissionsExt, symlink},
	},
	path::PathBuf,
	sync::Arc,
};

use gio::{glib, prelude::*};
use kairo_fs::{
	ArchiveFormat, Job, Outcome, Progress, StatsProgress, archive_stem, is_archive, scan_stats,
	unique_archive_path,
};

struct Fixture(PathBuf);

impl Fixture {
	fn new() -> Self {
		let path = std::env::temp_dir().join(format!("kairo-test-{}", glib::uuid_string_random()));
		fs::create_dir(&path).unwrap();
		Self(path)
	}
}

impl Drop for Fixture {
	fn drop(&mut self) {
		fs::remove_dir_all(&self.0).unwrap();
	}
}

fn run(job: Job, cancel: gio::Cancellable) -> Outcome {
	glib::MainContext::new().block_on(kairo_fs::run(job, cancel, Arc::new(Progress::default())))
}

#[test]
fn listing_preserves_native_names_and_broken_links() {
	let fixture = Fixture::new();
	let name = OsString::from_vec(b"raw-\xff".to_vec());
	fs::write(fixture.0.join(&name), b"contents").unwrap();
	fs::create_dir(fixture.0.join("subfolder")).unwrap();
	symlink("missing", fixture.0.join("broken-link")).unwrap();
	let context = glib::MainContext::new();

	let folder = gio::File::for_path(&fixture.0);
	let entries = context.block_on(kairo_fs::list(&folder)).unwrap();
	assert_eq!(entries.len(), 3);
	assert!(entries.iter().any(|entry| entry.name().as_os_str() == name));
	let link = entries
		.iter()
		.find(|entry| entry.name().as_os_str() == "broken-link")
		.unwrap();
	assert!(link.is_symlink());
	assert_eq!(link.file_type(), gio::FileType::SymbolicLink);
	let error = context
		.block_on(kairo_fs::list(&folder.child("missing")))
		.unwrap_err();
	assert!(error.matches(gio::IOErrorEnum::NotFound));
}

#[test]
fn operations_preserve_existing_files_and_reject_invalid_names() {
	let fixture = Fixture::new();
	let folder = fixture.0.clone();
	let source = folder.join("original");
	let existing = folder.join("existing");
	fs::write(&source, b"original").unwrap();
	fs::write(&existing, b"existing").unwrap();

	let paths = || vec![source.clone()];
	for job in [
		Job::Create {
			folder: folder.clone(),
			name: "existing".into(),
			directory: false,
		},
		Job::Create {
			folder: folder.clone(),
			name: "sub/escape".into(),
			directory: true,
		},
		Job::Rename {
			source: source.clone(),
			name: "existing".into(),
		},
		Job::Transfer {
			sources: paths(),
			folder: folder.clone(),
			moving: false,
		},
	] {
		let outcome = run(job, gio::Cancellable::new());
		assert_eq!(outcome.completed, 0);
		assert!(outcome.error.is_some());
		assert_eq!(fs::read(&source).unwrap(), b"original");
		assert_eq!(fs::read(&existing).unwrap(), b"existing");
		assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
	}

	let outcome = run(
		Job::Create {
			folder: folder.clone(),
			name: "destination".into(),
			directory: true,
		},
		gio::Cancellable::new(),
	);
	assert!(outcome.error.is_none());
	let destination = folder.join("destination");
	let outcome = run(
		Job::Transfer {
			sources: paths(),
			folder: destination.clone(),
			moving: false,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert_eq!(fs::read(destination.join("original")).unwrap(), b"original");

	let outcome = run(
		Job::Rename {
			source: source.clone(),
			name: "renamed".into(),
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	let renamed = folder.join("renamed");
	let outcome = run(
		Job::Transfer {
			sources: vec![renamed.clone()],
			folder: destination.clone(),
			moving: true,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert!(!renamed.exists());
	assert_eq!(fs::read(destination.join("renamed")).unwrap(), b"original");
}

#[test]
fn a_copy_preserves_a_symlink_and_a_cancelled_move_leaves_it_in_place() {
	let fixture = Fixture::new();
	let source = fixture.0.join("link");
	let folder = fixture.0.join("destination");
	fs::create_dir(&folder).unwrap();
	symlink("missing", &source).unwrap();

	let outcome = run(
		Job::Transfer {
			sources: vec![source.clone()],
			folder: folder.clone(),
			moving: false,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert_eq!(
		fs::read_link(folder.join("link")).unwrap(),
		PathBuf::from("missing")
	);
	fs::remove_file(folder.join("link")).unwrap();

	let cancel = gio::Cancellable::new();
	cancel.cancel();
	let outcome = run(
		Job::Transfer {
			sources: vec![source.clone()],
			folder: folder.clone(),
			moving: true,
		},
		cancel,
	);
	assert_eq!(outcome.completed, 0);
	assert!(outcome.error.is_some());
	assert!(source.is_symlink());
	assert_eq!(fs::read_dir(folder).unwrap().count(), 0);
}

#[test]
fn inaccessible_destination_is_reported() {
	let fixture = Fixture::new();
	let folder = fixture.0.join("inaccessible");
	fs::create_dir(&folder).unwrap();
	fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
	let outcome = run(
		Job::Create {
			folder: folder.clone(),
			name: "test".into(),
			directory: false,
		},
		gio::Cancellable::new(),
	);
	fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();

	// A privileged test process can bypass discretionary permissions.
	if unsafe { libc::geteuid() } != 0 {
		assert_eq!(outcome.completed, 0);
		assert!(outcome.error.is_some());
	}
}

#[test]
#[ignore = "performance probe; creates up to 100,000 temporary files"]
fn measure_directory_listing() {
	use std::time::Instant;

	let fixture = Fixture::new();
	let folder = gio::File::for_path(&fixture.0);
	let context = glib::MainContext::new();
	let mut previous = 0;
	for count in [1_000, 10_000, 100_000] {
		for index in previous..count {
			fs::File::create(fixture.0.join(format!("file-{index:06}.txt"))).unwrap();
		}
		previous = count;

		let mut samples = Vec::new();
		for _ in 0..5 {
			let started = Instant::now();
			let entries = context.block_on(kairo_fs::list(&folder)).unwrap();
			samples.push(started.elapsed());
			assert_eq!(entries.len(), count);
		}
		samples.sort();
		println!(
			"{count:>6} files · median {:?} · max {:?}",
			samples[2], samples[4]
		);
	}
}

#[test]
fn directory_copy_duplicate_delete_and_permissions() {
	let fixture = Fixture::new();
	let root = &fixture.0;
	let tree = root.join("Tree");
	let sub = tree.join("sub");
	fs::create_dir_all(&sub).unwrap();
	fs::write(sub.join("data.txt"), b"hello").unwrap();
	symlink("../data.txt", sub.join("rel-link")).unwrap();
	fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();

	let dest = root.join("dest");
	fs::create_dir(&dest).unwrap();
	let outcome = run(
		Job::Transfer {
			sources: vec![tree.clone()],
			folder: dest.clone(),
			moving: false,
		},
		gio::Cancellable::new(),
	);
	fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert_eq!(fs::read(dest.join("Tree/sub/data.txt")).unwrap(), b"hello");
	assert_eq!(
		fs::read_link(dest.join("Tree/sub/rel-link")).unwrap(),
		PathBuf::from("../data.txt")
	);
	// Restore writable perms on copied sub so Fixture drop can remove it.
	fs::set_permissions(dest.join("Tree/sub"), fs::Permissions::from_mode(0o755)).unwrap();

	// Cannot copy a directory into itself.
	let outcome = run(
		Job::Transfer {
			sources: vec![tree.clone()],
			folder: tree.clone(),
			moving: false,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 0);
	assert!(outcome.error.is_some());

	// Duplicate file and archive-style double extension.
	let note = root.join("note.txt");
	fs::write(&note, b"1").unwrap();
	let outcome = run(
		Job::Duplicate {
			sources: vec![note.clone()],
			folder: root.clone(),
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert_eq!(fs::read(root.join("note (Copy).txt")).unwrap(), b"1");

	let outcome = run(
		Job::Duplicate {
			sources: vec![note.clone()],
			folder: root.clone(),
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert_eq!(fs::read(root.join("note (Copy 2).txt")).unwrap(), b"1");

	// Permissions change on regular file and rejection on symlink.
	let outcome = run(
		Job::SetPermissions {
			path: note.clone(),
			mode: 0o750,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert_eq!(
		fs::metadata(&note).unwrap().permissions().mode() & 0o777,
		0o750
	);

	let link = root.join("note-link");
	symlink(&note, &link).unwrap();
	let outcome = run(
		Job::SetPermissions {
			path: link.clone(),
			mode: 0o600,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 0);
	assert!(outcome.error.is_some());

	// Permanent delete removes symlink without deleting its target.
	let outcome = run(
		Job::Delete(vec![link.clone(), dest]),
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 2, "{:?}", outcome.error);
	assert!(fs::symlink_metadata(&link).is_err());
	assert!(note.exists());
}

#[test]
fn compress_extract_and_conflict_safety() {
	assert!(is_archive("pack.tar.gz".as_ref(), None));
	assert!(is_archive("pack.ZIP".as_ref(), None));
	assert!(!is_archive("document.docx".as_ref(), None));
	assert_eq!(archive_stem("project.tar.gz"), "project");
	assert_eq!(archive_stem("notes.zip"), "notes");

	let fixture = Fixture::new();
	let root = &fixture.0;
	let alpha = root.join("alpha.txt");
	let folder = root.join("folder");
	fs::create_dir(&folder).unwrap();
	fs::write(&alpha, b"alpha-body").unwrap();
	fs::write(folder.join("beta.txt"), b"beta-body").unwrap();

	for format in [
		ArchiveFormat::Zip,
		ArchiveFormat::TarGz,
		ArchiveFormat::SevenZ,
	] {
		let archive = unique_archive_path(root, "bundle", format);
		let outcome = run(
			Job::Compress {
				sources: vec![alpha.clone(), folder.clone()],
				archive: archive.clone(),
				format,
			},
			gio::Cancellable::new(),
		);
		assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
		assert!(archive.is_file());

		let sub_target = root.join(format!("out_{}", format.extension()));
		let outcome = run(
			Job::Extract {
				archive: archive.clone(),
				destination: sub_target.clone(),
				create_subfolder: true,
			},
			gio::Cancellable::new(),
		);
		assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
		assert_eq!(
			fs::read(sub_target.join("alpha.txt")).unwrap(),
			b"alpha-body"
		);
		assert_eq!(
			fs::read(sub_target.join("folder/beta.txt")).unwrap(),
			b"beta-body"
		);
	}

	// Extracting directly where a conflicting file exists must fail cleanly without partial writes.
	let zip_archive = root.join("bundle.zip");
	let conflict_dir = root.join("conflict");
	fs::create_dir(&conflict_dir).unwrap();
	fs::write(conflict_dir.join("alpha.txt"), b"keep-me").unwrap();
	let outcome = run(
		Job::Extract {
			archive: zip_archive,
			destination: conflict_dir.clone(),
			create_subfolder: false,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 0);
	assert!(outcome.error.is_some());
	assert_eq!(
		fs::read(conflict_dir.join("alpha.txt")).unwrap(),
		b"keep-me"
	);
	assert!(!conflict_dir.join("folder").exists());
}

#[test]
fn folder_stats_scan_counts_entries_and_bytes() {
	let fixture = Fixture::new();
	let root = &fixture.0;
	let sub = root.join("sub");
	fs::create_dir(&sub).unwrap();
	fs::write(root.join("a.bin"), vec![0u8; 100]).unwrap();
	fs::write(sub.join("b.bin"), vec![0u8; 250]).unwrap();
	symlink("a.bin", root.join("link")).unwrap();

	let progress = Arc::new(StatsProgress::default());
	scan_stats(
		vec![root.to_path_buf()],
		&gio::Cancellable::new(),
		&progress,
		false,
	);
	let snap = progress.snapshot();
	assert!(snap.done);
	assert_eq!(snap.files, 2);
	assert_eq!(snap.folders, 1);
	assert_eq!(snap.symlinks, 1);
	assert!(snap.total_bytes >= 350);
}

#[cfg(feature = "hatchzip")]
#[test]
fn hatchzip_inspect_extract_in_place_keep_and_restore() {
	let fixture = Fixture::new();
	let root = &fixture.0;
	let src = root.join("payload.txt");
	fs::write(&src, b"hatchzip-large-archive-body").unwrap();

	let zip_keep = root.join("keep.zip");
	let outcome = run(
		Job::Compress {
			sources: vec![src.clone()],
			archive: zip_keep.clone(),
			format: ArchiveFormat::Zip,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);

	let plan = kairo_fs::hatchzip_inspect(&zip_keep, None, None).unwrap();
	assert!(!plan.resuming);
	assert!(plan.in_place_fits);
	assert!(plan.keep_fits);

	// Keep-archive extraction leaves the archive intact.
	let out_keep = root.join("out_keep");
	let outcome = run(
		Job::HatchzipExtract {
			archive: zip_keep.clone(),
			destination: out_keep.clone(),
			keep_archive: true,
			replace_existing: false,
			password: None,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert!(zip_keep.is_file());
	assert_eq!(
		fs::read(out_keep.join("payload.txt")).unwrap(),
		b"hatchzip-large-archive-body"
	);

	// Cancelling before start aborts cleanly without altering destination or archive.
	let cancel = gio::Cancellable::new();
	cancel.cancel();
	let out_paused = root.join("out_paused");
	let outcome = run(
		Job::HatchzipExtract {
			archive: zip_keep.clone(),
			destination: out_paused.clone(),
			keep_archive: false,
			replace_existing: false,
			password: None,
		},
		cancel,
	);
	assert_eq!(outcome.completed, 0);
	assert!(outcome.error.is_some());
	assert!(!out_paused.exists());
	assert!(!kairo_fs::hatchzip_has_journal(&zip_keep));

	// In-place extraction extracts contents and frees the archive on completion.
	let out_inplace = root.join("out_inplace");
	let outcome = run(
		Job::HatchzipExtract {
			archive: zip_keep.clone(),
			destination: out_inplace.clone(),
			keep_archive: false,
			replace_existing: false,
			password: None,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 1, "{:?}", outcome.error);
	assert!(!zip_keep.exists());
	assert_eq!(
		fs::read(out_inplace.join("payload.txt")).unwrap(),
		b"hatchzip-large-archive-body"
	);
}
