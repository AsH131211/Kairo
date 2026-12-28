use std::{cell::RefCell, path::PathBuf, rc::Rc};

use adw::prelude::*;
use gtk::{glib, glib::clone};
use kairo_fs::{HatchzipInspectError, HatchzipPlan, Job};

use super::Browser;

pub(super) fn show_hatchzip_dialog(
	browser: &Rc<Browser>,
	archive: PathBuf,
	output: Option<PathBuf>,
) {
	let Some(window) = browser.window.upgrade() else {
		return;
	};

	let dialog = adw::Dialog::builder()
		.title("Extract with HatchZip")
		.content_width(470)
		.content_height(520)
		.build();

	let cancel_btn = gtk::Button::builder().label("Cancel").build();
	let extract_btn = gtk::Button::builder()
		.label("Extract")
		.sensitive(false)
		.build();
	extract_btn.add_css_class("suggested-action");

	let header = adw::HeaderBar::new();
	header.set_show_start_title_buttons(false);
	header.set_show_end_title_buttons(false);
	header.pack_start(&cancel_btn);
	header.pack_end(&extract_btn);

	let page = adw::PreferencesPage::new();
	let groups: Rc<RefCell<Vec<adw::PreferencesGroup>>> = Rc::new(RefCell::new(Vec::new()));
	let toolbar = adw::ToolbarView::new();
	toolbar.add_top_bar(&header);
	toolbar.set_content(Some(&page));
	dialog.set_child(Some(&toolbar));

	cancel_btn.connect_clicked(clone!(
		#[weak]
		dialog,
		move |_| {
			dialog.close();
		}
	));

	dialog.present(Some(&window));

	let password_state: Rc<RefCell<Option<kairo_fs::ArchivePassword>>> = Rc::new(RefCell::new(None));
	dialog.connect_closed(clone!(
		#[strong]
		password_state,
		move |_| {
			password_state.borrow_mut().take();
		}
	));
	load_plan(
		browser,
		&dialog,
		&page,
		&groups,
		&extract_btn,
		archive,
		output,
		password_state,
	);
}

#[allow(clippy::too_many_arguments)]
fn load_plan(
	browser: &Rc<Browser>,
	dialog: &adw::Dialog,
	page: &adw::PreferencesPage,
	groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
	extract_btn: &gtk::Button,
	archive: PathBuf,
	custom_output: Option<PathBuf>,
	password_state: Rc<RefCell<Option<kairo_fs::ArchivePassword>>>,
) {
	clear_page(page, groups);
	extract_btn.set_sensitive(false);

	let loading_group = adw::PreferencesGroup::new();
	let loading_row = adw::ActionRow::builder()
		.title("Analyzing archive and disk space…")
		.build();
	let spinner = gtk::Spinner::builder().spinning(true).build();
	loading_row.add_prefix(&spinner);
	loading_group.add(&loading_row);
	add_group(page, groups, loading_group.clone());

	let pwd = password_state.borrow().clone();
	glib::spawn_future_local(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[weak]
		page,
		#[strong]
		groups,
		#[weak]
		extract_btn,
		#[strong]
		password_state,
		async move {
			let inspect_archive = archive.clone();
			let inspect_out = custom_output.clone();
			let result = gio::spawn_blocking(move || {
				kairo_fs::hatchzip_inspect(&inspect_archive, inspect_out.as_deref(), pwd.as_deref())
			})
			.await;

			clear_page(&page, &groups);

			match result {
				Ok(Ok(plan)) => render_plan(
					&browser,
					&dialog,
					&page,
					&groups,
					&extract_btn,
					archive,
					plan,
					password_state,
				),
				Ok(Err(HatchzipInspectError::PasswordNeeded)) => render_password_prompt(
					&browser,
					&dialog,
					&page,
					&groups,
					&extract_btn,
					archive,
					custom_output,
					password_state,
					false,
				),
				Ok(Err(HatchzipInspectError::WrongPassword)) => render_password_prompt(
					&browser,
					&dialog,
					&page,
					&groups,
					&extract_btn,
					archive,
					custom_output,
					password_state,
					true,
				),
				Ok(Err(HatchzipInspectError::Other(msg))) => {
					let group = adw::PreferencesGroup::builder()
						.title("Could Not Open Archive")
						.build();
					let row = adw::ActionRow::builder()
						.title("HatchZip could not inspect this archive")
						.subtitle(&msg)
						.build();
					row.add_prefix(&gtk::Image::from_icon_name("dialog-error-symbolic"));
					group.add(&row);
					add_group(&page, &groups, group);
				}
				Err(_) => {
					browser.toast("HatchZip inspection task stopped unexpectedly.");
					dialog.close();
				}
			}
		}
	));
}

