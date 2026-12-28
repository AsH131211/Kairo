use super::*;
use std::collections::{HashSet, VecDeque};

#[derive(Default)]
struct Tab {
	history: History,
	details: bool,
	sort: u32,
	descending: bool,
	zoom: f64,
	selected: HashSet<glib::GString>,
	offset: f64,
	query: String,
}

pub(super) struct Tabs {
	pub bar: gtk::Box,
	strip: gtk::Box,
	saved: RefCell<Vec<Tab>>,
	closed: RefCell<VecDeque<Tab>>,
	active: Cell<usize>,
	id: String,
}

impl Tabs {
	pub fn new() -> Self {
		let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
		let strip = gtk::Box::new(gtk::Orientation::Horizontal, 3);
		let scroll = gtk::ScrolledWindow::builder()
			.hscrollbar_policy(gtk::PolicyType::Automatic)
			.vscrollbar_policy(gtk::PolicyType::Never)
			.hexpand(true)
			.propagate_natural_height(true)
			.child(&strip)
			.build();
		bar.append(&scroll);
		bar.append(&button("list-add-symbolic", "New tab", "new-tab"));
		bar.append(&button(
			"window-close-symbolic",
			"Close current tab",
			"close-window",
		));
		bar.set_visible(false);
		Self {
			bar,
			strip,
			saved: RefCell::new(vec![Tab::default()]),
			closed: RefCell::default(),
			active: Cell::default(),
			id: glib::uuid_string_random().to_string(),
		}
	}
}

