use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib, glib::clone};

use super::{Browser, clear, folder_name, scroller};

impl Browser {
	pub(super) fn sidebar(self: &Rc<Self>) -> gtk::Box {
		let content = gtk::Box::new(gtk::Orientation::Vertical, 2);

		content.set_margin_top(12);
		content.set_margin_bottom(10);
		content.set_margin_start(12);
		content.set_margin_end(12);

		self.shared.bookmarks.add_css_class("kairo-bookmarks");
		self.shared.bookmarks.set_visible(false);

		for (label, icon, folder) in [
			(
				"Home",
				"user-home-symbolic",
				gio::File::for_path(glib::home_dir()),
			),
			(
				"Recent",
				"document-open-recent-symbolic",
				gio::File::for_uri(RECENT),
			),
			("Starred", "starred-symbolic", gio::File::for_uri(STARRED)),
			(
				"Trash",
				"user-trash-symbolic",
				gio::File::for_uri("trash:///"),
			),
		] {
			let row = place(label, icon, &folder);
			match label {
				"Home" => self.register_sidebar_folder(&row, folder),
				"Recent" => row.set_tooltip_text(Some("Open recent files")),
				"Starred" => {
					row.set_tooltip_text(Some("Open bookmarked folders"));
					self.register_sidebar_bookmark_area(&row);
				}
				"Trash" => row.set_tooltip_text(Some("Open Trash")),
				_ => {}
			}
			self.shared.places.append(&row);
		}
		content.append(&self.shared.places);

		self.register_sidebar_bookmark_area(&self.shared.bookmarks);
		content.append(&self.shared.bookmarks);

		self.shared.devices.add_css_class("kairo-devices");
		self.shared.devices.set_visible(false);
		content.append(&self.shared.devices);

		let scroll = scroller(&content);
		scroll.set_vexpand(true);
		scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);

		self
			.shared
			.bookmark_drop
			.add_css_class("kairo-bookmark-drop");
		self
			.shared
			.bookmark_drop
			.append(&gtk::Image::from_icon_name("starred-symbolic"));
		self
			.shared
			.bookmark_drop
			.append(&gtk::Label::new(Some("Drop to bookmark")));
		self.shared.bookmark_drop.set_visible(false);
		self.register_sidebar_bookmark_area(&self.shared.bookmark_drop);

		let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
		sidebar.add_css_class("kairo-sidebar");
		sidebar.append(&scroll);
		sidebar.append(&self.shared.bookmark_drop);
		self.install_sidebar_drop(&sidebar);
		sidebar
	}

	pub(super) fn load_bookmarks(self: &Rc<Self>) {
		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				match crate::bookmarks::load().await {
					Ok(saved) => {
						browser.shared.saved.replace(Some(saved));
						browser.rebuild_bookmarks();
					}
					Err(error) => browser.toast(&format!("Could not read bookmarks · {error}")),
				}
				browser.update_bookmark_actions();
			}
		));
	}

	pub(super) fn is_bookmarked(&self, folder: &gio::File) -> bool {
		self
			.shared
			.saved
			.borrow()
			.as_ref()
			.is_some_and(|saved| saved.iter().any(|bookmark| bookmark.equal(folder)))
	}

	pub(super) fn change_bookmark(self: &Rc<Self>, folder: gio::File, add: bool) {
		if add {
			self.add_bookmarks(vec![folder]);
		} else if let Some(mut saved) = self.shared.saved.borrow().clone() {
			saved.retain(|bookmark| !bookmark.equal(&folder));
			self.save_bookmarks(saved, 0);
		}
	}

	pub(super) fn add_bookmarks(self: &Rc<Self>, folders: Vec<gio::File>) {
		if self.shared.saving.get() {
			self.toast("Wait for the current bookmark to finish saving.");
			return;
		}
		let Some(mut saved) = self.shared.saved.borrow().clone() else {
			self.toast("Bookmarks could not be loaded.");
			return;
		};
		let count = saved.len();
		for folder in folders {
			if folder.is_native() && !saved.iter().any(|bookmark| bookmark.equal(&folder)) {
				saved.push(folder);
			}
		}
		if saved.len() == count {
			self.toast("Already bookmarked.");
			return;
		}
		let added = saved.len() - count;
		self.save_bookmarks(saved, added);
	}

	fn save_bookmarks(self: &Rc<Self>, saved: Vec<gio::File>, added: usize) {
		if self.shared.saving.get() {
			return;
		}
		self.shared.saving.set(true);
		self.shared.bookmarks.set_sensitive(false);
		self.update_bookmark_actions();
		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				match crate::bookmarks::save(&saved).await {
					Ok(()) => {
						browser.shared.saved.replace(Some(saved));
						browser.rebuild_bookmarks();
						if added > 0 {
							browser.toast(&if added == 1 {
								"Folder bookmarked".into()
							} else {
								format!("{added} folders bookmarked")
							});
						}
					}
					Err(error) => browser.toast(&format!("Could not save bookmarks · {error}")),
				}
				browser.shared.saving.set(false);
				browser.shared.bookmarks.set_sensitive(true);
				browser.update_bookmark_actions();
			}
		));
	}

	fn update_bookmark_actions(&self) {
		self.update();
		if let Some(peer) = self.peer.borrow().upgrade() {
			peer.update();
		}
	}

	fn rebuild_bookmarks(self: &Rc<Self>) {
		clear(&self.shared.bookmarks);
		let saved = self.shared.saved.borrow();
		let Some(saved) = saved.as_ref() else { return };
		self.shared.bookmarks.set_visible(!saved.is_empty());

		for folder in saved {
			let row = place(&folder_name(folder), bookmark_icon(folder), folder);
			self.register_sidebar_bookmark_row(&row, folder.clone());
			install_bookmark_menu(&row);
			self.shared.bookmarks.append(&row);
		}
		self.sync_sidebar();
		for pane in std::iter::once(self.clone()).chain(self.peer.borrow().upgrade()) {
			if pane.current().is_some_and(|folder| folder.uri() == STARRED) {
				pane.refresh();
			}
		}
	}

	pub(super) fn collection(&self, folder: &gio::File) -> Option<Vec<gio::File>> {
		match folder.uri().as_str() {
			STARRED => Some(self.shared.saved.borrow().clone().unwrap_or_default()),
			RECENT => Some(
				gtk::RecentManager::default()
					.items()
					.into_iter()
					.map(|recent| gio::File::for_uri(&recent.uri()))
					.filter(gio::File::is_native)
					.collect(),
			),
			_ => None,
		}
	}

	pub(super) fn sync_sidebar(&self) {
		let current = self
			.shared
			.active
			.borrow()
			.upgrade()
			.and_then(|pane| pane.current());
		for section in [
			&self.shared.places,
			&self.shared.devices,
			&self.shared.bookmarks,
		] {
			for child in std::iter::successors(section.first_child(), gtk::Widget::next_sibling) {
				let button = if let Some(row) = child.downcast_ref::<gtk::Box>() {
					row.first_child().and_downcast::<gtk::Button>()
				} else {
					child.downcast::<gtk::Button>().ok()
				};
				let Some(button) = button else { continue };
				let uri = button
					.action_target_value()
					.and_then(|target| target.get::<String>());
				let selected = current
					.as_ref()
					.zip(uri)
					.is_some_and(|(folder, uri)| folder.equal(&gio::File::for_uri(&uri)));
				if selected {
					button.add_css_class("kairo-place-current");
				} else {
					button.remove_css_class("kairo-place-current");
				}
				button.update_state(&[gtk::accessible::State::Selected(Some(selected))]);
			}
		}
	}
}

