use std::{
	cell::{Cell, RefCell},
	fs,
	os::unix::fs::MetadataExt,
	rc::{Rc, Weak},
};

use adw::prelude::*;
use gtk::{gdk, glib};

use super::Browser;
use crate::views::{self, HitTarget, ItemMap};

#[derive(Clone)]
enum Destination {
	Folder(gio::File),
	Volume(gio::Volume),
	Bookmark,
}

pub(super) struct SidebarTarget {
	row: glib::WeakRef<gtk::Widget>,
	destination: Destination,
}

struct ActiveDrag {
	drag: glib::WeakRef<gdk::Drag>,
	browser: Weak<Browser>,
	modifiers: gdk::ModifierType,
	source_device: Option<u64>,
	destination_device: RefCell<Option<(gio::File, bool)>>,
}

thread_local! {
	static FILE_DRAG: RefCell<Option<ActiveDrag>> = const { RefCell::new(None) };
}

impl Browser {
	pub(super) fn install_file_drag_drop(
		self: &Rc<Self>,
		widget: &impl IsA<gtk::Widget>,
		items: ItemMap,
	) {
		let widget = widget.upcast_ref::<gtk::Widget>();
		let source = gtk::DragSource::builder()
			.actions(gdk::DragAction::COPY)
			.propagation_phase(gtk::PropagationPhase::Capture)
			.build();
		let prepare_widget = widget.downgrade();
		let prepare_browser = Rc::downgrade(self);
		let prepare_items = items.clone();
		let modifiers = Rc::new(Cell::new(gdk::ModifierType::empty()));
		let prepare_modifiers = modifiers.clone();
		source.connect_prepare(move |source, x, y| {
			let browser = prepare_browser.upgrade()?;
			let widget = prepare_widget.upgrade()?;
			if browser.loading.borrow().is_some() {
				return None;
			}
			let HitTarget::Item(position) = prepare_items.hit_test(&widget, x, y) else {
				return None;
			};
			let files = if browser.selection.is_selected(position) {
				browser
					.selected_entries()
					.into_iter()
					.map(|(file, _)| file)
					.collect::<Vec<_>>()
			} else {
				vec![browser.entry_at(position)?.0]
			};
			if files.is_empty() || files.iter().any(|file| !supports_drop(file)) {
				return None;
			}

			let mut actions = gdk::DragAction::COPY;
			if files.iter().all(gio::File::is_native) {
				actions |= gdk::DragAction::MOVE;
			}
			prepare_modifiers.set(source.current_event_state());
			source.set_actions(actions);
			let uri_list = files
				.iter()
				.map(|file| file.uri().to_string())
				.collect::<Vec<_>>()
				.join("\r\n")
				+ "\r\n";
			Some(gdk::ContentProvider::new_union(&[
				gdk::ContentProvider::for_value(&gdk::FileList::from_array(&files).to_value()),
				gdk::ContentProvider::for_bytes(
					"text/uri-list",
					&glib::Bytes::from_owned(uri_list.into_bytes()),
				),
			]))
		});
		let browser = Rc::downgrade(self);
		source.connect_drag_begin(move |_, drag| {
			FILE_DRAG.with(|slot| {
				slot.replace(Some(ActiveDrag {
					drag: drag.downgrade(),
					browser: browser.clone(),
					modifiers: modifiers.get(),
					source_device: browser
						.upgrade()
						.and_then(|browser| browser.current())
						.and_then(|folder| folder.path())
						.and_then(|path| fs::metadata(path).ok())
						.map(|metadata| metadata.dev()),
					destination_device: RefCell::new(None),
				}))
			});
		});
		source.connect_drag_end(|_, drag, _| {
			FILE_DRAG.with(|slot| {
				if slot
					.borrow()
					.as_ref()
					.and_then(|active| active.drag.upgrade())
					.as_ref()
					== Some(drag)
				{
					slot.take();
				}
			});
		});
		widget.add_controller(source);

		let view = widget.downgrade();
		let browser = Rc::downgrade(self);
		self.install_drop(widget, move |x, y| {
			let browser = browser.upgrade()?;
			let widget = view.upgrade()?;
			if browser.loading.borrow().is_some() {
				return None;
			}
			let current = browser.current()?;
			match items.hit_test(&widget, x, y) {
				HitTarget::Ignore => None,
				HitTarget::Item(position) => {
					let (file, info) = browser.entry_at(position)?;
					Some(Destination::Folder(if views::is_directory(&info) {
						file
					} else {
						current
					}))
				}
				HitTarget::Background => Some(Destination::Folder(current)),
			}
		});
	}

