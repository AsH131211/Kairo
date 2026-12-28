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
use super::{Browser, desktop, open_with, properties, queue, share, sudo};
use crate::views;

pub(super) fn menu() -> gio::Menu {
	let menu = gio::Menu::new();
	for section in [
		&[
			("New Folder", "new-folder"),
			("New File", "new-file"),
			("Rename…", "rename"),
		][..],
		&[("Undo", "undo"), ("File Operations…", "queue")],
		&[
			("New Tab", "new-tab"),
			("Reopen Closed Tab", "reopen-tab"),
			("Move Tab to Other Pane", "move-tab"),
			("Split View", "split-view"),
			("Preferences…", "preferences"),
		],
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
			#[cfg(feature = "hatchzip")]
			("Interrupted Extractions…", "interrupted"),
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

enum ExtractMode {
	Here,
	Subfolder,
	Prompt,
}
pub(super) enum FileWork {
	Local(Job),
	Undo(Vec<kairo_fs::UndoChange>),
	EmptyTrash(Vec<gio::File>),
	RestoreTrash(Vec<gio::File>),
	DeviceCopy {
		sources: Vec<gio::File>,
		folder: gio::File,
	},
}

impl FileWork {
	fn tracks_undo(&self) -> bool {
		matches!(
			self,
			Self::Local(
				Job::Create { .. }
					| Job::Rename { .. }
					| Job::Transfer { .. }
					| Job::Duplicate { .. }
					| Job::Trash(_)
					| Job::Compress { .. }
			)
		)
	}
}
impl Browser {
	fn sync_toggle(&self, name: &str, state: bool) {
		if let Some(peer) = self.peer.borrow().upgrade()
			&& peer
				.actions
				.action_state(name)
				.and_then(|v| v.get::<bool>())
				!= Some(state)
		{
			peer.actions.change_action_state(name, &state.to_variant());
			return;
		}
		if name == "hidden" {
			self.save_preferences(|p| p.show_hidden = state)
		} else {
			self.save_preferences(|p| p.large = state)
		}
	}
	pub(super) fn install_actions(
		self: &Rc<Self>,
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
		self.actions.add_action(&visit);

		let remove_bookmark = gio::SimpleAction::new("remove-bookmark", Some(glib::VariantTy::STRING));
		remove_bookmark.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, parameter| {
				if let Some(uri) = parameter.and_then(glib::Variant::str) {
					browser.change_bookmark(gio::File::for_uri(uri), false);
				}
			}
		));
		self.actions.add_action(&remove_bookmark);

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
		self.actions.add_action(&open_location);

		let hidden = gio::SimpleAction::new_stateful("hidden", None, &show_hidden.get().to_variant());
		hidden.connect_change_state(clone!(
			#[weak(rename_to=browser)]
			self,
			#[weak]
			filter,
			move |action, state| {
				if let Some(state) = state.and_then(glib::Variant::get::<bool>) {
					show_hidden.set(state);
					action.set_state(&state.to_variant());
					filter.changed(gtk::FilterChange::Different);
					browser.sync_toggle("hidden", state);
					if browser.search_results.active() {
						browser.search_files(browser.search.text().trim(), state);
					}
				}
			}
		));
		self.actions.add_action(&hidden);

		#[cfg(feature = "hatchzip")]
		{
			let hatchzip_large = gio::SimpleAction::new_stateful(
				"hatchzip-large",
				None,
				&self.prefer_hatchzip.get().to_variant(),
			);
			hatchzip_large.connect_change_state(clone!(
				#[weak(rename_to = browser)]
				self,
				move |action, state| {
					if let Some(state) = state.and_then(glib::Variant::get::<bool>) {
						browser.prefer_hatchzip.set(state);
						action.set_state(&state.to_variant());
						browser.sync_toggle("hatchzip-large", state);
					}
				}
			));
			self.actions.add_action(&hatchzip_large);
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
		self.actions.add_action(&view_mode);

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
		self.actions.add_action(&sort_by);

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
		self.actions.add_action(&sort_desc);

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
		self.actions.add_action(&open_with_app);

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
		self.actions.add_action(&compress);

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
			("preferences", |browser| browser.show_preferences()),
			("zoom-in", |browser| browser.zoom_by(16.0)),
			("zoom-out", |browser| browser.zoom_by(-16.0)),
			("zoom-reset", |browser| {
				browser
					.zoom
					.set_value(f64::from(browser.preferences.get().icon_size));
			}),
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
			("queue", Browser::show_queue),
			("close-window", Browser::close_tab),
			("new-tab", |b| {
				if let Some(f) = b.current() {
					b.new_tab(f)
				}
			}),
			("open-tab", |b| {
				if let Some((f, _)) = b.selected_entries().first() {
					b.new_tab(f.clone())
				}
			}),
			("next-tab", Browser::cycle_tab),
			("reopen-tab", Browser::reopen_tab),
			("move-tab", Browser::move_tab),
			("restore-trash", Browser::restore_selected),
			("new-folder", |browser| browser.prompt_name(true, false)),
			("new-file", |browser| browser.prompt_name(false, false)),
			("rename", |browser| browser.prompt_name(false, true)),
			("copy-to", |browser| browser.transfer(false)),
			("move-to", |browser| browser.transfer(true)),
			("trash", |browser| browser.trash()),
			("empty-trash", |browser| browser.empty_trash()),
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
			("extract-here", |browser| {
				browser.extract_selection(ExtractMode::Here)
			}),
			("extract-subfolder", |browser| {
				browser.extract_selection(ExtractMode::Subfolder)
			}),
			("extract-to", |browser| {
				browser.extract_selection(ExtractMode::Prompt)
			}),
			#[cfg(feature = "hatchzip")]
			("hatchzip-extract", |browser| browser.hatchzip_extract()),
			#[cfg(feature = "hatchzip")]
			("interrupted", hatchzip::interrupted),
			#[cfg(feature = "hatchzip")]
			("verify-archive", hatchzip::verify),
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
			self.actions.add_action(&action);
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
		self.actions.add_action(&view);

		let find = gio::SimpleAction::new("find", None);
		find.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, _| {
				browser.search.grab_focus();
			}
		));
		self.actions.add_action(&find);
	}

	pub(super) fn install_shortcuts(app: &adw::Application, window: &adw::ApplicationWindow) {
		for (action, keys) in [
			("win.split-view", &["F3"][..]),
			("win.back", &["<Alt>Left"][..]),
			("win.forward", &["<Alt>Right"]),
			("win.up", &["<Alt>Up"]),
			("win.home", &["<Alt>Home"]),
			("win.new-window", &["<Ctrl>n"]),
			("win.new-tab", &["<Ctrl>t"]),
			("win.reopen-tab", &["<Ctrl><Shift>t"]),
			("win.next-tab", &["<Ctrl>Tab"]),
			("win.close-window", &["<Ctrl>w"]),
			("win.refresh", &["F5", "<Ctrl>r"]),
			("win.new-folder", &["<Ctrl><Shift>n"]),
			("win.bookmark", &["<Ctrl>d"]),
			("win.hidden", &["<Ctrl>h"]),
			("win.find", &["<Ctrl>f"]),
			("win.location", &["<Ctrl>l"]),
			("win.open-terminal", &["<Ctrl><Alt>t"]),
			(
				"win.zoom-in",
				&["<Ctrl>plus", "<Ctrl>equal", "<Ctrl>KP_Add"],
			),
			("win.zoom-out", &["<Ctrl>minus", "<Ctrl>KP_Subtract"]),
			("win.zoom-reset", &["<Ctrl>0", "<Ctrl>KP_0"]),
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
			.actions
			.lookup_action("view-mode")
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

	pub(super) fn install_address(self: &Rc<Self>, path: &gtk::Box) {
		self.address.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |entry| {
				let text = entry.text();
				let value = text.as_str();
				if value == "~" {
					browser.open_location_file(gio::File::for_path(glib::home_dir()));
				} else if value.starts_with('/') || value.starts_with("~/") || value.contains("://") {
					browser.open_location_file(desktop::location_file(value));
				} else {
					browser.toast("Enter an absolute path or URI.");
				}
			}
		));
		let focus = gtk::EventControllerFocus::new();
		focus.connect_leave(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_| browser.path_mode.set_visible_child_name("breadcrumbs")
		));
		self.address.add_controller(focus);

		let escape = gtk::ShortcutController::new();
		escape.add_shortcut(gtk::Shortcut::new(
			gtk::ShortcutTrigger::parse_string("Escape"),
			Some(gtk::CallbackAction::new(clone!(
				#[weak(rename_to = browser)]
				self,
				#[upgrade_or]
				glib::Propagation::Proceed,
				move |_, _| {
					browser.path_mode.set_visible_child_name("breadcrumbs");
					glib::Propagation::Stop
				}
			))),
		));
		self.address.add_controller(escape);
		let click = gtk::GestureClick::builder().button(1).build();
		click.connect_released(clone!(
			#[weak(rename_to = browser)]
			self,
			#[weak]
			path,
			move |_, _, x, y| {
				let mut picked = path.pick(x, y, gtk::PickFlags::DEFAULT);
				while let Some(widget) = picked {
					if widget.is::<gtk::Button>() || widget.is::<gtk::MenuButton>() {
						return;
					}
					if widget == *path.upcast_ref::<gtk::Widget>() {
						browser.location();
						return;
					}
					picked = widget.parent();
				}
			}
		));
		path.add_controller(click);
	}

	fn location(&self) {
		let initial = self
			.current()
			.map(|folder| folder.parse_name())
			.unwrap_or_default();
		self.address.set_text(&initial);
		self.path_mode.set_visible_child_name("address");
		self.address.grab_focus();
		self.address.select_region(0, -1);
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

	fn submit_extract(
		self: &Rc<Self>,
		mut archives: Vec<PathBuf>,
		destination: PathBuf,
		create_subfolder: bool,
	) {
		let total = archives.len();
		let job = if total == 1 {
			Job::Extract {
				archive: archives.pop().unwrap(),
				destination,
				create_subfolder,
			}
		} else {
			Job::ExtractAll {
				archives,
				destination,
			}
		};
		self.submit(job, total, "Extracting");
	}
	fn extract_selection(self: &Rc<Self>, mode: ExtractMode) {
		let Some(folder) = self.current().and_then(|f| f.path()) else {
			return;
		};
		let selected = self.selected_entries();
		let Some(archives) = selected
			.iter()
			.map(|(f, _)| f.path())
			.collect::<Option<Vec<_>>>()
		else {
			return;
		};
		if archives.is_empty() {
			return;
		}
		#[cfg(feature = "hatchzip")]
		if selected.len() == 1
			&& self.prefer_hatchzip.get()
			&& selected[0].1.size().max(0) as u64 >= self.preferences.get().threshold * 1024 * 1024
			&& kairo_fs::is_hatchzip_archive(selected[0].1.name().as_ref())
		{
			let output = matches!(mode, ExtractMode::Here).then_some(folder);
			hatchzip::show_hatchzip_dialog(self, archives[0].clone(), output);
			return;
		}
		match mode {
			ExtractMode::Here => return self.submit_extract(archives, folder, false),
			ExtractMode::Subfolder => {
				return self.submit_extract(
					archives,
					folder.join(kairo_fs::archive_stem(&selected[0].1.display_name())),
					true,
				);
			}
			ExtractMode::Prompt => {}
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
				let create = !destination.exists();
				browser.submit_extract(archives, destination, create);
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
		hatchzip::show_hatchzip_dialog(self, archive, None);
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

	fn empty_trash(self: &Rc<Self>) {
		let Some(root) = self.current().filter(|folder| folder.uri() == "trash:///") else {
			return;
		};
		let Some(window) = self.window.upgrade() else {
			return;
		};
		let files: Vec<_> = self
			.entries
			.iter::<glib::BoxedAnyObject>()
			.filter_map(Result::ok)
			.map(|entry| root.child(entry.borrow::<views::Entry>().info.name()))
			.collect();
		if files.is_empty() {
			return;
		}

		let dialog = adw::AlertDialog::builder()
			.heading("Empty Trash?")
			.body("All items currently in Trash will be permanently deleted.")
			.build();
		dialog.add_responses(&[("cancel", "Cancel"), ("empty", "Empty Trash")]);
		dialog.set_response_appearance("empty", adw::ResponseAppearance::Destructive);
		dialog.set_default_response(Some("cancel"));
		dialog.set_close_response("cancel");
		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				if dialog.choose_future(Some(&window)).await == "empty" {
					let total = files.len();
					browser.submit_work(FileWork::EmptyTrash(files), total, "Emptying Trash", |_| {});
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

	fn restore_selected(self: &Rc<Self>) {
		let files: Vec<_> = self
			.selected_entries()
			.into_iter()
			.map(|(f, _)| f)
			.filter(|f| f.parent().is_some_and(|p| p.uri() == "trash:///"))
			.collect();
		let total = files.len();
		if total > 0 {
			self.submit_work(FileWork::RestoreTrash(files), total, "Restoring", |_| {});
		}
	}
	fn undo_last(self: &Rc<Self>) {
		if self.operation.borrow().is_some() {
			return;
		}
		let changes = self.shared.undo.borrow_mut().pop();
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
		let waiting = self.operation.borrow().is_some()
			|| !self.queue.borrow().is_empty()
			|| queue::conflicts(&work);
		if waiting
			&& !matches!(
				work,
				FileWork::Local(
					Job::Transfer { .. }
						| Job::Duplicate { .. }
						| Job::Compress { .. }
						| Job::Extract { .. }
						| Job::ExtractAll { .. }
				) | FileWork::DeviceCopy { .. }
			) {
			if let FileWork::Undo(changes) = work {
				self.shared.undo.borrow_mut().push(changes);
			}
			self.toast("Wait for the conflicting operation to finish.");
			on_result(false);
			return;
		}
		let record = queue::persist(&work, &queue::new_id()).unwrap_or_else(|e| {
			self.toast(&format!("Recovery unavailable · {e}"));
			None
		});
		if waiting {
			self.enqueue(work, total, label, Box::new(on_result), record);
			return;
		}
		self.start_work(work, total, label, Box::new(on_result), record);
	}
	pub(super) fn start_work(
		self: &Rc<Self>,
		work: FileWork,
		total: usize,
		label: &'static str,
		on_result: Box<dyn FnOnce(bool)>,
		record: Option<PathBuf>,
	) {
		let cancel = gio::Cancellable::new();
		let mut tracks_undo = work.tracks_undo();
		let emptied_trash = matches!(work, FileWork::EmptyTrash(_));
		let removed = match &work {
			FileWork::Local(Job::Delete(paths)) => paths.clone(),
			#[cfg(feature = "hatchzip")]
			FileWork::Local(Job::HatchzipExtract {
				archive,
				keep_archive: false,
				..
			}) => vec![archive.clone()],
			_ => Vec::new(),
		};
		let mut progress = if tracks_undo {
			Progress::with_undo()
		} else {
			Progress::default()
		};
		let conflicts = queue::resolver(&mut progress, cancel.clone());
		let progress = Arc::new(progress);
		self
			.running
			.replace(Some(queue::Running::new(&work, progress.clone())));
		let undoing = matches!(work, FileWork::Undo(_));
		self.operation.replace(Some(cancel.clone()));
		if let Some(peer) = self.peer.borrow().upgrade() {
			peer.update();
		}
		self.progress.set_fraction(0.0);
		self.progress.set_text(Some(label));
		self.progress.set_visible(true);
		self.update();

		let started = std::time::Instant::now();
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
					if let Ok(request) = conflicts.try_recv() {
						queue::resolve(&browser, request);
					}
					let done =
						progress.completed.load(Ordering::Relaxed) + progress.skipped.load(Ordering::Relaxed);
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
					let mut text = format!("{label} · {done}/{total}");
					if let Some(path) = progress.entry.lock().unwrap().as_ref() {
						let rate = (bytes.saturating_sub(progress.initial_bytes.load(Ordering::Relaxed)) as f64
							/ started.elapsed().as_secs_f64()) as u64;
						if rate > 0 {
							text = format!(
								"{}/s · {}s left · {}",
								glib::format_size(rate),
								total_bytes.saturating_sub(bytes) / rate,
								path.display()
							);
						}
					}
					if progress.paused.load(Ordering::Relaxed) {
						text = "Paused · Resume in File Operations".into();
					}
					browser.progress.set_text(Some(&text));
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
					FileWork::RestoreTrash(files) => (
						trash_items(files, cancel.clone(), progress.clone(), true).await,
						None,
					),
					FileWork::EmptyTrash(files) => (
						trash_items(files, cancel.clone(), progress.clone(), false).await,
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
					tracks_undo = false;
					outcome = session.run_job(job).await;
				}

				{
					let mut history = browser.shared.undo.borrow_mut();
					if outcome.completed > 0 && (emptied_trash || !removed.is_empty()) {
						let removed = &removed[..removed.len().min(outcome.completed as usize)];
						history.retain_mut(|changes| {
							changes.retain(|c| !c.removed_by(removed, emptied_trash && outcome.error.is_none()));
							!changes.is_empty()
						});
					}
					if let Some(remaining) = remaining_undo {
						if !remaining.is_empty() {
							history.push(remaining);
						}
					} else if tracks_undo && outcome.completed > 0 {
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

				browser.running.take();
				if let Some(path) = record {
					if outcome.error.is_none() || cancel.is_cancelled() {
						let _ = std::fs::remove_file(path);
					} else {
						browser.failed.borrow_mut().insert(path);
					}
				}
				browser.operation.take();
				browser.progress.set_visible(false);

				let skipped = progress.skipped.load(Ordering::Relaxed);
				if skipped > 0 {
					browser.toast(&format!("{skipped} skipped"));
				}
				on_result(
					skipped == 0
						&& outcome.error.is_none()
						&& !matches!(outcome.notice, Some(kairo_fs::Notice::Paused)),
				);
				match outcome.notice {
					Some(kairo_fs::Notice::Finished(msg)) => browser.toast(&msg),
					Some(kairo_fs::Notice::Paused) => {
						browser.toast("Extraction paused · Resume or restore from Interrupted Extractions");
						browser.refresh_after_change();
					}
					None => {}
				}
				if let Some(peer) = browser.peer.borrow().upgrade() {
					let same_folder = browser
						.current()
						.zip(peer.current())
						.is_some_and(|(a, b)| a.equal(&b));
					if outcome.completed > 0
						&& (undoing || same_folder)
						&& peer.toasts.is_mapped()
						&& !peer.search_results.active()
					{
						peer.refresh_after_change();
					} else {
						peer.update();
					}
				}
				if let Some(error) = outcome.error {
					browser.toast(&format!(
						"{} of {total} completed · {error}",
						outcome.completed
					));
				}

				if outcome.completed > 0 {
					browser.refresh_after_change();
				}
				browser.update();
				queue::wake();
			}
		));
	}
}

async fn trash_items(
	files: Vec<gio::File>,
	cancel: gio::Cancellable,
	progress: Arc<Progress>,
	restore: bool,
) -> kairo_fs::Outcome {
	let worker_progress = progress.clone();
	let result = gio::spawn_blocking(move || {
		let mut first_error = None;
		for file in files {
			if cancel.is_cancelled() {
				return Some("Trash operation cancelled.".into());
			}
			let result = if restore {
				use std::os::unix::ffi::OsStrExt;
				let info = match file.query_info(
					"trash::orig-path",
					gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
					Some(&cancel),
				) {
					Ok(i) => i,
					Err(e) => return Some(e.to_string()),
				};
				let Some(path) = info.attribute_byte_string("trash::orig-path") else {
					return Some("Original path is unavailable".into());
				};
				let path = Path::new(std::ffi::OsStr::from_bytes(path.as_bytes()));
				if !path.is_absolute() {
					return Some("Invalid original path".into());
				}
				file.move_(
					&gio::File::for_path(path),
					gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
					Some(&cancel),
					None,
				)
			} else {
				file.delete(Some(&cancel))
			};
			match result {
				Ok(()) => {}
				Err(error) if !restore && error.matches(gio::IOErrorEnum::NotFound) => {}
				Err(error) => {
					first_error.get_or_insert_with(|| error.to_string());
					continue;
				}
			}
			worker_progress.completed.fetch_add(1, Ordering::Relaxed);
		}
		first_error
	})
	.await;

	kairo_fs::Outcome {
		completed: progress.completed.load(Ordering::Relaxed),
		error: result.unwrap_or_else(|_| Some("The Trash operation stopped unexpectedly.".into())),
		notice: None,
		permission_denied: false,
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
