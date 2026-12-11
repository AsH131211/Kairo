use std::{
	path::{Path, PathBuf},
	process::{Command, Stdio},
	rc::Rc,
};

use adw::prelude::*;
use gtk::{glib, glib::clone};

use super::{Browser, desktop};

pub(super) fn show_share_dialog(browser: &Rc<Browser>, paths: Vec<PathBuf>) {
	let Some(window) = browser.window.upgrade() else {
		return;
	};
	if paths.is_empty() {
		return;
	}

	let subtitle = if paths.len() == 1 {
		glib::filename_display_basename(&paths[0]).to_string()
	} else {
		format!("{} items", paths.len())
	};

	let dialog = adw::Dialog::builder()
		.title("Share")
		.content_width(420)
		.content_height(430)
		.build();

	let header = adw::HeaderBar::new();
	let page = adw::PreferencesPage::new();
	let toolbar = adw::ToolbarView::new();
	toolbar.add_top_bar(&header);
	toolbar.set_content(Some(&page));
	dialog.set_child(Some(&toolbar));

	let clipboard_group = adw::PreferencesGroup::builder()
		.title("Clipboard")
		.description(subtitle)
		.build();

	let copy_files = action_row(
		"Copy Files to Clipboard",
		"Paste directly into apps, chats, or file pickers",
		"edit-copy-symbolic",
	);
	copy_files.connect_activated(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[strong]
		paths,
		move |_| {
			desktop::set_clipboard_files(paths.iter().map(gio::File::for_path).collect(), false);
			browser.toast("Copied file(s) to clipboard.");
			dialog.close();
		}
	));
	clipboard_group.add(&copy_files);

	let copy_paths = action_row(
		"Copy File Paths",
		"Copy full local paths as text",
		"text-x-generic-symbolic",
	);
	copy_paths.connect_activated(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[strong]
		paths,
		move |_| {
			let text: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
			desktop::set_text_clipboard(&text.join("\n"));
			browser.toast("Copied path(s) to clipboard.");
			dialog.close();
		}
	));
	clipboard_group.add(&copy_paths);

	let copy_uris = action_row(
		"Copy file:// URIs",
		"Copy standard file URIs",
		"emblem-symbolic-link-symbolic",
	);
	copy_uris.connect_activated(clone!(
		#[weak]
		browser,
		#[weak]
		dialog,
		#[strong]
		paths,
		move |_| {
			let uris: Vec<String> = paths
				.iter()
				.map(|p| gio::File::for_path(p).uri().to_string())
				.collect();
			desktop::set_text_clipboard(&uris.join("\n"));
			browser.toast("Copied URI(s) to clipboard.");
			dialog.close();
		}
	));
	clipboard_group.add(&copy_uris);
	page.add(&clipboard_group);

	let send_group = adw::PreferencesGroup::builder().title("Send To").build();
	let has_dirs = paths.iter().any(|p| p.is_dir());

	if let Some(xdg_email) = desktop::find_executable("xdg-email") {
		let email_sub = if has_dirs {
			"Compress folders to an archive before sending by email"
		} else {
			"Attach file(s) in your default mail client"
		};
		let email = action_row("Send via Email…", email_sub, "mail-send-symbolic");
		email.set_sensitive(!has_dirs);
		email.connect_activated(clone!(
			#[weak]
			browser,
			#[weak]
			dialog,
			#[strong]
			paths,
			move |_| {
				let mut cmd = Command::new(&xdg_email);
				for path in &paths {
					cmd.arg("--attach").arg(path);
				}
				match desktop::spawn_detached(cmd) {
					Ok(()) => {
						dialog.close();
					}
					Err(error) => browser.toast(&format!("Could not launch email · {error}")),
				}
			}
		));
		send_group.add(&email);
	}

	if has_dirs {
		let zip_share = action_row(
			"Compress to ZIP…",
			"Package selection into a single ZIP file for sharing",
			"package-x-generic-symbolic",
		);
		zip_share.connect_activated(clone!(
			#[weak]
			browser,
			#[weak]
			dialog,
			move |_| {
				dialog.close();
				browser.compress_selected(kairo_fs::ArchiveFormat::Zip);
			}
		));
		send_group.add(&zip_share);
	}

	for (binaries, title, subtitle, icon) in [
		(
			&["blueman-sendto", "bluetooth-sendto"][..],
			"Send via Bluetooth…",
			"Send selected items to a paired Bluetooth device",
			"bluetooth-symbolic",
		),
		(
			&["localsend_app", "localsend"][..],
			"Send via LocalSend",
			"Share over local network with LocalSend",
			"network-wireless-symbolic",
		),
		(
			&["warpinator"][..],
			"Send via Warpinator",
			"Share over local network with Warpinator",
			"network-wireless-symbolic",
		),
	] {
		if let Some((binary, bin_path)) = binaries
			.iter()
			.find_map(|&binary| desktop::find_executable(binary).map(|path| (binary, path)))
		{
			let row = action_row(title, subtitle, icon);
			row.connect_activated(clone!(
				#[weak]
				browser,
				#[weak]
				dialog,
				#[strong]
				paths,
				move |_| {
					let mut cmd = Command::new(&bin_path);
					cmd.args(&paths);
					match desktop::spawn_detached(cmd) {
						Ok(()) => {
							dialog.close();
						}
						Err(error) => browser.toast(&format!("Could not launch {binary} · {error}")),
					}
				}
			));
			send_group.add(&row);
		}
	}

	if let Some(kdeconnect) = desktop::find_executable("kdeconnect-cli") {
		let kde_row = action_row(
			"Checking KDE Connect devices…",
			"Scanning paired devices on your local network",
			"phone-symbolic",
		);
		kde_row.set_sensitive(false);
		send_group.add(&kde_row);

		glib::spawn_future_local(clone!(
			#[weak]
			browser,
			#[weak]
			dialog,
			#[weak]
			send_group,
			#[weak]
			kde_row,
			#[strong]
			paths,
			async move {
				let query_program = kdeconnect.clone();
				let devices = gio::spawn_blocking(move || query_kdeconnect_devices(&query_program))
					.await
					.unwrap_or_default();
				send_group.remove(&kde_row);
				if devices.is_empty() {
					let empty = action_row(
						"KDE Connect",
						"No reachable paired devices found",
						"phone-symbolic",
					);
					empty.set_sensitive(false);
					send_group.add(&empty);
				} else {
					for (id, name) in devices {
						let row = action_row(
							&format!("Send to {name}"),
							"Send via KDE Connect",
							"phone-symbolic",
						);
						row.connect_activated(clone!(
							#[weak]
							browser,
							#[weak]
							dialog,
							#[strong]
							paths,
							#[strong]
							kdeconnect,
							move |_| {
								dialog.close();
								let paths = paths.clone();
								let device = id.clone();
								let program = kdeconnect.clone();
								glib::spawn_future_local(clone!(
									#[weak]
									browser,
									#[strong]
									name,
									async move {
										let total = paths.len();
										let result =
											gio::spawn_blocking(move || share_kdeconnect(&program, &device, &paths))
												.await;
										match result {
											Ok(sent) if sent == total => browser.toast(&format!(
												"Queued {sent} item(s) for {name} via KDE Connect."
											)),
											Ok(sent) => browser.toast(&format!(
												"KDE Connect queued {sent} of {total} item(s) for {name}."
											)),
											Err(_) => browser.toast("KDE Connect sharing stopped unexpectedly."),
										}
									}
								));
							}
						));
						send_group.add(&row);
					}
				}
			}
		));
	}

	page.add(&send_group);
	dialog.present(Some(&window));
}

