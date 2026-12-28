use std::{
	cell::{Cell, RefCell},
	collections::HashSet,
	path::Path,
	rc::Rc,
};

use adw::prelude::*;
use gtk::{glib, glib::clone};

use super::{Browser, scroller};
use crate::views;

const LIMIT: u32 = 1000;
const FOLDER_LIMIT: usize = 10_000;

pub(super) struct SearchResults {
	pub page: gtk::Overlay,
	list: gtk::ListView,
	entries: gio::ListStore,
	empty: adw::StatusPage,
	task: RefCell<Option<glib::JoinHandle<()>>>,
	active: Cell<bool>,
	pub running: Cell<bool>,
	limited: Cell<bool>,
	folders: Cell<usize>,
}

impl SearchResults {
	pub fn new() -> Self {
		let entries = gio::ListStore::new::<glib::BoxedAnyObject>();
		let selection = gtk::SingleSelection::new(Some(entries.clone()));
		selection.set_autoselect(false);
		let factory = gtk::SignalListItemFactory::new();
		factory.connect_setup(|_, item| {
			let item = item.downcast_ref::<gtk::ListItem>().unwrap();
			let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
			row.add_css_class("kairo-result");
			let icon = gtk::Image::new();
			icon.set_pixel_size(30);
			row.append(&icon);
			let labels = gtk::Box::new(gtk::Orientation::Vertical, 2);
			labels.set_hexpand(true);
			for class in ["heading", "dim-label"] {
				let label = gtk::Label::builder()
					.xalign(0.0)
					.ellipsize(gtk::pango::EllipsizeMode::Middle)
					.build();
				label.add_css_class(class);
				labels.append(&label);
			}
			row.append(&labels);
			let reveal = super::button("folder-open-symbolic", "Show in folder", "reveal-result");
			reveal.add_css_class("flat");
			row.append(&reveal);
			item.set_child(Some(&row));
		});
		factory.connect_bind(|_, item| {
			let item = item.downcast_ref::<gtk::ListItem>().unwrap();
			let entry = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
			let entry = entry.borrow::<views::Entry>();
			let file = entry.location.as_ref().unwrap();
			let row = item.child().unwrap();
			let icon = row.first_child().and_downcast::<gtk::Image>().unwrap();
			icon.set_from_gicon(
				&entry
					.info
					.icon()
					.unwrap_or_else(|| gio::ThemedIcon::new("text-x-generic").upcast()),
			);
			let labels = icon.next_sibling().unwrap();
			let title = labels.first_child().and_downcast::<gtk::Label>().unwrap();
			title.set_label(&entry.info.display_name());
			let path = labels.last_child().and_downcast::<gtk::Label>().unwrap();
			let location = file.parent().unwrap_or_else(|| file.clone()).parse_name();
			path.set_label(&location);
			row.set_tooltip_text(Some(&file.parse_name()));
			let reveal = row.last_child().and_downcast::<gtk::Button>().unwrap();
			reveal.set_action_target_value(Some(&file.uri().to_variant()));
		});
		let list = gtk::ListView::new(Some(selection), Some(factory));
		list.add_css_class("kairo-results");
		let empty = adw::StatusPage::builder()
			.icon_name("system-search-symbolic")
			.halign(gtk::Align::Center)
			.valign(gtk::Align::Center)
			.can_target(false)
			.build();
		empty.add_css_class("compact");
		let page = gtk::Overlay::new();
		page.set_child(Some(&scroller(&list)));
		page.add_overlay(&empty);
		Self {
			page,
			list,
			entries,
			empty,
			task: RefCell::default(),
			active: Cell::default(),
			running: Cell::default(),
			limited: Cell::default(),
			folders: Cell::default(),
		}
	}

	#[cfg(test)]
	pub fn contains_file(&self, file: &gio::File) -> bool {
		self.entries.iter::<glib::BoxedAnyObject>().any(|item| {
			item.is_ok_and(|item| {
				item
					.borrow::<views::Entry>()
					.location
					.as_ref()
					.is_some_and(|result| result.equal(file))
			})
		})
	}

	pub fn active(&self) -> bool {
		self.active.get()
	}

	pub fn cancel(&self) {
		if let Some(task) = self.task.take() {
			task.abort();
		}
		self.running.set(false);
	}

	pub fn status(&self) -> String {
		let count = self.entries.n_items();
		match (self.running.get(), self.limited.get(), count) {
			(true, _, 0) => "Searching files…".into(),
			(true, _, _) => format!("Searching files… {count} found"),
			(_, true, _) => format!(
				"Stopped after {count} results in {} folders · Refine your search",
				self.folders.get()
			),
			(_, _, 1) => "1 result".into(),
			_ => format!("{count} results"),
		}
	}
}

