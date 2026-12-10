use std::{
	cell::Cell,
	fs,
	path::{Path, PathBuf},
	rc::Rc,
	sync::Arc,
	time::Duration,
};

use adw::prelude::*;
use gtk::{glib, glib::clone};
use kairo_fs::{AdminSession, Job, StatsProgress, StatsSnapshot, scan_stats};

use super::{Browser, desktop, open_with, sudo};

pub(super) fn show_properties(
	browser: &Rc<Browser>,
	files: Vec<gio::File>,
	fallback_folder: Option<gio::File>,
) {
	let Some(window) = browser.window.upgrade() else {
		return;
	};
	let targets = if files.is_empty() {
		match fallback_folder {
			Some(folder) => vec![folder],
			None => return,
		}
	} else {
		files
	};

	let dialog = adw::Dialog::builder()
		.title("Properties")
		.content_width(470)
		.content_height(580)
		.build();

	let header = adw::HeaderBar::new();
	let page = adw::PreferencesPage::new();
	let toolbar = adw::ToolbarView::new();
	toolbar.add_top_bar(&header);
	toolbar.set_content(Some(&page));
	dialog.set_child(Some(&toolbar));

	let cancel = gio::Cancellable::new();
	dialog.connect_closed(clone!(
		#[strong]
		cancel,
		move |_| cancel.cancel()
	));

	let loading_group = adw::PreferencesGroup::new();
	let loading_row = adw::ActionRow::builder()
		.title("Loading properties…")
		.build();
	let spinner = gtk::Spinner::builder().spinning(true).build();
	loading_row.add_prefix(&spinner);
	loading_group.add(&loading_row);
	page.add(&loading_group);

	dialog.present(Some(&window));

	glib::spawn_future_local(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[weak]
		page,
		#[weak]
		loading_group,
		#[strong]
		cancel,
		async move {
			let mut infos = Vec::with_capacity(targets.len());
			for file in &targets {
				match file
					.query_info_future(
						"standard::*,time::*,unix::*,owner::*",
						gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
						glib::Priority::DEFAULT,
					)
					.await
				{
					Ok(info) => infos.push((file.clone(), info)),
					Err(error) if sudo::is_permission_denied(&error) && file.path().is_some() => {
						let path = file.path().unwrap();
						let Some(session) = sudo::ensure_admin(
							&browser,
							&format!(
								"Enter your sudo password to view properties for {}.",
								file.parse_name()
							),
						)
						.await
						else {
							dialog.close();
							return;
						};
						match session.stat(path).await {
							Ok(entry) => infos.push((file.clone(), entry.to_file_info())),
							Err(error) => {
								browser.toast(&format!("Could not read properties · {error}"));
								dialog.close();
								return;
							}
						}
					}
					Err(error) => {
						browser.toast(&format!("Could not read properties · {error}"));
						dialog.close();
						return;
					}
				}
			}
			page.remove(&loading_group);
			populate_properties(&browser, &dialog, &page, infos, cancel);
		}
	));
}

fn populate_properties(
	browser: &Rc<Browser>,
	dialog: &adw::Dialog,
	page: &adw::PreferencesPage,
	items: Vec<(gio::File, gio::FileInfo)>,
	cancel: gio::Cancellable,
) {
	if items.len() == 1 {
		let (file, info) = items.into_iter().next().unwrap();
		populate_single(browser, dialog, page, file, info, cancel);
	} else {
		populate_multiple(browser, dialog, page, items, cancel);
	}
}