fn action_row(title: &str, subtitle: &str, icon_name: &str) -> adw::ActionRow {
	let row = adw::ActionRow::builder()
		.title(title)
		.subtitle(subtitle)
		.activatable(true)
		.build();
	row.add_prefix(&gtk::Image::from_icon_name(icon_name));
	row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
	row
}

fn query_kdeconnect_devices(binary: &Path) -> Vec<(String, String)> {
	let Ok(output) = Command::new(binary).args(["-a", "--id-name-only"]).output() else {
		return Vec::new();
	};
	if !output.status.success() {
		return Vec::new();
	}
	String::from_utf8_lossy(&output.stdout)
		.lines()
		.filter_map(|line| {
			let trimmed = line.trim();
			let (id, name) = trimmed.split_once(' ')?;
			Some((id.trim().to_owned(), name.trim().to_owned()))
		})
		.collect()
}

fn share_kdeconnect(program: &Path, device: &str, paths: &[PathBuf]) -> usize {
	paths
		.iter()
		.filter(|path| {
			Command::new(program)
				.arg("-d")
				.arg(device)
				.arg("--share")
				.arg(path)
				.stdin(Stdio::null())
				.stdout(Stdio::null())
				.stderr(Stdio::null())
				.status()
				.is_ok_and(|status| status.success())
		})
		.count()
}

#[cfg(test)]
mod tests {
	use std::{fs, os::unix::fs::PermissionsExt};

	use super::share_kdeconnect;

	#[test]
	fn kde_connect_uses_one_invocation_per_path_and_counts_failures() {
		let root =
			std::env::temp_dir().join(format!("kairo-share-{}", gtk::glib::uuid_string_random()));
		fs::create_dir(&root).unwrap();
		let program = root.join("fake-kdeconnect");
		let calls = root.join("calls");
		let quoted_calls = gtk::glib::shell_quote(&calls);
		let script = format!(
			"#!/bin/sh\n[ \"$#\" -eq 4 ] && [ \"$1\" = -d ] && [ \"$2\" = device ] && [ \"$3\" = --share ] || exit 2\nprintf '%s\\n' \"$4\" >> {}\ncase \"$4\" in */fail) exit 1;; esac\n",
			quoted_calls.to_string_lossy(),
		);
		fs::write(&program, script).unwrap();
		fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
		let paths = [
			"/tmp/first file".into(),
			"/tmp/fail".into(),
			"/tmp/last file".into(),
		];
		let queued = share_kdeconnect(&program, "device", &paths);
		let calls = fs::read_to_string(calls).unwrap();
		fs::remove_dir_all(root).unwrap();
		assert_eq!(queued, 2);
		assert_eq!(
			calls.lines().collect::<Vec<_>>(),
			["/tmp/first file", "/tmp/fail", "/tmp/last file"]
		);
	}
}
