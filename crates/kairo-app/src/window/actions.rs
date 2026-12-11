use std::{
	cell::Cell,
	path::{Path, PathBuf},
	rc::Rc,
	sync::{Arc, atomic::Ordering},
	time::Duration,
};

use adw::prelude::*;
use gtk::{glib, glib::clone};
use kairo_fs::{ArchiveFormat, Job, Progress};

#[cfg(feature = "hatchzip")]
use super::hatchzip;
use super::{Browser, desktop, open_with, properties, share, sudo};
use crate::views;

pub(super) fn menu() -> gio::Menu {
	let menu = gio::Menu::new();
	for section in [
		&[
			("New Folder", "new-folder"),
			("New File", "new-file"),
			("Rename…", "rename"),
		][..],
		&[("Undo", "undo")],
		&[
			("Gather Selected", "gather"),
			("Copy Gathered Here", "place-gathered"),
			("Clear Gather", "clear-gathered"),
		],
		&[
			("Cut", "cut"),
			("Copy", "copy"),
			("Paste", "paste"),
			("Duplicate", "duplicate"),
		],
		&[
			("Copy to Folder…", "copy-to"),
			("Move to Folder…", "move-to"),
			("Move to Trash…", "trash"),
		],
		&[
			("Open Terminal Here", "open-terminal"),
			("Bookmark This Folder", "bookmark"),
			("Show Hidden Files", "hidden"),
			#[cfg(feature = "hatchzip")]
			("Use HatchZip for Large Archives", "hatchzip-large"),
			("Refresh", "refresh"),
			("Properties", "properties"),
		],
	] {
		let items = gio::Menu::new();
		for (label, action) in section {
			items.append(Some(label), Some(&format!("win.{action}")));
		}
		menu.append_section(None, &items);
	}
	menu
}

enum FileWork {
	Local(Job),
	Undo(Vec<kairo_fs::UndoChange>),
	DeviceCopy {
		sources: Vec<gio::File>,
		folder: gio::File,
	},
}