fn populate_single(
	browser: &Rc<Browser>,
	dialog: &adw::Dialog,
	page: &adw::PreferencesPage,
	file: gio::File,
	info: gio::FileInfo,
	cancel: gio::Cancellable,
) {
	let display_name = if file.uri() == "trash:///" {
		"Trash".to_owned()
	} else {
		info.display_name().to_string()
	};
	dialog.set_title(&format!("{display_name} — Properties"));

	let is_dir = info.file_type() == gio::FileType::Directory;
	let is_symlink = info.is_symlink();
	let content_type = open_with::content_type_for(&info);
	let type_label = if is_symlink {
		format!(
			"Symbolic link ({})",
			gio::content_type_get_description(&content_type)
		)
	} else if is_dir {
		"Folder".to_owned()
	} else {
		format!(
			"{} ({content_type})",
			gio::content_type_get_description(&content_type)
		)
	};

	let header_group = adw::PreferencesGroup::new();
	let banner = adw::ActionRow::builder()
		.title(&display_name)
		.subtitle(&type_label)
		.build();
	let icon = if let Some(gicon) = info.icon() {
		gtk::Image::from_gicon(&gicon)
	} else if is_dir {
		gtk::Image::from_icon_name("folder-symbolic")
	} else {
		gtk::Image::from_icon_name("text-x-generic-symbolic")
	};
	icon.set_pixel_size(40);
	banner.add_prefix(&icon);
	header_group.add(&banner);
	page.add(&header_group);

	let general = adw::PreferencesGroup::builder().title("General").build();
	let location = file
		.parent()
		.map(|parent| parent.parse_name().to_string())
		.unwrap_or_else(|| "/".to_owned());
	let location_row = info_row("Location", &location);
	let copy_loc = gtk::Button::builder()
		.icon_name("edit-copy-symbolic")
		.tooltip_text("Copy location path")
		.valign(gtk::Align::Center)
		.build();
	copy_loc.add_css_class("flat");
	copy_loc.connect_clicked(clone!(
		#[weak]
		browser,
		#[strong]
		location,
		move |_| {
			desktop::set_text_clipboard(&location);
			browser.toast("Copied location to clipboard.");
		}
	));
	location_row.add_suffix(&copy_loc);
	general.add(&location_row);

	let local_path = file.path();
	if is_dir && let Some(path) = local_path.clone() {
		let size_row = info_row("Size", "Calculating…");
		let contains_row = info_row("Contains", "Scanning folder…");
		general.add(&size_row);
		general.add(&contains_row);
		start_stats_scan(
			browser.admin.borrow().clone(),
			vec![path],
			false,
			cancel,
			size_row,
			Some(contains_row),
			None,
		);
	} else {
		let size = info.size().max(0) as u64;
		general.add(&info_row("Size", &format_size_exact(size)));
		if info.has_attribute("unix::blocks") {
			let blocks = info.attribute_uint64("unix::blocks");
			let disk_bytes = blocks.saturating_mul(512);
			general.add(&info_row("Size on disk", &format_size_exact(disk_bytes)));
		}
	}

	if is_symlink && let Some(path) = local_path.as_ref() {
		let target_text = match fs::read_link(path) {
			Ok(target) => {
				let target_exists = fs::metadata(path).is_ok();
				if target_exists {
					target.display().to_string()
				} else {
					format!("{} (broken link)", target.display())
				}
			}
			Err(error) => format!("Unavailable ({error})"),
		};
		general.add(&info_row("Link target", &target_text));
	}

	if !is_dir
		&& !is_symlink
		&& let Some(default_app) = gio::AppInfo::default_for_type(&content_type, false)
	{
		let app_row = info_row("Opens with", &default_app.display_name());
		let change = gtk::Button::builder()
			.label("Change…")
			.valign(gtk::Align::Center)
			.build();
		change.connect_clicked(clone!(
			#[weak]
			browser,
			#[weak]
			dialog,
			#[strong]
			file,
			#[strong]
			info,
			move |_| {
				dialog.close();
				open_with::show_open_with_dialog(&browser, file.clone(), info.clone());
			}
		));
		app_row.add_suffix(&change);
		general.add(&app_row);
	}

	if let Some(modified) = format_timestamp(&info, "time::modified") {
		general.add(&info_row("Modified", &modified));
	}
	if let Some(created) = format_timestamp(&info, "time::created") {
		general.add(&info_row("Created", &created));
	}
	if let Some(accessed) = format_timestamp(&info, "time::access") {
		general.add(&info_row("Accessed", &accessed));
	}
	general.add(&info_row(
		"Hidden",
		if info.is_hidden() { "Yes" } else { "No" },
	));
	page.add(&general);

	if let Some(path) = local_path
		&& info.has_attribute("unix::mode")
	{
		let perms = build_permissions_group(browser, &path, &info, is_dir, is_symlink);
		page.add(&perms);
	}
}