impl Browser {
	fn adjustment(&self) -> gtk::Adjustment {
		self
			.view
			.visible_child()
			.and_downcast::<gtk::ScrolledWindow>()
			.unwrap()
			.vadjustment()
	}
	fn tab_state(&self) -> Tab {
		Tab {
			history: self.history.borrow().clone(),
			details: self.view.visible_child_name().as_deref() == Some("details"),
			sort: self.sort.selected(),
			descending: self.descending.is_active(),
			zoom: self.zoom.value(),
			selected: self
				.selected_entries()
				.iter()
				.map(|(f, _)| f.uri())
				.collect(),
			offset: self.adjustment().value(),
			query: self.search.text().to_string(),
		}
	}
	pub(super) fn rebuild_tabs(self: &Rc<Self>) {
		let strip = &self.tabs.strip;
		clear(strip);
		let saved = self.tabs.saved.borrow();
		self.tabs.bar.set_visible(saved.len() > 1);
		if saved.len() < 2 {
			return;
		}
		for (i, state) in saved.iter().enumerate() {
			let active = i == self.tabs.active.get();
			let folder = if active {
				self.current()
			} else {
				state.history.current().cloned()
			};
			let Some(folder) = folder else { continue };
			let label = gtk::Label::new(Some(&folder_name(&folder)));
			label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
			label.set_max_width_chars(20);
			let tab = gtk::Button::builder()
				.child(&label)
				.hexpand(true)
				.tooltip_text(folder.parse_name())
				.build();
			if !active {
				tab.add_css_class("flat");
			}
			tab.connect_clicked(clone!(
				#[weak(rename_to=b)]
				self,
				move |_| b.switch_tab(i)
			));
			let middle = gtk::GestureClick::builder()
				.button(gtk::gdk::BUTTON_MIDDLE)
				.build();
			middle.connect_pressed(clone!(
				#[weak(rename_to=b)]
				self,
				move |_, _, _, _| {
					b.switch_tab(i);
					b.close_tab();
				}
			));
			tab.add_controller(middle);
			let drag = gtk::DragSource::builder()
				.actions(gtk::gdk::DragAction::MOVE)
				.build();
			let token = format!("{}-{i}", self.tabs.id);
			drag.connect_prepare(move |_, _, _| {
				Some(gtk::gdk::ContentProvider::for_value(&token.to_value()))
			});
			tab.add_controller(drag);
			let drop = gtk::DropTarget::new(String::static_type(), gtk::gdk::DragAction::MOVE);
			drop.connect_drop(clone!(
				#[weak(rename_to=b)]
				self,
				#[upgrade_or]
				false,
				move |_, v, _, _| {
					let Ok(value) = v.get::<String>() else {
						return false;
					};
					let Some((id, from)) = value.rsplit_once('-') else {
						return false;
					};
					let Ok(from) = from.parse::<usize>() else {
						return false;
					};
					if id != b.tabs.id {
						return false;
					}
					b.reorder_tab(from, i);
					true
				}
			));
			tab.add_controller(drop);
			strip.append(&tab);
			if active {
				tab.add_tick_callback(|t, _| {
					if let Some(scroll) = t
						.ancestor(gtk::ScrolledWindow::static_type())
						.and_downcast::<gtk::ScrolledWindow>()
					{
						let x = t.allocation().x() as f64;
						scroll.hadjustment().clamp_page(x, x + f64::from(t.width()));
					}
					glib::ControlFlow::Break
				});
			}
		}
	}
	pub(super) fn reorder_tab(self: &Rc<Self>, from: usize, to: usize) {
		let mut saved = self.tabs.saved.borrow_mut();
		if from >= saved.len() || to >= saved.len() || from == to {
			return;
		}
		let item = saved.remove(from);
		saved.insert(to, item);
		let i = self.tabs.active.get();
		self.tabs.active.set(if i == from {
			to
		} else if from < i && i <= to {
			i - 1
		} else if to <= i && i < from {
			i + 1
		} else {
			i
		});
		drop(saved);
		self.rebuild_tabs();
	}
	pub(super) fn new_tab(self: &Rc<Self>, folder: gio::File) {
		let mut state = self.tab_state();
		state.history = History::default();
		state.history.commit(folder, None);
		state.selected.clear();
		state.offset = 0.;
		state.query.clear();
		self.append_tab(state);
	}
	fn append_tab(self: &Rc<Self>, state: Tab) {
		let i = self.tabs.saved.borrow().len();
		self.tabs.saved.borrow_mut().push(state);
		self.switch_tab(i);
	}
	pub(super) fn cycle_tab(self: &Rc<Self>) {
		let count = self.tabs.saved.borrow().len();
		self.switch_tab((self.tabs.active.get() + 1) % count);
	}
	fn switch_tab(self: &Rc<Self>, index: usize) {
		let old = self.tabs.active.get();
		if old == index {
			return;
		}
		let state = {
			let mut saved = self.tabs.saved.borrow_mut();
			if index >= saved.len() {
				return;
			}
			saved[old] = self.tab_state();
			std::mem::take(&mut saved[index])
		};
		self.tabs.active.set(index);
		self.apply_tab(state);
	}
	fn apply_tab(self: &Rc<Self>, state: Tab) {
		self.clear_search();
		self.entries.remove_all();
		self.history.replace(state.history);
		self.set_view_mode(if state.details { "details" } else { "grid" });
		self.sort.set_selected(state.sort);
		self.descending.set_active(state.descending);
		self.zoom.set_value(state.zoom);
		self.rebuild_tabs();
		self.rebuild_breadcrumbs();
		self.sync_sidebar();
		let Some(folder) = self.current() else { return };
		self.navigate(folder, None);
		if !state.query.is_empty() {
			self.search.set_text(&state.query);
		}
		if state.selected.is_empty() && state.offset == 0. {
			return;
		}
		let visit = self.visit.get();
		glib::timeout_add_local(
			std::time::Duration::from_millis(16),
			clone!(
				#[weak(rename_to=b)]
				self,
				#[upgrade_or]
				glib::ControlFlow::Break,
				move || {
					if visit != b.visit.get() {
						return glib::ControlFlow::Break;
					}
					if b.loading.borrow().is_some() || b.sorted.pending() > 0 {
						return glib::ControlFlow::Continue;
					}
					if !state.selected.is_empty() {
						let found = gtk::Bitset::new_empty();
						for i in 0..b.selection.n_items() {
							if b
								.entry_at(i)
								.is_some_and(|(f, _)| state.selected.contains(&f.uri()))
							{
								found.add(i);
							}
						}
						b.selection
							.set_selection(&found, &gtk::Bitset::new_range(0, b.selection.n_items()));
					}
					b.adjustment().set_value(state.offset);
					glib::ControlFlow::Break
				}
			),
		);
	}
	pub(super) fn close_tab(self: &Rc<Self>) {
		let count = self.tabs.saved.borrow().len();
		if count == 1 {
			if let Some(window) = self.window.upgrade() {
				window.close();
			}
			return;
		}
		let old = self.tabs.active.get();
		self.switch_tab(if old + 1 < count { old + 1 } else { old - 1 });
		let closed = self.tabs.saved.borrow_mut().remove(old);
		let mut recent = self.tabs.closed.borrow_mut();
		recent.push_front(closed);
		recent.truncate(12);
		self.tabs.active.set(old.min(count - 2));
		self.rebuild_tabs();
	}
	pub(super) fn reopen_tab(self: &Rc<Self>) {
		let Some(state) = self.tabs.closed.borrow_mut().pop_front() else {
			self.toast("No recently closed tabs");
			return;
		};
		self.append_tab(state);
	}
	pub(super) fn move_tab(self: &Rc<Self>) {
		let Some(other) = self
			.peer
			.borrow()
			.upgrade()
			.filter(|p| p.toasts.is_visible())
		else {
			self.toast("Open Split View first");
			return;
		};
		let state = self.tab_state();
		if self.tabs.saved.borrow().len() == 1 {
			self.new_tab(gio::File::for_path(glib::home_dir()));
			self.switch_tab(0);
		}
		self.close_tab();
		self.tabs.closed.borrow_mut().pop_front();
		other.append_tab(state);
		other.make_active();
		other.toggle_view.grab_focus();
	}
}
