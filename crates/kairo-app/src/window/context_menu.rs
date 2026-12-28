use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib, glib::clone, graphene};
use kairo_fs::ArchiveFormat;

use super::{Browser, open_with};
use crate::views::{self, HitTarget, ItemMap};

impl Browser {
	pub(super) fn install_context_menu(
		self: &Rc<Self>,
		grid: &gtk::GridView,
		grid_map: ItemMap,
		details: &gtk::ColumnView,
		details_map: ItemMap,
	) {
		self.context_menu.set_parent(&self.overlay);
		self.context_menu.set_has_arrow(false);
		self.context_menu.set_halign(gtk::Align::Start);

		attach_right_click(self, grid, grid_map);
		attach_right_click(self, details, details_map);
	}

	pub(super) fn show_keyboard_context_menu(self: &Rc<Self>) {
		if self.loading.borrow().is_some() || self.current().is_none() {
			return;
		}
		let width = self.overlay.width().max(1);
		let height = self.overlay.height().max(1);
		let rect = gdk::Rectangle::new(width / 2, (height / 3).max(24), 1, 1);
		let selected = self.selected_entries();
		let menu = if selected.is_empty() {
			self.background_menu()
		} else {
			self.selection_menu(&selected)
		};
		self.present_context_menu(&menu, rect);
	}

	fn present_context_menu(&self, menu: &gio::Menu, rect: gdk::Rectangle) {
		self.update();
		self.context_menu.set_menu_model(Some(menu));
		self.context_menu.set_pointing_to(Some(&rect));
		self.context_menu.popup();
	}