#[allow(clippy::too_many_arguments)]
fn render_password_prompt(
	browser: &Rc<Browser>,
	dialog: &adw::Dialog,
	page: &adw::PreferencesPage,
	groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
	extract_btn: &gtk::Button,
	archive: PathBuf,
	custom_output: Option<PathBuf>,
	password_state: Rc<RefCell<Option<kairo_fs::ArchivePassword>>>,
	wrong: bool,
) {
	let group = adw::PreferencesGroup::builder()
		.title("Encrypted Archive")
		.description(if wrong {
			"Incorrect password. Enter the archive password to continue."
		} else {
			"This archive is encrypted. Enter its password to inspect and extract it."
		})
		.build();

	let entry = gtk::PasswordEntry::builder()
		.show_peek_icon(true)
		.placeholder_text("Archive password")
		.hexpand(true)
		.build();
	let unlock = gtk::Button::builder()
		.label("Unlock")
		.valign(gtk::Align::Center)
		.build();
	unlock.add_css_class("suggested-action");

	let row = adw::ActionRow::builder().title("Password").build();
	row.add_suffix(&entry);
	row.add_suffix(&unlock);
	group.add(&row);
	add_group(page, groups, group);
	dialog.set_focus(Some(&entry));

	let submit_pwd = Rc::new(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[weak]
		page,
		#[strong]
		groups,
		#[weak]
		extract_btn,
		#[weak]
		entry,
		#[strong]
		password_state,
		#[strong]
		archive,
		#[strong]
		custom_output,
		move || {
			let text = entry.text().to_string();
			if text.is_empty() {
				return;
			}
			*password_state.borrow_mut() = Some(text.into());
			entry.set_text("");
			load_plan(
				&browser,
				&dialog,
				&page,
				&groups,
				&extract_btn,
				archive.clone(),
				custom_output.clone(),
				password_state.clone(),
			);
		}
	));

	unlock.connect_clicked(clone!(
		#[strong]
		submit_pwd,
		move |_| submit_pwd()
	));
	entry.connect_activate(clone!(
		#[strong]
		submit_pwd,
		move |_| submit_pwd()
	));
}

