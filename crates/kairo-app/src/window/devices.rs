use std::rc::Rc;

use adw::prelude::*;
use gtk::{glib, glib::clone};

use super::{Browser, clear, sidebar::location_button};

pub(super) struct VolumeWatch {
	monitor: gio::VolumeMonitor,
	handlers: Vec<glib::SignalHandlerId>,
}

impl Drop for VolumeWatch {
	fn drop(&mut self) {
		for handler in self.handlers.drain(..) {
			self.monitor.disconnect(handler);
		}
	}
}

impl Browser {
	pub(super) fn watch_devices(self: &Rc<Self>) {
		let monitor = gio::VolumeMonitor::get();
		let weak = Rc::downgrade(self);
		let mut handlers: Vec<_> = [
			"drive-connected",
			"drive-changed",
			"drive-disconnected",
			"volume-added",
			"volume-changed",
			"volume-removed",
			"mount-added",
			"mount-changed",
		]
		.into_iter()
		.map(|signal| {
			let weak = weak.clone();
			monitor.connect_local(signal, false, move |values| {
				if let Some(browser) = weak.upgrade()
					&& let Ok(monitor) = values[0].get::<gio::VolumeMonitor>()
				{
					browser.rebuild_devices(&monitor);
				}
				None
			})
		})
		.collect();
		handlers.push(monitor.connect_mount_removed(clone!(
			#[weak(rename_to = browser)]
			self,
			move |monitor, mount| {
				browser.rebuild_devices(monitor);
				let root = mount.root();
				for pane in std::iter::once(browser.clone()).chain(browser.peer.borrow().upgrade()) {
					if pane
						.current()
						.is_some_and(|folder| folder.equal(&root) || folder.has_prefix(&root))
					{
						pane.toast(&format!("{} disconnected", mount.name()));
						pane.navigate(gio::File::for_path(glib::home_dir()), None);
					}
				}
			}
		)));
		self.rebuild_devices(&monitor);
		self
			.shared
			.volume_watch
			.replace(Some(VolumeWatch { monitor, handlers }));
	}

	fn rebuild_devices(self: &Rc<Self>, monitor: &gio::VolumeMonitor) {
		clear(&self.shared.devices);
		let volumes = monitor.volumes();
		let mut mounts = monitor.mounts();
		for volume in &volumes {
			if let Some(mount) = volume.get_mount() {
				mounts.retain(|other| other != &mount);
				self.add_mounted_device(&mount);
			} else if volume.can_mount() {
				let row = location_button(&volume.name(), &volume.symbolic_icon());
				row.set_tooltip_text(Some("Mount and open"));
				self.register_sidebar_volume(&row, volume.clone());
				row.connect_clicked(clone!(
					#[weak(rename_to = browser)]
					self,
					#[strong]
					volume,
					move |row| {
						let browser = browser.active_pane();
						row.set_sensitive(false);
						glib::spawn_future_local(clone!(
							#[weak]
							browser,
							#[weak]
							row,
							#[strong]
							volume,
							async move {
								let root = browser.mount_device(&volume).await;
								row.set_sensitive(true);
								if let Some(root) = root {
									browser.navigate(root, None);
								}
							}
						));
					}
				));
				self.shared.devices.append(&row);
			}
		}
		for mount in mounts {
			self.add_mounted_device(&mount);
		}
		for drive in monitor.connected_drives() {
			if drive.is_removable() && drive.has_media() && drive.volumes().is_empty() {
				let row = location_button(&drive.name(), &drive.symbolic_icon());
				row.set_tooltip_text(Some("No mountable volume"));
				row.set_sensitive(false);
				self.shared.devices.append(&row);
			}
		}

		self
			.shared
			.devices
			.set_visible(self.shared.devices.first_child().is_some());
		self.sync_sidebar();
	}

	fn add_mounted_device(self: &Rc<Self>, mount: &gio::Mount) {
		let root = mount.root();
		if mount.is_shadowed()
			|| root
				.path()
				.is_some_and(|path| path == std::path::Path::new("/"))
		{
			return;
		}

		let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
		let link = location_button(&mount.name(), &mount.symbolic_icon());
		link.set_tooltip_text(Some(&root.parse_name()));
		link.set_action_name(Some("win.visit"));
		link.set_action_target_value(Some(&root.uri().to_variant()));
		link.set_hexpand(true);
		self.register_sidebar_folder(&row, root);
		row.append(&link);

		let eject = mount.can_eject();
		if eject || mount.can_unmount() {
			let label = if eject {
				"Eject device"
			} else {
				"Unmount device"
			};
			let button = gtk::Button::builder()
				.icon_name("media-eject-symbolic")
				.tooltip_text(label)
				.build();
			button.add_css_class("flat");
			button.update_property(&[gtk::accessible::Property::Label(label)]);
			button.connect_clicked(clone!(
				#[weak(rename_to = browser)]
				self,
				#[strong]
				mount,
				move |button| {
					let Some(window) = browser.window.upgrade() else {
						return;
					};
					let operation = gtk::MountOperation::new(Some(&window));
					button.set_sensitive(false);
					glib::spawn_future_local(clone!(
						#[weak]
						browser,
						#[weak]
						button,
						#[strong]
						mount,
						async move {
							let flags = gio::MountUnmountFlags::NONE;
							let result = if eject {
								mount
									.eject_with_operation_future(flags, Some(&operation))
									.await
							} else {
								mount
									.unmount_with_operation_future(flags, Some(&operation))
									.await
							};
							button.set_sensitive(true);
							if let Err(error) = result
								&& !mount_error_handled(&error)
							{
								browser.toast(&format!("Could not disconnect {} · {error}", mount.name()));
							}
						}
					));
				}
			));
			row.append(&button);
		}
		self.shared.devices.append(&row);
	}

	pub(super) async fn mount_device(&self, volume: &gio::Volume) -> Option<gio::File> {
		if let Some(mount) = volume.get_mount() {
			return Some(mount.root());
		}
		let operation = gtk::MountOperation::new(self.window.upgrade().as_ref());
		let result = volume
			.mount_future(gio::MountMountFlags::NONE, Some(&operation))
			.await;
		if let Some(mount) = volume.get_mount() {
			return Some(mount.root());
		}
		match result {
			Err(error) if !mount_error_handled(&error) => {
				self.toast(&format!("Could not open {} · {error}", volume.name()));
			}
			Ok(()) => self.toast(&format!("{} is no longer available", volume.name())),
			_ => {}
		}
		None
	}
}

fn mount_error_handled(error: &glib::Error) -> bool {
	error.matches(gio::IOErrorEnum::FailedHandled) || error.matches(gio::IOErrorEnum::Cancelled)
}