	pub(super) fn selection_menu(&self, selected: &[(gio::File, gio::FileInfo)]) -> gio::Menu {
		let menu = gio::Menu::new();
		let count = selected.len();
		let is_local = self.current().is_some_and(|folder| folder.is_native());
		let single_dir = count == 1 && views::is_directory(&selected[0].1);
		let single_file = count == 1 && !views::is_directory(&selected[0].1);
		let all_archives = is_local
			&& count >= 1
			&& selected.iter().all(|(_, info)| {
				!views::is_directory(info)
					&& kairo_fs::is_archive(info.name().as_ref(), info.content_type().as_deref())
			});

		let open_section = gio::Menu::new();
		if self.current().is_some_and(|f| f.uri() == "trash:///") {
			open_section.append(
				Some("Restore to Original Location"),
				Some("win.restore-trash"),
			);
		}
		open_section.append(Some("Open"), Some("win.open"));
		if single_dir {
			open_section.append(Some("Open in New Tab"), Some("win.open-tab"));
			open_section.append(Some("Open in New Window"), Some("win.open-new-window"));
		}
		if single_file && is_local {
			let content_type = open_with::content_type_for(&selected[0].1);
			let apps = open_with::recommended_apps(&content_type);
			if apps.is_empty() {
				open_section.append(Some("Open With…"), Some("win.open-with"));
			} else {
				let sub = gio::Menu::new();
				let apps_section = gio::Menu::new();
				for app in apps {
					let Some(id) = app.id() else { continue };
					let item = gio::MenuItem::new(Some(&app.display_name()), None);
					item.set_action_and_target_value(
						Some("win.open-with-app"),
						Some(&id.as_str().to_variant()),
					);
					apps_section.append_item(&item);
				}
				sub.append_section(None, &apps_section);
				let choose = gio::Menu::new();
				choose.append(Some("Choose Another App…"), Some("win.open-with"));
				sub.append_section(None, &choose);
				open_section.append_submenu(Some("Open With"), &sub);
			}
		}
		if is_local {
			let terminal_label = if single_dir {
				"Open in Terminal"
			} else {
				"Open Terminal Here"
			};
			open_section.append(Some(terminal_label), Some("win.open-terminal"));
		}
		menu.append_section(None, &open_section);

		if is_local {
			let clip_section = gio::Menu::new();
			clip_section.append(Some("Cut"), Some("win.cut"));
			clip_section.append(Some("Copy"), Some("win.copy"));
			if single_dir && self.has_clipboard_files() {
				clip_section.append(Some("Paste into Folder"), Some("win.paste-into"));
			}
			clip_section.append(Some("Duplicate"), Some("win.duplicate"));
			clip_section.append(Some("Copy as Path"), Some("win.copy-path"));
			menu.append_section(None, &clip_section);

			let archive_section = gio::Menu::new();
			if all_archives {
				archive_section.append(Some("Extract Here"), Some("win.extract-here"));
				if count == 1 {
					let stem = kairo_fs::archive_stem(&selected[0].1.display_name());
					archive_section.append(
						Some(&format!("Extract to \"{stem}/\"")),
						Some("win.extract-subfolder"),
					);
				}
				archive_section.append(Some("Extract To…"), Some("win.extract-to"));
			}
			#[cfg(feature = "hatchzip")]
			if count == 1
				&& !views::is_directory(&selected[0].1)
				&& kairo_fs::is_hatchzip_archive(selected[0].1.name().as_ref())
			{
				if selected[0]
					.0
					.path()
					.is_some_and(|path| kairo_fs::hatchzip_has_journal(&path))
				{
					archive_section.append(
						Some("Resume HatchZip Extraction…"),
						Some("win.hatchzip-extract"),
					);
					archive_section.append(
						Some("Restore Archive (HatchZip)"),
						Some("win.hatchzip-restore"),
					);
				} else {
					archive_section.append(
						Some("Extract with HatchZip (Large Files)…"),
						Some("win.hatchzip-extract"),
					);
					archive_section.append(Some("Verify Archive"), Some("win.verify-archive"));
				}
			}
			let compress_sub = gio::Menu::new();
			let formats = gio::Menu::new();
			for format in [
				ArchiveFormat::Zip,
				ArchiveFormat::TarGz,
				ArchiveFormat::TarXz,
				ArchiveFormat::TarZst,
				ArchiveFormat::SevenZ,
			] {
				let item = gio::MenuItem::new(Some(format.label()), None);
				item.set_action_and_target_value(Some("win.compress"), Some(&format.key().to_variant()));
				formats.append_item(&item);
			}
			compress_sub.append_section(None, &formats);
			let custom_compress = gio::Menu::new();
			custom_compress.append(Some("Compress…"), Some("win.compress-prompt"));
			compress_sub.append_section(None, &custom_compress);
			archive_section.append_submenu(Some("Compress to"), &compress_sub);
			menu.append_section(None, &archive_section);

			let organize_section = gio::Menu::new();
			organize_section.append(Some("Copy to Folder…"), Some("win.copy-to"));
			organize_section.append(Some("Move to Folder…"), Some("win.move-to"));
			if single_dir {
				let label = if self.is_bookmarked(&selected[0].0) {
					"Remove from Bookmarks"
				} else {
					"Pin to Bookmarks"
				};
				organize_section.append(Some(label), Some("win.pin-bookmark"));
			}
			organize_section.append(Some("Share…"), Some("win.share"));
			menu.append_section(None, &organize_section);

			let danger_section = gio::Menu::new();
			if count == 1 {
				danger_section.append(Some("Rename…"), Some("win.rename"));
			}
			danger_section.append(Some("Move to Trash"), Some("win.trash"));
			danger_section.append(Some("Delete Permanently"), Some("win.delete-permanently"));
			menu.append_section(None, &danger_section);
		}

		let props_section = gio::Menu::new();
		props_section.append(Some("Properties"), Some("win.properties"));
		menu.append_section(None, &props_section);
		menu
	}