fn populate_multiple(
	browser: &Rc<Browser>,
	dialog: &adw::Dialog,
	page: &adw::PreferencesPage,
	items: Vec<(gio::File, gio::FileInfo)>,
	cancel: gio::Cancellable,
) {
	let total = items.len();
	let mut dir_count = 0usize;
	let mut file_count = 0usize;
	for (_, info) in &items {
		if info.file_type() == gio::FileType::Directory {
			dir_count += 1;
		} else {
			file_count += 1;
		}
	}
	dialog.set_title(&format!("{total} items — Properties"));

	let header_group = adw::PreferencesGroup::new();
	let banner = adw::ActionRow::builder()
		.title(format!("{total} items selected"))
		.subtitle(format!("{file_count} file(s), {dir_count} folder(s)"))
		.build();
	let icon = gtk::Image::from_icon_name("edit-copy-symbolic");
	icon.set_pixel_size(36);
	banner.add_prefix(&icon);
	header_group.add(&banner);
	page.add(&header_group);

	let general = adw::PreferencesGroup::builder().title("General").build();
	if let Some(location) = items
		.first()
		.and_then(|(file, _)| file.parent())
		.map(|parent| parent.parse_name().to_string())
	{
		let location_row = info_row("Location", &location);
		let copy_loc = gtk::Button::builder()
			.icon_name("edit-copy-symbolic")
			.tooltip_text("Copy location path")
			.valign(gtk::Align::Center)
			.build();
		copy_loc.add_css_class("flat");
		copy_loc.connect_clicked(clone!(
			#[weak]
			browser,
			#[strong]
			location,
			move |_| {
				desktop::set_text_clipboard(&location);
				browser.toast("Copied location to clipboard.");
			}
		));
		location_row.add_suffix(&copy_loc);
		general.add(&location_row);
	}

	let paths: Vec<PathBuf> = items.iter().filter_map(|(file, _)| file.path()).collect();
	if !paths.is_empty() {
		let size_row = info_row("Total size", "Calculating…");
		let disk_row = info_row("Size on disk", "Calculating…");
		let contains_row = info_row("Contains", "Scanning…");
		general.add(&size_row);
		general.add(&disk_row);
		general.add(&contains_row);
		start_stats_scan(
			browser.admin.borrow().clone(),
			paths,
			true,
			cancel,
			size_row,
			Some(contains_row),
			Some(disk_row),
		);
	}
	page.add(&general);
}

fn start_stats_scan(
	admin: Option<Arc<AdminSession>>,
	paths: Vec<PathBuf>,
	include_roots: bool,
	cancel: gio::Cancellable,
	size_row: adw::ActionRow,
	contains_row: Option<adw::ActionRow>,
	disk_row: Option<adw::ActionRow>,
) {
	let progress = Arc::new(StatsProgress::default());
	let worker_progress = progress.clone();
	let worker_cancel = cancel.clone();
	gio::spawn_blocking(move || {
		scan_stats(
			paths.clone(),
			&worker_cancel,
			&worker_progress,
			include_roots,
		);
		let snap = worker_progress.snapshot();
		if snap.unreadable > 0
			&& !worker_cancel.is_cancelled()
			&& let Some(session) = admin.filter(|s| s.is_alive())
			&& let Ok(admin_snap) = session.scan_stats_blocking(paths, include_roots)
		{
			use std::sync::atomic::Ordering;
			worker_progress
				.files
				.store(admin_snap.files, Ordering::Relaxed);
			worker_progress
				.folders
				.store(admin_snap.folders, Ordering::Relaxed);
			worker_progress
				.symlinks
				.store(admin_snap.symlinks, Ordering::Relaxed);
			worker_progress
				.total_bytes
				.store(admin_snap.total_bytes, Ordering::Relaxed);
			worker_progress
				.allocated_bytes
				.store(admin_snap.allocated_bytes, Ordering::Relaxed);
			worker_progress
				.unreadable
				.store(admin_snap.unreadable, Ordering::Relaxed);
			worker_progress.done.store(true, Ordering::Release);
		}
	});

	let weak_size = size_row.downgrade();
	let apply = move |snap: StatsSnapshot| {
		let suffix = if snap.done { "" } else { " (scanning…)" };
		size_row.set_subtitle(&format!("{}{suffix}", format_size_exact(snap.total_bytes)));
		if let Some(disk_row) = &disk_row {
			disk_row.set_subtitle(&format_size_exact(snap.allocated_bytes));
		}
		if let Some(contains_row) = &contains_row {
			let mut parts = vec![
				format!("{} files", snap.files),
				format!("{} folders", snap.folders),
			];
			if snap.symlinks > 0 {
				parts.push(format!("{} links", snap.symlinks));
			}
			if snap.unreadable > 0 {
				parts.push(format!("{} unreadable", snap.unreadable));
			}
			contains_row.set_subtitle(&parts.join(", "));
		}
	};

	glib::timeout_add_local(
		Duration::from_millis(100),
		clone!(
			#[strong]
			progress,
			#[strong]
			cancel,
			#[strong]
			weak_size,
			move || {
				if cancel.is_cancelled() || weak_size.upgrade().is_none() {
					return glib::ControlFlow::Break;
				}
				let snap = progress.snapshot();
				apply(snap);
				if snap.done {
					glib::ControlFlow::Break
				} else {
					glib::ControlFlow::Continue
				}
			}
		),
	);
}

