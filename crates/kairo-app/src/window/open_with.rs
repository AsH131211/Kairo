use std::{cell::RefCell, collections::HashSet, rc::Rc};

use adw::prelude::*;
use gtk::{glib, glib::clone};

use super::Browser;

pub(super) fn content_type_for(info: &gio::FileInfo) -> String {
	info
		.content_type()
		.map(|kind| kind.to_string())
		.unwrap_or_else(|| {
			gio::content_type_guess(Some(info.name()), None)
				.0
				.to_string()
		})
}

pub(super) fn recommended_apps(content_type: &str) -> Vec<gio::AppInfo> {
	let mut seen = HashSet::new();
	let mut apps = Vec::new();
	for app in gio::AppInfo::recommended_for_type(content_type) {
		let Some(id) = app.id() else { continue };
		if app.should_show() && seen.insert(id.to_string()) {
			apps.push(app);
			if apps.len() == 6 {
				break;
			}
		}
	}
	apps
}

pub(super) fn find_app_by_id(app_id: &str) -> Option<gio::AppInfo> {
	gio::AppInfo::all()
		.into_iter()
		.find(|app| app.id().as_deref() == Some(app_id))
}

pub(super) fn launch_with_app(browser: &Rc<Browser>, file: gio::File, app: gio::AppInfo) {
	glib::spawn_future_local(clone!(
		#[weak]
		browser,
		async move {
			let context = gtk::gdk::Display::default().map(|display| display.app_launch_context());
			let uri = file.uri();
			if let Err(error) = app.launch_uris_future(&[&uri], context.as_ref()).await {
				browser.toast(&format!(
					"Could not open with {} · {error}",
					app.display_name()
				));
			}
		}
	));
}

