use std::{cell::OnceCell, rc::Rc};

use adw::prelude::*;
use gtk::{gdk, glib, glib::clone};

use super::{Browser, build_pane};

pub(super) fn install(window: &adw::ApplicationWindow, first: &Rc<Browser>) {
	let second = Rc::new(OnceCell::<Rc<Browser>>::new());
	let split = gio::SimpleAction::new_stateful("split-view", None, &false.to_variant());
	split.connect_activate(clone!(
		#[weak]
		window,
		#[strong]
		first,
		#[strong]
		second,
		move |action, _| {
			let Some(app) = first.app.upgrade() else {
				return;
			};
			let shared = &first.shared;
			let opening = !action.state().unwrap().get::<bool>().unwrap();
			let active = first.active_pane();
			let other = second.get_or_init(|| {
				let pane = build_pane(&app, &window, shared);
				first.peer.replace(Rc::downgrade(&pane));
				pane.peer.replace(Rc::downgrade(&first));
				shared.paned.set_end_child(Some(&pane.toasts));
				pane
			});
			let inactive = if Rc::ptr_eq(&active, &first) {
				other
			} else {
				&first
			};
			if !opening && (inactive.operation.borrow().is_some() || !inactive.queue.borrow().is_empty())
			{
				active.toast("Wait for the operation in the other pane to finish.");
				return;
			}
			if opening {
				shared.paned.add_css_class("split");
				inactive.toasts.set_visible(true);
				let size = if shared.paned.orientation() == gtk::Orientation::Horizontal {
					shared.paned.width()
				} else {
					shared.paned.height()
				};
				shared
					.paned
					.set_position(if size > 0 { size / 2 } else { -1 });
				let folder = inactive
					.current()
					.or_else(|| active.current())
					.unwrap_or_else(|| gio::File::for_path(glib::home_dir()));
				inactive.navigate(folder, None);
			} else {
				inactive.lock_admin();
				inactive.clear_search();
				inactive.toasts.set_visible(false);
				shared.paned.remove_css_class("split");
			}
			for pane in [&first, other] {
				pane.sort_controls.set_visible(!opening);
				pane.compact_sort.set_visible(opening);
			}
			action.set_state(&opening.to_variant());
		}
	));
	window.add_action(&split);
	first.make_active();
	first
		.shared
		.paned
		.connect_orientation_notify(|paned| paned.set_position(-1));

	window.connect_close_request(clone!(
		#[strong]
		first,
		move |_| {
			let panes = || std::iter::once(&first).chain(second.get());
			if first.shared.saving.get()
				|| panes().any(|pane| pane.operation.borrow().is_some() || !pane.queue.borrow().is_empty())
			{
				first
					.active_pane()
					.toast("Wait for the current operation or cancel it before closing.");
				return glib::Propagation::Stop;
			}
			for pane in panes() {
				if let Some(load) = pane.loading.take() {
					load.abort();
				}
				if let Some(read) = pane.clipboard_read.take() {
					read.abort();
				}
				pane.context_menu.popdown();
				if pane.context_menu.parent().is_some() {
					pane.context_menu.unparent();
				}
				pane.search_results.cancel();
				pane.cleanup_admin();
			}
			first.shared.volume_watch.take();
			glib::Propagation::Proceed
		}
	));
}

impl Browser {
	pub(super) fn active_pane(self: &Rc<Self>) -> Rc<Self> {
		self
			.shared
			.active
			.borrow()
			.upgrade()
			.unwrap_or_else(|| self.clone())
	}

	pub(super) fn is_active_pane(&self) -> bool {
		std::ptr::eq(self.shared.active.borrow().as_ptr(), self)
	}

	pub(super) fn make_active(self: &Rc<Self>) {
		if self.is_active_pane() {
			return;
		}
		let Some(window) = self.window.upgrade() else {
			return;
		};
		if let Some(previous) = self.shared.active.replace(Rc::downgrade(self)).upgrade() {
			previous.toasts.remove_css_class("active-pane");
		}
		self.toasts.add_css_class("active-pane");
		self.shared.searches.set_visible_child(&self.search);
		// Pane widgets use their own action group. Global shortcuts, the menu
		// and the shared sidebar use the active pane's same action objects.
		for name in self.actions.list_actions() {
			if let Some(action) = self.actions.lookup_action(&name) {
				window.add_action(&action);
			}
		}
		self.sync_sidebar();
	}

	pub(super) fn install_pane_focus(self: &Rc<Self>) {
		let focus = gtk::EventControllerFocus::new();
		focus.connect_enter(clone!(
			#[weak(rename_to = pane)]
			self,
			move |_| pane.make_active()
		));
		self.toasts.add_controller(focus);
		// Observe presses even on empty space without claiming a drag gesture.
		let pointer = gtk::EventControllerLegacy::new();
		pointer.set_propagation_phase(gtk::PropagationPhase::Capture);
		pointer.connect_event(clone!(
			#[weak(rename_to = pane)]
			self,
			#[upgrade_or]
			glib::Propagation::Proceed,
			move |_, event| {
				if matches!(
					event.event_type(),
					gdk::EventType::ButtonPress | gdk::EventType::TouchBegin
				) {
					pane.make_active();
				}
				glib::Propagation::Proceed
			}
		));
		self.toasts.add_controller(pointer);
	}
}

pub(super) fn sort_menu() -> gtk::MenuButton {
	let menu = gio::Menu::new();
	for (label, field) in [
		("Name", "name"),
		("Size", "size"),
		("Type", "type"),
		("Modified", "modified"),
	] {
		menu.append(Some(label), Some(&format!("win.sort-by::{field}")));
	}
	let order = gio::Menu::new();
	order.append(Some("Descending"), Some("win.sort-descending"));
	menu.append_section(None, &order);
	let button = gtk::MenuButton::builder()
		.icon_name("view-sort-ascending-symbolic")
		.tooltip_text("Sort by")
		.menu_model(&menu)
		.visible(false)
		.build();
	button.add_css_class("flat");
	button
}