fn build_permissions_group(
	browser: &Rc<Browser>,
	path: &Path,
	info: &gio::FileInfo,
	is_dir: bool,
	is_symlink: bool,
) -> adw::PreferencesGroup {
	let group = adw::PreferencesGroup::builder()
		.title("Permissions")
		.build();

	let owner = info
		.attribute_string("owner::user")
		.unwrap_or_else(|| "—".into());
	let owner_group = info
		.attribute_string("owner::group")
		.unwrap_or_else(|| "—".into());
	group.add(&info_row(
		"Owner / Group",
		&format!("{owner} : {owner_group}"),
	));

	let initial_mode = info.attribute_uint32("unix::mode") & 0o7777;
	let mode_state = Rc::new(Cell::new(initial_mode));
	let mode_row = info_row("Access mode", &format_mode(initial_mode));
	group.add(&mode_row);

	if is_symlink {
		group.set_description(Some(
			"Permissions apply to the link target, not the link itself.",
		));
		return group;
	}

	let updating = Rc::new(Cell::new(false));
	let exec_switch = (!is_dir).then(|| {
		adw::SwitchRow::builder()
			.title("Executable as program")
			.active(initial_mode & 0o100 != 0)
			.build()
	});

	let classes: [(&str, u32); 3] = [("Owner", 6), ("Group", 3), ("Others", 0)];
	let class_buttons: Rc<Vec<(u32, [gtk::ToggleButton; 3])>> = Rc::new(
		classes
			.into_iter()
			.map(|(title, shift)| {
				let row = adw::ActionRow::builder().title(title).build();
				let controls = gtk::Box::new(gtk::Orientation::Horizontal, 0);
				controls.add_css_class("linked");
				controls.set_valign(gtk::Align::Center);
				let read = perm_button("Read", initial_mode & (0o4 << shift) != 0);
				let write = perm_button("Write", initial_mode & (0o2 << shift) != 0);
				let exec = perm_button("Exec", initial_mode & (0o1 << shift) != 0);
				controls.append(&read);
				controls.append(&write);
				controls.append(&exec);
				row.add_suffix(&controls);
				group.add(&row);
				(shift, [read, write, exec])
			})
			.collect(),
	);

	let weak_exec = exec_switch.as_ref().map(|s| s.downgrade());
	let sync_ui = Rc::new(clone!(
		#[strong]
		updating,
		#[strong]
		mode_state,
		#[weak]
		mode_row,
		#[strong]
		class_buttons,
		#[strong]
		weak_exec,
		move |mode: u32| {
			updating.set(true);
			mode_state.set(mode);
			mode_row.set_subtitle(&format_mode(mode));
			for (shift, buttons) in class_buttons.iter() {
				buttons[0].set_active(mode & (0o4 << shift) != 0);
				buttons[1].set_active(mode & (0o2 << shift) != 0);
				buttons[2].set_active(mode & (0o1 << shift) != 0);
			}
			if let Some(switch) = weak_exec.as_ref().and_then(glib::WeakRef::upgrade) {
				switch.set_active(mode & 0o100 != 0);
			}
			updating.set(false);
		}
	));

	let path = path.to_path_buf();
	let apply_mode = Rc::new(clone!(
		#[weak]
		browser,
		#[strong]
		mode_state,
		#[strong]
		sync_ui,
		#[strong]
		path,
		move |new_mode: u32| {
			let previous = mode_state.get();
			sync_ui(new_mode);
			glib::spawn_future_local(clone!(
				#[weak]
				browser,
				#[strong]
				sync_ui,
				#[strong]
				path,
				async move {
					let job = Job::SetPermissions {
						path: path.clone(),
						mode: new_mode,
					};
					let mut outcome = kairo_fs::run(
						job.clone(),
						gio::Cancellable::new(),
						Arc::new(kairo_fs::Progress::default()),
					)
					.await;
					if outcome.permission_denied
						&& outcome.completed == 0
						&& let Some(session) = sudo::ensure_admin(
							&browser,
							&format!(
								"Enter your sudo password to change permissions on {}.",
								path.display()
							),
						)
						.await
					{
						outcome = session.run_job(job).await;
					}
					if let Some(error) = outcome.error {
						sync_ui(previous);
						browser.toast(&format!("Could not update permissions · {error}"));
					}
				}
			));
		}
	));

	for (shift, buttons) in class_buttons.iter() {
		for (bit_offset, button) in [
			(0o4u32, &buttons[0]),
			(0o2, &buttons[1]),
			(0o1, &buttons[2]),
		] {
			let mask = bit_offset << shift;
			button.connect_toggled(clone!(
				#[strong]
				updating,
				#[strong]
				mode_state,
				#[strong]
				apply_mode,
				move |btn| {
					if updating.get() {
						return;
					}
					let current = mode_state.get();
					let next = if btn.is_active() {
						current | mask
					} else {
						current & !mask
					};
					apply_mode(next);
				}
			));
		}
	}

	if let Some(switch) = &exec_switch {
		switch.connect_active_notify(clone!(
			#[strong]
			updating,
			#[strong]
			mode_state,
			#[strong]
			apply_mode,
			move |switch| {
				if updating.get() {
					return;
				}
				let current = mode_state.get();
				let next = if switch.is_active() {
					current | 0o111
				} else {
					current & !0o111
				};
				apply_mode(next);
			}
		));
		group.add(switch);
	}

	group
}

