use std::{
	ffi::OsString,
	fs,
	os::unix::{
		ffi::OsStringExt,
		fs::{MetadataExt, PermissionsExt, symlink},
	},
	path::{Path, PathBuf},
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
		Self::in_dir(&std::env::temp_dir())
	}

	fn in_dir(parent: &std::path::Path) -> Self {
		let path = parent.join(format!("kairo-test-{}", glib::uuid_string_random()));
		fs::create_dir(&path).unwrap();
		Self(path)
	}
}

impl Drop for Fixture {
	fn drop(&mut self) {
		if let Err(error) = fs::remove_dir_all(&self.0) {
			eprintln!(
				"Could not clean up test fixture {}: {error}",
				self.0.display()
			);
		}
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
fn concurrent_publications_never_overwrite_a_winner() {
	use std::{sync::Barrier, thread};
	const CONTESTANTS: usize = 8;
	let fixture = Fixture::new();
	for round in 0..12 {
		let root = fixture.0.join(format!("round-{round}"));
		let out = root.join("destination");
		fs::create_dir_all(&out).unwrap();
		let mut paths = Vec::new();
		for index in 0..CONTESTANTS {
			let parent = root.join(format!("source-{index}"));
			fs::create_dir(&parent).unwrap();
			let source = parent.join("shared-name");
			fs::write(&source, [index as u8; 64 * 1024]).unwrap();
			paths.push(source);
		}

		let barrier = Barrier::new(CONTESTANTS);
		let moving = round % 2 == 0;
		let outcomes = thread::scope(|scope| {
			let workers: Vec<_> = paths
				.iter()
				.map(|path| {
					let barrier = &barrier;
					let out = &out;
					scope.spawn(move || {
						barrier.wait();
						run(
							Job::Transfer {
								sources: vec![path.clone()],
								folder: out.clone(),
								moving,
							},
							gio::Cancellable::new(),
						)
					})
				})
				.collect();
			workers
				.into_iter()
				.map(|worker| worker.join().unwrap())
				.collect::<Vec<_>>()
		});
		let winners: Vec<_> = outcomes
			.iter()
			.enumerate()
			.filter(|(_, outcome)| outcome.completed == 1 && outcome.error.is_none())
			.collect();
		assert_eq!(winners.len(), 1, "round {round}: {outcomes:?}");
		let winner = winners[0].0;
		assert_eq!(
			fs::read(out.join("shared-name")).unwrap(),
			[winner as u8; 64 * 1024]
		);
		assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
		for (index, path) in paths.iter().enumerate() {
			if moving && index == winner {
				assert!(!path.exists());
			} else {
				assert_eq!(fs::read(path).unwrap(), [index as u8; 64 * 1024]);
			}
			let folder = path.parent().unwrap();
			assert_eq!(
				fs::read_dir(folder).unwrap().count(),
				usize::from(path.exists())
			);
		}
	}
}

#[test]
fn permission_changes_reject_symlinks_and_work_on_unreadable_files() {
	let fixture = Fixture::new();
	let real = fixture.0.join("real");
	let link = fixture.0.join("link");
	fs::write(&real, b"contents").unwrap();
	symlink(&real, &link).unwrap();
	fs::set_permissions(&real, fs::Permissions::from_mode(0o000)).unwrap();
	let change = |path| {
		run(
			Job::SetPermissions { path, mode: 0o640 },
			gio::Cancellable::new(),
		)
	};
	assert!(change(link).error.unwrap().contains("symbolic link"));
	assert_eq!(fs::metadata(&real).unwrap().mode() & 0o777, 0o000);
	assert_eq!(change(real.clone()).completed, 1);
	assert_eq!(fs::metadata(&real).unwrap().mode() & 0o777, 0o640);
}

#[test]
fn cross_mount_move_keeps_source_on_conflict_then_moves_the_whole_tree() {
	let Some(other_mount) = std::env::var_os("KAIRO_TEST_OTHER_MOUNT") else {
		return;
	};
	let fixture = Fixture::new();
	let destination = Fixture::in_dir(&PathBuf::from(other_mount));
	assert_ne!(
		fs::metadata(&fixture.0).unwrap().dev(),
		fs::metadata(&destination.0).unwrap().dev()
	);

	let source = fixture.0.join("folder");
	fs::create_dir(&source).unwrap();
	fs::write(source.join("contents"), b"original").unwrap();
	symlink("contents", source.join("link")).unwrap();
	fs::hard_link(source.join("contents"), source.join("other-name")).unwrap();
	let target = destination.0.join("folder");
	fs::write(&target, b"existing").unwrap();
	let job = || Job::Transfer {
		sources: vec![source.clone()],
		folder: destination.0.clone(),
		moving: true,
	};
	assert!(run(job(), gio::Cancellable::new()).error.is_some());
	assert_eq!(fs::read(&target).unwrap(), b"existing");
	assert_eq!(fs::read(source.join("contents")).unwrap(), b"original");

	fs::set_permissions(&source, fs::Permissions::from_mode(0o555)).unwrap();

	fs::remove_file(&target).unwrap();
	let result = run(job(), gio::Cancellable::new());
	let permissions = fs::metadata(&target).map(|meta| meta.mode() & 0o777);
	if source.exists() {
		fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
	}
	if target.exists() {
		fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
	}

	assert_eq!(result.completed, 1, "{:?}", result.error);
	assert_eq!(permissions.unwrap(), 0o555);
	assert_eq!(fs::read(target.join("contents")).unwrap(), b"original");
	assert_eq!(
		fs::metadata(target.join("contents")).unwrap().ino(),
		fs::metadata(target.join("other-name")).unwrap().ino()
	);
	assert_eq!(
		fs::read_link(target.join("link")).unwrap(),
		PathBuf::from("contents")
	);
	assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
	assert_eq!(fs::read_dir(&destination.0).unwrap().count(), 1);
}

// Set KAIRO_TEST_CASE_INSENSITIVE_MOUNTS to a colon-separated list of writable mounts.
#[test]
fn case_insensitive_volumes_support_case_renames_and_round_trip_moves() {
	let Some(mounts) = std::env::var_os("KAIRO_TEST_CASE_INSENSITIVE_MOUNTS") else {
		return;
	};
	for mount in std::env::split_paths(&mounts) {
		let volume = Fixture::in_dir(&mount);
		let home = Fixture::new();
		let source = home.0.join("Folder");
		fs::create_dir(&source).unwrap();
		fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
		fs::write(source.join("note.txt"), b"contents").unwrap();

		let transfer = |path: PathBuf, parent: &Path| {
			let outcome = run(
				Job::Transfer {
					sources: vec![path],
					folder: parent.to_path_buf(),
					moving: true,
				},
				gio::Cancellable::new(),
			);
			assert_eq!(outcome.completed, 1, "{mount:?}: {:?}", outcome.error);
		};
		let rename = |source: PathBuf, name: &str| {
			let outcome = run(
				Job::Rename {
					source,
					name: name.into(),
				},
				gio::Cancellable::new(),
			);
			assert_eq!(outcome.completed, 1, "{mount:?}: {:?}", outcome.error);
		};

		transfer(source.clone(), &volume.0);
		assert!(!source.exists());
		assert!(volume.0.join("folder/note.txt").is_file());
		rename(volume.0.join("Folder"), "FOLDER");
		let renamed = volume.0.join("FOLDER");
		assert_eq!(
			fs::read_dir(&volume.0)
				.unwrap()
				.next()
				.unwrap()
				.unwrap()
				.path(),
			renamed
		);
		rename(renamed.join("note.txt"), "Note.txt");
		assert_eq!(
			fs::read_dir(&renamed)
				.unwrap()
				.next()
				.unwrap()
				.unwrap()
				.file_name(),
			"Note.txt"
		);
		transfer(renamed.clone(), &home.0);
		assert!(!renamed.exists());
		assert_eq!(
			fs::read(home.0.join("FOLDER/Note.txt")).unwrap(),
			b"contents"
		);
	}
}

#[test]
fn failed_cross_mount_copy_keeps_original_when_destination_is_full() {
	let Some(mount) = std::env::var_os("KAIRO_TEST_SMALL_MOUNT") else {
		return;
	};
	let home = Fixture::new();
	let destination = Fixture::in_dir(&PathBuf::from(mount));
	let source = home.0.join("too-large");
	let file = fs::File::create(&source).unwrap();
	file.set_len(64 * 1024 * 1024).unwrap();
	let outcome = run(
		Job::Transfer {
			sources: vec![source.clone()],
			folder: destination.0.clone(),
			moving: true,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(outcome.completed, 0, "{:?}", outcome.error);
	assert!(
		outcome
			.error
			.as_deref()
			.is_some_and(|error| error.contains("No space left")),
		"{outcome:?}"
	);
	assert_eq!(fs::metadata(source).unwrap().len(), 64 * 1024 * 1024);
	assert_eq!(fs::read_dir(&destination.0).unwrap().count(), 0);
}

#[test]
fn extract_here_preserves_a_read_only_directory_and_its_internal_symlink() {
	let fixture = Fixture::new();
	let root = &fixture.0;
	let readonly = root.join("read-only");
	fs::create_dir(&readonly).unwrap();
	fs::write(readonly.join("real"), b"archive contents").unwrap();
	symlink("real", readonly.join("link")).unwrap();
	fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
	let archive = root.join("bundle.tar");
	let result = run(
		Job::Compress {
			sources: vec![readonly.clone()],
			archive: archive.clone(),
			format: ArchiveFormat::Tar,
		},
		gio::Cancellable::new(),
	);
	fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
	assert_eq!(result.completed, 1, "{result:?}");

	let destination = root.join("out");
	fs::create_dir(&destination).unwrap();
	let result = run(
		Job::Extract {
			archive,
			destination: destination.clone(),
			create_subfolder: false,
		},
		gio::Cancellable::new(),
	);
	let extracted = destination.join("read-only");
	let mode = fs::metadata(&extracted).map(|meta| meta.mode() & 0o777);
	if extracted.is_dir() {
		fs::set_permissions(&extracted, fs::Permissions::from_mode(0o755)).unwrap();
	}
	assert_eq!(result.completed, 1, "{result:?}");
	assert_eq!(mode.unwrap(), 0o555);
	assert_eq!(
		fs::read_link(extracted.join("link")).unwrap(),
		PathBuf::from("real")
	);
	assert_eq!(
		fs::read(extracted.join("link")).unwrap(),
		b"archive contents"
	);
	assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
}

#[test]
fn extraction_rejects_symlinks_outside_the_output() {
	let fixture = Fixture::new();
	let link = fixture.0.join("link");
	symlink("../outside", &link).unwrap();
	let archive = fixture.0.join("bundle.tar");
	let packed = run(
		Job::Compress {
			sources: vec![link],
			archive: archive.clone(),
			format: ArchiveFormat::Tar,
		},
		gio::Cancellable::new(),
	);
	assert_eq!(packed.completed, 1, "{:?}", packed.error);

	let destination = fixture.0.join("extracted");
	let outcome = run(
		Job::Extract {
			archive,
			destination: destination.clone(),
			create_subfolder: true,
		},
		gio::Cancellable::new(),
	);
	assert!(outcome.error.unwrap().contains("unsafe symlink"));
	assert!(!destination.exists());
	assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 2);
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
		let archive = unique_archive_path(root, "bundle", format).unwrap();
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

#[test]
fn cancelled_stats_scan_is_not_complete() {
	let cancel = gio::Cancellable::new();
	cancel.cancel();
	let progress = Arc::new(StatsProgress::default());
	scan_stats(vec![std::env::temp_dir()], &cancel, &progress, false);
	assert!(!progress.snapshot().done);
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

#[test]
fn undo_reverses_partial_moves_and_leaves_an_existing_restore_target_alone() {
	let fixture = Fixture::new();
	let source = fixture.0.join("source");
	let destination = fixture.0.join("destination");
	fs::create_dir(&source).unwrap();
	fs::create_dir(&destination).unwrap();
	fs::write(source.join("one"), b"original one").unwrap();
	fs::write(source.join("two"), b"original two").unwrap();
	fs::write(destination.join("two"), b"existing two").unwrap();

	let context = glib::MainContext::new();
	let progress = Arc::new(Progress::with_undo());
	let outcome = context.block_on(kairo_fs::run(
		Job::Transfer {
			sources: vec![source.join("one"), source.join("two")],
			folder: destination.clone(),
			moving: true,
		},
		gio::Cancellable::new(),
		progress.clone(),
	));
	assert_eq!(outcome.completed, 1);
	assert!(outcome.error.is_some());
	let changes = progress.take_undo();
	assert_eq!(changes.len(), 1);

	fs::write(source.join("one"), b"made later").unwrap();
	let (outcome, remaining) = context.block_on(kairo_fs::undo(
		changes,
		gio::Cancellable::new(),
		Arc::new(Progress::default()),
	));
	assert!(outcome.error.is_some());
	assert_eq!(fs::read(source.join("one")).unwrap(), b"made later");
	assert_eq!(fs::read(destination.join("one")).unwrap(), b"original one");

	fs::remove_file(source.join("one")).unwrap();
	let (outcome, remaining) = context.block_on(kairo_fs::undo(
		remaining,
		gio::Cancellable::new(),
		Arc::new(Progress::default()),
	));
	assert_eq!(outcome.completed, 1, "{outcome:?}");
	assert!(remaining.is_empty());
	assert_eq!(fs::read(source.join("one")).unwrap(), b"original one");
	assert_eq!(fs::read(source.join("two")).unwrap(), b"original two");
	assert_eq!(fs::read(destination.join("two")).unwrap(), b"existing two");
	assert!(!destination.join("one").exists());
}

#[test]
fn undo_keeps_a_copied_folder_when_a_child_was_edited() {
	let fixture = Fixture::new();
	let source = fixture.0.join("folder");
	let out = fixture.0.join("destination");
	fs::create_dir(&source).unwrap();
	fs::create_dir(&out).unwrap();
	fs::write(source.join("one"), b"original").unwrap();

	let context = glib::MainContext::new();
	let progress = Arc::new(Progress::with_undo());
	let outcome = context.block_on(kairo_fs::run(
		Job::Transfer {
			sources: vec![source],
			folder: out.clone(),
			moving: false,
		},
		gio::Cancellable::new(),
		progress.clone(),
	));
	assert_eq!(outcome.completed, 1);
	let child = out.join("folder/one");
	fs::write(&child, b"edited after copying").unwrap();
	let (outcome, remaining) = context.block_on(kairo_fs::undo(
		progress.take_undo(),
		gio::Cancellable::new(),
		Arc::new(Progress::default()),
	));
	assert!(outcome.error.unwrap().contains("changed"));
	assert_eq!(remaining.len(), 1);
	assert_eq!(fs::read(child).unwrap(), b"edited after copying");
}

#[test]
fn transfer_conflicts_preserve_originals_and_undo_replacement() {
	use kairo_fs::Conflict;
	let context = glib::MainContext::new();
	for decision in [
		Conflict::Cancel,
		Conflict::Skip,
		Conflict::Replace,
		Conflict::KeepBoth,
	] {
		let root = Fixture::new();
		let src = root.0.join("note.txt");
		let folder = root.0.join("dest");
		fs::create_dir(&folder).unwrap();
		let dst = folder.join("note.txt");
		let other = folder.join("note (Copy).txt");
		fs::write(&src, b"new").unwrap();
		fs::write(&dst, b"old").unwrap();
		let mut progress = Progress::with_undo();
		progress.on_conflict(move |_| decision);
		let progress = Arc::new(progress);
		let result = context.block_on(kairo_fs::run(
			Job::Transfer {
				sources: vec![src.clone()],
				folder,
				moving: true,
			},
			gio::Cancellable::new(),
			progress.clone(),
		));
		assert_eq!(result.error.is_some(), decision == Conflict::Cancel);
		if matches!(decision, Conflict::KeepBoth | Conflict::Replace) {
			assert_eq!(result.completed, 1);
			assert_eq!(
				fs::read(&other).unwrap(),
				if decision == Conflict::Replace {
					b"old"
				} else {
					b"new"
				}
			);
			let (outcome, remaining) = context.block_on(kairo_fs::undo(
				progress.take_undo(),
				gio::Cancellable::new(),
				progress,
			));
			assert!(remaining.is_empty(), "{outcome:?}");
		}
		assert_eq!(fs::read(&src).unwrap(), b"new");
		assert_eq!(fs::read(&dst).unwrap(), b"old");
		assert!(!other.exists());
	}
}

#[test]
fn cancelled_paused_copy_never_publishes_partial_data() {
	let root = Fixture::new();
	let src = root.0.join("payload");
	let folder = root.0.join("target");
	fs::create_dir(&folder).unwrap();
	fs::write(&src, b"original").unwrap();
	let cancel = gio::Cancellable::new();
	let trigger = cancel.clone();
	let progress = Arc::new(Progress::default());
	progress
		.paused
		.store(true, std::sync::atomic::Ordering::Relaxed);
	let thread = std::thread::spawn(move || {
		std::thread::sleep(std::time::Duration::from_millis(80));
		trigger.cancel()
	});
	let result = glib::MainContext::new().block_on(kairo_fs::run(
		Job::Transfer {
			sources: vec![src.clone()],
			folder: folder.clone(),
			moving: false,
		},
		cancel,
		progress,
	));
	thread.join().unwrap();
	assert!(result.error.is_some());
	assert_eq!(fs::read(&src).unwrap(), b"original");
	assert_eq!(fs::read_dir(folder).unwrap().count(), 0);
}