pub(super) fn show_open_with_dialog(browser: &Rc<Browser>, file: gio::File, info: gio::FileInfo) {
	let Some(window) = browser.window.upgrade() else {
		return;
	};
	let content_type = content_type_for(&info);
	let type_desc = gio::content_type_get_description(&content_type);

	let recommended = gio::AppInfo::recommended_for_type(&content_type);
	let mut seen = HashSet::new();
	let mut entries: Vec<(gio::AppInfo, bool)> = Vec::new();
	for app in recommended {
		if app.should_show() {
			let key = app_key(&app);
			if seen.insert(key) {
				entries.push((app, true));
			}
		}
	}
	let mut others: Vec<gio::AppInfo> = gio::AppInfo::all()
		.into_iter()
		.filter(|app| app.should_show() && seen.insert(app_key(app)))
		.collect();
	others.sort_by_cached_key(|app| glib::casefold(app.display_name()).to_string());
	entries.extend(others.into_iter().map(|app| (app, false)));

	let dialog = adw::Dialog::builder()
		.title("Open With")
		.content_width(430)
		.content_height(520)
		.build();

	let open_button = gtk::Button::builder()
		.label("Open")
		.sensitive(false)
		.build();
	open_button.add_css_class("suggested-action");
	let cancel_button = gtk::Button::builder().label("Cancel").build();
	cancel_button.connect_clicked(clone!(
		#[weak]
		dialog,
		move |_| {
			dialog.close();
		}
	));

	let header = adw::HeaderBar::new();
	header.set_show_end_title_buttons(false);
	header.set_show_start_title_buttons(false);
	header.pack_start(&cancel_button);
	header.pack_end(&open_button);

	let subtitle = gtk::Label::builder()
		.label(format!("{} · {type_desc}", info.display_name()))
		.xalign(0.0)
		.ellipsize(gtk::pango::EllipsizeMode::End)
		.build();
	subtitle.add_css_class("dim-label");

	let search = gtk::SearchEntry::builder()
		.placeholder_text("Filter applications…")
		.hexpand(true)
		.build();

	let list = gtk::ListBox::builder()
		.selection_mode(gtk::SelectionMode::Single)
		.build();
	list.add_css_class("boxed-list");

	let rows_meta: Rc<RefCell<Vec<(gtk::ListBoxRow, gio::AppInfo, String)>>> =
		Rc::new(RefCell::new(Vec::new()));

	for (app, is_recommended) in &entries {
		let mut desc = app.description().map(|s| s.to_string()).unwrap_or_default();
		if *is_recommended {
			desc = if desc.is_empty() {
				"Recommended".to_owned()
			} else {
				format!("Recommended · {desc}")
			};
		}

		let row = adw::ActionRow::builder()
			.title(app.display_name())
			.subtitle(desc)
			.activatable(false)
			.build();
		let icon = if let Some(gicon) = app.icon() {
			gtk::Image::from_gicon(&gicon)
		} else {
			gtk::Image::from_icon_name("application-x-executable-symbolic")
		};
		icon.set_pixel_size(24);
		row.add_prefix(&icon);

		let search_blob = glib::casefold(format!(
			"{} {}",
			app.display_name(),
			app.description().unwrap_or_default()
		))
		.to_string();
		list.append(&row);
		rows_meta.borrow_mut().push((
			row.clone().upcast::<gtk::ListBoxRow>(),
			app.clone(),
			search_blob,
		));
	}

	let scrolled = gtk::ScrolledWindow::builder()
		.child(&list)
		.vexpand(true)
		.build();

	let always_switch = adw::SwitchRow::builder()
		.title("Always use this application")
		.subtitle(format!("Set as default for {type_desc}"))
		.build();
	let switch_list = gtk::ListBox::builder()
		.selection_mode(gtk::SelectionMode::None)
		.build();
	switch_list.add_css_class("boxed-list");
	switch_list.append(&always_switch);

	let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
	body.set_margin_start(16);
	body.set_margin_end(16);
	body.set_margin_top(12);
	body.set_margin_bottom(16);
	body.append(&subtitle);
	body.append(&search);
	body.append(&scrolled);
	body.append(&switch_list);

	let toolbar = adw::ToolbarView::new();
	toolbar.add_top_bar(&header);
	toolbar.set_content(Some(&body));
	dialog.set_child(Some(&toolbar));

	let selected_app: Rc<RefCell<Option<gio::AppInfo>>> = Rc::new(RefCell::new(None));
	if let Some((first_row, first_app, _)) = rows_meta.borrow().first() {
		list.select_row(Some(first_row));
		*selected_app.borrow_mut() = Some(first_app.clone());
		open_button.set_sensitive(true);
	}

	list.connect_row_selected(clone!(
		#[strong]
		rows_meta,
		#[strong]
		selected_app,
		#[weak]
		open_button,
		move |_, row| {
			let app = row.and_then(|target| {
				rows_meta
					.borrow()
					.iter()
					.find(|(candidate, _, _)| candidate == target)
					.map(|(_, app, _)| app.clone())
			});
			open_button.set_sensitive(app.is_some());
			*selected_app.borrow_mut() = app;
		}
	));

	search.connect_search_changed(clone!(
		#[strong]
		rows_meta,
		move |entry| {
			let query = glib::casefold(entry.text()).to_string();
			for (row, _, blob) in rows_meta.borrow().iter() {
				row.set_visible(query.is_empty() || blob.contains(&query));
			}
		}
	));

	let accept = Rc::new(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[strong]
		selected_app,
		#[weak]
		always_switch,
		move || {
			let Some(app) = selected_app.borrow().clone() else {
				return;
			};
			if always_switch.is_active()
				&& let Err(error) = app.set_as_default_for_type(&content_type)
			{
				browser.toast(&format!("Could not set default application · {error}"));
			}
			launch_with_app(&browser, file.clone(), app);
			dialog.close();
		}
	));

	open_button.connect_clicked(clone!(
		#[strong]
		accept,
		move |_| accept()
	));

	let double_click = gtk::GestureClick::builder().button(1).build();
	double_click.connect_released(clone!(
		#[strong]
		accept,
		move |_, n_press, _, _| {
			if n_press == 2 {
				accept();
			}
		}
	));
	list.add_controller(double_click);

	dialog.present(Some(&window));
}

fn app_key(app: &gio::AppInfo) -> String {
	app
		.id()
		.map(|id| id.to_string())
		.unwrap_or_else(|| app.display_name().to_string())
}