	pub(super) fn register_sidebar_folder(&self, row: &impl IsA<gtk::Widget>, folder: gio::File) {
		if supports_drop(&folder) {
			self.register_sidebar_target(row, Destination::Folder(folder));
		}
	}

	pub(super) fn register_sidebar_volume(&self, row: &impl IsA<gtk::Widget>, volume: gio::Volume) {
		self.register_sidebar_target(row, Destination::Volume(volume));
	}

	pub(super) fn register_sidebar_bookmark_area(&self, row: &impl IsA<gtk::Widget>) {
		self.register_sidebar_target(row, Destination::Bookmark);
	}

	fn register_sidebar_target(&self, row: &impl IsA<gtk::Widget>, destination: Destination) {
		let mut targets = self.sidebar_targets.borrow_mut();
		targets.retain(|target| target.row.upgrade().is_some());
		targets.push(SidebarTarget {
			row: row.upcast_ref::<gtk::Widget>().downgrade(),
			destination,
		});
	}

	pub(super) fn install_sidebar_drop(self: &Rc<Self>, sidebar: &gtk::ScrolledWindow) {
		let widget = sidebar.downgrade();
		let browser = Rc::downgrade(self);
		self.install_drop(sidebar, move |x, y| {
			let sidebar = widget.upgrade()?;
			let browser = browser.upgrade()?;
			let point = gtk::graphene::Point::new(x as f32, y as f32);
			browser
				.sidebar_targets
				.borrow()
				.iter()
				.rev()
				.find_map(|target| {
					let row = target.row.upgrade()?;
					(row.is_mapped()
						&& row.is_sensitive()
						&& row
							.compute_bounds(&sidebar)
							.is_some_and(|bounds| bounds.contains_point(&point)))
					.then(|| target.destination.clone())
				})
		});
	}

	fn install_drop(
		self: &Rc<Self>,
		widget: &impl IsA<gtk::Widget>,
		destination: impl Fn(f64, f64) -> Option<Destination> + 'static,
	) {
		let formats =
			gdk::ContentFormats::for_type(gdk::FileList::static_type()).union_deserialize_mime_types();
		let target =
			gtk::DropTargetAsync::new(Some(formats), gdk::DragAction::COPY | gdk::DragAction::MOVE);
		target.set_propagation_phase(gtk::PropagationPhase::Capture);
		let destination = Rc::new(destination);
		let motion_browser = Rc::downgrade(self);
		let motion_destination = destination.clone();
		let action = move |_: &gtk::DropTargetAsync, drop: &gdk::Drop, x, y| {
			let Some(browser) = motion_browser.upgrade() else {
				return gdk::DragAction::empty();
			};
			let Some(destination) = motion_destination(x, y) else {
				return gdk::DragAction::empty();
			};
			if browser.operation.borrow().is_some() {
				return gdk::DragAction::empty();
			}
			drop_action(drop, &destination)
		};
		target.connect_drag_enter(action.clone());
		target.connect_drag_motion(action);

		let browser = Rc::downgrade(self);
		target.connect_drop(move |_, drop, x, y| {
			let Some(browser) = browser.upgrade() else {
				return false;
			};
			let Some(destination) = destination(x, y) else {
				return false;
			};
			let action = drop_action(drop, &destination);
			if action.is_empty() || browser.operation.borrow().is_some() {
				return false;
			}
			let drop = drop.clone();
			let source_browser = with_active_drag(&drop, |active| active.browser.clone());
			glib::spawn_future_local(async move {
				let kind = gdk::FileList::static_type();
				let value =
					if let Some(value) = drop.drag().and_then(|drag| drag.content().value(kind).ok()) {
						Ok(value)
					} else {
						drop.read_value_future(kind, glib::Priority::DEFAULT).await
					};
				let files = value.and_then(|value| {
					value
						.get::<gdk::FileList>()
						.map_err(|error| glib::Error::new(gio::IOErrorEnum::InvalidData, &error.to_string()))
				});
				let accepted = match files.map(|list| list.files()) {
					Ok(files) if !files.is_empty() => {
						match destination {
							Destination::Folder(folder) => browser.accept_file_drop(
								files,
								folder,
								action == gdk::DragAction::MOVE,
								source_browser,
							),
							Destination::Volume(volume) => {
								// Finish the drag before showing any mount dialog.
								drop.finish(gdk::DragAction::COPY);
								if let Some(folder) = browser.mount_device(&volume).await {
									browser.accept_file_drop(files, folder, false, None);
								}
								return;
							}
							Destination::Bookmark => {
								drop.finish(gdk::DragAction::COPY);
								if files.len() == 1 {
									let folder = files.into_iter().next().unwrap();
									if folder
										.query_info_future(
											"standard::type",
											gio::FileQueryInfoFlags::NONE,
											glib::Priority::DEFAULT,
										)
										.await
										.is_ok_and(|info| info.file_type() == gio::FileType::Directory)
									{
										browser.change_bookmark(folder, true);
									}
								}
								return;
							}
						}
					}
					Ok(_) => false,
					Err(error) => {
						browser.toast(&format!("Could not read dragged files · {error}"));
						false
					}
				};
				drop.finish(if accepted {
					action
				} else {
					gdk::DragAction::empty()
				});
			});
			true
		});
		widget.add_controller(target);
	}

