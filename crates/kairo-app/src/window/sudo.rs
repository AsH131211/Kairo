use std::{
	cell::{Cell, RefCell},
	fs::{self, DirBuilder, OpenOptions},
	future::poll_fn,
	io::Write,
	os::unix::fs::{DirBuilderExt, PermissionsExt},
	path::PathBuf,
	rc::Rc,
	sync::Arc,
	task::{Poll, Waker},
};

use adw::prelude::*;
use gtk::{glib, glib::clone};
use kairo_fs::{AdminSession, AuthError};

use super::{Browser, desktop};

const MAX_PROTECTED_READ_BYTES: usize = 16 * 1024 * 1024;

#[cfg(test)]
thread_local! {
	static TEST_SUDO_OVERRIDE: RefCell<Option<(PathBuf, PathBuf)>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn set_test_sudo_override(override_paths: Option<(PathBuf, PathBuf)>) {
	TEST_SUDO_OVERRIDE.with(|slot| *slot.borrow_mut() = override_paths);
}

fn resolve_sudo_and_helper() -> Result<(PathBuf, PathBuf), String> {
	#[cfg(test)]
	if let Some(pair) = TEST_SUDO_OVERRIDE.with(|slot| slot.borrow().clone()) {
		return Ok(pair);
	}
	let sudo_bin = kairo_fs::default_sudo_binary()
		.ok_or_else(|| "sudo is not installed on this system".to_owned())?;
	let exe = std::env::current_exe().map_err(|error| error.to_string())?;
	Ok((exe, sudo_bin))
}

pub(super) fn is_permission_denied(error: &glib::Error) -> bool {
	error.matches(gio::IOErrorEnum::PermissionDenied)
}

pub(super) async fn ensure_admin(browser: &Rc<Browser>, reason: &str) -> Option<Arc<AdminSession>> {
	if let Some(existing) = browser.admin.borrow().as_ref().filter(|s| s.is_alive()) {
		return Some(existing.clone());
	}
	browser.set_admin(None);

	let (exe, sudo_bin) = match resolve_sudo_and_helper() {
		Ok(pair) => pair,
		Err(error) => {
			browser.toast(&error);
			return None;
		}
	};

	let nopass_exe = exe.clone();
	let nopass_sudo = sudo_bin.clone();
	if let Ok(Some(session)) =
		gio::spawn_blocking(move || AdminSession::try_nopasswd(&nopass_exe, &nopass_sudo)).await
	{
		let session = Arc::new(session);
		browser.set_admin(Some(session.clone()));
		return Some(session);
	}

	let session = prompt_sudo_dialog(browser, reason, exe, sudo_bin).await?;
	browser.set_admin(Some(session.clone()));
	Some(session)
}

struct WaitState {
	result: Option<Option<Arc<AdminSession>>>,
	waker: Option<Waker>,
}

async fn prompt_sudo_dialog(
	browser: &Rc<Browser>,
	reason: &str,
	exe: PathBuf,
	sudo_bin: PathBuf,
) -> Option<Arc<AdminSession>> {
	let window = browser.window.upgrade()?;

	let dialog = adw::Dialog::builder()
		.title("Authentication Required")
		.content_width(410)
		.build();

	let cancel_btn = gtk::Button::builder().label("Cancel").build();
	let auth_btn = gtk::Button::builder()
		.label("Authenticate")
		.sensitive(false)
		.build();
	auth_btn.add_css_class("suggested-action");

	let header = adw::HeaderBar::new();
	header.set_show_start_title_buttons(false);
	header.set_show_end_title_buttons(false);
	header.pack_start(&cancel_btn);
	header.pack_end(&auth_btn);

	let icon = gtk::Image::from_icon_name("dialog-password-symbolic");
	icon.set_pixel_size(48);

	let heading = gtk::Label::builder()
		.label("Administrator Authentication Required")
		.wrap(true)
		.justify(gtk::Justification::Center)
		.build();
	heading.add_css_class("title-2");

	let body = gtk::Label::builder()
		.label(reason)
		.wrap(true)
		.justify(gtk::Justification::Center)
		.build();
	body.add_css_class("dim-label");

	let entry = gtk::PasswordEntry::builder()
		.show_peek_icon(true)
		.placeholder_text("Sudo password")
		.hexpand(true)
		.build();
	entry.update_property(&[gtk::accessible::Property::Label("Sudo password")]);

	let spinner = gtk::Spinner::new();
	spinner.set_visible(false);

	let entry_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
	entry_row.append(&entry);
	entry_row.append(&spinner);

	let error_label = gtk::Label::builder()
		.xalign(0.0)
		.wrap(true)
		.visible(false)
		.build();
	error_label.add_css_class("error");

	let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
	content.set_margin_start(24);
	content.set_margin_end(24);
	content.set_margin_top(16);
	content.set_margin_bottom(24);
	content.append(&icon);
	content.append(&heading);
	content.append(&body);
	content.append(&entry_row);
	content.append(&error_label);

	let toolbar = adw::ToolbarView::new();
	toolbar.add_top_bar(&header);
	toolbar.set_content(Some(&content));
	dialog.set_child(Some(&toolbar));
	dialog.set_focus(Some(&entry));

	let state = Rc::new(RefCell::new(WaitState {
		result: None,
		waker: None,
	}));
	let verifying = Rc::new(Cell::new(false));

	cancel_btn.connect_clicked(clone!(
		#[weak]
		dialog,
		move |_| {
			dialog.close();
		}
	));

	dialog.connect_closed(clone!(
		#[strong]
		state,
		move |_| {
			let mut state = state.borrow_mut();
			if state.result.is_none() {
				state.result = Some(None);
				if let Some(waker) = state.waker.take() {
					waker.wake();
				}
			}
		}
	));

	entry.connect_changed(clone!(
		#[weak]
		auth_btn,
		#[strong]
		verifying,
		move |entry| {
			auth_btn.set_sensitive(!verifying.get() && !entry.text().is_empty());
		}
	));

	let submit = Rc::new(clone!(
		#[weak]
		dialog,
		#[weak]
		entry,
		#[weak]
		auth_btn,
		#[weak]
		cancel_btn,
		#[weak]
		spinner,
		#[weak]
		error_label,
		#[strong]
		verifying,
		#[strong]
		state,
		#[strong]
		exe,
		#[strong]
		sudo_bin,
		move || {
			if verifying.get() || entry.text().is_empty() {
				return;
			}
			let mut password = entry.text().as_bytes().to_vec();
			verifying.set(true);
			entry.set_sensitive(false);
			auth_btn.set_sensitive(false);
			cancel_btn.set_sensitive(false);
			spinner.set_visible(true);
			spinner.start();
			error_label.set_visible(false);

			let exe = exe.clone();
			let sudo_bin = sudo_bin.clone();
			glib::spawn_future_local(clone!(
				#[weak]
				dialog,
				#[weak]
				entry,
				#[weak]
				auth_btn,
				#[weak]
				cancel_btn,
				#[weak]
				spinner,
				#[weak]
				error_label,
				#[strong]
				verifying,
				#[strong]
				state,
				async move {
					let res =
						gio::spawn_blocking(move || AdminSession::authenticate(&exe, &sudo_bin, &mut password))
							.await;

					verifying.set(false);
					spinner.stop();
					spinner.set_visible(false);
					cancel_btn.set_sensitive(true);
					entry.set_sensitive(true);

					match res {
						Ok(Ok(session)) => {
							entry.set_text("");
							dialog.set_focus(None::<&gtk::Widget>);
							{
								let mut s = state.borrow_mut();
								s.result = Some(Some(Arc::new(session)));
								if let Some(waker) = s.waker.take() {
									waker.wake();
								}
							}
							dialog.close();
						}
						Ok(Err(AuthError::WrongPassword)) => {
							entry.set_text("");
							auth_btn.set_sensitive(false);
							error_label.set_label("Incorrect password. Please try again.");
							error_label.set_visible(true);
							entry.grab_focus();
						}
						Ok(Err(AuthError::Failed(msg))) => {
							auth_btn.set_sensitive(!entry.text().is_empty());
							error_label.set_label(&msg);
							error_label.set_visible(true);
							entry.grab_focus();
						}
						Err(_) => {
							auth_btn.set_sensitive(!entry.text().is_empty());
							error_label.set_label("Authentication task stopped unexpectedly.");
							error_label.set_visible(true);
						}
					}
				}
			));
		}
	));

	auth_btn.connect_clicked(clone!(
		#[strong]
		submit,
		move |_| submit()
	));
	entry.connect_activate(clone!(
		#[strong]
		submit,
		move |_| submit()
	));

	dialog.present(Some(&window));

	poll_fn(move |cx| {
		let mut s = state.borrow_mut();
		if let Some(result) = s.result.take() {
			Poll::Ready(result)
		} else {
			s.waker = Some(cx.waker().clone());
			Poll::Pending
		}
	})
	.await
}

pub(super) async fn open_protected_file(
	browser: &Rc<Browser>,
	session: &Arc<AdminSession>,
	path: PathBuf,
	display_name: String,
) {
	let bytes = match session
		.read_file(path.clone(), MAX_PROTECTED_READ_BYTES)
		.await
	{
		Ok(bytes) => bytes,
		Err(error) => {
			browser.toast(&format!("Could not open {display_name} · {error}"));
			return;
		}
	};

	if !session.is_alive() {
		return;
	}

	if let Ok(text) = std::str::from_utf8(&bytes) {
		show_protected_editor(browser, session.clone(), path, display_name, text);
		return;
	}

	let preview_dir =
		glib::user_runtime_dir().join(format!("kairo-admin-{}", glib::uuid_string_random()));
	let preview_path = preview_dir.join(
		path
			.file_name()
			.unwrap_or_else(|| std::ffi::OsStr::new("preview")),
	);
	let write_path = preview_path.clone();
	let write_dir = preview_dir.clone();
	let write_res = gio::spawn_blocking(move || -> std::io::Result<()> {
		DirBuilder::new().mode(0o700).create(&write_dir)?;
		let mut out = OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&write_path)?;
		out.write_all(&bytes)?;
		fs::set_permissions(&write_path, fs::Permissions::from_mode(0o400))?;
		Ok(())
	})
	.await;

	if !matches!(write_res, Ok(Ok(()))) || !session.is_alive() {
		let _ = fs::remove_dir_all(&preview_dir);
	}
	match write_res {
		Ok(Ok(())) if !session.is_alive() => {}
		Ok(Ok(())) => {
			browser.admin_temp_dirs.borrow_mut().push(preview_dir);
			let uri = gio::File::for_path(&preview_path).uri();
			let context = gtk::gdk::Display::default().map(|display| display.app_launch_context());
			if let Err(error) = gio::AppInfo::launch_default_for_uri_future(&uri, context.as_ref()).await
			{
				browser.toast(&format!("Could not open {display_name} · {error}"));
			}
		}
		Ok(Err(error)) => browser.toast(&format!("Could not open {display_name} · {error}")),
		Err(_) => browser.toast("Could not prepare protected file preview."),
	}
}