#[allow(clippy::too_many_arguments)]
fn render_plan(
	browser: &Rc<Browser>,
	dialog: &adw::Dialog,
	page: &adw::PreferencesPage,
	groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
	extract_btn: &gtk::Button,
	archive: PathBuf,
	plan: HatchzipPlan,
	password_state: Rc<RefCell<Option<kairo_fs::ArchivePassword>>>,
) {
	extract_btn.set_label(if plan.finalizing {
		"Finish"
	} else if plan.resuming {
		"Resume"
	} else {
		"Extract"
	});

	let info_group = adw::PreferencesGroup::builder().title("Archive").build();
	let archive_row = adw::ActionRow::builder()
		.title(&plan.display_name)
		.subtitle(format!(
			"Output size: {} · Remaining: {}",
			glib::format_size(plan.total_size),
			glib::format_size(plan.remaining_size)
		))
		.build();
	archive_row.add_prefix(&gtk::Image::from_icon_name("package-x-generic-symbolic"));
	if !plan.resuming && password_state.borrow().is_some() {
		let verify = gtk::Button::with_label("Verify Archive");
		verify.set_valign(gtk::Align::Center);
		verify.connect_clicked(clone!(
			#[weak]
			browser,
			#[strong]
			archive,
			#[strong]
			password_state,
			#[weak]
			dialog,
			move |_| {
				let password = password_state.borrow_mut().take();
				dialog.close();
				verify_path(&browser, archive.clone(), password);
			}
		));
		archive_row.add_suffix(&verify);
	}
	info_group.add(&archive_row);

	if plan.resuming {
		let resume_row = adw::ActionRow::builder()
			.title("Interrupted extraction found")
			.subtitle(if plan.finalizing {
				"All entries extracted. Finish pending links and archive cleanup."
			} else if plan.keep_locked {
				"Started with Keep Archive enabled"
			} else {
				"Started in In-Place mode — resume or restore back to an archive"
			})
			.build();
		let restore_btn = gtk::Button::builder()
			.label("Restore Archive")
			.valign(gtk::Align::Center)
			.build();
		restore_btn.connect_clicked(clone!(
			#[weak]
			browser,
			#[weak]
			dialog,
			#[strong]
			archive,
			move |btn| {
				btn.set_sensitive(false);
				let restore_path = archive.clone();
				glib::spawn_future_local(clone!(
					#[weak]
					browser,
					#[weak]
					dialog,
					async move {
						let res = gio::spawn_blocking(move || kairo_fs::hatchzip_restore(&restore_path)).await;
						match res {
							Ok(Ok(msg)) => {
								browser.toast(&msg);
								browser.refresh();
								dialog.close();
							}
							Ok(Err(err)) => browser.toast(&format!("Restore failed · {err}")),
							Err(_) => browser.toast("Restore task stopped unexpectedly."),
						}
					}
				));
			}
		));
		if !plan.finalizing {
			resume_row.add_suffix(&restore_btn);
		}
		info_group.add(&resume_row);
	}
	page_add_group(page, groups, info_group);

	let options_group = adw::PreferencesGroup::builder()
		.title("Extraction Options")
		.build();

	let dest_entry = gtk::Entry::builder()
		.text(plan.output.display().to_string())
		.tooltip_text("Press Enter to update the destination and disk space plan")
		.hexpand(true)
		.sensitive(!plan.resuming)
		.valign(gtk::Align::Center)
		.build();
	let dest_row = adw::ActionRow::builder()
		.title("Destination folder")
		.build();
	dest_row.add_suffix(&dest_entry);
	options_group.add(&dest_row);

	let in_place_possible = !plan.resuming && plan.in_place_refusal.is_none();
	let default_in_place = if plan.resuming {
		!plan.keep_locked
	} else {
		plan.in_place_refusal.is_none()
	};
	let in_place_subtitle = if let Some(refusal) = &plan.in_place_refusal {
		format!("Unavailable: {refusal}")
	} else if plan.resuming {
		"Locked to the mode used when this extraction started".to_owned()
	} else {
		"Extracts backward and truncates the archive as it goes to save disk space".to_owned()
	};
	let in_place_switch = adw::SwitchRow::builder()
		.title("Extract in place (free archive space)")
		.subtitle(in_place_subtitle)
		.active(default_in_place)
		.sensitive(in_place_possible)
		.build();
	options_group.add(&in_place_switch);

	let replace_switch = adw::SwitchRow::builder()
		.title("Replace existing files")
		.subtitle(format!(
			"{} conflicting item(s) already exist at destination",
			plan.existing_conflicts.len()
		))
		.active(false)
		.visible(!plan.existing_conflicts.is_empty())
		.build();
	options_group.add(&replace_switch);
	page_add_group(page, groups, options_group);

	let space_group = adw::PreferencesGroup::builder()
		.title("Disk Space Plan")
		.build();
	let free_row = adw::ActionRow::builder()
		.title("Available free space")
		.subtitle(glib::format_size(plan.free))
		.build();
	free_row.add_css_class("property");
	let needed_row = adw::ActionRow::builder().title("Peak space needed").build();
	needed_row.add_css_class("property");
	let after_row = adw::ActionRow::builder()
		.title("Free space after completion")
		.build();
	after_row.add_css_class("property");
	let status_row = adw::ActionRow::builder().title("Status").build();
	status_row.add_css_class("property");
	space_group.add(&free_row);
	space_group.add(&needed_row);
	space_group.add(&after_row);
	space_group.add(&status_row);
	space_group.set_visible(!plan.finalizing);
	page_add_group(page, groups, space_group);

	let update_space_ui = Rc::new(clone!(
		#[weak]
		in_place_switch,
		#[weak]
		replace_switch,
		#[weak]
		needed_row,
		#[weak]
		after_row,
		#[weak]
		status_row,
		#[weak]
		extract_btn,
		#[weak]
		dest_entry,
		#[strong]
		plan,
		move || {
			if plan.finalizing {
				extract_btn.set_sensitive(true);
				return;
			}
			let in_place = in_place_switch.is_active();
			let needed = if in_place {
				plan.needed_in_place
			} else {
				plan.needed_keep
			};
			let after = if in_place {
				plan.free_after_in_place
			} else {
				plan.free_after_keep
			};
			let fits = if in_place {
				plan.in_place_fits
			} else {
				plan.keep_fits
			};
			let mut needed_text = glib::format_size(needed).to_string();
			if in_place && plan.needed_keep > plan.needed_in_place {
				needed_text.push_str(&format!(
					" (saves {} vs normal {})",
					glib::format_size(plan.needed_keep - plan.needed_in_place),
					glib::format_size(plan.needed_keep)
				));
			}
			needed_row.set_subtitle(&needed_text);
			after_row.set_subtitle(&glib::format_size(after));

			let conflicts_ok = plan.existing_conflicts.is_empty() || replace_switch.is_active();
			let destination_committed = dest_entry.text().as_str() == plan.output.to_string_lossy();
			let status_text = if !destination_committed {
				"Press Enter to update the destination and disk space plan.".to_owned()
			} else if !fits {
				format!(
					"Not enough free space (short by {})",
					glib::format_size(needed.saturating_sub(plan.free))
				)
			} else if !conflicts_ok {
				"Destination has existing files — enable Replace existing files or change destination"
					.to_owned()
			} else if in_place && plan.archive_kept_whole {
				"Fits on disk (archive kept whole until end on this filesystem)".to_owned()
			} else if in_place && !plan.reclaims {
				"Fits on disk (output is on another disk — archive freed at completion)".to_owned()
			} else {
				"Ready — fits on disk".to_owned()
			};
			status_row.set_subtitle(&status_text);
			extract_btn.set_sensitive(fits && conflicts_ok && destination_committed);
		}
	));

	update_space_ui();
	dest_entry.connect_changed(clone!(
		#[strong]
		update_space_ui,
		move |_| update_space_ui()
	));
	in_place_switch.connect_active_notify(clone!(
		#[strong]
		update_space_ui,
		move |_| update_space_ui()
	));
	replace_switch.connect_active_notify(clone!(
		#[strong]
		update_space_ui,
		move |_| update_space_ui()
	));

	let extract_handler = Rc::new(RefCell::new(None));
	dest_entry.connect_activate(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[weak]
		page,
		#[strong]
		groups,
		#[weak]
		extract_btn,
		#[strong]
		archive,
		#[strong]
		password_state,
		#[strong]
		extract_handler,
		move |entry| {
			let value = entry.text();
			let value = value.trim();
			if !value.starts_with('/') && !value.starts_with("~/") {
				browser.toast("Enter an absolute destination folder path.");
				return;
			}
			let Some(path) = super::desktop::location_file(value).path() else {
				return;
			};
			if let Some(handler) = extract_handler.take() {
				extract_btn.disconnect(handler);
			}
			load_plan(
				&browser,
				&dialog,
				&page,
				&groups,
				&extract_btn,
				archive.clone(),
				Some(path),
				password_state.clone(),
			);
		}
	));

	let handler = extract_btn.connect_clicked(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[weak]
		in_place_switch,
		#[weak]
		replace_switch,
		#[strong]
		archive,
		#[strong]
		password_state,
		move |_| {
			let destination = plan.output.clone();
			let keep_archive = !in_place_switch.is_active();
			let replace_existing = replace_switch.is_active();
			let password = password_state.borrow_mut().take();
			dialog.close();
			browser.submit(
				Job::HatchzipExtract {
					archive: archive.clone(),
					destination,
					keep_archive,
					replace_existing,
					password,
				},
				1,
				"Extracting (HatchZip)",
			);
			show_progress(&browser);
		}
	));
	extract_handler.replace(Some(handler));
}