fn perm_button(label: &str, active: bool) -> gtk::ToggleButton {
	let button = gtk::ToggleButton::builder()
		.label(label)
		.active(active)
		.build();
	button.add_css_class("kairo-perm-btn");
	button
}

fn info_row(title: &str, value: &str) -> adw::ActionRow {
	let row = adw::ActionRow::builder()
		.title(title)
		.subtitle(value)
		.subtitle_selectable(true)
		.build();
	row.add_css_class("property");
	row
}

fn format_size_exact(bytes: u64) -> String {
	format!(
		"{} ({} bytes)",
		glib::format_size(bytes),
		format_thousands(bytes)
	)
}

fn format_thousands(value: u64) -> String {
	let digits = value.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (index, ch) in digits.chars().rev().enumerate() {
		if index > 0 && index % 3 == 0 {
			out.push(',');
		}
		out.push(ch);
	}
	out.chars().rev().collect()
}

fn format_timestamp(info: &gio::FileInfo, attribute: &str) -> Option<String> {
	if !info.has_attribute(attribute) {
		return None;
	}
	let secs = info.attribute_uint64(attribute) as i64;
	if secs <= 0 {
		return None;
	}
	let dt = glib::DateTime::from_unix_local(secs).ok()?;
	dt.format("%x %X").ok().map(|s| s.to_string())
}

fn format_mode(mode: u32) -> String {
	let triplet = |shift: u32| -> String {
		let r = if mode & (0o4 << shift) != 0 { 'r' } else { '-' };
		let w = if mode & (0o2 << shift) != 0 { 'w' } else { '-' };
		let x = if mode & (0o1 << shift) != 0 { 'x' } else { '-' };
		format!("{r}{w}{x}")
	};
	format!(
		"{:04o} ({}{}{})",
		mode & 0o7777,
		triplet(6),
		triplet(3),
		triplet(0)
	)
}