const RECENT: &str = "kairo:///recent";
const STARRED: &str = "kairo:///starred";

pub(super) const COLLECTION_ATTRIBUTES: &str = "standard::name,standard::display-name,standard::type,standard::is-hidden,standard::is-symlink,standard::icon,standard::size,standard::content-type,time::modified";

pub(super) fn collection_name(folder: &gio::File) -> Option<&'static str> {
	match folder.uri().as_str() {
		RECENT => Some("Recent"),
		STARRED => Some("Starred"),
		_ => None,
	}
}

pub(super) async fn collection_entries(files: Vec<gio::File>) -> Vec<glib::BoxedAnyObject> {
	let mut items = Vec::new();
	for file in files {
		if let Ok(info) = file
			.query_info_future(
				COLLECTION_ATTRIBUTES,
				gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
				glib::Priority::DEFAULT,
			)
			.await
		{
			items.push(crate::views::Entry::at(info, Some(file)));
		}
	}
	items
}

fn bookmark_icon(folder: &gio::File) -> &'static str {
	use glib::UserDirectory::*;

	let Some(path) = folder.path() else {
		return "folder-symbolic";
	};
	for (directory, icon) in [
		(Desktop, "user-desktop-symbolic"),
		(Documents, "folder-documents-symbolic"),
		(Downloads, "folder-download-symbolic"),
		(Music, "folder-music-symbolic"),
		(Pictures, "folder-pictures-symbolic"),
		(PublicShare, "folder-publicshare-symbolic"),
		(Templates, "folder-templates-symbolic"),
		(Videos, "folder-videos-symbolic"),
	] {
		if glib::user_special_dir(directory).as_ref() == Some(&path) {
			return icon;
		}
	}
	"folder-symbolic"
}

fn install_bookmark_menu(row: &gtk::Button) {
	let click = gtk::GestureClick::builder()
		.button(gdk::BUTTON_SECONDARY)
		.propagation_phase(gtk::PropagationPhase::Capture)
		.build();
	click.connect_pressed(clone!(
		#[weak]
		row,
		move |gesture, _, x, y| {
			gesture.set_state(gtk::EventSequenceState::Claimed);
			let menu = gio::Menu::new();
			let remove = gio::MenuItem::new(Some("Remove from Bookmarks"), None);
			remove.set_action_and_target_value(
				Some("win.remove-bookmark"),
				row.action_target_value().as_ref(),
			);
			menu.append_item(&remove);

			let popup = gtk::PopoverMenu::from_model(Some(&menu));
			popup.set_parent(&row);
			popup.set_has_arrow(false);
			popup.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
			popup.connect_closed(|popup| {
				// GTK closes the menu before resolving the window action.
				let popup = popup.clone();
				glib::idle_add_local_once(move || popup.unparent());
			});
			popup.popup();
		}
	));
	row.add_controller(click);
}

pub(super) fn place(text: &str, icon: &str, folder: &gio::File) -> gtk::Button {
	let button = location_button(text, &gio::ThemedIcon::new(icon));
	button.set_tooltip_text(Some(&folder.parse_name()));
	button.set_action_name(Some("win.visit"));
	button.set_action_target_value(Some(&folder.uri().to_variant()));
	button
}

pub(super) fn location_button(text: &str, icon: &impl IsA<gio::Icon>) -> gtk::Button {
	let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
	row.append(&gtk::Image::from_gicon(icon));
	row.append(
		&gtk::Label::builder()
			.label(text)
			.ellipsize(gtk::pango::EllipsizeMode::End)
			.max_width_chars(16)
			.xalign(0.0)
			.build(),
	);

	let button = gtk::Button::builder().child(&row).build();
	button.add_css_class("flat");
	button.add_css_class("kairo-place");
	button.update_property(&[gtk::accessible::Property::Label(text)]);
	button
}
