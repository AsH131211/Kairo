use std::{cell::RefCell, rc::Rc};

use adw::prelude::*;
use gtk::glib::{self, clone};

mod thumbnails;
pub struct Entry {
	thumbnail: Option<std::path::PathBuf>,
	pub info: gio::FileInfo,
	pub location: Option<gio::File>,
	pub sort_name: glib::FilenameCollationKey,
}

impl Entry {
	pub fn in_folder(info: gio::FileInfo, folder: &gio::File) -> glib::BoxedAnyObject {
		let thumbnail = if !info.is_symlink()
			&& info.file_type() == gio::FileType::Regular
			&& info.size() <= 32 * 1024 * 1024
			&& matches!(
				info.content_type().as_deref(),
				Some("image/png" | "image/jpeg")
			) {
			folder.child(info.name()).path()
		} else {
			None
		};
		let entry = Self::wrap(info);
		entry.borrow_mut::<Entry>().thumbnail = thumbnail;
		entry
	}
	pub fn wrap(info: gio::FileInfo) -> glib::BoxedAnyObject {
		Self::at(info, None)
	}

	pub fn at(info: gio::FileInfo, location: Option<gio::File>) -> glib::BoxedAnyObject {
		let name = info.display_name();
		glib::BoxedAnyObject::new(Self {
			thumbnail: None,
			info,
			location,
			sort_name: glib::FilenameCollationKey::from(name),
		})
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
	Item(u32),
	Background,
	Ignore,
}

type ItemBinding = (glib::WeakRef<gtk::Widget>, glib::WeakRef<gtk::ListItem>);

#[derive(Clone, Default)]
pub struct ItemMap {
	entries: Rc<RefCell<Vec<ItemBinding>>>,
}

impl ItemMap {
	fn register(&self, widget: &gtk::Widget, item: &gtk::ListItem) {
		let mut entries = self.entries.borrow_mut();
		entries.retain(|(existing, _)| existing.upgrade().is_some());
		let item_ref = item.downgrade();
		if let Some((_, slot)) = entries
			.iter_mut()
			.find(|(existing, _)| existing.upgrade().as_ref() == Some(widget))
		{
			*slot = item_ref;
		} else {
			entries.push((widget.downgrade(), item_ref));
		}
	}

	fn lookup(&self, widget: &gtk::Widget) -> Option<u32> {
		let entries = self.entries.borrow();
		for (candidate, item) in entries.iter() {
			if candidate.upgrade().as_ref() == Some(widget)
				&& let Some(item) = item.upgrade()
			{
				let pos = item.position();
				if pos != gtk::INVALID_LIST_POSITION {
					return Some(pos);
				}
			}
		}
		None
	}