impl Browser {
	pub(super) fn install_actions(
		self: &Rc<Self>,
		app: &adw::Application,
		window: &adw::ApplicationWindow,
		show_hidden: Rc<Cell<bool>>,
		filter: &gtk::CustomFilter,
	) {
		let visit = gio::SimpleAction::new("visit", Some(glib::VariantTy::STRING));
		visit.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, parameter| {
				if let Some(uri) = parameter.and_then(glib::Variant::str) {
					browser.navigate(gio::File::for_uri(uri), None);
				}
			}
		));
		window.add_action(&visit);

		let open_location = gio::SimpleAction::new("open-location-file", Some(glib::VariantTy::STRING));
		open_location.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, parameter| {
				if let Some(uri) = parameter.and_then(glib::Variant::str) {
					browser.open_location_file(gio::File::for_uri(uri));
				}
			}
		));
		window.add_action(&open_location);

		let hidden = gio::SimpleAction::new_stateful("hidden", None, &false.to_variant());
		hidden.connect_change_state(clone!(
			#[weak]
			filter,
			move |action, state| {
				if let Some(state) = state.and_then(glib::Variant::get::<bool>) {
					show_hidden.set(state);
					action.set_state(&state.to_variant());
					filter.changed(gtk::FilterChange::Different);
				}
			}
		));
		window.add_action(&hidden);

		#[cfg(feature = "hatchzip")]
		{
			let hatchzip_large =
				gio::SimpleAction::new_stateful("hatchzip-large", None, &false.to_variant());
			hatchzip_large.connect_change_state(clone!(
				#[weak(rename_to = browser)]
				self,
				move |action, state| {
					if let Some(state) = state.and_then(glib::Variant::get::<bool>) {
						browser.prefer_hatchzip.set(state);
						action.set_state(&state.to_variant());
					}
				}
			));
			window.add_action(&hatchzip_large);
		}

		let view_mode = gio::SimpleAction::new_stateful(
			"view-mode",
			Some(glib::VariantTy::STRING),
			&"grid".to_variant(),
		);
		view_mode.connect_change_state(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, state| {
				if let Some(mode) = state.and_then(glib::Variant::str) {
					browser.set_view_mode(mode);
				}
			}
		));
		window.add_action(&view_mode);

		let sort_by = gio::SimpleAction::new_stateful(
			"sort-by",
			Some(glib::VariantTy::STRING),
			&"name".to_variant(),
		);
		sort_by.connect_change_state(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, state| {
				if let Some(field) = state.and_then(glib::Variant::str) {
					let idx = match field {
						"size" => 1,
						"type" => 2,
						"modified" => 3,
						_ => 0,
					};
					if browser.sort.selected() != idx {
						browser.sort.set_selected(idx);
					}
				}
			}
		));
		window.add_action(&sort_by);

		let sort_desc = gio::SimpleAction::new_stateful("sort-descending", None, &false.to_variant());
		sort_desc.connect_change_state(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, state| {
				if let Some(active) = state.and_then(glib::Variant::get::<bool>)
					&& browser.descending.is_active() != active
				{
					browser.descending.set_active(active);
				}
			}
		));
		window.add_action(&sort_desc);

		let open_with_app = gio::SimpleAction::new("open-with-app", Some(glib::VariantTy::STRING));
		open_with_app.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, parameter| {
				let Some(app_id) = parameter.and_then(glib::Variant::str) else {
					return;
				};
				let Some((file, _)) = browser.selected_entries().into_iter().next() else {
					return;
				};
				if let Some(app_info) = open_with::find_app_by_id(app_id) {
					open_with::launch_with_app(&browser, file, app_info);
				} else {
					browser.toast("The selected application could not be found.");
				}
			}
		));
		window.add_action(&open_with_app);

		let compress = gio::SimpleAction::new("compress", Some(glib::VariantTy::STRING));
		compress.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, parameter| {
				if let Some(key) = parameter.and_then(glib::Variant::str)
					&& let Some(format) = ArchiveFormat::from_key(key)
				{
					browser.compress_selected(format);
				}
			}
		));
		window.add_action(&compress);

		for (name, handler) in [
			(
				"back",
				(|browser: &Rc<Browser>| browser.step(-1)) as fn(&Rc<Browser>),
			),
			("forward", |browser| browser.step(1)),
			("up", |browser| {
				if let Some(parent) = browser.current().and_then(|folder| folder.parent()) {
					browser.navigate(parent, None);
				}
			}),
			("refresh", |browser| browser.refresh()),
			("undo", |browser| browser.undo_last()),
			("home", |browser| {
				browser.navigate(gio::File::for_path(glib::home_dir()), None)
			}),
			("new-window", |browser| {
				if let Some(app) = browser.app.upgrade() {
					let folder = browser
						.current()
						.unwrap_or_else(|| gio::File::for_path(glib::home_dir()));
					super::open_new(&app, folder);
				}
			}),
			("close-window", |browser| {
				if let Some(window) = browser.window.upgrade() {
					window.close();
				}
			}),
			("new-folder", |browser| browser.prompt_name(true, false)),
			("new-file", |browser| browser.prompt_name(false, false)),
			("rename", |browser| browser.prompt_name(false, true)),
			("copy-to", |browser| browser.transfer(false)),
			("move-to", |browser| browser.transfer(true)),
			("trash", |browser| browser.trash()),
			("delete-permanently", |browser| browser.delete_permanently()),
			("bookmark", |browser| {
				if let Some(folder) = browser.current() {
					browser.change_bookmark(folder, true);
				}
			}),
			("pin-bookmark", |browser| browser.toggle_selected_bookmark()),
			("cancel", |browser| {
				if let Some(cancel) = browser.operation.borrow().as_ref() {
					cancel.cancel();
				}
			}),
			("location", |browser| browser.location()),
			("open", |browser| browser.open_selected()),
			("open-new-window", |browser| browser.open_new_window()),
			("open-with", |browser| browser.open_with_dialog()),
			("open-terminal", |browser| browser.open_terminal_here()),
			("cut", |browser| browser.clipboard_copy(true)),
			("copy", |browser| browser.clipboard_copy(false)),
			("paste", |browser| browser.paste(None)),
			("paste-into", |browser| browser.paste_into_selected()),
			("duplicate", |browser| browser.duplicate_selected()),
			("copy-path", |browser| browser.copy_paths()),
			("select-all", |browser| {
				browser.selection.select_all();
			}),
			("extract-here", |browser| browser.extract_here()),
			("extract-subfolder", |browser| browser.extract_subfolder()),
			("extract-to", |browser| browser.extract_to_prompt()),
			#[cfg(feature = "hatchzip")]
			("hatchzip-extract", |browser| browser.hatchzip_extract()),
			#[cfg(feature = "hatchzip")]
			("hatchzip-restore", |browser| browser.hatchzip_restore()),
			("compress-prompt", |browser| browser.compress_prompt()),
			("share", |browser| browser.share_selected()),
			("properties", |browser| browser.show_properties()),
			("context-menu", |browser| {
				browser.show_keyboard_context_menu()
			}),
			("lock-admin", |browser| browser.lock_admin()),
		] {
			let action = gio::SimpleAction::new(name, None);
			action.connect_activate(clone!(
				#[weak(rename_to = browser)]
				self,
				move |_, _| handler(&browser)
			));
			window.add_action(&action);
		}

		let view = gio::SimpleAction::new("view", None);
		view.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, _| {
				let details = browser.view.visible_child_name().as_deref() == Some("details");
				browser.set_view_mode(if details { "grid" } else { "details" });
			}
		));
		window.add_action(&view);

		let find = gio::SimpleAction::new("find", None);
		find.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, _| browser.search.set_search_mode(true)
		));
		window.add_action(&find);

		for (action, keys) in [
			("win.back", &["<Alt>Left"][..]),
			("win.forward", &["<Alt>Right"]),
			("win.up", &["<Alt>Up"]),
			("win.home", &["<Alt>Home"]),
			("win.new-window", &["<Ctrl>n"]),
			("win.close-window", &["<Ctrl>w"]),
			("win.refresh", &["F5", "<Ctrl>r"]),
			("win.new-folder", &["<Ctrl><Shift>n"]),
			("win.bookmark", &["<Ctrl>d"]),
			("win.hidden", &["<Ctrl>h"]),
			("win.find", &["<Ctrl>f"]),
			("win.location", &["<Ctrl>l"]),
			("win.open-terminal", &["<Ctrl><Alt>t"]),
		] {
			app.set_accels_for_action(action, keys);
		}

		let view_shortcuts = gtk::ShortcutController::new();
		view_shortcuts.set_scope(gtk::ShortcutScope::Local);
		for (trigger, action) in [
			("<Ctrl>x", "win.cut"),
			("<Ctrl>c", "win.copy"),
			("<Ctrl>v", "win.paste"),
			("<Ctrl>z", "win.undo"),
			("<Ctrl><Shift>c", "win.copy-path"),
			("<Ctrl><Shift>d", "win.duplicate"),
			("<Ctrl>a", "win.select-all"),
			("F2", "win.rename"),
			("Delete", "win.trash"),
			("<Shift>Delete", "win.delete-permanently"),
			("<Alt>Return", "win.properties"),
			("<Alt>KP_Enter", "win.properties"),
			("Menu", "win.context-menu"),
			("<Shift>F10", "win.context-menu"),
		] {
			if let Some(trigger) = gtk::ShortcutTrigger::parse_string(trigger) {
				view_shortcuts.add_shortcut(gtk::Shortcut::new(
					Some(trigger),
					Some(gtk::CallbackAction::new(move |widget, _| {
						let Some(window) = widget.downcast_ref::<adw::ApplicationWindow>() else {
							return glib::Propagation::Proceed;
						};
						if window.visible_dialog().is_some()
							|| gtk::prelude::RootExt::focus(window)
								.is_some_and(|focus| focus.is::<gtk::Editable>() || focus.is::<gtk::TextView>())
						{
							return glib::Propagation::Proceed;
						}
						widget.activate_action(action, None).is_ok().into()
					})),
				));
			}
		}
		window.add_controller(view_shortcuts);
	}

	pub(super) fn set_view_mode(&self, mode: &str) {
		let (page, icon, label) = if mode == "details" {
			("details", "view-grid-symbolic", "Switch to grid")
		} else {
			("grid", "view-list-symbolic", "Switch to details")
		};
		self.view.set_visible_child_name(page);
		self.toggle_view.set_icon_name(icon);
		self.toggle_view.set_tooltip_text(Some(label));
		self
			.toggle_view
			.update_property(&[gtk::accessible::Property::Label(label)]);
		if let Some(action) = self
			.window
			.upgrade()
			.and_then(|window| window.lookup_action("view-mode"))
			.and_downcast::<gio::SimpleAction>()
		{
			action.set_state(&page.to_variant());
		}
	}

	fn step(self: &Rc<Self>, offset: isize) {
		let target = self.history.borrow().neighbor(offset);
		if let Some((index, folder)) = target {
			self.navigate(folder, Some(index));
		}
	}

	pub(super) fn refresh(self: &Rc<Self>) {
		if let Some(folder) = self.current() {
			self.navigate(folder, None);
		}
	}

	fn location(self: &Rc<Self>) {
		let initial = self
			.current()
			.map(|folder| folder.parse_name())
			.unwrap_or_default();
		self.ask_text(
			"Open Location",
			"Folder path",
			"Open",
			&initial,
			|browser, value| {
				if value.starts_with('/') || value.starts_with("~/") || value.contains("://") {
					browser.navigate(desktop::location_file(value), None);
				} else {
					browser.toast("Enter an absolute folder path or URI.");
				}
			},
		);
	}

	fn selected_paths(&self) -> Vec<PathBuf> {
		self
			.selected_entries()
			.into_iter()
			.filter_map(|(file, _)| file.path())
			.collect()
	}

	fn open_selected(self: &Rc<Self>) {
		let selected = self.selected_entries();
		if selected.len() == 1 {
			let (file, info) = selected.into_iter().next().unwrap();
			self.open_entry(file, info);
			return;
		}
		for (file, info) in selected {
			if !views::is_directory(&info) {
				self.open_entry(file, info);
			}
		}
	}

	fn open_new_window(&self) {
		let Some(app) = self.app.upgrade() else {
			return;
		};
		let Some((file, info)) = self.selected_entries().into_iter().next() else {
			return;
		};
		if views::is_directory(&info) {
			super::open_new(&app, file);
		}
	}

	fn open_with_dialog(self: &Rc<Self>) {
		let Some((file, info)) = self.selected_entries().into_iter().next() else {
			return;
		};
		if !views::is_directory(&info) {
			open_with::show_open_with_dialog(self, file, info);
		}
	}

	fn open_terminal_here(&self) {
		let selected = self.selected_entries();
		let dir = if selected.len() == 1 && views::is_directory(&selected[0].1) {
			selected[0].0.path()
		} else {
			self.current().and_then(|folder| folder.path())
		};
		let Some(dir) = dir else {
			self.toast("Open Terminal Here is available for local folders only.");
			return;
		};
		if let Err(error) = desktop::open_terminal(&dir) {
			self.toast(&format!("Could not open terminal · {error}"));
		}
	}

	fn clipboard_copy(&self, moving: bool) {
		let files: Vec<_> = self
			.selected_entries()
			.into_iter()
			.map(|(file, _)| file)
			.collect();
		if files.is_empty() {
			return;
		}
		desktop::set_clipboard_files(files, moving);
		self.update();
	}

	fn paste(self: &Rc<Self>, target_folder: Option<gio::File>) {
		let Some(folder) = target_folder.or_else(|| self.current()) else {
			return;
		};
		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				let Some(payload) = desktop::read_clipboard_files().await else {
					browser.toast("Clipboard has no files to paste.");
					return;
				};
				if super::drag_drop::mtp_root(&folder) {
					browser.toast("Open the phone’s storage folder before pasting files.");
					return;
				}
				let total = payload.files.len();
				let local_sources = payload
					.files
					.iter()
					.map(gio::File::path)
					.collect::<Option<Vec<_>>>();
				let (Some(sources), Some(path)) = (local_sources, folder.path()) else {
					if payload.moving {
						browser.toast("Cut and paste requires local folders. Use Copy for this device.");
					} else {
						browser.submit_device_copy(payload.files, folder);
					}
					return;
				};
				let same_parent = payload
					.files
					.iter()
					.all(|file| file.parent().is_some_and(|parent| parent.equal(&folder)));
				if same_parent {
					if payload.moving {
						browser.toast("Selected item(s) are already in this folder.");
					} else {
						browser.submit(
							Job::Duplicate {
								sources,
								folder: path,
							},
							total,
							"Duplicating",
						);
					}
					return;
				}
				let cut_files = payload.moving.then_some(payload.files);
				browser.submit_with_result(
					Job::Transfer {
						sources,
						folder: path,
						moving: payload.moving,
					},
					total,
					if payload.moving { "Moving" } else { "Copying" },
					move |success| {
						if success && let Some(files) = cut_files {
							desktop::clear_cut_clipboard(&files);
						}
					},
				);
			}
		));
	}

	fn paste_into_selected(self: &Rc<Self>) {
		let Some((file, info)) = self.selected_entries().into_iter().next() else {
			return;
		};
		if views::is_directory(&info) {
			self.paste(Some(file));
		}
	}

	fn duplicate_selected(self: &Rc<Self>) {
		let Some(folder) = self.current().and_then(|f| f.path()) else {
			return;
		};
		let sources = self.selected_paths();
		if sources.is_empty() {
			return;
		}
		let total = sources.len();
		browser_submit_duplicate(self, sources, folder, total);
	}

	fn copy_paths(&self) {
		let paths = self.selected_paths();
		let text = if !paths.is_empty() {
			paths
				.iter()
				.map(|p| p.display().to_string())
				.collect::<Vec<_>>()
				.join("\n")
		} else if let Some(current) = self.current().and_then(|f| f.path()) {
			current.display().to_string()
		} else {
			return;
		};
		desktop::set_text_clipboard(&text);
	}

	fn toggle_selected_bookmark(self: &Rc<Self>) {
		let selected = self.selected_entries();
		let target = if selected.len() == 1 && views::is_directory(&selected[0].1) {
			Some(selected[0].0.clone())
		} else {
			self.current()
		};
		let Some(folder) = target else {
			return;
		};
		let add = !self.is_bookmarked(&folder);
		self.change_bookmark(folder, add);
	}

	fn extract_here(self: &Rc<Self>) {
		let Some(dest) = self.current().and_then(|f| f.path()) else {
			return;
		};
		let archives = self.selected_paths();
		if archives.is_empty() {
			return;
		}
		let total = archives.len();
		if total == 1 {
			self.submit(
				Job::Extract {
					archive: archives.into_iter().next().unwrap(),
					destination: dest,
					create_subfolder: false,
				},
				1,
				"Extracting",
			);
		} else {
			self.submit(
				Job::ExtractAll {
					archives,
					destination: dest,
				},
				total,
				"Extracting",
			);
		}
	}

	fn extract_subfolder(self: &Rc<Self>) {
		let Some(folder) = self.current().and_then(|f| f.path()) else {
			return;
		};
		let Some((file, info)) = self.selected_entries().into_iter().next() else {
			return;
		};
		let Some(archive) = file.path() else {
			return;
		};
		#[cfg(feature = "hatchzip")]
		if self.prefer_hatchzip.get()
			&& info.size().max(0) as u64 >= kairo_fs::HATCHZIP_LARGE_THRESHOLD
			&& kairo_fs::is_hatchzip_archive(info.name().as_ref())
		{
			hatchzip::show_hatchzip_dialog(self, archive);
			return;
		}
		let stem = kairo_fs::archive_stem(&info.display_name());
		let destination = folder.join(stem);
		self.submit(
			Job::Extract {
				archive,
				destination,
				create_subfolder: true,
			},
			1,
			"Extracting",
		);
	}

	fn extract_to_prompt(self: &Rc<Self>) {
		let Some(folder) = self.current().and_then(|f| f.path()) else {
			return;
		};
		let selected = self.selected_entries();
		#[cfg(feature = "hatchzip")]
		if self.prefer_hatchzip.get()
			&& selected.len() == 1
			&& selected[0].1.size().max(0) as u64 >= kairo_fs::HATCHZIP_LARGE_THRESHOLD
			&& kairo_fs::is_hatchzip_archive(selected[0].1.name().as_ref())
			&& let Some(archive) = selected[0].0.path()
		{
			hatchzip::show_hatchzip_dialog(self, archive);
			return;
		}
		let archives: Vec<PathBuf> = selected
			.iter()
			.filter_map(|(file, _)| file.path())
			.collect();
		if archives.is_empty() {
			return;
		}
		let initial = if selected.len() == 1 {
			let stem = kairo_fs::archive_stem(&selected[0].1.display_name());
			folder.join(stem).display().to_string()
		} else {
			folder.display().to_string()
		};
		self.ask_text(
			"Extract To",
			"Destination folder path",
			"Extract",
			&initial,
			move |browser, value| {
				if !value.starts_with('/') && !value.starts_with("~/") {
					browser.toast("Enter an absolute destination folder path.");
					return;
				}
				let Some(destination) = desktop::location_file(value).path() else {
					return;
				};
				if archives.len() == 1 {
					let create_subfolder = !destination.exists();
					browser.submit(
						Job::Extract {
							archive: archives.into_iter().next().unwrap(),
							destination,
							create_subfolder,
						},
						1,
						"Extracting",
					);
				} else {
					let total = archives.len();
					browser.submit(
						Job::ExtractAll {
							archives,
							destination,
						},
						total,
						"Extracting",
					);
				}
			},
		);
	}

	#[cfg(feature = "hatchzip")]
	fn hatchzip_extract(self: &Rc<Self>) {
		let Some((file, info)) = self.selected_entries().into_iter().next() else {
			return;
		};
		if crate::views::is_directory(&info) || !kairo_fs::is_hatchzip_archive(info.name().as_ref()) {
			return;
		}
		let Some(archive) = file.path() else {
			self.toast("HatchZip supports local files only.");
			return;
		};
		hatchzip::show_hatchzip_dialog(self, archive);
	}

	#[cfg(feature = "hatchzip")]
	fn hatchzip_restore(self: &Rc<Self>) {
		let Some((file, _)) = self.selected_entries().into_iter().next() else {
			return;
		};
		let Some(archive) = file.path() else {
			return;
		};
		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				match gio::spawn_blocking(move || kairo_fs::hatchzip_restore(&archive)).await {
					Ok(Ok(msg)) => {
						browser.toast(&msg);
						browser.refresh();
					}
					Ok(Err(err)) => browser.toast(&format!("Restore failed · {err}")),
					Err(_) => browser.toast("Restore task stopped unexpectedly."),
				}
			}
		));
	}

	pub(super) fn compress_selected(self: &Rc<Self>, format: ArchiveFormat) {
		let Some(folder) = self.current().and_then(|f| f.path()) else {
			return;
		};
		let selected = self.selected_entries();
		let sources: Vec<PathBuf> = selected
			.iter()
			.filter_map(|(file, _)| file.path())
			.collect();
		if sources.is_empty() {
			return;
		}
		let stem = default_archive_stem(&selected, self.current().as_ref());
		let archive = match kairo_fs::unique_archive_path(&folder, &stem, format) {
			Ok(archive) => archive,
			Err(error) => {
				self.toast(&format!("Could not choose an archive name · {error}"));
				return;
			}
		};
		self.submit(
			Job::Compress {
				sources,
				archive,
				format,
			},
			1,
			"Compressing",
		);
	}

	fn compress_prompt(self: &Rc<Self>) {
		let Some(window) = self.window.upgrade() else {
			return;
		};
		let Some(folder) = self.current().and_then(|f| f.path()) else {
			return;
		};
		let selected = self.selected_entries();
		let sources: Vec<PathBuf> = selected
			.iter()
			.filter_map(|(file, _)| file.path())
			.collect();
		if sources.is_empty() {
			return;
		}
		let initial = default_archive_stem(&selected, self.current().as_ref());

		let dialog = adw::AlertDialog::builder()
			.heading("Compress Selection")
			.build();
		let container = gtk::Box::new(gtk::Orientation::Vertical, 10);
		let entry = gtk::Entry::builder()
			.text(&initial)
			.placeholder_text("Archive name")
			.build();
		entry.update_property(&[gtk::accessible::Property::Label("Archive name")]);
		let labels: Vec<&str> = ArchiveFormat::ALL.iter().map(|f| f.label()).collect();
		let format_dropdown = gtk::DropDown::from_strings(&labels);
		format_dropdown.update_property(&[gtk::accessible::Property::Label("Archive format")]);
		container.append(&entry);
		container.append(&format_dropdown);
		dialog.set_extra_child(Some(&container));
		dialog.add_responses(&[("cancel", "Cancel"), ("compress", "Compress")]);
		dialog.set_response_appearance("compress", adw::ResponseAppearance::Suggested);
		dialog.set_close_response("cancel");
		dialog.set_default_response(Some("compress"));
		dialog.set_response_enabled("compress", !initial.is_empty());
		dialog.set_focus(Some(&entry));

		entry.connect_changed(clone!(
			#[weak]
			dialog,
			move |entry| {
				let text = entry.text();
				dialog.set_response_enabled("compress", !text.trim().is_empty() && !text.contains('/'));
			}
		));
		entry.connect_activate(clone!(
			#[weak]
			dialog,
			move |_| {
				if let Some(button) = dialog
					.default_widget()
					.filter(|button| button.is_sensitive())
				{
					button.activate();
				}
			}
		));

		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				if dialog.choose_future(Some(&window)).await == "compress" {
					let name = entry.text().trim().to_owned();
					let idx = format_dropdown.selected() as usize;
					let format = ArchiveFormat::ALL
						.get(idx)
						.copied()
						.unwrap_or(ArchiveFormat::Zip);
					let archive = folder.join(format!("{name}.{}", format.extension()));
					browser.submit(
						Job::Compress {
							sources,
							archive,
							format,
						},
						1,
						"Compressing",
					);
				}
			}
		));
	}

	fn share_selected(self: &Rc<Self>) {
		let paths = self.selected_paths();
		share::show_share_dialog(self, paths);
	}

	fn show_properties(self: &Rc<Self>) {
		let files: Vec<gio::File> = self
			.selected_entries()
			.into_iter()
			.map(|(file, _)| file)
			.collect();
		properties::show_properties(self, files, self.current());
	}

	fn prompt_name(self: &Rc<Self>, directory: bool, rename: bool) {
		if rename {
			let Some(source) = self.selected_paths().into_iter().next() else {
				return;
			};
			let initial = glib::filename_display_basename(&source);
			self.ask_text(
				"Rename",
				"New name",
				"Rename",
				&initial,
				move |browser, name| {
					if name == glib::filename_display_basename(&source) {
						return;
					}

					browser.submit(
						Job::Rename {
							source,
							name: name.to_owned(),
						},
						1,
						"Renaming",
					);
				},
			);
		} else {
			let Some(folder) = self.current().and_then(|file| file.path()) else {
				return;
			};
			let (heading, label) = if directory {
				("New Folder", "Folder name")
			} else {
				("New File", "File name")
			};
			self.ask_text(heading, label, "Create", "", move |browser, name| {
				browser.submit(
					Job::Create {
						folder,
						name: name.to_owned(),
						directory,
					},
					1,
					"Creating",
				);
			});
		}
	}

	fn transfer(self: &Rc<Self>, moving: bool) {
		let sources = self.selected_paths();
		if sources.is_empty() {
			return;
		}
		let title = if moving {
			"Move to Folder"
		} else {
			"Copy to Folder"
		};
		let initial = self
			.current()
			.map(|folder| folder.parse_name())
			.unwrap_or_default();
		self.ask_text(
			title,
			"Destination folder path",
			if moving { "Move" } else { "Copy" },
			&initial,
			move |browser, value| {
				if !value.starts_with('/') && !value.starts_with("~/") {
					browser.toast("Enter an absolute destination folder path.");
					return;
				}
				let Some(folder) = desktop::location_file(value).path() else {
					return;
				};
				let total = sources.len();
				browser.submit(
					Job::Transfer {
						sources,
						folder,
						moving,
					},
					total,
					if moving { "Moving" } else { "Copying" },
				);
			},
		);
	}

	fn ask_text(
		self: &Rc<Self>,
		heading: &str,
		label: &str,
		affirmative: &str,
		initial: &str,
		handler: impl FnOnce(&Rc<Self>, &str) + 'static,
	) {
		let Some(window) = self.window.upgrade() else {
			return;
		};
		let dialog = adw::AlertDialog::builder().heading(heading).build();
		let entry = gtk::Entry::builder()
			.text(initial)
			.placeholder_text(label)
			.build();
		entry.update_property(&[gtk::accessible::Property::Label(label)]);
		dialog.set_extra_child(Some(&entry));
		dialog.add_responses(&[("cancel", "Cancel"), ("accept", affirmative)]);
		dialog.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
		dialog.set_close_response("cancel");
		dialog.set_default_response(Some("accept"));
		dialog.set_response_enabled("accept", !initial.is_empty());
		dialog.set_focus(Some(&entry));
		entry.connect_changed(clone!(
			#[weak]
			dialog,
			move |entry| dialog.set_response_enabled("accept", !entry.text().is_empty())
		));
		entry.connect_activate(clone!(
			#[weak]
			dialog,
			move |_| {
				if let Some(button) = dialog
					.default_widget()
					.filter(|button| button.is_sensitive())
				{
					button.activate();
				}
			}
		));

		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				if dialog.choose_future(Some(&window)).await == "accept" {
					handler(&browser, &entry.text());
				}
			}
		));
	}

	fn trash(self: &Rc<Self>) {
		let Some(window) = self.window.upgrade() else {
			return;
		};
		let sources = self.selected_paths();
		if sources.is_empty() {
			return;
		}
		let total = sources.len();
		let dialog = adw::AlertDialog::builder()
			.heading("Move to Trash?")
			.body(format!("Move {total} selected item(s) to Trash."))
			.build();
		dialog.add_responses(&[("cancel", "Cancel"), ("trash", "Move to Trash")]);
		dialog.set_close_response("cancel");
		dialog.set_response_appearance("trash", adw::ResponseAppearance::Destructive);

		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				if dialog.choose_future(Some(&window)).await == "trash" {
					browser.submit(Job::Trash(sources), total, "Moving to Trash");
				}
			}
		));
	}

	fn delete_permanently(self: &Rc<Self>) {
		let Some(window) = self.window.upgrade() else {
			return;
		};
		let sources = self.selected_paths();
		if sources.is_empty() {
			return;
		}
		let total = sources.len();
		let dialog = adw::AlertDialog::builder()
			.heading("Delete Permanently?")
			.body(format!(
				"Permanently delete {total} selected item(s)? This cannot be undone."
			))
			.build();
		dialog.add_responses(&[("cancel", "Cancel"), ("delete", "Delete Permanently")]);
		dialog.set_close_response("cancel");
		dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);

		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				if dialog.choose_future(Some(&window)).await == "delete" {
					browser.submit(Job::Delete(sources), total, "Deleting");
				}
			}
		));
	}

	pub(super) fn submit(self: &Rc<Self>, job: Job, total: usize, label: &'static str) {
		self.submit_with_result(job, total, label, |_| {});
	}

	pub(super) fn submit_with_result(
		self: &Rc<Self>,
		job: Job,
		total: usize,
		label: &'static str,
		on_result: impl FnOnce(bool) + 'static,
	) {
		self.submit_work(FileWork::Local(job), total, label, on_result);
	}

	pub(super) fn submit_device_copy(self: &Rc<Self>, sources: Vec<gio::File>, folder: gio::File) {
		let total = sources.len();
		self.submit_work(
			FileWork::DeviceCopy { sources, folder },
			total,
			"Copying",
			|_| {},
		);
	}

	fn undo_last(self: &Rc<Self>) {
		if self.operation.borrow().is_some() {
			return;
		}
		let changes = self.undo.borrow_mut().pop();
		if let Some(changes) = changes {
			let total = changes.len();
			self.submit_work(FileWork::Undo(changes), total, "Undoing", |_| {});
		}
	}

	fn submit_work(
		self: &Rc<Self>,
		work: FileWork,
		total: usize,
		label: &'static str,
		on_result: impl FnOnce(bool) + 'static,
	) {
		if self.operation.borrow().is_some() {
			self.toast("A file operation is already running.");
			on_result(false);
			return;
		}

		let cancel = gio::Cancellable::new();
		let progress = Arc::new(if matches!(work, FileWork::Local(_)) {
			Progress::with_undo()
		} else {
			Progress::default()
		});
		self.operation.replace(Some(cancel.clone()));
		self.progress.set_fraction(0.0);
		self.progress.set_text(Some(label));
		self.progress.set_visible(true);
		self.update();

		let timer = glib::timeout_add_local(
			Duration::from_millis(120),
			clone!(
				#[weak(rename_to = browser)]
				self,
				#[strong]
				progress,
				#[upgrade_or]
				glib::ControlFlow::Break,
				move || {
					let done = progress.completed.load(Ordering::Relaxed);
					let bytes = progress.bytes.load(Ordering::Relaxed);
					let total_bytes = progress.total_bytes.load(Ordering::Relaxed);
					let partial = if total_bytes > 0 {
						(bytes as f64 / total_bytes as f64).min(1.0)
					} else {
						0.0
					};
					browser
						.progress
						.set_fraction(((done as f64 + partial) / total as f64).min(1.0));
					browser
						.progress
						.set_text(Some(&format!("{label} · {done}/{total}")));
					glib::ControlFlow::Continue
				}
			),
		);

		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				let mut remaining_undo = None;
				let (mut outcome, local_job) = match work {
					FileWork::Local(job) => (
						kairo_fs::run(job.clone(), cancel.clone(), progress.clone()).await,
						Some(job),
					),
					FileWork::DeviceCopy { sources, folder } => (
						kairo_fs::copy_files(sources, folder, cancel.clone(), progress.clone()).await,
						None,
					),
					FileWork::Undo(changes) => {
						let (outcome, remaining) =
							kairo_fs::undo(changes, cancel.clone(), progress.clone()).await;
						remaining_undo = Some(remaining);
						(outcome, None)
					}
				};
				timer.remove();

				if outcome.permission_denied
					&& !cancel.is_cancelled()
					&& outcome.completed == 0
					&& let Some(job) = local_job
					&& let Some(session) = sudo::ensure_admin(
						&browser,
						"Enter your sudo password to complete this operation.",
					)
					.await
					&& !cancel.is_cancelled()
				{
					browser.progress.set_text(Some(label));
					browser.progress.set_fraction(0.5);
					outcome = session.run_job(job).await;
				}

				{
					let mut history = browser.undo.borrow_mut();
					if let Some(remaining) = remaining_undo {
						if !remaining.is_empty() {
							history.push(remaining);
						}
					} else if outcome.completed > 0 {
						let changes = progress.take_undo();
						if changes.len() as u64 != outcome.completed {
							history.clear();
						}
						if !changes.is_empty() {
							if history.len() >= 30 {
								history.remove(0);
							}
							history.push(changes);
						}
					}
				}

				browser.operation.take();
				browser.progress.set_visible(false);

				on_result(outcome.error.is_none());
				if let Some(error) = outcome.error {
					browser.toast(&format!(
						"{} of {total} completed · {error}",
						outcome.completed
					));
				}

				if browser.loading.borrow().is_none() && outcome.completed > 0 {
					browser.refresh();
				} else {
					browser.update();
				}
			}
		));
	}
}

fn browser_submit_duplicate(
	browser: &Rc<Browser>,
	sources: Vec<PathBuf>,
	folder: PathBuf,
	total: usize,
) {
	browser.submit(Job::Duplicate { sources, folder }, total, "Duplicating");
}

fn default_archive_stem(
	selected: &[(gio::File, gio::FileInfo)],
	current: Option<&gio::File>,
) -> String {
	if selected.len() == 1 {
		let name = selected[0].1.display_name().to_string();
		if views::is_directory(&selected[0].1) {
			return name;
		}
		if let Some(stem) = Path::new(&name).file_stem().and_then(|s| s.to_str())
			&& !stem.is_empty()
		{
			return stem.to_owned();
		}
		return name;
	}
	current
		.and_then(|folder| folder.basename())
		.map(|path| glib::filename_display_basename(path).to_string())
		.filter(|name| !name.is_empty())
		.unwrap_or_else(|| "Archive".to_owned())
}
