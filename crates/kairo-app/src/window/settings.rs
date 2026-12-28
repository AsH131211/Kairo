use std::rc::Rc;

use adw::prelude::*;
use gtk::{glib, glib::clone};

use super::Browser;

const ICON_SIZES: [i32; 7] = [32, 48, 64, 80, 96, 112, 128];

#[derive(Clone, Copy)]
pub(super) struct Preferences {
	pub view: &'static str,
	pub icon_size: i32,
	pub show_hidden: bool,
	pub large: bool,
	pub threshold: u64,
}

impl Preferences {
	pub fn load() -> Self {
		let file = glib::KeyFile::new();
		let _ = file.load_from_file(path(), glib::KeyFileFlags::NONE);
		Self {
			view: if file.string("View", "Mode").as_deref() == Ok("details") {
				"details"
			} else {
				"grid"
			},
			icon_size: file
				.integer("View", "IconSize")
				.ok()
				.filter(|size| ICON_SIZES.contains(size))
				.unwrap_or(64),
			large: file.boolean("HatchZip", "LargeArchives").unwrap_or(false),
			threshold: file
				.uint64("HatchZip", "ThresholdMiB")
				.ok()
				.filter(|n| [0, 64, 256, 1024].contains(n))
				.unwrap_or(256),
			show_hidden: file.boolean("View", "ShowHidden").unwrap_or(false),
		}
	}

	fn save(self) -> Result<(), Box<dyn std::error::Error>> {
		let path = path();
		std::fs::create_dir_all(path.parent().unwrap())?;
		let file = glib::KeyFile::new();
		let _ = file.load_from_file(&path, glib::KeyFileFlags::KEEP_COMMENTS);
		file.set_boolean("HatchZip", "LargeArchives", self.large);
		file.set_uint64("HatchZip", "ThresholdMiB", self.threshold);
		file.set_string("View", "Mode", self.view);
		file.set_integer("View", "IconSize", self.icon_size);
		file.set_boolean("View", "ShowHidden", self.show_hidden);
		file.save_to_file(path)?;
		Ok(())
	}
}

fn path() -> std::path::PathBuf {
	glib::user_config_dir().join("kairo/settings.ini")
}

impl Browser {
	pub(super) fn zoom_by(&self, delta: f64) {
		self.zoom.set_value(self.zoom.value() + delta);
	}

	pub(super) fn show_preferences(self: &Rc<Self>) {
		let Some(window) = self.window.upgrade() else {
			return;
		};
		let preferences = Preferences::load();
		let dialog = adw::PreferencesDialog::new();
		let page = adw::PreferencesPage::new();
		page.set_title("Preferences");
		let view = adw::PreferencesGroup::new();
		view.set_title("Default view");
		let mode = adw::ComboRow::builder()
			.title("Layout")
			.model(&gtk::StringList::new(&["Grid", "Details"]))
			.selected(u32::from(preferences.view == "details"))
			.build();
		let label_strings = ICON_SIZES.map(|size| format!("{size} px"));
		let sizes = adw::ComboRow::builder()
			.title("Grid icon size")
			.model(&gtk::StringList::new(
				&label_strings.each_ref().map(String::as_str),
			))
			.selected(
				ICON_SIZES
					.iter()
					.position(|size| *size == preferences.icon_size)
					.unwrap() as u32,
			)
			.build();
		let hidden = adw::SwitchRow::builder()
			.title("Show hidden files")
			.active(preferences.show_hidden)
			.build();
		view.add(&mode);
		view.add(&sizes);
		view.add(&hidden);
		page.add(&view);
		#[cfg(feature = "hatchzip")]
		{
			let row = adw::ComboRow::builder()
				.title("Use HatchZip")
				.model(&gtk::StringList::new(&[
					"Off",
					"Always",
					"64 MiB and larger",
					"256 MiB and larger",
					"1 GiB and larger",
				]))
				.selected(if preferences.large {
					1 + [0, 64, 256, 1024]
						.iter()
						.position(|n| *n == preferences.threshold)
						.unwrap() as u32
				} else {
					0
				})
				.build();
			row.connect_selected_notify(clone!(
				#[weak(rename_to=browser)]
				self,
				move |row| {
					let index = row.selected() as usize;
					if index > 0 {
						browser.save_preferences(|p| p.threshold = [0, 64, 256, 1024][index - 1]);
					}
					browser
						.actions
						.change_action_state("hatchzip-large", &(index > 0).to_variant());
				}
			));
			view.add(&row);
		}

		let keys = adw::PreferencesGroup::new();
		keys.set_title("Keyboard shortcuts");
		for (title, shortcut) in [
			("New tab", "Ctrl+T"),
			("Next tab", "Ctrl+Tab"),
			("Close tab or window", "Ctrl+W"),
			("Split view", "F3"),
			("Search everywhere", "Ctrl+F"),
			("Open a location", "Ctrl+L"),
			("Back / Forward", "Alt+← / Alt+→"),
			("Parent folder / Home", "Alt+↑ / Alt+Home"),
			("New folder", "Ctrl+Shift+N"),
			("Bookmark this folder", "Ctrl+D"),
			("Show hidden files", "Ctrl+H"),
			("Larger / Smaller icons", "Ctrl++ / Ctrl+−"),
			("Reset icon size", "Ctrl+0"),
			("Copy / Cut / Paste", "Ctrl+C / Ctrl+X / Ctrl+V"),
			("Rename / Move to Trash", "F2 / Delete"),
			("Undo file operation", "Ctrl+Z"),
		] {
			let row = adw::ActionRow::builder().title(title).build();
			let value = gtk::Label::new(Some(shortcut));
			value.add_css_class("dim-label");
			row.add_suffix(&value);
			keys.add(&row);
		}
		page.add(&keys);
		dialog.add(&page);

		mode.connect_selected_notify(clone!(
			#[weak(rename_to = browser)]
			self,
			move |row| {
				let mode = if row.selected() == 1 {
					"details"
				} else {
					"grid"
				};
				browser.save_preferences(|prefs| prefs.view = mode);
				browser.set_view_mode(mode);
			}
		));
		sizes.connect_selected_notify(clone!(
			#[weak(rename_to = browser)]
			self,
			move |row| {
				if let Some(&size) = ICON_SIZES.get(row.selected() as usize) {
					browser.save_preferences(|prefs| prefs.icon_size = size);
					browser.zoom.set_value(f64::from(size));
				}
			}
		));
		hidden.connect_active_notify(clone!(
			#[weak(rename_to = browser)]
			self,
			move |row| {
				browser
					.actions
					.change_action_state("hidden", &row.is_active().to_variant());
			}
		));
		dialog.present(Some(&window));
	}

	pub(super) fn save_preferences(&self, change: impl FnOnce(&mut Preferences)) {
		let mut preferences = Preferences::load();
		change(&mut preferences);
		match preferences.save() {
			Ok(()) => {
				self.preferences.set(preferences);
				if let Some(peer) = self.peer.borrow().upgrade() {
					peer.preferences.set(preferences);
				}
			}
			Err(error) => self.toast(&format!("Could not save preferences · {error}")),
		}
	}
}

pub(super) fn exclusions() -> Vec<std::path::PathBuf> {
	let file = glib::KeyFile::new();
	let _ = file.load_from_file(path(), glib::KeyFileFlags::NONE);
	file
		.string_list("Search", "ExcludePaths")
		.unwrap_or_default()
		.iter()
		.map(|s| std::path::PathBuf::from(s.as_str()))
		.filter(|p| p.is_absolute())
		.collect()
}