	pub fn hit_test(&self, view: &impl IsA<gtk::Widget>, x: f64, y: f64) -> HitTarget {
		let Some(picked) = view.pick(x, y, gtk::PickFlags::DEFAULT) else {
			return HitTarget::Background;
		};
		let root = view.upcast_ref::<gtk::Widget>();
		let mut current = Some(picked);
		while let Some(widget) = current {
			if &widget == root {
				break;
			}
			let css = widget.css_name();
			if css == "header" {
				return HitTarget::Ignore;
			}
			if let Some(pos) = self.lookup(&widget) {
				return HitTarget::Item(pos);
			}
			if css == "child"
				&& let Some(child) = widget.first_child()
				&& let Some(pos) = self.lookup(&child)
			{
				return HitTarget::Item(pos);
			}
			if css == "row" {
				let mut cell = widget.first_child();
				while let Some(cell_widget) = cell {
					if let Some(inner) = cell_widget.first_child()
						&& let Some(pos) = self.lookup(&inner)
					{
						return HitTarget::Item(pos);
					}
					cell = cell_widget.next_sibling();
				}
			}
			current = widget.parent();
		}
		HitTarget::Background
	}
}

pub fn grid(selection: &gtk::MultiSelection, zoom: &gtk::Adjustment) -> (gtk::GridView, ItemMap) {
	let map = ItemMap::default();
	let factory = gtk::SignalListItemFactory::new();
	let zoom = zoom.clone();
	factory.connect_setup(move |_, item| {
		let item = item.downcast_ref::<gtk::ListItem>().unwrap();
		let icon = gtk::Image::new();
		zoom
			.bind_property("value", &icon, "pixel-size")
			.sync_create()
			.transform_to(|_, value: f64| Some(value as i32))
			.build();

		let text = label(0.5);
		text.set_yalign(0.0);
		text.set_width_chars(11);
		text.set_max_width_chars(15);
		text.set_single_line_mode(false);
		text.set_wrap(true);
		text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
		text.set_lines(2);
		text.set_justify(gtk::Justification::Center);
		let tile = gtk::Box::new(gtk::Orientation::Vertical, 7);
		tile.append(&icon);
		tile.append(&text);
		item.set_child(Some(&tile));
	});
	factory.connect_bind(clone!(
		#[strong]
		map,
		move |_, item| {
			let item = item.downcast_ref::<gtk::ListItem>().unwrap();
			let entry = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
			let tile = item.child().and_downcast::<gtk::Box>().unwrap();
			let icon = tile.first_child().and_downcast::<gtk::Image>().unwrap();
			let text = tile.last_child().and_downcast::<gtk::Label>().unwrap();
			let data = entry.borrow::<Entry>();
			bind_name(&data.info, &icon, &text);
			if let Some(path) = &data.thumbnail {
				thumbnails::request(path, &data.info, &icon, item, &entry);
			}
			tile.set_tooltip_text(Some(&data.info.display_name()));

			map.register(tile.upcast_ref(), item);
		}
	));

	let grid = gtk::GridView::new(Some(selection.clone()), Some(factory));
	grid.add_css_class("kairo-grid");
	grid.set_max_columns(12);
	grid.set_enable_rubberband(true);
	(grid, map)
}

pub fn details(
	selection: &gtk::MultiSelection,
	zoom: &gtk::Adjustment,
) -> (gtk::ColumnView, ItemMap) {
	let view = gtk::ColumnView::new(Some(selection.clone()));
	view.add_css_class("kairo-details");
	view.set_enable_rubberband(true);

	let map = ItemMap::default();
	let factory = gtk::SignalListItemFactory::new();
	let zoom = zoom.clone();
	factory.connect_setup(move |_, item| {
		let item = item.downcast_ref::<gtk::ListItem>().unwrap();
		let row = gtk::Box::new(gtk::Orientation::Horizontal, 9);
		let icon = gtk::Image::new();
		zoom
			.bind_property("value", &icon, "pixel-size")
			.sync_create()
			.transform_to(|_, value: f64| Some((value / 3.0).round() as i32))
			.build();
		row.append(&icon);
		let text = label(0.0);
		text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
		row.append(&text);
		item.set_child(Some(&row));
	});
	factory.connect_bind(clone!(
		#[strong]
		map,
		move |_, item| {
			let item = item.downcast_ref::<gtk::ListItem>().unwrap();
			let entry = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
			let row = item.child().and_downcast::<gtk::Box>().unwrap();
			let icon = row.first_child().and_downcast::<gtk::Image>().unwrap();
			let text = row.last_child().and_downcast::<gtk::Label>().unwrap();
			let data = entry.borrow::<Entry>();
			bind_name(&data.info, &icon, &text);
			if let Some(path) = &data.thumbnail {
				thumbnails::request(path, &data.info, &icon, item, &entry);
			}

			map.register(row.upcast_ref(), item);
		}
	));

	let name = gtk::ColumnViewColumn::new(Some("Name"), Some(factory));
	name.set_expand(true);
	name.set_resizable(true);
	view.append_column(&name);
	view.append_column(&column("Size", 1.0, |info| {
		if is_directory(info) {
			"—".into()
		} else {
			glib::format_size(info.size().max(0) as u64)
		}
	}));
	view.append_column(&column("Type", 0.0, |info| match info.content_type() {
		Some(kind) => gio::content_type_get_description(&kind),
		None => "Unknown".into(),
	}));
	view.append_column(&column("Modified", 0.0, |info| {
		info
			.modification_date_time()
			.and_then(|date| date.format("%x %H:%M").ok())
			.unwrap_or_else(|| "—".into())
	}));
	(view, map)
}

pub fn is_directory(info: &gio::FileInfo) -> bool {
	info.file_type() == gio::FileType::Directory
}

fn label(xalign: f32) -> gtk::Label {
	gtk::Label::builder()
		.xalign(xalign)
		.ellipsize(gtk::pango::EllipsizeMode::End)
		.single_line_mode(true)
		.build()
}

fn bind_name(info: &gio::FileInfo, icon: &gtk::Image, label: &gtk::Label) {
	let name = info.display_name();
	label.set_label(&name);
	label.set_tooltip_text(Some(&name));
	if let Some(file_icon) = info.icon() {
		icon.set_from_gicon(&file_icon);
	} else {
		icon.set_icon_name(Some("text-x-generic"));
	}
}

fn column(
	title: &str,
	xalign: f32,
	value: fn(&gio::FileInfo) -> glib::GString,
) -> gtk::ColumnViewColumn {
	let factory = gtk::SignalListItemFactory::new();
	factory.connect_setup(move |_, item| {
		let item = item.downcast_ref::<gtk::ListItem>().unwrap();
		let text = label(xalign);
		text.add_css_class("kairo-metadata");
		text.set_margin_start(6);
		text.set_margin_end(6);
		text.set_max_width_chars(25);
		item.set_child(Some(&text));
	});
	factory.connect_bind(move |_, item| {
		let item = item.downcast_ref::<gtk::ListItem>().unwrap();
		let info = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
		let text = item.child().and_downcast::<gtk::Label>().unwrap();
		text.set_label(&value(&info.borrow::<Entry>().info));
	});

	let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
	column.set_resizable(true);
	column
}