impl Browser {
	pub(super) fn install_search(self: &Rc<Self>) {
		let field = &self.search;
		field.connect_search_changed(clone!(
			#[weak(rename_to = browser)]
			self,
			move |field| {
				let include_hidden = browser
					.actions
					.action_state("hidden")
					.and_then(|value| value.get::<bool>())
					.unwrap_or(false);
				browser.search_files(field.text().trim(), include_hidden);
			}
		));
		field.connect_stop_search(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_| browser.clear_search()
		));
		let reveal = gio::SimpleAction::new("reveal-result", Some(glib::VariantTy::STRING));
		reveal.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, uri| {
				if let Some(uri) = uri.and_then(glib::Variant::str) {
					let file = gio::File::for_uri(uri);
					if let Some(parent) = file.parent() {
						browser.navigate(parent, None);
					}
				}
			}
		));
		self.actions.add_action(&reveal);
		self.search_results.list.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_, position| {
				if let Some(item) = browser
					.search_results
					.entries
					.item(position)
					.and_downcast::<glib::BoxedAnyObject>()
				{
					let item = item.borrow::<views::Entry>();
					browser.open_entry(item.location.clone().unwrap(), item.info.clone());
				}
			}
		));
		field.connect_activate(clone!(
			#[weak(rename_to = browser)]
			self,
			move |_| {
				let list = &browser.search_results.list;
				if browser.search_results.entries.n_items() > 0 {
					list.grab_focus();
				}
			}
		));
	}

	pub(super) fn clear_search(self: &Rc<Self>) {
		if !self.search.text().is_empty() {
			self.search.set_text("");
		}
		if self.search_results.active() {
			self.search_files("", false);
		}
	}

	pub(super) fn search_files(self: &Rc<Self>, text: &str, include_hidden: bool) {
		let results = &self.search_results;
		results.cancel();
		let active = !text.is_empty();
		results.active.set(active);
		results.limited.set(false);
		results.entries.remove_all();
		self
			.pages
			.set_visible_child_name(if active { "search" } else { "browse" });
		if !active {
			self.update();
			return;
		}
		results.empty.set_title("Searching files…");
		results.empty.set_visible(true);
		results.running.set(true);
		self.update();

		let query = glib::casefold(text);
		let mut roots = Vec::new();
		if let Some(folder) = self
			.current()
			.filter(|file| file.is_native() && file.parent().is_some())
		{
			roots.push(folder);
		}
		roots.push(gio::File::for_path(glib::home_dir()));
		roots.extend(
			gio::VolumeMonitor::get()
				.mounts()
				.into_iter()
				.filter(|mount| !mount.is_shadowed())
				.map(|mount| mount.root()),
		);
		roots.push(gio::File::for_path("/run/media"));
		let exclusions = super::settings::exclusions();
		let excluded = move |file: &gio::File| {
			system_directory(file)
				|| file
					.path()
					.is_some_and(|p| exclusions.iter().any(|e| p.starts_with(e)))
		};
		let mut seen = HashSet::new();
		roots.retain(|f| !excluded(f) && seen.insert(f.uri()));
		results.empty.set_description(Some(
			&roots
				.iter()
				.map(|f| glib::markup_escape_text(&f.parse_name()).to_string())
				.collect::<Vec<_>>()
				.join(" · "),
		));
		let browser = Rc::downgrade(self);
		results
			.task
			.replace(Some(glib::spawn_future_local(async move {
				let mut visited = HashSet::new();
				let mut pending: Vec<_> = roots.into_iter().rev().collect();
				'walk: while let Some(folder) = pending.pop() {
					if visited.len() >= FOLDER_LIMIT {
						if let Some(b) = browser.upgrade() {
							b.search_results.limited.set(true);
						}
						break;
					}
					if !visited.insert(folder.uri()) || excluded(&folder) {
						continue;
					}
					let Ok(enumerator) = folder
						.enumerate_children_future(
							super::sidebar::COLLECTION_ATTRIBUTES,
							gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
							glib::Priority::LOW,
						)
						.await
					else {
						continue;
					};
					let mut children = Vec::new();
					while let Ok(batch) = enumerator.next_files_future(128, glib::Priority::LOW).await {
						if batch.is_empty() {
							break;
						}
						let mut matches = Vec::new();
						for info in batch {
							if !include_hidden && info.is_hidden() {
								continue;
							}
							let file = folder.child(info.name());
							if excluded(&file) {
								continue;
							}
							if views::is_directory(&info) && !info.is_symlink() {
								children.push(file.clone());
							}
							if glib::casefold(info.display_name()).contains(query.as_str()) {
								matches.push(views::Entry::at(info, Some(file)));
							}
						}
						if !matches.is_empty() {
							let Some(browser) = browser.upgrade() else {
								return;
							};
							let results = &browser.search_results;
							let count = results.entries.n_items();
							let available = (LIMIT - count) as usize;
							if matches.len() >= available {
								matches.truncate(available);
								results.limited.set(true);
							}
							results.entries.splice(count, 0, &matches);
							results.empty.set_visible(false);
							browser.update();
							if results.limited.get() {
								break 'walk;
							}
						}
					}
					let _ = enumerator.close_future(glib::Priority::LOW).await;
					pending.extend(children.into_iter().rev());
				}
				if let Some(browser) = browser.upgrade() {
					let results = &browser.search_results;
					results.folders.set(visited.len());
					results.running.set(false);
					results.empty.set_title(if results.limited.get() {
						"Search limit reached"
					} else {
						"No matching files"
					});
					results.empty.set_visible(results.entries.n_items() == 0);
					browser.update();
				}
			})));
	}
}

fn system_directory(file: &gio::File) -> bool {
	file.path().is_some_and(|path| {
		[
			"/proc",
			"/sys",
			"/dev",
			"/usr",
			"/var/lib",
			"/var/cache",
			"/snap",
			"/nix",
			"/boot",
			"/lost+found",
		]
		.iter()
		.any(|root| path.starts_with(root))
			|| path == Path::new("/")
			|| (path.starts_with("/run") && !path.starts_with("/run/media"))
	})
}

#[test]
fn search_skips_system_roots_but_keeps_removable_media() {
	for path in [
		"/",
		"/proc/1",
		"/var/lib/containers",
		"/usr/share",
		"/run/user",
	] {
		assert!(system_directory(&gio::File::for_path(path)));
	}
	for path in ["/home/me/usr", "/run/media/me/drive", "/usr-local", "/tmp"] {
		assert!(!system_directory(&gio::File::for_path(path)));
	}
}