fn add_group(
	page: &adw::PreferencesPage,
	groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
	group: adw::PreferencesGroup,
) {
	page.add(&group);
	groups.borrow_mut().push(group);
}

fn page_add_group(
	page: &adw::PreferencesPage,
	groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
	group: adw::PreferencesGroup,
) {
	add_group(page, groups, group);
}

fn clear_page(page: &adw::PreferencesPage, groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>) {
	for group in groups.borrow_mut().drain(..) {
		page.remove(&group);
	}
}

pub(super) fn interrupted(browser: &Rc<Browser>) {
	glib::spawn_future_local(clone!(
		#[weak]
		browser,
		async move {
			let Ok(paths) = gio::spawn_blocking(kairo_fs::interrupted_archives).await else {
				browser.toast("Could not read extraction records");
				return;
			};
			if paths.is_empty() {
				browser.toast("No interrupted extractions found");
				return;
			}
			let Some(window) = browser.window.upgrade() else {
				return;
			};
			let dialog = adw::Dialog::builder()
				.title("Interrupted Extractions")
				.content_width(480)
				.content_height(360)
				.build();
			let toolbar = adw::ToolbarView::new();
			toolbar.add_top_bar(&adw::HeaderBar::new());
			let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
			for path in paths {
				let button = gtk::Button::with_label(&path.display().to_string());
				button.connect_clicked(clone!(
					#[weak]
					browser,
					#[weak]
					dialog,
					move |_| {
						dialog.close();
						show_hatchzip_dialog(&browser, path.clone(), None);
					}
				));
				list.append(&button);
			}
			toolbar.set_content(Some(&super::scroller(&list)));
			dialog.set_child(Some(&toolbar));
			dialog.present(Some(&window));
		}
	));
}