	pub(super) fn accept_file_drop(
		self: &Rc<Self>,
		mut files: Vec<gio::File>,
		folder: gio::File,
		moving: bool,
		source_browser: Option<Weak<Browser>>,
	) -> bool {
		files.retain(|file| {
			!file.has_uri_scheme("trash") && !file.parent().is_some_and(|parent| parent.equal(&folder))
		});
		if files.is_empty() {
			self.toast("The items are already in this folder or cannot be dragged.");
			return false;
		}
		if mtp_root(&folder) {
			self.toast("Open the phone’s storage folder before dropping files.");
			return false;
		}
		if !supports_drop(&folder)
			|| files
				.iter()
				.any(|source| folder.equal(source) || folder.has_prefix(source))
		{
			self.toast("Choose a different destination folder.");
			return false;
		}

		let total = files.len();
		if let Some(native) = files
			.iter()
			.map(gio::File::path)
			.collect::<Option<Vec<_>>>()
			&& let Some(path) = folder.path()
		{
			let refresh_source = source_browser
				.and_then(|browser| browser.upgrade())
				.filter(|browser| !Rc::ptr_eq(browser, self))
				.map(|browser| Rc::downgrade(&browser));
			self.submit_with_result(
				kairo_fs::Job::Transfer {
					sources: native,
					folder: path,
					moving,
				},
				total,
				if moving { "Moving" } else { "Copying" },
				move |_| {
					if moving
						&& let Some(browser) = refresh_source.and_then(|browser| browser.upgrade())
						&& browser.loading.borrow().is_none()
					{
						browser.refresh();
					}
				},
			);
		} else {
			self.submit_device_copy(files, folder);
		}
		true
	}
}

pub(super) fn mtp_root(folder: &gio::File) -> bool {
	folder.has_uri_scheme("mtp") && folder.parent().is_none()
}

pub(super) fn supports_drop(folder: &gio::File) -> bool {
	!["trash", "recent", "computer", "network", "http", "https"]
		.iter()
		.any(|scheme| folder.has_uri_scheme(scheme))
}

fn with_active_drag<R>(drop: &gdk::Drop, inspect: impl FnOnce(&ActiveDrag) -> R) -> Option<R> {
	let drag = drop.drag()?;
	FILE_DRAG.with(|slot| {
		let slot = slot.borrow();
		let active = slot.as_ref()?;
		(active.drag.upgrade().as_ref() == Some(&drag)).then(|| inspect(active))
	})
}

impl ActiveDrag {
	fn should_move_to(&self, folder: &gio::File, current_modifiers: gdk::ModifierType) -> bool {
		let modifiers = self.modifiers | current_modifiers;
		if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
			return false;
		}
		if modifiers.contains(gdk::ModifierType::SHIFT_MASK) {
			return true;
		}
		let mut cache = self.destination_device.borrow_mut();
		if let Some((cached_folder, same_device)) = cache.as_ref()
			&& cached_folder.equal(folder)
		{
			return *same_device;
		}
		let same_device = self.source_device.is_some_and(|source| {
			folder
				.path()
				.and_then(|path| fs::metadata(path).ok())
				.is_some_and(|metadata| metadata.dev() == source)
		});
		*cache = Some((folder.clone(), same_device));
		same_device
	}
}

fn drop_action(drop: &gdk::Drop, destination: &Destination) -> gdk::DragAction {
	let moving = match destination {
		Destination::Folder(folder) if !supports_drop(folder) => return gdk::DragAction::empty(),
		Destination::Folder(folder)
			if folder.is_native() && drop.actions().contains(gdk::DragAction::MOVE) =>
		{
			with_active_drag(drop, |active| {
				active.should_move_to(folder, drop.device().modifier_state())
			})
			.unwrap_or(false)
		}
		Destination::Bookmark => false,
		_ => false,
	};
	if moving {
		gdk::DragAction::MOVE
	} else {
		drop.actions() & gdk::DragAction::COPY
	}
}
