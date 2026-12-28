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
	BookmarkRow(gio::File),
}

pub(super) struct SidebarTarget {
	row: glib::WeakRef<gtk::Widget>,
	destination: Destination,
}

struct ActiveDrag {
	drag: glib::WeakRef<gdk::Drag>,
	browser: Weak<Browser>,
	modifiers: gdk::ModifierType,
	can_bookmark: bool,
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
		let can_bookmark = Rc::new(Cell::new(false));
		let prepare_bookmark = can_bookmark.clone();
		source.connect_prepare(move |source, x, y| {
			let browser = prepare_browser.upgrade()?;
			let widget = prepare_widget.upgrade()?;
			if browser.loading.borrow().is_some() {
				return None;
			}
			let HitTarget::Item(position) = prepare_items.hit_test(&widget, x, y) else {
				return None;
			};
			let entries = if browser.selection.is_selected(position) {
				browser.selected_entries()
			} else {
				vec![browser.entry_at(position)?]
			};
			prepare_bookmark.set(
				entries
					.iter()
					.any(|(file, info)| file.is_native() && (views::is_directory(info) || info.is_symlink())),
			);
			let files: Vec<_> = entries.into_iter().map(|(file, _)| file).collect();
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
					can_bookmark: can_bookmark.get(),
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
		self.install_drop(widget, false, move |_, x, y| {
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

	pub(super) fn register_sidebar_bookmark_row(
		&self,
		row: &impl IsA<gtk::Widget>,
		folder: gio::File,
	) {
		self.register_sidebar_target(row, Destination::BookmarkRow(folder));
	}

	pub(super) fn register_sidebar_bookmark_area(&self, row: &impl IsA<gtk::Widget>) {
		self.register_sidebar_target(row, Destination::Bookmark);
	}

	fn register_sidebar_target(&self, row: &impl IsA<gtk::Widget>, destination: Destination) {
		let mut targets = self.shared.sidebar_targets.borrow_mut();
		targets.retain(|target| target.row.upgrade().is_some());
		targets.push(SidebarTarget {
			row: row.upcast_ref::<gtk::Widget>().downgrade(),
			destination,
		});
	}

	pub(super) fn install_sidebar_drop(self: &Rc<Self>, sidebar: &gtk::Box) {
		let motion = gtk::DropControllerMotion::new();
		let bookmark_drop = self.shared.bookmark_drop.downgrade();
		motion.connect_leave(move |_| {
			if let Some(zone) = bookmark_drop.upgrade() {
				zone.set_visible(false);
			}
		});
		sidebar.add_controller(motion);

		let widget = sidebar.downgrade();
		let browser = Rc::downgrade(self);
		self.install_drop(sidebar, true, move |drop, x, y| {
			let sidebar = widget.upgrade()?;
			let browser = browser.upgrade()?;
			let can_bookmark = bookmark_drag(drop)
				&& browser.shared.saved.borrow().is_some()
				&& !browser.shared.saving.get();
			browser.shared.bookmark_drop.set_visible(can_bookmark);
			let point = gtk::graphene::Point::new(x as f32, y as f32);
			browser
				.shared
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
					.then(|| match &target.destination {
						Destination::BookmarkRow(folder) => {
							match with_active_drag(drop, |active| active.can_bookmark) {
								Some(true) => Destination::Bookmark,
								Some(false) => Destination::Folder(folder.clone()),
								None => target.destination.clone(),
							}
						}
						_ => target.destination.clone(),
					})
				})
				.or_else(|| can_bookmark.then_some(Destination::Bookmark))
		});
	}

	fn install_drop(
		self: &Rc<Self>,
		widget: &impl IsA<gtk::Widget>,
		sidebar: bool,
		destination: impl Fn(&gdk::Drop, f64, f64) -> Option<Destination> + 'static,
	) {
		let formats =
			gdk::ContentFormats::for_type(gdk::FileList::static_type()).union_deserialize_mime_types();
		let target = gtk::DropTargetAsync::new(
			Some(formats),
			gdk::DragAction::COPY | gdk::DragAction::MOVE | gdk::DragAction::LINK,
		);
		target.set_propagation_phase(gtk::PropagationPhase::Capture);
		let destination = Rc::new(destination);
		// The sidebar belongs to the window. A file canvas always belongs to
		// its destination pane, even while the source still has keyboard focus.
		let owner = Rc::downgrade(self);
		let receiver = move || {
			let pane = owner.upgrade()?;
			Some(if sidebar { pane.active_pane() } else { pane })
		};
		let motion_browser = receiver.clone();
		let motion_destination = destination.clone();
		let action = move |_: &gtk::DropTargetAsync, drop: &gdk::Drop, x, y| {
			let Some(_browser) = motion_browser() else {
				return gdk::DragAction::empty();
			};
			let Some(destination) = motion_destination(drop, x, y) else {
				return gdk::DragAction::empty();
			};

			drop_action(drop, &destination)
		};
		target.connect_drag_enter(action.clone());
		target.connect_drag_motion(action);

		target.connect_drop(move |_, drop, x, y| {
			let Some(browser) = receiver() else {
				return false;
			};
			let Some(destination) = destination(drop, x, y) else {
				return false;
			};
			let action = drop_action(drop, &destination);
			if action.is_empty() {
				return false;
			}
			browser.shared.bookmark_drop.set_visible(false);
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
							Destination::Bookmark | Destination::BookmarkRow(_) => {
								let folders = bookmark_folders(&files).await;
								match folders {
									Ok(folders) if !folders.is_empty() => {
										browser.add_bookmarks(folders);
										drop.finish(action);
										return;
									}
									Ok(_) => {
										if let Destination::BookmarkRow(folder) = destination {
											// External file drags offer MIME types, so the target can
											// only distinguish files from folders after reading them.
											if action == gdk::DragAction::COPY {
												browser.accept_file_drop(files, folder, false, None)
											} else {
												false
											}
										} else {
											browser.toast("Drop a local folder to add it to Bookmarks.");
											false
										}
									}
									Err(error) => {
										browser.toast(&format!("Could not check the dropped folder · {error}"));
										false
									}
								}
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

		if source_browser
			.as_ref()
			.is_some_and(|source| source.ptr_eq(&self.peer.borrow()))
		{
			self.make_active();
			if let Some(scroll) = self
				.view
				.visible_child()
				.and_downcast::<gtk::ScrolledWindow>()
				&& let Some(view) = scroll.child()
			{
				view.grab_focus();
			}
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
					if moving && let Some(browser) = refresh_source.and_then(|browser| browser.upgrade()) {
						browser.refresh_after_change();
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
	![
		"kairo", "trash", "recent", "computer", "network", "http", "https",
	]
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

async fn bookmark_folders(files: &[gio::File]) -> Result<Vec<gio::File>, glib::Error> {
	let mut folders = Vec::new();
	for file in files.iter().filter(|file| file.is_native()) {
		let info = file
			.query_info_future(
				"standard::type",
				gio::FileQueryInfoFlags::NONE,
				glib::Priority::DEFAULT,
			)
			.await?;
		if info.file_type() == gio::FileType::Directory {
			folders.push(file.clone());
		}
	}
	Ok(folders)
}

fn bookmark_drag(drop: &gdk::Drop) -> bool {
	with_active_drag(drop, |active| active.can_bookmark).unwrap_or_else(|| {
		let formats = drop.formats();
		formats.contains_type(gdk::FileList::static_type())
			|| formats.contain_mime_type("text/uri-list")
	})
}

fn drop_action(drop: &gdk::Drop, destination: &Destination) -> gdk::DragAction {
	if matches!(
		destination,
		Destination::Bookmark | Destination::BookmarkRow(_)
	) {
		if !bookmark_drag(drop) {
			return gdk::DragAction::empty();
		}
		// A drag that passed over the file view may already have settled on MOVE
		// (the same-device default), which leaves COPY unavailable. Bookmarking
		// never touches the files themselves, so accept MOVE for our own drags.
		// External sources keep COPY or LINK so they never delete what was dropped.
		let actions = drop.actions();
		let internal = with_active_drag(drop, |_| ()).is_some();
		return if actions.contains(gdk::DragAction::COPY) {
			gdk::DragAction::COPY
		} else if internal && actions.contains(gdk::DragAction::MOVE) {
			gdk::DragAction::MOVE
		} else {
			actions & gdk::DragAction::LINK
		};
	}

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
		_ => false,
	};
	if moving {
		gdk::DragAction::MOVE
	} else {
		drop.actions() & gdk::DragAction::COPY
	}
}