pub(super) fn verify(browser: &Rc<Browser>) {
	let Some(path) = browser
		.selected_entries()
		.first()
		.and_then(|(f, _)| f.path())
	else {
		return;
	};
	verify_path(browser, path, None);
}
fn verify_path(browser: &Rc<Browser>, path: PathBuf, password: Option<kairo_fs::ArchivePassword>) {
	browser.toast("Verifying archive…");
	glib::spawn_future_local(clone!(
		#[weak]
		browser,
		async move {
			match gio::spawn_blocking(move || kairo_fs::verify_archive(&path, password.as_deref())).await
			{
				Ok(Ok(msg)) => browser.toast(&msg),
				Ok(Err(e)) => browser.toast(&format!("Verification failed · {e}")),
				Err(_) => browser.toast("Verification stopped unexpectedly"),
			}
		}
	));
}

fn show_progress(browser: &Rc<Browser>) {
	let Some(window) = browser.window.upgrade() else {
		return;
	};
	let Some(cancel) = browser.operation.borrow().clone() else {
		return;
	};
	let dialog = adw::Dialog::builder()
		.title("Extracting with HatchZip")
		.content_width(440)
		.build();
	let toolbar = adw::ToolbarView::new();
	toolbar.add_top_bar(&adw::HeaderBar::new());
	let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
	body.set_margin_start(20);
	body.set_margin_end(20);
	body.set_margin_top(12);
	body.set_margin_bottom(20);
	let label = gtk::Label::new(None);
	label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
	let bar = gtk::ProgressBar::new();
	browser
		.progress
		.bind_property("fraction", &bar, "fraction")
		.sync_create()
		.build();
	browser
		.progress
		.bind_property("text", &label, "label")
		.sync_create()
		.build();
	let pause = gtk::Button::with_label("Pause");
	pause.connect_clicked(move |b| {
		b.set_sensitive(false);
		cancel.cancel();
	});
	body.append(&label);
	body.append(&bar);
	body.append(&pause);
	toolbar.set_content(Some(&body));
	dialog.set_child(Some(&toolbar));
	let id = browser.progress.connect_visible_notify(clone!(
		#[weak]
		dialog,
		move |p| {
			if !p.is_visible() {
				dialog.close();
			}
		}
	));
	let id = RefCell::new(Some(id));
	dialog.connect_closed(clone!(
		#[weak]
		browser,
		move |_| {
			if let Some(id) = id.take() {
				browser.progress.disconnect(id);
			}
		}
	));
	dialog.present(Some(&window));
}
