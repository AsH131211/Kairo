use std::rc::Rc;

use adw::prelude::*;
use gtk::{glib, glib::clone};

use super::{Browser, button, clear, folder_name, scroller};

impl Browser {
	pub(super) fn sidebar(self: &Rc<Self>) -> gtk::ScrolledWindow {
		let content = gtk::Box::new(gtk::Orientation::Vertical, 2);

		content.set_margin_top(16);
		content.set_margin_bottom(10);
		content.set_margin_start(10);
		content.set_margin_end(10);

		content.append(&heading("Places"));
		self.places.append(&place(
			"Home",
			"user-home-symbolic",
			&gio::File::for_path(glib::home_dir()),
		));
		use glib::UserDirectory::*;
		for (directory, label, icon) in [
			(Desktop, "Desktop", "user-desktop-symbolic"),
			(Documents, "Documents", "folder-documents-symbolic"),
			(Downloads, "Downloads", "folder-download-symbolic"),
			(Pictures, "Pictures", "folder-pictures-symbolic"),
			(Music, "Music", "folder-music-symbolic"),
			(Videos, "Videos", "folder-videos-symbolic"),
		] {
			let path = glib::user_special_dir(directory).unwrap_or_else(|| glib::home_dir().join(label));
			self
				.places
				.append(&place(label, icon, &gio::File::for_path(path)));
		}
		self.places.append(&place(
			"Trash",
			"user-trash-symbolic",
			&gio::File::for_uri("trash:///"),
		));

		content.append(&self.places);

		let devices_heading = heading("Devices");
		devices_heading.set_margin_top(20);
		content.append(&devices_heading);
		content.append(&self.devices);
		for child in std::iter::successors(self.places.first_child(), gtk::Widget::next_sibling) {
			if let Some(uri) = child
				.downcast_ref::<gtk::Button>()
				.and_then(|button| button.action_target_value())
				.and_then(|variant| variant.get::<String>())
				&& uri != "trash:///"
			{
				self.register_sidebar_folder(&child, gio::File::for_uri(&uri));
			}
		}

		let bookmark_header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
		let bookmark_label = heading("Bookmarks");
		bookmark_label.set_hexpand(true);
		bookmark_header.append(&bookmark_label);
		let add = button("list-add-symbolic", "Bookmark this folder", "bookmark");
		add.add_css_class("flat");
		bookmark_header.append(&add);
		bookmark_header.set_margin_top(20);
		self.register_sidebar_bookmark_area(&bookmark_header);
		content.append(&bookmark_header);
		content.append(&self.bookmarks);

		let sidebar = scroller(&content);
		sidebar.add_css_class("kairo-sidebar");
		sidebar.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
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
						browser.saved.replace(Some(saved));
						browser.rebuild_bookmarks();
					}
					Err(error) => browser.toast(&format!("Could not read bookmarks · {error}")),
				}
				browser.update();
			}
		));
	}

	pub(super) fn is_bookmarked(&self, folder: &gio::File) -> bool {
		self
			.saved
			.borrow()
			.as_ref()
			.is_some_and(|saved| saved.iter().any(|bookmark| bookmark.equal(folder)))
	}

	pub(super) fn change_bookmark(self: &Rc<Self>, folder: gio::File, add: bool) {
		if self.saving.get() {
			return;
		}
		let Some(mut saved) = self.saved.borrow().clone() else {
			return;
		};
		if add {
			if saved.iter().any(|bookmark| bookmark.equal(&folder)) {
				self.toast("This folder is already bookmarked.");
				return;
			}
			saved.push(folder);
		} else {
			saved.retain(|bookmark| !bookmark.equal(&folder));
		}

		self.saving.set(true);
		self.bookmarks.set_sensitive(false);
		self.update();
		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				match crate::bookmarks::save(&saved).await {
					Ok(()) => {
						browser.saved.replace(Some(saved));
						browser.rebuild_bookmarks();
					}
					Err(error) => browser.toast(&format!("Could not save bookmarks · {error}")),
				}
				browser.saving.set(false);
				browser.bookmarks.set_sensitive(true);
				browser.update();
			}
		));
	}

	fn rebuild_bookmarks(self: &Rc<Self>) {
		clear(&self.bookmarks);
		let saved = self.saved.borrow();
		let Some(saved) = saved.as_ref() else { return };
		if saved.is_empty() {
			let empty = gtk::Label::builder()
				.label("No bookmarks")
				.xalign(0.0)
				.margin_start(10)
				.build();
			empty.add_css_class("dim-label");
			self.bookmarks.append(&empty);
			return;
		}

		for folder in saved {
			let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
			let link = place(&folder_name(folder), "folder-symbolic", folder);
			self.register_sidebar_folder(&row, folder.clone());
			link.set_hexpand(true);
			row.append(&link);

			let remove = gtk::Button::builder()
				.icon_name("list-remove-symbolic")
				.tooltip_text("Remove bookmark")
				.build();
			remove.add_css_class("flat");
			remove.update_property(&[gtk::accessible::Property::Label("Remove bookmark")]);
			remove.connect_clicked(clone!(
				#[weak(rename_to = browser)]
				self,
				#[strong]
				folder,
				move |_| browser.change_bookmark(folder.clone(), false)
			));
			row.append(&remove);
			self.bookmarks.append(&row);
		}
		self.sync_sidebar();
	}

	pub(super) fn sync_sidebar(&self) {
		let current = self.current();
		for section in [&self.places, &self.devices, &self.bookmarks] {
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

fn heading(text: &str) -> gtk::Label {
	let heading = gtk::Label::builder()
		.label(text)
		.xalign(0.0)
		.margin_start(10)
		.margin_bottom(4)
		.build();
	heading.add_css_class("kairo-sidebar-heading");
	heading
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
