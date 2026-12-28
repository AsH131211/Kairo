use std::{
	collections::BTreeMap,
	fs,
	os::unix::{ffi::OsStrExt, fs::MetadataExt},
	path::{Path, PathBuf},
	sync::{Arc, atomic::Ordering},
};

use gio::prelude::*;

use crate::{
	Outcome, Progress,
	operations::{
		MoveEntry, mount_id, move_across_mounts, rename_entry, rename_exclusive, snapshot_move_source,
	},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identity(u64, u64);

impl Identity {
	pub(crate) fn read(path: &Path) -> std::io::Result<Self> {
		fs::symlink_metadata(path).map(|meta| Self(meta.dev(), meta.ino()))
	}
}

pub struct UndoChange(UndoAction, Option<Box<UndoChange>>);

enum UndoAction {
	Created {
		path: PathBuf,
		snapshot: BTreeMap<PathBuf, MoveEntry>,
	},
	Moved {
		from: PathBuf,
		to: PathBuf,
		identity: Identity,
	},
	Trashed {
		path: PathBuf,
		identity: Identity,
	},
}

impl UndoChange {
	/// Ignore old actions targeting files consumed by a later permanent operation.
	pub fn removed_by(&self, removed: &[PathBuf], emptied_trash: bool) -> bool {
		match &self.0 {
			UndoAction::Trashed { .. } => emptied_trash,
			UndoAction::Created { path, .. } | UndoAction::Moved { to: path, .. } => {
				removed.iter().any(|root| path.starts_with(root))
			}
		}
	}

	pub(crate) fn created(path: PathBuf) -> Option<Self> {
		let snapshot = snapshot(&path).ok()?;
		Some(Self(UndoAction::Created { path, snapshot }, None))
	}

	pub(crate) fn moved(from: PathBuf, to: PathBuf) -> Option<Self> {
		let identity = Identity::read(&to).ok()?;
		Some(Self(UndoAction::Moved { from, to, identity }, None))
	}

	pub(crate) fn trashed(path: PathBuf, identity: Identity) -> Self {
		Self(UndoAction::Trashed { path, identity }, None)
	}

	pub(crate) fn with_backup(mut self, old: PathBuf, target: PathBuf) -> Option<Self> {
		self.1 = Some(Box::new(Self::moved(target, old)?));
		Some(self)
	}
	fn apply(&self, cancel: &gio::Cancellable, progress: &Progress) -> Result<(), String> {
		match &self.0 {
			UndoAction::Created {
				path,
				snapshot: previous,
			} => {
				if !snapshot(path).is_ok_and(|current| current == *previous) {
					return Err(format!(
						"{} has changed since it was created",
						path.display()
					));
				}
				gio::File::for_path(path)
					.trash(Some(cancel))
					.map_err(|error| error.to_string())
			}
			UndoAction::Moved { from, to, identity } => {
				if Identity::read(to).ok() != Some(*identity) {
					return Err(format!(
						"{} is no longer the item that was moved",
						to.display()
					));
				}
				let result = if from.parent() == to.parent() {
					rename_entry(to, from)
				} else {
					rename_exclusive(to, from)
				};
				match result {
					Ok(()) => Ok(()),
					Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
						move_across_mounts(to, from, cancel, progress)
					}
					Err(error) => Err(format!("{} · {error}", from.display())),
				}
			}
			UndoAction::Trashed { path, identity } => restore_trash(path, *identity, cancel),
		}
	}
}

fn snapshot(path: &Path) -> Result<BTreeMap<PathBuf, MoveEntry>, String> {
	let mount = mount_id(path).map_err(|error| error.to_string())?;
	snapshot_move_source(path, mount, &gio::Cancellable::new(), true)
}

fn restore_trash(path: &Path, identity: Identity, cancel: &gio::Cancellable) -> Result<(), String> {
	let trash = gio::File::for_uri("trash:///");
	let children = trash
		.enumerate_children(
			"standard::name,trash::orig-path,unix::device,unix::inode",
			gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
			Some(cancel),
		)
		.map_err(|error| error.to_string())?;
	let mut found = None;
	while let Some(info) = children
		.next_file(Some(cancel))
		.map_err(|error| error.to_string())?
	{
		if info
			.attribute_byte_string("trash::orig-path")
			.is_some_and(|original| original.as_bytes() == path.as_os_str().as_bytes())
			&& Identity(
				u64::from(info.attribute_uint32("unix::device")),
				info.attribute_uint64("unix::inode"),
			) == identity
			&& found.replace(children.child(&info)).is_some()
		{
			return Err(format!(
				"More than one Trash entry matches {}",
				path.display()
			));
		}
	}
	let file = found.ok_or_else(|| format!("{} could not be found in Trash", path.display()))?;
	file
		.move_(
			&gio::File::for_path(path),
			gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
			Some(cancel),
			None,
		)
		.map_err(|error| format!("{} · {error}", path.display()))
}

pub async fn undo(
	mut changes: Vec<UndoChange>,
	cancel: gio::Cancellable,
	progress: Arc<Progress>,
) -> (Outcome, Vec<UndoChange>) {
	let completed = progress.clone();
	let result = gio::spawn_blocking(move || {
		let error = loop {
			let Some(change) = changes.last() else {
				break None;
			};
			if let Err(error) = cancel.set_error_if_cancelled() {
				break Some(error.to_string());
			}
			if let Err(error) = change.apply(&cancel, &progress) {
				break Some(error);
			}
			if let Some(backup) = changes.pop().unwrap().1 {
				changes.push(*backup);
				continue;
			}
			progress.completed.fetch_add(1, Ordering::Relaxed);
		};
		(error, changes)
	})
	.await;
	let (error, remaining) = result.unwrap_or_else(|_| {
		(
			Some("The undo worker stopped unexpectedly".into()),
			Vec::new(),
		)
	});
	(
		Outcome {
			completed: completed.completed.load(Ordering::Relaxed),
			error,
			notice: None,
			permission_denied: false,
		},
		remaining,
	)
}
