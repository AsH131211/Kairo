mod bookmarks;
mod history;
mod views;
mod window;

use adw::prelude::*;
use gtk::glib;

fn main() -> glib::ExitCode {
	if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--kairo-fs-helper")) {
		return kairo_fs::helper_main();
	}

	let app = adw::Application::builder()
		.application_id("io.github.kairo.FileManager")
		.flags(gio::ApplicationFlags::HANDLES_OPEN)
		.build();

	app.connect_startup(|_| {
		let styles = gtk::CssProvider::new();
		styles.load_from_data(include_str!("../resources/style.css"));
		if let Some(display) = gtk::gdk::Display::default() {
			gtk::style_context_add_provider_for_display(
				&display,
				&styles,
				gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
			);
		}
	});

	app.connect_activate(|app| {
		if let Some(window) = app.active_window() {
			window.present();
		} else {
			window::open(app, gio::File::for_path(glib::home_dir()));
		}
	});
	app.connect_open(|app, folders, _| {
		for folder in folders {
			window::open(app, folder.clone());
		}
	});

	app.run()
}
