use std::{
	path::{Component, Path},
	sync::{Arc, atomic::Ordering},
};

use gio::{glib, prelude::*};

use crate::{Outcome, Progress};

pub async fn copy_files(
	sources: Vec<gio::File>,
	folder: gio::File,
	cancel: gio::Cancellable,
	progress: Arc<Progress>,
) -> Outcome {
	let completed = progress.clone();
	let result = gio::spawn_blocking(move || {
		for source in sources {
			cancel
				.set_error_if_cancelled()
				.map_err(|error| error.to_string())?;
			let name = source
				.basename()
				.filter(|name| is_file_name(name))
				.ok_or("The source has no file name")?;
			let destination = folder.child(name);
			if destination.equal(&source) || destination.has_prefix(&source) {
				return Err("Cannot copy an item into itself".into());
			}

			let mut created = Vec::new();
			if let Err(error) = copy_entry(&source, &destination, &cancel, &progress, &mut created) {
				let mut message = format!(
					"{} → {} · {error}",
					source.parse_name(),
					destination.parse_name()
				);
				for file in created.iter().rev() {
					if let Err(error) = file.delete(gio::Cancellable::NONE)
						&& !error.matches(gio::IOErrorEnum::NotFound)
					{
						message.push_str(&format!(
							" · Could not clean up {} · {error}",
							file.parse_name()
						));
					}
				}
				return Err(message);
			}
			progress.completed.fetch_add(1, Ordering::Relaxed);
		}
		Ok(())
	})
	.await;
	Outcome {
		completed: completed.completed.load(Ordering::Relaxed),
		error: match result {
			Ok(result) => result.err(),
			Err(_) => Some("The device transfer stopped unexpectedly".into()),
		},
		notice: None,
		permission_denied: false,
	}
}

fn is_file_name(name: &Path) -> bool {
	matches!(name.components().next(), Some(Component::Normal(part)) if part == name.as_os_str())
}

fn copy_entry(
	source: &gio::File,
	destination: &gio::File,
	cancel: &gio::Cancellable,
	progress: &Progress,
	created: &mut Vec<gio::File>,
) -> Result<(), glib::Error> {
	let flags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
	let info = source.query_info(
		"standard::type,standard::symlink-target,standard::size",
		flags,
		Some(cancel),
	)?;
	match info.file_type() {
		gio::FileType::Directory => {
			destination.make_directory(Some(cancel))?;
			created.push(destination.clone());
			let children = source.enumerate_children("standard::name", flags, Some(cancel))?;
			while let Some(info) = children.next_file(Some(cancel))? {
				let name = info.name();
				if !is_file_name(&name) {
					return Err(glib::Error::new(
						gio::IOErrorEnum::InvalidFilename,
						"Device returned an invalid file name",
					));
				}
				copy_entry(
					&source.child(&name),
					&destination.child(&name),
					cancel,
					progress,
					created,
				)?;
			}
		}
		gio::FileType::SymbolicLink => {
			let target = info.symlink_target().ok_or_else(|| {
				glib::Error::new(gio::IOErrorEnum::InvalidData, "Symbolic link has no target")
			})?;
			destination.make_symbolic_link(target, Some(cancel))?;
			created.push(destination.clone());
		}
		gio::FileType::Regular => {
			*progress.entry.lock().unwrap() = source.basename();
			let input = source.read(Some(cancel))?;
			let output = destination.create(gio::FileCreateFlags::NONE, Some(cancel))?;
			created.push(destination.clone());
			progress
				.total_bytes
				.store(info.size().max(0) as u64, Ordering::Relaxed);
			progress.bytes.store(0, Ordering::Relaxed);
			let transfer = (|| {
				let mut total = 0u64;
				loop {
					progress.checkpoint(cancel);
					let bytes = input.read_bytes(256 * 1024, Some(cancel))?;
					if bytes.is_empty() {
						if info.has_attribute("standard::size")
							&& info.size() > 0
							&& total != info.size() as u64
						{
							return Err(glib::Error::new(
								gio::IOErrorEnum::PartialInput,
								"Source size changed during the copy",
							));
						}
						return output.close(Some(cancel));
					}
					let (written, partial_error) = output.write_all(bytes.as_ref(), Some(cancel))?;
					total += written as u64;
					progress.bytes.store(total, Ordering::Relaxed);
					if let Some(error) = partial_error {
						return Err(error);
					}
				}
			})();
			if transfer.is_err() {
				let _ = output.close(gio::Cancellable::NONE);
			}
			transfer?;
		}
		_ => {
			return Err(glib::Error::new(
				gio::IOErrorEnum::NotSupported,
				"Only files, folders, and symbolic links can be copied",
			));
		}
	}
	Ok(())
}