	pub(super) fn background_menu(&self) -> gio::Menu {
		let menu = gio::Menu::new();
		let is_local = self.current().is_some_and(|folder| folder.is_native());

		let view_section = gio::Menu::new();
		let view_sub = gio::Menu::new();
		let view_modes = gio::Menu::new();
		for (label, target) in [("Grid", "grid"), ("Details", "details")] {
			let item = gio::MenuItem::new(Some(label), None);
			item.set_action_and_target_value(Some("win.view-mode"), Some(&target.to_variant()));
			view_modes.append_item(&item);
		}
		view_sub.append_section(None, &view_modes);
		let hidden_sec = gio::Menu::new();
		hidden_sec.append(Some("Show Hidden Files"), Some("win.hidden"));
		view_sub.append_section(None, &hidden_sec);
		view_section.append_submenu(Some("View"), &view_sub);

		let sort_sub = gio::Menu::new();
		let sort_fields = gio::Menu::new();
		for (label, target) in [
			("Name", "name"),
			("Size", "size"),
			("Type", "type"),
			("Modified", "modified"),
		] {
			let item = gio::MenuItem::new(Some(label), None);
			item.set_action_and_target_value(Some("win.sort-by"), Some(&target.to_variant()));
			sort_fields.append_item(&item);
		}
		sort_sub.append_section(None, &sort_fields);
		let sort_dir = gio::Menu::new();
		sort_dir.append(Some("Descending"), Some("win.sort-descending"));
		sort_sub.append_section(None, &sort_dir);
		view_section.append_submenu(Some("Sort by"), &sort_sub);

		view_section.append(Some("Refresh"), Some("win.refresh"));
		menu.append_section(None, &view_section);

		if is_local {
			let edit_section = gio::Menu::new();
			edit_section.append(Some("Paste"), Some("win.paste"));
			let new_sub = gio::Menu::new();
			new_sub.append(Some("Folder"), Some("win.new-folder"));
			new_sub.append(Some("File"), Some("win.new-file"));
			edit_section.append_submenu(Some("New"), &new_sub);
			menu.append_section(None, &edit_section);

			let tools_section = gio::Menu::new();
			tools_section.append(Some("Open Terminal Here"), Some("win.open-terminal"));
			tools_section.append(Some("Select All"), Some("win.select-all"));
			tools_section.append(Some("Copy Folder Path"), Some("win.copy-path"));
			let bookmark_label = if self
				.current()
				.is_some_and(|folder| self.is_bookmarked(&folder))
			{
				"Remove from Bookmarks"
			} else {
				"Bookmark This Folder"
			};
			tools_section.append(Some(bookmark_label), Some("win.pin-bookmark"));
			menu.append_section(None, &tools_section);
		}

		if self
			.current()
			.is_some_and(|folder| folder.uri() == "trash:///")
		{
			let trash_section = gio::Menu::new();
			trash_section.append(Some("Empty Trash…"), Some("win.empty-trash"));
			menu.append_section(None, &trash_section);
		}

		let props_section = gio::Menu::new();
		props_section.append(Some("Properties"), Some("win.properties"));
		menu.append_section(None, &props_section);
		menu
	}
}

fn attach_right_click(browser: &Rc<Browser>, view: &impl IsA<gtk::Widget>, map: ItemMap) {
	let view_widget = view.as_ref().clone();
	let middle = gtk::GestureClick::builder()
		.button(gdk::BUTTON_MIDDLE)
		.propagation_phase(gtk::PropagationPhase::Capture)
		.build();
	middle.connect_pressed(clone!(
		#[weak]
		browser,
		#[weak]
		view_widget,
		#[strong]
		map,
		move |gesture, _, x, y| {
			if let HitTarget::Item(i) = map.hit_test(&view_widget, x, y)
				&& let Some((folder, info)) = browser.entry_at(i)
				&& views::is_directory(&info)
			{
				gesture.set_state(gtk::EventSequenceState::Claimed);
				browser.new_tab(folder);
			}
		}
	));
	view_widget.add_controller(middle);
	let gesture = gtk::GestureClick::builder()
		.button(gdk::BUTTON_SECONDARY)
		.propagation_phase(gtk::PropagationPhase::Capture)
		.build();
	gesture.connect_pressed(clone!(
		#[weak]
		browser,
		#[weak]
		view_widget,
		move |gesture, _, x, y| {
			if browser.loading.borrow().is_some() || browser.current().is_none() {
				return;
			}
			let target = map.hit_test(&view_widget, x, y);
			match target {
				HitTarget::Ignore => return,
				HitTarget::Item(pos) => {
					gesture.set_state(gtk::EventSequenceState::Claimed);
					if !browser.selection.is_selected(pos) {
						browser.selection.select_item(pos, true);
					}
					let selected = browser.selected_entries();
					let menu = if selected.is_empty() {
						browser.background_menu()
					} else {
						browser.selection_menu(&selected)
					};
					let rect = popup_rect(&view_widget, &browser.overlay, x, y);
					browser.present_context_menu(&menu, rect);
				}
				HitTarget::Background => {
					gesture.set_state(gtk::EventSequenceState::Claimed);
					browser.selection.unselect_all();
					let menu = browser.background_menu();
					let rect = popup_rect(&view_widget, &browser.overlay, x, y);
					browser.present_context_menu(&menu, rect);
				}
			}
		}
	));
	view_widget.add_controller(gesture);
}

fn popup_rect(
	source: &impl IsA<gtk::Widget>,
	anchor: &impl IsA<gtk::Widget>,
	x: f64,
	y: f64,
) -> gdk::Rectangle {
	let point = source
		.compute_point(anchor, &graphene::Point::new(x as f32, y as f32))
		.unwrap_or_else(|| graphene::Point::new(x as f32, y as f32));
	gdk::Rectangle::new(point.x().round() as i32, point.y().round() as i32, 1, 1)
}