fn show_protected_editor(
	browser: &Rc<Browser>,
	session: Arc<AdminSession>,
	path: PathBuf,
	display_name: String,
	initial_text: &str,
) {
	let Some(window) = browser.window.upgrade() else {
		return;
	};

	let dialog = adw::Dialog::builder()
		.title(&display_name)
		.content_width(720)
		.content_height(560)
		.build();

	let save_btn = gtk::Button::builder()
		.label("Save")
		.sensitive(false)
		.build();
	save_btn.add_css_class("suggested-action");

	let sudoedit_btn = gtk::Button::builder()
		.icon_name("utilities-terminal-symbolic")
		.tooltip_text("Edit in Terminal (sudoedit)")
		.build();

	let header = adw::HeaderBar::new();
	header.set_title_widget(Some(&adw::WindowTitle::new(
		&display_name,
		&path.display().to_string(),
	)));
	header.pack_start(&sudoedit_btn);
	header.pack_end(&save_btn);

	let text_view = gtk::TextView::builder()
		.monospace(true)
		.top_margin(12)
		.bottom_margin(12)
		.left_margin(14)
		.right_margin(14)
		.vexpand(true)
		.hexpand(true)
		.build();
	let buffer = text_view.buffer();
	buffer.set_text(initial_text);
	buffer.set_modified(false);

	buffer.connect_modified_changed(clone!(
		#[weak]
		save_btn,
		move |buf| {
			save_btn.set_sensitive(buf.is_modified());
		}
	));

	let scrolled = gtk::ScrolledWindow::builder()
		.child(&text_view)
		.vexpand(true)
		.hexpand(true)
		.build();

	let toolbar = adw::ToolbarView::new();
	toolbar.add_top_bar(&header);
	toolbar.set_content(Some(&scrolled));
	dialog.set_child(Some(&toolbar));

	save_btn.connect_clicked(clone!(
		#[weak]
		browser,
		#[weak]
		buffer,
		#[weak]
		save_btn,
		#[strong]
		session,
		#[strong]
		path,
		move |_| {
			let (start, end) = buffer.bounds();
			let data = buffer.text(&start, &end, true).as_bytes().to_vec();
			save_btn.set_sensitive(false);
			glib::spawn_future_local(clone!(
				#[weak]
				browser,
				#[weak]
				buffer,
				#[weak]
				save_btn,
				#[strong]
				session,
				#[strong]
				path,
				async move {
					match session.write_file(path.clone(), data).await {
						Ok(()) => {
							buffer.set_modified(false);
							browser.toast("Saved administrator changes.");
							if browser.loading.borrow().is_none() {
								browser.refresh();
							}
						}
						Err(error) => {
							save_btn.set_sensitive(true);
							browser.toast(&format!("Could not save {} · {error}", path.display()));
						}
					}
				}
			));
		}
	));

	sudoedit_btn.connect_clicked(clone!(
		#[weak]
		browser,
		#[strong]
		path,
		move |_| {
			if let Err(error) = desktop::open_sudoedit(&path) {
				browser.toast(&format!("Could not open terminal · {error}"));
			}
		}
	));

	dialog.present(Some(&window));
}
