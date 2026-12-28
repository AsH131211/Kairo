mod actions;
mod context_menu;
mod desktop;
mod devices;
mod drag_drop;
#[cfg(feature = "hatchzip")]
mod hatchzip;
mod open_with;
mod panes;
mod properties;
mod queue;
mod search;
mod settings;
mod share;
mod sidebar;
mod sudo;
mod tabs;
mod watch;

use std::{
	cell::{Cell, RefCell},
	cmp::Ordering,
	path::PathBuf,
	rc::Rc,
	sync::Arc,
};

use adw::prelude::*;
use gtk::{glib, glib::clone};

use crate::{history::History, views};

struct WindowState {
	paned: gtk::Paned,
	searches: gtk::Stack,
	active: RefCell<std::rc::Weak<Browser>>,
	split: adw::OverlaySplitView,
	places: gtk::Box,
	devices: gtk::Box,
	sidebar_targets: RefCell<Vec<drag_drop::SidebarTarget>>,
	volume_watch: RefCell<Option<devices::VolumeWatch>>,
	bookmarks: gtk::Box,
	bookmark_drop: gtk::Box,
	saved: RefCell<Option<Vec<gio::File>>>,
	saving: Cell<bool>,
	undo: RefCell<Vec<Vec<kairo_fs::UndoChange>>>,
}

struct Browser {
	shared: Rc<WindowState>,
	peer: RefCell<std::rc::Weak<Browser>>,
	actions: gio::SimpleActionGroup,
	sort_controls: gtk::Box,
	compact_sort: gtk::MenuButton,
	app: glib::WeakRef<adw::Application>,
	window: glib::WeakRef<adw::ApplicationWindow>,
	running: RefCell<Option<queue::Running>>,
	failed: RefCell<std::collections::HashSet<PathBuf>>,
	queue: queue::Queue,
	watch: watch::Watch,
	tabs: tabs::Tabs,
	history: RefCell<History>,
	loading: RefCell<Option<glib::JoinHandle<()>>>,
	refresh_pending: Cell<bool>,
	visit: Cell<u64>,
	open_selection: RefCell<Option<PathBuf>>,
	entries: gio::ListStore,
	sorted: gtk::SortListModel,
	selection: gtk::MultiSelection,
	breadcrumbs: gtk::Box,
	view: gtk::Stack,
	overlay: gtk::Overlay,
	context_menu: gtk::PopoverMenu,
	#[cfg(test)]
	grid: gtk::GridView,
	#[cfg(test)]
	grid_map: views::ItemMap,
	#[cfg(test)]
	details: gtk::ColumnView,
	#[cfg(test)]
	details_map: views::ItemMap,
	sort: gtk::DropDown,
	descending: gtk::ToggleButton,
	toggle_view: gtk::Button,
	address: gtk::Entry,
	path_mode: gtk::Stack,
	search: gtk::SearchEntry,
	search_results: search::SearchResults,
	pages: gtk::Stack,
	zoom: gtk::Adjustment,
	preferences: Cell<settings::Preferences>,
	status: gtk::Label,
	empty: adw::StatusPage,
	spinner: gtk::Spinner,
	toasts: adw::ToastOverlay,
	progress: gtk::ProgressBar,
	operation: RefCell<Option<gio::Cancellable>>,
	external_file_clipboard: Cell<bool>,
	clipboard_read: RefCell<Option<glib::JoinHandle<()>>>,
	admin: RefCell<Option<Arc<kairo_fs::AdminSession>>>,
	admin_temp_dirs: RefCell<Vec<PathBuf>>,
	admin_button: gtk::Button,
	empty_trash_button: gtk::Button,
	#[cfg(feature = "hatchzip")]
	prefer_hatchzip: Cell<bool>,
}

pub fn open(app: &adw::Application, file: gio::File) {
	if let Some(window) = app.active_window() {
		let _ = window.activate_action("win.open-location-file", Some(&file.uri().to_variant()));
		window.present();
	} else {
		let (window, browser) = build(app);
		browser.load_bookmarks();
		browser.open_location_file(file);
		window.present();
	}
}

pub fn open_new(app: &adw::Application, folder: gio::File) {
	let (window, browser) = build(app);
	browser.load_bookmarks();
	browser.navigate(folder, None);
	window.present();
}

fn build(app: &adw::Application) -> (adw::ApplicationWindow, Rc<Browser>) {
	let window = adw::ApplicationWindow::builder()
		.application(app)
		.title("Kairo")
		.default_width(1080)
		.default_height(690)
		.width_request(470)
		.height_request(360)
		.build();
	window.add_css_class("kairo");

	let header = adw::HeaderBar::new();
	header.add_css_class("kairo-header");
	let sidebar_toggle = toggle("sidebar-show-symbolic", "Show or hide sidebar");
	sidebar_toggle.set_valign(gtk::Align::Center);
	header.pack_start(&sidebar_toggle);
	let searches = gtk::Stack::new();
	searches.set_valign(gtk::Align::Center);
	header.set_title_widget(Some(&searches));

	let menu = gtk::MenuButton::builder()
		.icon_name("open-menu-symbolic")
		.tooltip_text("File actions")
		.menu_model(&actions::menu())
		.build();
	menu.set_valign(gtk::Align::Center);
	header.pack_end(&menu);
	let split = adw::OverlaySplitView::builder()
		.min_sidebar_width(218.0)
		.max_sidebar_width(254.0)
		.sidebar_width_fraction(0.21)
		.build();
	split
		.bind_property("show-sidebar", &sidebar_toggle, "active")
		.bidirectional()
		.sync_create()
		.build();
	let compact = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
		adw::BreakpointConditionLengthType::MaxWidth,
		760.0,
		adw::LengthUnit::Sp,
	));
	compact.add_setters(&[(&split, "collapsed", true), (&split, "show-sidebar", false)]);
	let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
	paned.add_css_class("kairo-panes");
	paned.set_shrink_start_child(false);
	paned.set_shrink_end_child(false);
	compact.add_setters(&[(&paned, "orientation", gtk::Orientation::Vertical)]);
	window.add_breakpoint(compact);

	let shared = Rc::new(WindowState {
		paned,
		searches,
		active: RefCell::default(),
		split,
		places: gtk::Box::new(gtk::Orientation::Vertical, 2),
		devices: gtk::Box::new(gtk::Orientation::Vertical, 2),
		sidebar_targets: RefCell::default(),
		volume_watch: RefCell::default(),
		bookmarks: gtk::Box::new(gtk::Orientation::Vertical, 2),
		bookmark_drop: gtk::Box::new(gtk::Orientation::Horizontal, 8),
		saved: RefCell::default(),
		saving: Cell::new(false),
		undo: RefCell::default(),
	});
	let browser = build_pane(app, &window, &shared);
	shared.paned.set_start_child(Some(&browser.toasts));
	shared.split.set_sidebar(Some(&browser.sidebar()));
	shared.split.set_content(Some(&shared.paned));

	let content = adw::ToolbarView::new();
	content.add_top_bar(&header);
	content.set_top_bar_style(adw::ToolbarStyle::Flat);
	content.set_content(Some(&shared.split));
	window.set_content(Some(&content));

	browser.watch_devices();
	Browser::install_shortcuts(app, &window);
	panes::install(&window, &browser);
	(window, browser)
}

fn build_pane(
	app: &adw::Application,
	window: &adw::ApplicationWindow,
	shared: &Rc<WindowState>,
) -> Rc<Browser> {
	let actions = gio::SimpleActionGroup::new();
	let preferences = settings::Preferences::load();
	let entries = gio::ListStore::new::<glib::BoxedAnyObject>();
	let search = gtk::SearchEntry::builder()
		.placeholder_text("Search files")
		.tooltip_text("Search everywhere (Ctrl+F)")
		.width_chars(8)
		.max_width_chars(34)
		.search_delay(300)
		.build();
	search.update_property(&[gtk::accessible::Property::Label("Search files everywhere")]);
	search.add_css_class("kairo-search-field");
	let show_hidden = Rc::new(Cell::new(preferences.show_hidden));
	let filter = gtk::CustomFilter::new(clone!(
		#[strong]
		show_hidden,
		move |object| {
			let entry = object
				.downcast_ref::<glib::BoxedAnyObject>()
				.unwrap()
				.borrow::<views::Entry>();
			entry.location.is_some() || show_hidden.get() || !entry.info.is_hidden()
		}
	));
	let filtered = gtk::FilterListModel::new(Some(entries.clone()), Some(filter.clone()));
	filtered.set_incremental(true);

	let sort = gtk::DropDown::from_strings(&["Name", "Size", "Type", "Modified"]);
	sort.set_tooltip_text(Some("Sort by"));
	sort.update_property(&[gtk::accessible::Property::Label("Sort by")]);
	let descending = gtk::ToggleButton::builder()
		.icon_name("view-sort-ascending-symbolic")
		.tooltip_text("Ascending order. Click to reverse.")
		.build();
	descending.update_property(&[gtk::accessible::Property::Label(
		"Ascending order. Click to reverse.",
	)]);
	let sort_field = Rc::new(Cell::new(0));
	let reverse = Rc::new(Cell::new(false));
	let sorter = gtk::CustomSorter::new(clone!(
		#[strong]
		sort_field,
		#[strong]
		reverse,
		move |a, b| {
			let a = a
				.downcast_ref::<glib::BoxedAnyObject>()
				.unwrap()
				.borrow::<views::Entry>();
			let b = b
				.downcast_ref::<glib::BoxedAnyObject>()
				.unwrap()
				.borrow::<views::Entry>();
			let by_name = || {
				a.sort_name
					.cmp(&b.sort_name)
					.then_with(|| a.info.name().cmp(&b.info.name()))
			};
			let order = match sort_field.get() {
				1 => a.info.size().cmp(&b.info.size()).then_with(by_name),
				2 => a
					.info
					.content_type()
					.cmp(&b.info.content_type())
					.then_with(by_name),
				3 => a
					.info
					.attribute_uint64("time::modified")
					.cmp(&b.info.attribute_uint64("time::modified"))
					.then_with(by_name),
				_ => by_name(),
			};
			match (views::is_directory(&a.info), views::is_directory(&b.info)) {
				(true, false) => Ordering::Less,
				(false, true) => Ordering::Greater,
				_ if reverse.get() => order.reverse(),
				_ => order,
			}
			.into()
		}
	));
	sort.connect_selected_notify(clone!(
		#[weak]
		sorter,
		#[weak]
		actions,
		move |sort| {
			let selected = sort.selected();
			sort_field.set(selected);
			sorter.changed(gtk::SorterChange::Different);
			let name = match selected {
				1 => "size",
				2 => "type",
				3 => "modified",
				_ => "name",
			};
			if let Some(action) = actions
				.lookup_action("sort-by")
				.and_downcast::<gio::SimpleAction>()
			{
				action.set_state(&name.to_variant());
			}
		}
	));
	descending.connect_toggled(clone!(
		#[weak]
		sorter,
		#[weak]
		actions,
		move |button| {
			let (icon, label) = if button.is_active() {
				(
					"view-sort-descending-symbolic",
					"Descending order. Click to reverse.",
				)
			} else {
				(
					"view-sort-ascending-symbolic",
					"Ascending order. Click to reverse.",
				)
			};
			button.set_icon_name(icon);
			button.set_tooltip_text(Some(label));
			button.update_property(&[gtk::accessible::Property::Label(label)]);
			reverse.set(button.is_active());
			sorter.changed(gtk::SorterChange::Different);
			if let Some(action) = actions
				.lookup_action("sort-descending")
				.and_downcast::<gio::SimpleAction>()
			{
				action.set_state(&button.is_active().to_variant());
			}
		}
	));
	let sorted = gtk::SortListModel::new(Some(filtered.clone()), Some(sorter));
	let selection = gtk::MultiSelection::new(Some(sorted.clone()));
	let zoom = gtk::Adjustment::new(
		f64::from(preferences.icon_size),
		32.0,
		128.0,
		16.0,
		16.0,
		0.0,
	);
	let (grid, grid_map) = views::grid(&selection, &zoom);
	let (details, details_map) = views::details(&selection, &zoom);

	let view = gtk::Stack::new();
	view.add_named(&scroller(&grid), Some("grid"));
	view.add_named(&scroller(&details), Some("details"));

	let empty = adw::StatusPage::builder()
		.halign(gtk::Align::Center)
		.valign(gtk::Align::Center)
		.can_target(false)
		.visible(false)
		.build();
	empty.add_css_class("compact");
	let overlay = gtk::Overlay::new();
	overlay.set_child(Some(&view));
	overlay.add_overlay(&empty);
	overlay.set_vexpand(true);

	let toggle_view = button("view-list-symbolic", "Switch to details", "view");
	toggle_view.set_valign(gtk::Align::Center);
	toggle_view.add_css_class("flat");

	let admin_button = button(
		"dialog-password-symbolic",
		"Administrator mode active · Click to lock",
		"lock-admin",
	);
	admin_button.add_css_class("warning");
	admin_button.set_visible(false);

	let breadcrumbs = gtk::Box::new(gtk::Orientation::Horizontal, 2);
	let crumb_scroll = scroller(&breadcrumbs);
	crumb_scroll.set_policy(gtk::PolicyType::External, gtk::PolicyType::Never);
	crumb_scroll.set_hexpand(true);
	crumb_scroll.hadjustment().connect_changed(|scroll| {
		scroll.set_value(scroll.upper() - scroll.page_size());
	});

	let path = gtk::Box::new(gtk::Orientation::Horizontal, 2);
	path.add_css_class("kairo-path");
	path.set_hexpand(true);
	let open_location = button("folder-open-symbolic", "Edit path (Ctrl+L)", "location");
	open_location.add_css_class("flat");
	path.append(&open_location);
	path.append(&crumb_scroll);

	let address = gtk::Entry::builder()
		.placeholder_text("Enter a file or folder path")
		.primary_icon_name("folder-open-symbolic")
		.width_chars(1)
		.hexpand(true)
		.build();
	address.add_css_class("kairo-address");
	address.update_property(&[gtk::accessible::Property::Label("File or folder path")]);
	let path_mode = gtk::Stack::new();
	path_mode.set_hexpand(true);
	path_mode.add_named(&path, Some("breadcrumbs"));
	path_mode.add_named(&address, Some("address"));

	let sort_controls = gtk::Box::new(gtk::Orientation::Horizontal, 0);
	sort_controls.add_css_class("linked");
	sort_controls.append(&sort);
	sort_controls.append(&descending);
	sort_controls.set_valign(gtk::Align::Center);
	sort_controls.add_css_class("kairo-sort");

	let location = bar();
	location.add_css_class("kairo-location");
	let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 0);
	for (icon, label, action) in [
		("go-previous-symbolic", "Back", "back"),
		("go-next-symbolic", "Forward", "forward"),
		("go-up-symbolic", "Parent folder", "up"),
	] {
		let control = button(icon, label, action);
		control.add_css_class("flat");
		navigation.append(&control);
	}
	location.append(&navigation);
	location.append(&path_mode);
	location.append(&sort_controls);
	let compact_sort = panes::sort_menu();
	location.append(&compact_sort);
	location.append(&toggle_view);
	location.append(&admin_button);

	let spinner = gtk::Spinner::new();
	let status = gtk::Label::new(Some("Opening folder…"));
	status.add_css_class("dim-label");
	status.set_hexpand(true);
	status.set_ellipsize(gtk::pango::EllipsizeMode::End);
	status.set_xalign(0.0);
	let progress = gtk::ProgressBar::new();
	progress.set_width_request(140);
	progress.set_show_text(true);
	progress.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
	progress.set_visible(false);
	let cancel = button("process-stop-symbolic", "Cancel operation", "cancel");
	progress
		.bind_property("visible", &cancel, "visible")
		.sync_create()
		.build();
	let footer = bar();
	footer.add_css_class("kairo-status");
	footer.append(&spinner);
	footer.append(&status);
	footer.append(&progress);
	footer.append(&cancel);
	let empty_trash_button = gtk::Button::builder()
		.label("Empty Trash")
		.action_name("win.empty-trash")
		.valign(gtk::Align::Center)
		.visible(false)
		.build();
	empty_trash_button.add_css_class("kairo-empty-trash");
	footer.append(&empty_trash_button);

	let browser = Rc::new(Browser {
		shared: shared.clone(),
		peer: RefCell::default(),
		actions,
		sort_controls,
		compact_sort,
		app: app.downgrade(),
		window: window.downgrade(),
		running: Default::default(),
		failed: Default::default(),
		queue: Default::default(),
		watch: Default::default(),
		tabs: tabs::Tabs::new(),
		history: RefCell::default(),
		loading: RefCell::default(),
		refresh_pending: Cell::default(),
		visit: Cell::new(0),
		open_selection: RefCell::default(),
		entries,
		sorted: sorted.clone(),
		selection,
		breadcrumbs,
		view,
		overlay,
		context_menu: gtk::PopoverMenu::builder().build(),
		#[cfg(test)]
		grid: grid.clone(),
		#[cfg(test)]
		grid_map: grid_map.clone(),
		#[cfg(test)]
		details: details.clone(),
		#[cfg(test)]
		details_map: details_map.clone(),
		sort,
		descending,
		toggle_view,
		address,
		path_mode,
		search,
		search_results: search::SearchResults::new(),
		pages: gtk::Stack::new(),
		zoom,
		preferences: Cell::new(preferences),
		status,
		empty,
		spinner,
		toasts: adw::ToastOverlay::new(),
		progress,
		operation: RefCell::default(),
		external_file_clipboard: Cell::default(),
		clipboard_read: RefCell::default(),
		admin: RefCell::default(),
		admin_temp_dirs: RefCell::default(),
		admin_button,
		empty_trash_button,
		#[cfg(feature = "hatchzip")]
		prefer_hatchzip: Cell::new(preferences.large),
	});

	let files = adw::ToolbarView::new();
	queue::register(&browser);
	files.add_top_bar(&browser.tabs.bar);
	files.add_top_bar(&location);
	files.add_css_class("kairo-pane");
	browser.pages.add_named(&browser.overlay, Some("browse"));
	browser
		.pages
		.add_named(&browser.search_results.page, Some("search"));
	files.set_content(Some(&browser.pages));
	files.add_bottom_bar(&footer);
	browser.toasts.set_child(Some(&files));

	shared.searches.add_child(&browser.search);
	browser.install_actions(show_hidden, &filter);
	browser
		.toasts
		.insert_action_group("win", Some(&browser.actions));
	browser.set_view_mode(preferences.view);
	browser.install_search();
	browser.install_address(&path);
	browser.zoom.connect_value_changed(clone!(
		#[weak]
		browser,
		move |_| browser.update()
	));
	browser.install_context_menu(&grid, grid_map.clone(), &details, details_map.clone());
	browser.install_file_drag_drop(&grid, grid_map);
	browser.install_file_drag_drop(&details, details_map);
	if let Some(display) = gtk::gdk::Display::default() {
		display.clipboard().connect_changed(clone!(
			#[weak]
			browser,
			move |_| browser.refresh_clipboard_files()
		));
		browser.refresh_clipboard_files();
	}
	grid.connect_activate(clone!(
		#[weak]
		browser,
		move |_, position| browser.activate(position)
	));
	details.connect_activate(clone!(
		#[weak]
		browser,
		move |_, position| browser.activate(position)
	));
	browser.selection.connect_items_changed(clone!(
		#[weak]
		browser,
		move |_, _, _, _| {
			browser.select_opened_file();
			browser.update();
		}
	));
	browser.selection.connect_selection_changed(clone!(
		#[weak]
		browser,
		move |_, _, _| browser.update()
	));
	sorted.connect_pending_notify(clone!(
		#[weak]
		browser,
		move |_| browser.update()
	));
	filtered.connect_pending_notify(clone!(
		#[weak]
		browser,
		move |_| browser.update()
	));
	browser.install_pane_focus();
	browser
}

impl Browser {
	pub(super) fn set_admin(&self, session: Option<Arc<kairo_fs::AdminSession>>) {
		let active = session.is_some();
		*self.admin.borrow_mut() = session;
		self.admin_button.set_visible(active);
		self.enable("lock-admin", active);
	}

	pub(super) fn lock_admin(&self) {
		let was_active = self.admin.borrow().is_some();
		self.cleanup_admin();
		if was_active {
			self.toast("Locked administrator mode.");
		}
		self.admin_button.set_visible(false);
		self.enable("lock-admin", false);
	}

	fn cleanup_admin(&self) {
		if let Some(session) = self.admin.borrow_mut().take() {
			session.close();
		}
		for dir in self.admin_temp_dirs.borrow_mut().drain(..) {
			let _ = std::fs::remove_dir_all(dir);
		}
	}

	fn has_clipboard_files(&self) -> bool {
		self.external_file_clipboard.get() || desktop::has_local_clipboard_files()
	}

	fn refresh_clipboard_files(self: &Rc<Self>) {
		if let Some(read) = self.clipboard_read.take() {
			read.abort();
		}
		self.external_file_clipboard.set(false);
		self.update();
		if desktop::has_local_clipboard_files() {
			return;
		}
		let browser = Rc::downgrade(self);
		self
			.clipboard_read
			.replace(Some(glib::spawn_future_local(async move {
				let contains_files = desktop::read_clipboard_files().await.is_some();
				if let Some(browser) = browser.upgrade() {
					browser.clipboard_read.take();
					browser.external_file_clipboard.set(contains_files);
					browser.update();
				}
			})));
	}

	fn commit_listing(
		self: &Rc<Self>,
		folder: gio::File,
		index: Option<usize>,
		entries: Vec<glib::BoxedAnyObject>,
	) {
		self.watch_folder(&folder);
		self.history.borrow_mut().commit(folder, index);
		self.rebuild_tabs();
		self.rebuild_breadcrumbs();
		self.sync_sidebar();
		if self.is_active_pane() && self.shared.split.is_collapsed() {
			self.shared.split.set_show_sidebar(false);
		}
		self.selection.unselect_all();
		// Finish small sorts before GTK anchors the viewport to an unsorted item.
		// Keep large folders responsive by sorting those in batches.
		self.sorted.set_incremental(entries.len() > 256);
		self.entries.splice(0, self.entries.n_items(), &entries);
	}

	fn navigate(self: &Rc<Self>, folder: gio::File, index: Option<usize>) {
		self.clear_search();
		self.path_mode.set_visible_child_name("breadcrumbs");
		self.load_location(folder, index, false);
	}

	fn open_location_file(self: &Rc<Self>, file: gio::File) {
		self.clear_search();
		self.path_mode.set_visible_child_name("breadcrumbs");
		self.load_location(file, None, true);
	}

	// A move or undo can finish while the other pane is still enumerating.
	// Re-read that pending location without replacing it with the old folder.
	fn refresh_after_change(self: &Rc<Self>) {
		if self.loading.borrow().is_some() {
			self.refresh_pending.set(true);
		} else if !self.search_results.active() {
			self.refresh();
		}
	}

	fn load_location(self: &Rc<Self>, location: gio::File, index: Option<usize>, select_file: bool) {
		self.watch.cancel_batch();
		self.refresh_pending.set(false);
		let visit = self.visit.get().wrapping_add(1);
		self.visit.set(visit);
		self.open_selection.take();
		if let Some(previous) = self.loading.take() {
			previous.abort();
		}

		let handle = glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				let mut selected = None;
				let mut folder = location.clone();
				if select_file
					&& let Ok(info) = location
						.query_info_future(
							"standard::type,standard::is-hidden",
							gio::FileQueryInfoFlags::NONE,
							glib::Priority::DEFAULT,
						)
						.await
					&& !views::is_directory(&info)
					&& let Some(parent) = location.parent()
				{
					selected = location.basename();
					folder = parent;
					if info.is_hidden()
						&& let Some(action) = browser.actions.lookup_action("hidden")
					{
						action.change_state(&true.to_variant());
					}
				}
				let mut streamed = false;
				let result = if let Some(files) = browser.collection(&folder) {
					Ok(sidebar::collection_entries(files).await)
				} else {
					kairo_fs::list_batches(&folder, |batch| {
						let entries = batch
							.into_iter()
							.map(|info| views::Entry::in_folder(info, &folder))
							.collect::<Vec<_>>();
						if !streamed {
							browser.commit_listing(folder.clone(), index, entries);
							streamed = true;
						} else {
							browser.sorted.set_incremental(true);
							browser
								.entries
								.splice(browser.entries.n_items(), 0, &entries);
						}
					})
					.await
					.map(|_| Vec::new())
				};
				browser.loading.take();
				if browser.refresh_pending.get() {
					browser.load_location(location, index, select_file);
					return;
				}
				let show_listing = |entries| {
					if !streamed {
						browser.commit_listing(folder.clone(), index, entries);
					}
					browser.open_selection.replace(selected.clone());
					browser.select_opened_file();
				};
				match result {
					Ok(entries) => show_listing(entries),
					Err(error) if streamed => browser.toast(&format!("Folder partially loaded · {error}")),
					Err(error) if sudo::is_permission_denied(&error) && folder.path().is_some() => {
						browser.update();
						let path = folder.path().unwrap();
						if let Some(session) = sudo::ensure_admin(
							&browser,
							&format!("Enter your sudo password to open {}.", folder.parse_name()),
						)
						.await
						{
							if browser.visit.get() != visit {
								return;
							}
							let result = session.list(path).await;
							if browser.visit.get() != visit {
								return;
							}
							match result {
								Ok(entries) => show_listing(entries.into_iter().map(views::Entry::wrap).collect()),
								Err(error) => {
									browser.toast(&format!("Could not open {} · {error}", folder.parse_name()))
								}
							}
						}
					}
					Err(error) => {
						browser.toast(&format!("Could not open {} · {error}", folder.parse_name()));
					}
				}
				browser.update();
			}
		));

		self.loading.replace(Some(handle));
		self.update();
	}

	fn select_opened_file(&self) {
		let position = self.open_selection.borrow().as_ref().and_then(|name| {
			(0..self.selection.n_items()).find(|&position| {
				self
					.selection
					.item(position)
					.and_downcast::<glib::BoxedAnyObject>()
					.is_some_and(|item| item.borrow::<views::Entry>().info.name() == *name)
			})
		});
		if let Some(position) = position {
			self.open_selection.take();
			self.selection.select_item(position, true);
		}
	}

	fn entry_at(&self, position: u32) -> Option<(gio::File, gio::FileInfo)> {
		let folder = self.current()?;
		let entry = self
			.selection
			.item(position)
			.and_downcast::<glib::BoxedAnyObject>()?;
		let entry = entry.borrow::<views::Entry>();
		let file = entry
			.location
			.clone()
			.unwrap_or_else(|| folder.child(entry.info.name()));
		Some((file, entry.info.clone()))
	}

	fn current(&self) -> Option<gio::File> {
		self.history.borrow().current().cloned()
	}

	pub(super) fn selected_entries(&self) -> Vec<(gio::File, gio::FileInfo)> {
		if self.search_results.active() {
			return Vec::new();
		}
		let selected = self.selection.selection();
		gtk::BitsetIter::init_first(&selected)
			.into_iter()
			.flat_map(|(iter, first)| std::iter::once(first).chain(iter))
			.filter_map(|index| self.entry_at(index))
			.collect()
	}

	fn activate(self: &Rc<Self>, position: u32) {
		if let Some((file, info)) = self.entry_at(position) {
			self.open_entry(file, info);
		}
	}

	fn open_entry(self: &Rc<Self>, file: gio::File, info: gio::FileInfo) {
		if self.loading.borrow().is_some() {
			return;
		}
		if views::is_directory(&info) {
			self.navigate(file, None);
			return;
		}

		let visit = self.visit.get();
		glib::spawn_future_local(clone!(
			#[weak(rename_to = browser)]
			self,
			async move {
				if info.is_symlink() {
					match file
						.query_info_future(
							"standard::type",
							gio::FileQueryInfoFlags::NONE,
							glib::Priority::DEFAULT,
						)
						.await
					{
						Ok(target) => {
							if browser.visit.get() != visit {
								return;
							}
							if views::is_directory(&target) {
								browser.navigate(file.clone(), None);
								return;
							}
						}
						Err(error) if sudo::is_permission_denied(&error) && file.path().is_some() => {
							let path = file.path().unwrap();
							let Some(session) = sudo::ensure_admin(
								&browser,
								&format!("Enter your sudo password to open {}.", info.display_name()),
							)
							.await
							else {
								return;
							};
							if browser.visit.get() != visit {
								return;
							}
							match session.stat(path.clone()).await {
								Ok(entry) if entry.target_is_dir => {
									browser.navigate(file.clone(), None);
								}
								Ok(_) => {
									sudo::open_protected_file(
										&browser,
										&session,
										path,
										info.display_name().to_string(),
									)
									.await;
								}
								Err(error) => {
									browser.toast(&format!("Could not open {} · {error}", info.display_name()))
								}
							}
							return;
						}
						Err(error) => {
							browser.toast(&format!("Could not open {} · {error}", info.display_name()));
							return;
						}
					}
				}

				if let Some(path) = file.path()
					&& let Err(error) = file.read_future(glib::Priority::DEFAULT).await
					&& sudo::is_permission_denied(&error)
				{
					let Some(session) = sudo::ensure_admin(
						&browser,
						&format!("Enter your sudo password to open {}.", info.display_name()),
					)
					.await
					else {
						return;
					};
					if browser.visit.get() != visit {
						return;
					}
					sudo::open_protected_file(&browser, &session, path, info.display_name().to_string())
						.await;
					return;
				}

				let context = gtk::gdk::Display::default().map(|display| display.app_launch_context());
				if let Err(error) =
					gio::AppInfo::launch_default_for_uri_future(&file.uri(), context.as_ref()).await
				{
					browser.toast(&format!("Could not open {} · {error}", info.display_name()));
				} else {
					gtk::RecentManager::default().add_item(&file.uri());
				}
			}
		));
	}

	fn rebuild_breadcrumbs(self: &Rc<Self>) {
		clear(&self.breadcrumbs);
		let mut current = self.current();
		let mut crumbs = Vec::new();
		let home = gio::File::for_path(glib::home_dir());
		while let Some(folder) = current {
			current = if folder.equal(&home) || sidebar::collection_name(&folder).is_some() {
				None
			} else {
				folder.parent()
			};
			crumbs.push(folder);
		}

		let hidden = crumbs.len().saturating_sub(4);
		if hidden > 0 {
			let menu = gio::Menu::new();
			for folder in crumbs.iter().skip(4).rev() {
				let item = gio::MenuItem::new(Some(&folder_name(folder)), None);
				item.set_action_and_target_value(Some("win.visit"), Some(&folder.uri().to_variant()));
				menu.append_item(&item);
			}
			self.breadcrumbs.append(
				&gtk::MenuButton::builder()
					.label("…")
					.tooltip_text("Parent folders")
					.menu_model(&menu)
					.build(),
			);
		}

		for (index, folder) in crumbs.into_iter().take(4).enumerate().rev() {
			if self.breadcrumbs.first_child().is_some() {
				let separator = gtk::Image::from_icon_name("go-next-symbolic");
				separator.set_pixel_size(12);
				separator.add_css_class("kairo-crumb-divider");
				self.breadcrumbs.append(&separator);
			}
			let crumb = gtk::Button::builder()
				.label(folder_name(&folder))
				.tooltip_text(folder.parse_name())
				.build();
			if index == 0 {
				crumb.set_action_name(Some("win.location"));
			} else {
				crumb.set_action_name(Some("win.visit"));
				crumb.set_action_target_value(Some(&folder.uri().to_variant()));
			}
			let label = crumb.child().and_downcast::<gtk::Label>().unwrap();
			label.set_ellipsize(gtk::pango::EllipsizeMode::End);
			label.set_max_width_chars(16);
			crumb.add_css_class("flat");
			if index == 0 {
				crumb.add_css_class("kairo-current-crumb");
			}
			self.breadcrumbs.append(&crumb);
		}
	}

	fn toast(&self, text: &str) {
		let toast = adw::Toast::new(text);
		toast.set_use_markup(false);
		self.toasts.add_toast(toast);
	}

	fn update(&self) {
		let searching = self.search_results.active();
		let count = self.selection.n_items();
		let selected = if searching {
			0
		} else {
			self.selection.selection().size()
		};
		let loading = self.loading.borrow().is_some();
		let busy = self.operation.borrow().is_some();
		let folder = self.current();
		let local = !searching && folder.as_ref().is_some_and(gio::File::is_native);
		let trash = !searching
			&& folder
				.as_ref()
				.is_some_and(|folder| folder.uri() == "trash:///");
		self.empty_trash_button.set_visible(trash);
		self.enable(
			"empty-trash",
			trash && !loading && !busy && self.entries.n_items() > 0,
		);
		let can_queue = local && !loading;
		let can_edit = can_queue && !busy && self.queue.borrow().is_empty();
		let can_copy = !searching && !loading && folder.as_ref().is_some_and(drag_drop::supports_drop);
		let spinning = loading || self.search_results.running.get();
		self.spinner.set_spinning(spinning);
		self.spinner.set_visible(spinning);
		self.status.set_label(&if searching {
			self.search_results.status()
		} else if loading {
			"Opening folder…".into()
		} else if folder.is_none() {
			"Choose a folder to begin".into()
		} else if selected > 0 {
			format!("{selected} selected · {count} items")
		} else {
			format!("{count} {}", if count == 1 { "item" } else { "items" })
		});
		let (title, icon) = if trash && self.entries.n_items() == 0 {
			("Trash is empty", "user-trash-symbolic")
		} else if folder.is_none() {
			("Choose a folder", "folder-open-symbolic")
		} else if self.entries.n_items() == 0 {
			match folder.as_ref().and_then(sidebar::collection_name) {
				Some("Starred") => ("No starred folders", "starred-symbolic"),
				Some("Recent") => ("No recent files", "document-open-recent-symbolic"),
				_ => ("This folder is empty", "folder-symbolic"),
			}
		} else {
			("No matching files", "system-search-symbolic")
		};
		self.empty.set_title(title);
		self.empty.set_icon_name(Some(icon));
		self.empty.set_visible(!loading && count == 0);

		let selected_entries = self.selected_entries();
		let single_dir = selected == 1
			&& selected_entries
				.first()
				.is_some_and(|(_, info)| views::is_directory(info));
		let all_archives = local
			&& selected > 0
			&& selected_entries.iter().all(|(_, info)| {
				!views::is_directory(info)
					&& kairo_fs::is_archive(info.name().as_ref(), info.content_type().as_deref())
			});
		let has_clipboard = self.has_clipboard_files();

		self.enable("back", self.history.borrow().neighbor(-1).is_some());
		self.enable("forward", self.history.borrow().neighbor(1).is_some());
		self.enable(
			"up",
			folder
				.as_ref()
				.is_some_and(|file| sidebar::collection_name(file).is_none() && file.parent().is_some()),
		);
		self.enable("refresh", folder.is_some());
		self.enable("new-folder", can_edit);
		self.enable("new-file", can_edit);
		self.enable("rename", can_edit && selected == 1);
		self.enable(
			"undo",
			!searching
				&& !busy
				&& !self.shared.undo.borrow().is_empty()
				&& !self
					.peer
					.borrow()
					.upgrade()
					.is_some_and(|peer| peer.operation.borrow().is_some()),
		);
		self.enable("copy-to", local && !loading && selected > 0);
		self.enable("move-to", can_queue && selected > 0);
		self.enable("restore-trash", trash && selected > 0 && !busy && !loading);
		self.enable("trash", can_edit && selected > 0);
		self.enable("delete-permanently", can_edit && selected > 0);
		self.enable("open", !loading && selected > 0);
		self.enable("open-new-window", !loading && single_dir);
		self.enable(
			"open-with",
			local && !loading && selected == 1 && !single_dir,
		);
		self.enable(
			"open-with-app",
			local && !loading && selected == 1 && !single_dir,
		);
		self.enable("open-terminal", local && !loading);
		self.enable("cut", can_queue && selected > 0);
		self.enable("copy", can_copy && selected > 0);
		self.enable("paste", can_copy && has_clipboard);
		self.enable("paste-into", can_copy && single_dir && has_clipboard);
		self.enable("duplicate", can_queue && selected > 0);
		self.enable("copy-path", local && !loading);
		self.enable("select-all", !searching && !loading && count > 0);
		self.enable("extract-here", can_queue && all_archives);
		self.enable(
			"extract-subfolder",
			can_queue && selected == 1 && all_archives,
		);
		self.enable("extract-to", can_queue && all_archives);
		#[cfg(feature = "hatchzip")]
		{
			let single_hatchzip = can_edit
				&& selected == 1
				&& selected_entries.first().is_some_and(|(_, info)| {
					!views::is_directory(info) && kairo_fs::is_hatchzip_archive(info.name().as_ref())
				});
			let has_journal = single_hatchzip
				&& folder
					.as_ref()
					.and_then(gio::File::path)
					.zip(selected_entries.first())
					.is_some_and(|(dir, (_, info))| kairo_fs::hatchzip_has_journal(&dir.join(info.name())));
			self.enable("verify-archive", single_hatchzip && !has_journal);
			self.enable("hatchzip-extract", single_hatchzip);
			self.enable("hatchzip-restore", has_journal);
		}
		self.enable("compress", can_queue && selected > 0);
		self.enable("compress-prompt", can_queue && selected > 0);
		self.enable("share", can_edit && selected > 0);
		self.enable(
			"pin-bookmark",
			local && !loading && !self.shared.saving.get() && self.shared.saved.borrow().is_some(),
		);
		self.enable(
			"bookmark",
			local && !loading && !self.shared.saving.get() && self.shared.saved.borrow().is_some(),
		);
		self.enable("properties", !searching && !loading && folder.is_some());
		self.enable("context-menu", !searching);
		self.enable(
			"zoom-in",
			!searching && self.zoom.value() < self.zoom.upper(),
		);
		self.enable(
			"zoom-out",
			!searching && self.zoom.value() > self.zoom.lower(),
		);
		self.enable("zoom-reset", !searching);
		self.toggle_view.set_sensitive(!searching);
		self.sort.set_sensitive(!searching);
		self.descending.set_sensitive(!searching);
		self.compact_sort.set_sensitive(!searching);
		self.enable("cancel", busy);
	}

	fn enable(&self, name: &str, enabled: bool) {
		if let Some(action) = self
			.actions
			.lookup_action(name)
			.and_downcast::<gio::SimpleAction>()
		{
			action.set_enabled(enabled);
		}
	}
}

fn scroller(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
	gtk::ScrolledWindow::builder().child(child).build()
}

fn bar() -> gtk::Box {
	let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
	bar.set_margin_start(12);
	bar.set_margin_end(12);
	bar.set_margin_top(7);
	bar.set_margin_bottom(7);
	bar
}

fn button(icon: &str, label: &str, action: &str) -> gtk::Button {
	let button = gtk::Button::builder()
		.icon_name(icon)
		.tooltip_text(label)
		.action_name(format!("win.{action}"))
		.build();
	button.update_property(&[gtk::accessible::Property::Label(label)]);
	button
}

fn toggle(icon: &str, label: &str) -> gtk::ToggleButton {
	let button = gtk::ToggleButton::builder()
		.icon_name(icon)
		.tooltip_text(label)
		.build();
	button.update_property(&[gtk::accessible::Property::Label(label)]);
	button
}

fn folder_name(folder: &gio::File) -> glib::GString {
	if let Some(name) = sidebar::collection_name(folder) {
		name.into()
	} else if folder.uri() == "trash:///" {
		"Trash".into()
	} else if folder.equal(&gio::File::for_path(glib::home_dir())) {
		"Home".into()
	} else if let Some(path) = folder.basename() {
		glib::filename_display_basename(path)
	} else {
		folder.parse_name()
	}
}

fn clear(container: &gtk::Box) {
	while let Some(child) = container.first_child() {
		container.remove(&child);
	}
}

#[cfg(test)]
mod tests {
	use std::{fs, path::PathBuf, time::Duration};

	use super::*;

	#[test]
	#[ignore = "requires a Wayland compositor and isolated XDG directories; run tests/wayland.sh"]
	fn split_view_on_wayland() {
		let root = PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").expect("use tests/wayland.sh"));
		let left = root.join("split-left");
		let right = root.join("split-right");
		fs::create_dir(&left).unwrap();
		fs::create_dir(&right).unwrap();
		fs::write(left.join("report.txt"), b"split test").unwrap();
		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.SplitTest")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();
		glib::MainContext::default().block_on(async {
			let (window, first) = build(&app);
			let toggle =
				|| gtk::prelude::WidgetExt::activate_action(&window, "win.split-view", None).unwrap();
			window.present();
			first.navigate(gio::File::for_path(&left), None);
			wait_until("first pane", || {
				first.grid.is_mapped() && first.selection.n_items() == 1
			})
			.await;
			toggle();
			let second = first.peer.borrow().upgrade().unwrap();
			first
				.actions
				.change_action_state("hidden", &true.to_variant());
			assert_eq!(
				second.actions.action_state("hidden"),
				Some(true.to_variant())
			);
			first
				.actions
				.change_action_state("hidden", &false.to_variant());
			#[cfg(feature = "hatchzip")]
			{
				first
					.actions
					.change_action_state("hatchzip-large", &true.to_variant());
				assert!(second.prefer_hatchzip.get() && settings::Preferences::load().large);
				second
					.actions
					.change_action_state("hatchzip-large", &false.to_variant());
				assert!(!first.prefer_hatchzip.get() && !settings::Preferences::load().large);
			}
			wait_until("new pane starts in same folder", || {
				second.grid.is_mapped() && second.selection.n_items() == 1
			})
			.await;
			first.selection.select_item(0, true);
			first.new_tab(gio::File::for_path(&right));
			wait_until("new tab", || {
				first.loading.borrow().is_none() && first.current().unwrap().path().unwrap() == right
			})
			.await;
			first.set_view_mode("details");
			first.zoom.set_value(96.);
			first.sort.set_selected(2);
			first.descending.set_active(true);
			first.reorder_tab(1, 0);
			first.close_tab();
			wait_until("previous tab", || {
				first.loading.borrow().is_none() && first.selection.n_items() == 1
			})
			.await;
			wait_until("selection restored", || first.selection.is_selected(0)).await;
			assert_eq!(first.view.visible_child_name().as_deref(), Some("grid"));
			first.reopen_tab();
			assert_eq!(first.view.visible_child_name().as_deref(), Some("details"));
			assert_eq!(first.zoom.value(), 96.);
			assert_eq!(first.sort.selected(), 2);
			assert!(first.descending.is_active());
			first.close_tab();
			wait_until("restored after reopen", || {
				first.loading.borrow().is_none() && first.selection.n_items() == 1
			})
			.await;
			assert!(second.toggle_view.grab_focus());
			assert!(second.is_active_pane());
			let dest = gio::File::for_path(&right);
			gtk::prelude::WidgetExt::activate_action(
				&window,
				"win.visit",
				Some(&dest.uri().to_variant()),
			)
			.unwrap();
			gtk::prelude::WidgetExt::activate_action(&window, "win.view", None).unwrap();
			wait_until("second pane navigated independently", || {
				second.details.is_mapped() && second.current().is_some_and(|f| f.equal(&dest))
			})
			.await;
			assert!(first.grid.is_mapped());
			assert_eq!(first.current().unwrap().path().unwrap(), left);
			assert!(second.accept_file_drop(
				vec![gio::File::for_path(left.join("report.txt"))],
				dest.clone(),
				true,
				Some(Rc::downgrade(&first))
			));
			wait_until("move refreshes both panes", || {
				first.selection.n_items() == 0 && second.selection.n_items() == 1
			})
			.await;
			assert!(!left.join("report.txt").exists());
			assert_eq!(fs::read(right.join("report.txt")).unwrap(), b"split test");
			assert!(first.accept_file_drop(
				vec![dest.child("report.txt")],
				first.current().unwrap(),
				false,
				Some(Rc::downgrade(&second))
			));
			wait_until("reverse copy", || first.selection.n_items() == 1).await;
			assert!(right.join("report.txt").is_file());
			assert_eq!(fs::read(left.join("report.txt")).unwrap(), b"split test");
			assert!(second.toggle_view.grab_focus());
			toggle();
			wait_until("only the active pane remains", || {
				!first.grid.is_mapped() && second.details.is_mapped()
			})
			.await;
			assert_eq!(second.current().unwrap().path().unwrap(), right);
			toggle();
			wait_until("split restored", || {
				first.grid.is_mapped() && second.details.is_mapped()
			})
			.await;
			assert!(window.lookup_action("undo").unwrap().is_enabled());
			gtk::prelude::WidgetExt::activate_action(&window, "win.undo", None).unwrap();
			wait_until("undo updates the opposite pane", || {
				first.selection.n_items() == 0
			})
			.await;
			assert!(right.join("report.txt").is_file());
			assert!(!left.join("report.txt").exists());
			let copy = |name: &str| {
				let folder = root.join(name);
				fs::create_dir(&folder).unwrap();
				first.submit(
					kairo_fs::Job::Transfer {
						sources: vec![right.join("report.txt")],
						folder,
						moving: false,
					},
					1,
					"Copying",
				);
			};
			copy("one");
			copy("two");
			copy("cancelled");
			assert_eq!(first.queue.borrow().len(), 2);
			first.show_queue();
			let dialog = window.visible_dialog().unwrap();
			let mut buttons = Vec::new();
			fn collect(widget: &gtk::Widget, buttons: &mut Vec<gtk::Button>) {
				if let Some(b) = widget.downcast_ref::<gtk::Button>()
					&& b.label().as_deref() == Some("Cancel")
				{
					buttons.push(b.clone());
				}
				let mut child = widget.first_child();
				while let Some(w) = child {
					collect(&w, buttons);
					child = w.next_sibling();
				}
			}
			collect(dialog.upcast_ref(), &mut buttons);
			buttons.last().unwrap().emit_clicked();
			assert_eq!(first.queue.borrow().len(), 1);
			wait_until("queued copy", || {
				first.operation.borrow().is_none() && root.join("two/report.txt").is_file()
			})
			.await;
			assert!(root.join("one/report.txt").is_file() && !root.join("cancelled/report.txt").exists());
			wait_until("queue dialog closed", || window.visible_dialog().is_none()).await;
			let record = queue::folder().join("4294967295-recovered.copy");
			queue::save(
				&record,
				&kairo_fs::Job::Transfer {
					sources: vec![right.join("report.txt")],
					folder: root.join("cancelled"),
					moving: false,
				},
			)
			.unwrap();
			first.show_queue();
			let dialog = window.visible_dialog().unwrap();
			let resume = find_button_by_label(dialog.upcast_ref(), "Resume copy").unwrap();
			assert!(!root.join("cancelled/report.txt").exists());
			resume.emit_clicked();
			wait_until("explicit recovery of pending copy", || {
				first.operation.borrow().is_none() && root.join("cancelled/report.txt").is_file()
			})
			.await;
			assert!(!record.exists());
			window.close();
		});
	}

	#[test]
	#[ignore = "requires isolated XDG directories and GVfs; set KAIRO_TEST_GVFS=1 in tests/wayland.sh"]
	fn empty_trash_on_wayland() {
		use std::os::unix::ffi::OsStrExt;

		let root = PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").expect("use tests/wayland.sh"));
		assert_eq!(glib::user_data_dir(), root.join("data"));

		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.TrashTest")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();
		glib::MainContext::default().block_on(async {
			let trash = gio::File::for_uri("trash:///");
			assert!(
				kairo_fs::list(&trash).await.unwrap().is_empty(),
				"test requires empty isolated Trash"
			);
			let file = root.join("trash-test.txt");
			let directory = root.join("trash-test-folder");
			fs::write(&file, b"test").unwrap();
			fs::create_dir(&directory).unwrap();
			fs::write(directory.join("nested.txt"), b"nested test").unwrap();
			for path in [&file, &directory] {
				gio::File::for_path(path)
					.trash_future(glib::Priority::DEFAULT)
					.await
					.unwrap();
			}
			let (window, browser) = build(&app);
			assert!(!browser.empty_trash_button.is_visible());
			window.present();
			browser.shared.split.set_show_sidebar(true);
			browser.navigate(trash.clone(), None);
			wait_until("Trash shows both fixtures", || {
				browser.empty_trash_button.is_sensitive() && browser.selection.n_items() == 2
			})
			.await;
			assert!(browser.empty_trash_button.is_visible());
			assert_eq!(browser.empty_trash_button.parent(), browser.status.parent());
			assert!(!browser.empty_trash_button.has_css_class("flat"));

			let contents = kairo_fs::list(&trash).await.unwrap();
			assert_eq!(contents.len(), 2);
			for path in [&file, &directory] {
				assert!(contents.iter().any(|info| {
					info
						.attribute_byte_string("trash::orig-path")
						.is_some_and(|original| original.as_bytes() == path.as_os_str().as_bytes())
				}));
			}

			browser.selection.select_all();
			browser.actions.activate_action("restore-trash", None);
			wait_until("restore from trash", || {
				file.is_file()
					&& directory.is_dir()
					&& browser.operation.borrow().is_none()
					&& browser.loading.borrow().is_none()
			})
			.await;
			for path in [&file, &directory] {
				gio::File::for_path(path)
					.trash_future(glib::Priority::DEFAULT)
					.await
					.unwrap();
			}
			browser.refresh();
			wait_until("trash repopulated", || {
				browser.loading.borrow().is_none() && browser.selection.n_items() == 2
			})
			.await;
			for response in ["Cancel", "Empty Trash"] {
				browser.empty_trash_button.emit_clicked();
				wait_until("Empty Trash confirmation appears", || {
					window.visible_dialog().is_some()
				})
				.await;
				let dialog = window
					.visible_dialog()
					.and_downcast::<adw::AlertDialog>()
					.unwrap();
				assert_eq!(dialog.default_response().as_deref(), Some("cancel"));
				find_button_by_label(dialog.upcast_ref(), response)
					.unwrap()
					.emit_clicked();
				wait_until("confirmation closes", || window.visible_dialog().is_none()).await;
				if response == "Cancel" {
					assert_eq!(kairo_fs::list(&trash).await.unwrap().len(), 2);
				}
			}
			wait_until("Trash emptied", || {
				browser.operation.borrow().is_none() && browser.entries.n_items() == 0
			})
			.await;
			assert!(kairo_fs::list(&trash).await.unwrap().is_empty());
			assert!(!browser.empty_trash_button.is_sensitive());
			window.close();
		});
	}

	#[test]
	#[ignore = "requires an isolated Wayland and GVfs session; set KAIRO_TEST_GVFS=1 in tests/wayland.sh"]
	fn devices_on_wayland() {
		let root = PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").expect("use tests/wayland.sh"));
		let fixture = root.join("device-test");
		fs::create_dir_all(fixture.join("source/folder")).unwrap();
		fs::create_dir_all(fixture.join("device")).unwrap();
		fs::create_dir_all(fixture.join("received")).unwrap();
		fs::write(fixture.join("source/folder/report.txt"), b"sent to device").unwrap();

		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.DeviceTest")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();
		glib::MainContext::default().block_on(async {
			let (window, browser) = build(&app);
			window.present();
			if let Ok(name) = std::env::var("KAIRO_TEST_DEVICE_NAME") {
				wait_until("attached USB volume appears", || {
					find_label_matching(browser.shared.devices.upcast_ref(), &name).is_some()
				})
				.await;
			}
			let device = gio::File::for_uri("localtest:///");
			let shown = || {
				std::iter::successors(
					browser.shared.devices.first_child(),
					gtk::Widget::next_sibling,
				)
				.filter_map(|row| row.first_child().and_downcast::<gtk::Button>())
				.any(|button| {
					button
						.action_target_value()
						.and_then(|value| value.get::<String>())
						.is_some_and(|uri| gio::File::for_uri(&uri).equal(&device))
				})
			};
			assert!(!shown());

			for _ in 0..2 {
				device
					.mount_enclosing_volume_future(gio::MountMountFlags::NONE, gio::MountOperation::NONE)
					.await
					.unwrap();
				wait_until("device added to the sidebar", shown).await;
				let mount = gio::VolumeMonitor::get()
					.mounts()
					.into_iter()
					.find(|mount| mount.root().equal(&device))
					.unwrap();
				let relative = fixture.join("device");
				let destination = device.resolve_relative_path(relative.strip_prefix("/").unwrap());
				assert!(!destination.is_native());

				if !fixture.join("device/folder/report.txt").exists() {
					assert!(browser.accept_file_drop(
						vec![gio::File::for_path(fixture.join("source/folder"))],
						destination.clone(),
						false,
						None
					));
					wait_until("dragged folder copied to virtual device", || {
						browser.operation.borrow().is_none()
					})
					.await;
					assert_eq!(
						fs::read(fixture.join("device/folder/report.txt")).unwrap(),
						b"sent to device"
					);
					assert!(fixture.join("source/folder/report.txt").exists());

					let from_device = destination.child("folder");
					let received = gio::File::for_path(fixture.join("received"));
					assert!(browser.accept_file_drop(
						vec![from_device.clone()],
						received.clone(),
						false,
						None
					));
					wait_until("dragged folder copied back from virtual device", || {
						browser.operation.borrow().is_none()
					})
					.await;
					let output = fixture.join("received/folder/report.txt");
					assert_eq!(fs::read(&output).unwrap(), b"sent to device");

					fs::write(&output, b"keep existing file").unwrap();
					assert!(browser.accept_file_drop(vec![from_device], received, false, None));
					wait_until("device copy conflict handled", || {
						browser.operation.borrow().is_none()
					})
					.await;
					assert_eq!(fs::read(&output).unwrap(), b"keep existing file");
				}

				browser.navigate(destination, None);
				wait_until("device folder opened", || {
					browser
						.current()
						.is_some_and(|folder| folder.has_uri_scheme("localtest"))
				})
				.await;
				let clipboard_source = fixture.join("source/clipboard.txt");
				fs::write(&clipboard_source, b"pasted on device").unwrap();
				if !fixture.join("device/clipboard.txt").exists() {
					desktop::set_clipboard_files(vec![gio::File::for_path(&clipboard_source)], false);
					wait_until("Paste enabled on device", || {
						window
							.lookup_action("paste")
							.is_some_and(|action| action.is_enabled())
					})
					.await;
					gtk::prelude::WidgetExt::activate_action(&window, "win.paste", None).unwrap();
					wait_until("file from clipboard reached device", || {
						fixture.join("device/clipboard.txt").exists() && browser.operation.borrow().is_none()
					})
					.await;
					assert_eq!(
						fs::read(fixture.join("device/clipboard.txt")).unwrap(),
						b"pasted on device"
					);
				}

				mount
					.unmount_with_operation_future(gio::MountUnmountFlags::NONE, gio::MountOperation::NONE)
					.await
					.unwrap();
				wait_until("device removed and browser left detached storage", || {
					!shown()
						&& browser
							.current()
							.is_some_and(|folder| folder.equal(&gio::File::for_path(glib::home_dir())))
				})
				.await;
			}
			window.close();
		});
	}

	#[test]
	#[ignore = "requires an isolated display and KAIRO_TEST_DRAG_DRIVER to generate pointer input"]
	fn drag_drop_on_display() {
		use std::process::Command;
		let driver = std::env::var_os("KAIRO_TEST_DRAG_DRIVER").expect("set a pointer input driver");

		let root =
			PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").expect("set a temporary XDG test root"));
		let folder = root.join("pointer-test");
		let destination = folder.join("Destination");
		fs::create_dir_all(&destination).unwrap();
		fs::write(folder.join("drag-copy.txt"), b"copy").unwrap();
		fs::write(folder.join("grid-move.txt"), b"grid").unwrap();
		fs::write(folder.join("details-move.txt"), b"details").unwrap();

		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.PointerTest")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();
		glib::MainContext::default().block_on(async {
			let (window, browser) = build(&app);
			window.set_title(Some("Kairo pointer integration test"));
			browser.navigate(gio::File::for_path(&folder), None);
			window.present();
			wait_until("drag fixture loaded", || {
				window.is_mapped() && browser.selection.n_items() == 4
			})
			.await;

			for (view, name, modifier, contents) in [
				("grid", "grid-move.txt", 0, b"grid".as_slice()),
				("details", "details-move.txt", 0, b"details".as_slice()),
				("details", "drag-copy.txt", 2, b"copy".as_slice()),
			] {
				gtk::prelude::WidgetExt::activate_action(
					&window,
					"win.view-mode",
					Some(&view.to_variant()),
				)
				.unwrap();
				let (widget, items) = if view == "details" {
					(
						browser.details.upcast_ref::<gtk::Widget>(),
						&browser.details_map,
					)
				} else {
					(browser.grid.upcast_ref::<gtk::Widget>(), &browser.grid_map)
				};
				let point = |name| {
					let position = find_item_pos(&browser, name)?;
					for y in (16..widget.height()).step_by(8) {
						for x in (16..widget.width()).step_by(8) {
							if items.hit_test(widget, f64::from(x), f64::from(y))
								== views::HitTarget::Item(position)
								&& let Some(point) =
									widget.compute_point(&window, &gtk::graphene::Point::new(x as f32, y as f32))
							{
								return Some((point.x() as i32, point.y() as i32));
							}
						}
					}
					None
				};
				wait_until("drop coordinates ready", || {
					point(name).is_some() && point("Destination").is_some()
				})
				.await;
				let (x1, y1) = point(name).unwrap();
				let (x2, y2) = point("Destination").unwrap();

				let driver = driver.clone();
				let output = gio::spawn_blocking(move || {
					Command::new(driver)
						.args([x1, y1, x2, y2, modifier].map(|value| value.to_string()))
						.output()
						.unwrap()
				})
				.await
				.unwrap();
				assert!(
					output.status.success(),
					"{}",
					String::from_utf8_lossy(&output.stderr)
				);
				wait_until("dragged file arrived", || {
					destination.join(name).is_file() && browser.operation.borrow().is_none()
				})
				.await;
				assert_eq!(fs::read(destination.join(name)).unwrap(), contents);
				assert_eq!(folder.join(name).exists(), modifier == 2);
			}
			window.close();
		});
	}

	#[test]
	#[ignore = "requires an isolated display and KAIRO_TEST_DRAG_DRIVER to generate pointer input"]
	fn sidebar_drop_on_display() {
		let driver = std::env::var_os("KAIRO_TEST_DRAG_DRIVER").expect("set a pointer input driver");
		let root = PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").expect("set a test root"));
		let source = root.join("sidebar-source");
		let destination = root.join("sidebar-destination");
		fs::create_dir_all(&source).unwrap();
		fs::create_dir_all(&destination).unwrap();
		let filename = "sidebar-file.txt";
		fs::write(source.join(filename), b"sidebar drop").unwrap();

		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.SidebarDropTest")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();

		glib::MainContext::default().block_on(async {
			let (window, browser) = build(&app);
			window.present();
			browser.navigate(gio::File::for_path(&source), None);
			browser.load_bookmarks();
			wait_until("sidebar fixture loaded", || {
				window.is_active()
					&& browser.selection.n_items() == 1
					&& browser.shared.saved.borrow().is_some()
			})
			.await;
			browser.change_bookmark(gio::File::for_path(&destination), true);
			wait_until("bookmark added", || {
				!browser.shared.saving.get() && browser.shared.bookmarks.first_child().is_some()
			})
			.await;
			browser.shared.split.set_show_sidebar(true);
			glib::timeout_future(Duration::from_millis(400)).await;

			let grid = &browser.grid;
			let source_point = (16..grid.height())
				.step_by(8)
				.find_map(|y| {
					(16..grid.width()).step_by(8).find_map(|x| {
						(browser.grid_map.hit_test(grid, f64::from(x), f64::from(y))
							== views::HitTarget::Item(0))
						.then(|| grid.compute_point(&window, &gtk::graphene::Point::new(x as f32, y as f32)))
						.flatten()
					})
				})
				.unwrap();
			let row = browser.shared.bookmarks.first_child().unwrap();
			let bounds = row.compute_bounds(&window).unwrap();
			let x = (bounds.x() + bounds.width() - 8.0) as i32;
			let y = (bounds.y() + bounds.height() / 2.0) as i32;
			let args =
				[source_point.x() as i32, source_point.y() as i32, x, y, 0].map(|value| value.to_string());
			let drag_driver = driver.clone();
			let result =
				gio::spawn_blocking(move || std::process::Command::new(drag_driver).args(args).output())
					.await
					.unwrap()
					.unwrap();
			assert!(
				result.status.success(),
				"{}",
				String::from_utf8_lossy(&result.stderr)
			);
			wait_until("file moved to the sidebar bookmark", || {
				destination.join(filename).is_file() && browser.operation.borrow().is_none()
			})
			.await;
			assert!(!source.join(filename).exists());
			assert_eq!(
				fs::read(destination.join(filename)).unwrap(),
				b"sidebar drop"
			);
			assert!(find_label_matching(window.upcast_ref(), "completed").is_none());

			let drop_zone_shown = Rc::new(Cell::new(false));
			browser.shared.bookmark_drop.connect_visible_notify(clone!(
				#[strong]
				drop_zone_shown,
				move |zone| {
					if zone.is_visible() {
						drop_zone_shown.set(true);
					}
				}
			));

			let targets = [
				(
					"pin-on-starred",
					find_label_matching(browser.shared.places.upcast_ref(), "Starred")
						.unwrap()
						.upcast(),
				),
				(
					"pin-on-row",
					browser.shared.bookmarks.first_child().unwrap(),
				),
				(
					"pin-at-bottom",
					browser.shared.bookmark_drop.parent().unwrap(),
				),
			];
			for (name, target) in targets {
				let candidate = source.join(name);
				fs::create_dir(&candidate).unwrap();
				browser.refresh();
				wait_until("folder available to bookmark", || {
					find_item_pos(&browser, name).is_some()
				})
				.await;
				let position = find_item_pos(&browser, name).unwrap();
				let folder_point = (16..grid.height())
					.step_by(8)
					.find_map(|y| {
						(16..grid.width()).step_by(8).find_map(|x| {
							(browser.grid_map.hit_test(grid, f64::from(x), f64::from(y))
								== views::HitTarget::Item(position))
							.then(|| grid.compute_point(&window, &gtk::graphene::Point::new(x as f32, y as f32)))
							.flatten()
						})
					})
					.unwrap();
				let target = if name == "pin-on-row" {
					// Saving a bookmark rebuilds the rows.
					browser.shared.bookmarks.first_child().unwrap()
				} else {
					target
				};
				let bounds = target.compute_bounds(&window).unwrap();
				let y = if name == "pin-at-bottom" {
					bounds.y() + bounds.height() - 30.0
				} else {
					bounds.y() + bounds.height() / 2.0
				};
				let args = [
					folder_point.x() as i32,
					folder_point.y() as i32,
					(bounds.x() + bounds.width() / 2.0) as i32,
					y as i32,
					0,
				]
				.map(|value| value.to_string());
				let drag_driver = driver.clone();
				let result =
					gio::spawn_blocking(move || std::process::Command::new(drag_driver).args(args).output())
						.await
						.unwrap()
						.unwrap();
				assert!(
					result.status.success(),
					"{}",
					String::from_utf8_lossy(&result.stderr)
				);

				let original = gio::File::for_path(&candidate);
				wait_until(name, || {
					!browser.shared.saving.get() && browser.is_bookmarked(&original)
				})
				.await;
				assert!(candidate.is_dir());
				assert!(!destination.join(name).exists());
				let saved = crate::bookmarks::load().await.unwrap();
				assert!(saved.iter().any(|bookmark| bookmark.equal(&original)));
				assert!(!browser.shared.bookmark_drop.is_visible());
			}
			assert!(
				drop_zone_shown.get(),
				"the bottom bookmark drop target should appear during the drag"
			);
			assert!(find_label_matching(window.upcast_ref(), "completed").is_none());

			window.close();
		});
	}

	#[test]
	#[ignore = "requires an isolated Wayland and GVfs session with KAIRO_TEST_KEY_DRIVER"]
	fn shortcuts_on_display() {
		let driver = PathBuf::from(
			std::env::var_os("KAIRO_TEST_KEY_DRIVER").expect("set a keyboard input driver"),
		);
		let root = PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").expect("set a test root"));
		let source = root.join("shortcut-source");
		let destination = root.join("shortcut-dest");
		fs::create_dir_all(&source).unwrap();
		fs::create_dir_all(&destination).unwrap();
		let original = source.join("shortcut.txt");
		let pasted = destination.join("shortcut.txt");
		fs::write(&original, b"shortcut data").unwrap();
		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.ShortcutTest")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();

		glib::MainContext::default().block_on(async {
			let press = |key: &'static str| {
				let driver = driver.clone();
				async move {
					let status =
						gio::spawn_blocking(move || std::process::Command::new(driver).arg(key).status())
							.await
							.unwrap()
							.unwrap();
					assert!(status.success());
				}
			};
			let (window, browser) = build(&app);
			window.present();
			browser.navigate(gio::File::for_path(&source), None);
			wait_until("shortcut source ready", || {
				window.is_active() && browser.selection.n_items() == 1
			})
			.await;
			browser.selection.select_item(0, true);
			assert!(browser.toggle_view.grab_focus());
			press("copy").await;
			wait_until("Ctrl+C copied files with toolbar focus", || {
				browser.has_clipboard_files()
			})
			.await;
			browser.navigate(gio::File::for_path(&destination), None);
			wait_until("shortcut destination ready", || {
				browser.current().and_then(|file| file.path()).as_ref() == Some(&destination)
			})
			.await;
			assert!(browser.toggle_view.grab_focus());
			press("paste").await;
			wait_until("Ctrl+V pasted into an empty folder", || {
				pasted.exists() && browser.operation.borrow().is_none()
			})
			.await;
			assert!(original.exists());
			assert_eq!(fs::read(&pasted).unwrap(), b"shortcut data");
			let entry = &browser.search;
			assert!(entry.grab_focus());
			entry.set_text("text field");
			press("undo").await;
			assert!(
				pasted.exists(),
				"Ctrl+Z in a text field must leave files alone"
			);
			browser.clear_search();
			assert!(browser.toggle_view.grab_focus());

			press("undo").await;
			wait_until("Ctrl+Z undid the copy", || {
				!pasted.exists() && browser.operation.borrow().is_none()
			})
			.await;
			assert!(original.exists());

			browser.navigate(gio::File::for_path(&source), None);
			wait_until("source open again", || {
				browser.current().and_then(|file| file.path()).as_ref() == Some(&source)
					&& browser.selection.n_items() == 1
			})
			.await;
			browser.selection.select_item(0, true);
			assert!(browser.toggle_view.grab_focus());
			press("cut").await;
			let payload = desktop::read_clipboard_files().await.unwrap();
			assert!(payload.moving);
			browser.navigate(gio::File::for_path(&destination), None);
			wait_until("cut destination ready", || {
				browser.current().and_then(|file| file.path()).as_ref() == Some(&destination)
			})
			.await;
			assert!(browser.toggle_view.grab_focus());
			press("paste").await;
			wait_until("cut and paste moved the file", || {
				pasted.exists() && !original.exists() && browser.operation.borrow().is_none()
			})
			.await;
			press("undo").await;
			wait_until("Ctrl+Z reversed the move", || {
				original.exists() && !pasted.exists() && browser.operation.borrow().is_none()
			})
			.await;

			browser.submit(
				kairo_fs::Job::Trash(vec![original.clone()]),
				1,
				"Moving to Trash",
			);
			wait_until("original in Trash", || {
				!original.exists() && browser.operation.borrow().is_none()
			})
			.await;
			assert!(browser.toggle_view.grab_focus());
			press("undo").await;
			wait_until("Ctrl+Z restored the trashed file", || {
				original.exists() && browser.operation.borrow().is_none()
			})
			.await;
			assert_eq!(fs::read(original).unwrap(), b"shortcut data");
			window.close();
		});
	}

	#[test]
	#[ignore = "requires a Wayland compositor and isolated XDG directories; run tests/wayland.sh"]
	fn browsing_on_wayland() {
		let root = PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").expect("use tests/wayland.sh"));
		assert_eq!(glib::user_config_dir(), root.join("config"));
		assert_eq!(glib::user_data_dir(), root.join("data"));
		let fixture = root.join("fixture");
		fs::create_dir_all(fixture.join("Folder")).unwrap();
		fs::write(fixture.join("report.txt"), b"kairo").unwrap();
		fs::write(fixture.join(".hidden"), b"").unwrap();

		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.FileManager.Test")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();
		let context = glib::MainContext::default();

		context.block_on(async {
			let (window, browser) = build(&app);
			let folder = gio::File::for_path(&fixture);
			browser.load_bookmarks();
			browser.navigate(folder.clone(), None);
			window.present();

			wait_until("mapped window with two visible entries", || {
				browser.selection.n_items() == 2 && window.is_mapped()
			})
			.await;
			assert!(browser.current().unwrap().equal(&folder));
			gtk::prelude::WidgetExt::activate_action(&window, "win.location", None).unwrap();
			assert_eq!(
				browser.path_mode.visible_child_name().as_deref(),
				Some("address")
			);
			assert!(browser.address.selection_bounds().is_some());
			browser
				.address
				.set_text(&folder.child("Folder").parse_name());
			browser.address.emit_activate();
			wait_until("typed path opened", || {
				browser
					.current()
					.is_some_and(|current| current.equal(&folder.child("Folder")))
			})
			.await;
			assert_eq!(
				browser.path_mode.visible_child_name().as_deref(),
				Some("breadcrumbs")
			);
			gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
			wait_until("returned from the typed path", || {
				browser
					.current()
					.is_some_and(|current| current.equal(&folder))
					&& browser.selection.n_items() == 2
			})
			.await;
			assert_eq!(browser.view.visible_child_name().as_deref(), Some("grid"));
			assert!(browser.selection.select_item(0, true));
			gtk::prelude::WidgetExt::activate_action(&window, "win.view", None).unwrap();
			assert_eq!(
				browser.view.visible_child_name().as_deref(),
				Some("details")
			);
			assert!(browser.selection.is_selected(0));
			let default_zoom = browser.zoom.value();
			gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-in", None).unwrap();
			assert!(browser.zoom.value() > default_zoom);
			gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-reset", None).unwrap();
			assert_eq!(browser.zoom.value(), default_zoom);

			gtk::prelude::WidgetExt::activate_action(&window, "win.find", None).unwrap();
			let search = &browser.search;
			let nested = fixture.join("Folder/kairo-search-report.txt");
			fs::write(&nested, b"nested").unwrap();
			search.set_text("SEARCH-REPORT");
			wait_until("global search found a nested file", || {
				browser
					.search_results
					.contains_file(&gio::File::for_path(&nested))
			})
			.await;
			fs::remove_file(nested).unwrap();
			browser.clear_search();
			wait_until("search cleared", || browser.selection.n_items() == 2).await;

			gtk::prelude::WidgetExt::activate_action(&window, "win.hidden", None).unwrap();
			wait_until("hidden entries shown", || browser.selection.n_items() == 3).await;
			browser.activate(0);
			wait_until("folder activation", || {
				browser
					.current()
					.is_some_and(|current| current.equal(&folder.child("Folder")))
			})
			.await;
			gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
			wait_until("back navigation", || {
				browser
					.current()
					.is_some_and(|current| current.equal(&folder))
			})
			.await;
			browser.navigate(folder.child("missing"), None);
			wait_until("failed navigation handled", || {
				browser.loading.borrow().is_none()
			})
			.await;
			assert!(browser.current().unwrap().equal(&folder));

			gtk::prelude::WidgetExt::activate_action(
				&window,
				"win.open-location-file",
				Some(&folder.child("report.txt").uri().to_variant()),
			)
			.unwrap();
			wait_until("file argument selected in parent", || {
				browser
					.selected_entries()
					.iter()
					.any(|(file, _)| file.equal(&folder.child("report.txt")))
			})
			.await;
			assert!(browser.current().unwrap().equal(&folder));

			gtk::prelude::WidgetExt::activate_action(&window, "win.hidden", None).unwrap();
			wait_until("hidden entries filtered", || {
				browser.selection.n_items() == 2
			})
			.await;
			browser.open_location_file(folder.child(".hidden"));
			wait_until("explicit hidden file selected", || {
				browser
					.selected_entries()
					.iter()
					.any(|(file, _)| file.equal(&folder.child(".hidden")))
			})
			.await;

			wait_until("bookmarks loaded", || {
				browser.shared.saved.borrow().is_some()
			})
			.await;
			assert!(!browser.shared.bookmarks.is_visible());
			assert!(
				find_label_matching(&browser.shared.bookmarks.parent().unwrap(), "Bookmarks").is_none()
			);
			gtk::prelude::WidgetExt::activate_action(&window, "win.bookmark", None).unwrap();
			wait_until("bookmarks saved", || !browser.shared.saving.get()).await;
			let saved = crate::bookmarks::load().await.unwrap();
			assert_eq!(saved.len(), 1);
			assert!(saved[0].equal(&folder));
			let starred = gio::File::for_uri("kairo:///starred");
			browser.navigate(starred.clone(), None);
			wait_until("Starred shows the saved folder", || {
				browser
					.current()
					.is_some_and(|current| current.equal(&starred))
					&& browser
						.entry_at(0)
						.is_some_and(|(file, _)| file.equal(&folder))
			})
			.await;
			browser.activate(0);
			wait_until("Starred folder opens at its real path", || {
				browser
					.current()
					.is_some_and(|current| current.equal(&folder))
			})
			.await;
			browser.shared.split.set_show_sidebar(true);
			let row = browser
				.shared
				.bookmarks
				.first_child()
				.and_downcast::<gtk::Button>()
				.unwrap();
			wait_until("bookmark row mapped", || row.is_mapped()).await;
			let click = row
				.observe_controllers()
				.iter::<glib::Object>()
				.filter_map(|controller| controller.unwrap().downcast::<gtk::GestureClick>().ok())
				.find(|gesture| gesture.button() == gtk::gdk::BUTTON_SECONDARY)
				.unwrap();
			click.emit_by_name::<()>("pressed", &[&1i32, &10.0f64, &10.0f64]);
			let popup = row.last_child().and_downcast::<gtk::PopoverMenu>().unwrap();
			wait_until("bookmark menu mapped", || popup.is_mapped()).await;
			let remove = find_label_matching(popup.upcast_ref(), "Remove from Bookmarks").unwrap();
			assert!(remove.parent().unwrap().activate());
			wait_until("bookmark removed", || {
				!browser.shared.saving.get() && !browser.shared.bookmarks.is_visible()
			})
			.await;
			assert!(crate::bookmarks::load().await.unwrap().is_empty());

			gtk::prelude::WidgetExt::activate_action(&window, "win.new-folder", None).unwrap();
			wait_until("new folder dialog", || window.visible_dialog().is_some()).await;
			let dialog = window
				.visible_dialog()
				.and_downcast::<adw::AlertDialog>()
				.unwrap();
			let entry = dialog.extra_child().and_downcast::<gtk::Entry>().unwrap();
			entry.set_text("Created");
			wait_until("create button is ready", || {
				dialog
					.default_widget()
					.is_some_and(|button| button.is_mapped() && button.is_sensitive())
			})
			.await;
			entry.emit_activate();
			wait_until("folder created on disk", || {
				fixture.join("Created").is_dir()
			})
			.await;
			wait_until("created folder appears in the view", || {
				browser.selection.n_items() == 4
			})
			.await;

			// Verify context menu models, keyboard popup, hit-testing, clipboard, archive, dialogs, and permanent delete.
			let bg_labels = collect_menu_labels(browser.background_menu().upcast_ref());
			for expected in [
				"View",
				"Sort by",
				"Refresh",
				"Paste",
				"New",
				"Open Terminal Here",
				"Select All",
				"Copy Folder Path",
				"Properties",
			] {
				assert!(
					bg_labels.iter().any(|l| l == expected),
					"missing background menu item {expected} in {bg_labels:?}"
				);
			}

			// Verify hit_test in Details view (currently active), then switch to Grid view and verify there too.
			assert_eq!(
				browser.view.visible_child_name().as_deref(),
				Some("details")
			);
			assert_eq!(
				browser.details_map.hit_test(&browser.details, 20.0, 12.0),
				views::HitTarget::Ignore
			);
			wait_until("details row allocated", || {
				find_widget_by_css(browser.details.upcast_ref(), "row")
					.is_some_and(|row| row.is_mapped() && row.width() > 0 && row.height() > 0)
			})
			.await;
			let details_row = find_widget_by_css(browser.details.upcast_ref(), "row").unwrap();
			let row_bounds = details_row.compute_bounds(&browser.details).unwrap();
			let row_y = f64::from(row_bounds.y() + row_bounds.height() / 2.0);
			assert!(matches!(
				browser
					.details_map
					.hit_test(&browser.details, f64::from(row_bounds.x() + 24.0), row_y,),
				views::HitTarget::Item(_)
			));
			assert!(matches!(
				browser.details_map.hit_test(
					&browser.details,
					f64::from(row_bounds.x() + row_bounds.width() - 24.0),
					row_y,
				),
				views::HitTarget::Item(_)
			));
			assert_eq!(
				browser.details_map.hit_test(
					&browser.details,
					f64::from(browser.details.width() - 4),
					f64::from(browser.details.height() - 4),
				),
				views::HitTarget::Background
			);

			gtk::prelude::WidgetExt::activate_action(
				&window,
				"win.view-mode",
				Some(&"grid".to_variant()),
			)
			.unwrap();
			wait_until("grid child allocated", || {
				browser
					.grid
					.first_child()
					.is_some_and(|c| c.is_mapped() && c.width() > 0 && c.height() > 0)
			})
			.await;
			assert_eq!(
				browser.grid_map.hit_test(
					&browser.grid,
					f64::from(browser.grid.width() - 4),
					f64::from(browser.grid.height() - 4),
				),
				views::HitTarget::Background
			);
			if let Some(child) = browser.grid.first_child() {
				let bounds = child.compute_bounds(&browser.grid).unwrap();
				let cx = f64::from(bounds.x() + bounds.width() / 2.0);
				let cy = f64::from(bounds.y() + bounds.height() / 2.0);
				assert!(matches!(
					browser.grid_map.hit_test(&browser.grid, cx, cy),
					views::HitTarget::Item(_)
				));
			}

			// Select Folder (index 0) and inspect folder context menu + Open in New Window.
			assert!(browser.selection.select_item(0, true));
			let folder_menu = browser.selection_menu(&browser.selected_entries());
			let folder_labels = collect_menu_labels(folder_menu.upcast_ref());
			for expected in [
				"Open",
				"Open in New Window",
				"Open in Terminal",
				"Cut",
				"Copy",
				"Duplicate",
				"Copy as Path",
				"Compress to",
				"Pin to Bookmarks",
				"Share…",
				"Rename…",
				"Move to Trash",
				"Delete Permanently",
				"Properties",
			] {
				assert!(
					folder_labels.iter().any(|l| l == expected),
					"missing folder menu item {expected} in {folder_labels:?}"
				);
			}

			gtk::prelude::WidgetExt::activate_action(&window, "win.context-menu", None).unwrap();
			wait_until("context menu visible", || browser.context_menu.is_visible()).await;
			browser.context_menu.popdown();
			wait_until("context menu closed", || !browser.context_menu.is_visible()).await;

			gtk::prelude::WidgetExt::activate_action(&window, "win.open-new-window", None).unwrap();
			wait_until("second window opened", || app.windows().len() == 2).await;
			let second = app
				.windows()
				.into_iter()
				.find(|w| w != window.upcast_ref::<gtk::Window>())
				.unwrap();
			second.close();
			wait_until("second window closed", || app.windows().len() == 1).await;

			// Test Sort by / Descending / View-mode stateful actions.
			gtk::prelude::WidgetExt::activate_action(
				&window,
				"win.view-mode",
				Some(&"details".to_variant()),
			)
			.unwrap();
			assert_eq!(
				browser.view.visible_child_name().as_deref(),
				Some("details")
			);
			assert_eq!(
				browser.details_map.hit_test(&browser.details, 20.0, 12.0),
				views::HitTarget::Ignore
			);
			wait_until("details row allocated", || {
				find_widget_by_css(browser.details.upcast_ref(), "row")
					.is_some_and(|row| row.is_mapped() && row.width() > 0 && row.height() > 0)
			})
			.await;
			let details_row = find_widget_by_css(browser.details.upcast_ref(), "row").unwrap();
			let row_bounds = details_row.compute_bounds(&browser.details).unwrap();
			let row_y = f64::from(row_bounds.y() + row_bounds.height() / 2.0);
			assert!(matches!(
				browser
					.details_map
					.hit_test(&browser.details, f64::from(row_bounds.x() + 24.0), row_y,),
				views::HitTarget::Item(_)
			));
			assert!(matches!(
				browser.details_map.hit_test(
					&browser.details,
					f64::from(row_bounds.x() + row_bounds.width() - 24.0),
					row_y,
				),
				views::HitTarget::Item(_)
			));
			gtk::prelude::WidgetExt::activate_action(&window, "win.sort-by", Some(&"size".to_variant()))
				.unwrap();
			assert_eq!(browser.sort.selected(), 1);
			gtk::prelude::WidgetExt::activate_action(&window, "win.sort-descending", None).unwrap();
			assert!(browser.descending.is_active());
			gtk::prelude::WidgetExt::activate_action(&window, "win.sort-by", Some(&"name".to_variant()))
				.unwrap();
			gtk::prelude::WidgetExt::activate_action(&window, "win.sort-descending", None).unwrap();
			gtk::prelude::WidgetExt::activate_action(
				&window,
				"win.view-mode",
				Some(&"grid".to_variant()),
			)
			.unwrap();

			let clipboard = gtk::gdk::Display::default().unwrap().clipboard();
			let set_uri_clipboard = |uri: &str| {
				let list = gtk::gdk::ContentProvider::for_bytes(
					"text/uri-list",
					&glib::Bytes::from_owned(format!("{uri}\r\n").into_bytes()),
				);
				clipboard.set_content(Some(&list)).unwrap();
			};
			set_uri_clipboard(&folder.child("report.txt").uri());
			wait_until("local URIs enable paste", || browser.has_clipboard_files()).await;
			set_uri_clipboard("https://example.com/");
			wait_until("web link clipboard checked", || {
				browser.clipboard_read.borrow().is_none()
			})
			.await;
			assert!(!browser.has_clipboard_files());

			// Find report.txt position, test Copy + Paste in same folder -> report (Copy).txt.
			let report_pos = find_item_pos(&browser, "report.txt").unwrap();
			assert!(browser.selection.select_item(report_pos, true));
			let file_labels = collect_menu_labels(
				browser
					.selection_menu(&browser.selected_entries())
					.upcast_ref(),
			);
			assert!(
				file_labels
					.iter()
					.any(|l| l == "Open With" || l == "Open With…")
			);

			gtk::prelude::WidgetExt::activate_action(&window, "win.copy", None).unwrap();
			gtk::prelude::WidgetExt::activate_action(&window, "win.paste", None).unwrap();
			wait_until("copy+paste created duplicate", || {
				fixture.join("report (Copy).txt").is_file()
					&& find_item_pos(&browser, "report (Copy).txt").is_some()
					&& browser.operation.borrow().is_none()
					&& browser.loading.borrow().is_none()
			})
			.await;

			// Compress report (Copy).txt -> report (Copy).zip, verify archive menu, then extract to subfolder.
			let copy_pos = find_item_pos(&browser, "report (Copy).txt").unwrap();
			assert!(browser.selection.select_item(copy_pos, true));
			gtk::prelude::WidgetExt::activate_action(&window, "win.compress", Some(&"zip".to_variant()))
				.unwrap();
			wait_until("zip created", || {
				fixture.join("report (Copy).zip").is_file()
					&& find_item_pos(&browser, "report (Copy).zip").is_some()
					&& browser.operation.borrow().is_none()
					&& browser.loading.borrow().is_none()
			})
			.await;

			let zip_pos = find_item_pos(&browser, "report (Copy).zip").unwrap();
			assert!(browser.selection.select_item(zip_pos, true));
			let zip_labels = collect_menu_labels(
				browser
					.selection_menu(&browser.selected_entries())
					.upcast_ref(),
			);
			assert!(zip_labels.iter().any(|l| l == "Extract Here"));
			assert!(
				zip_labels
					.iter()
					.any(|l| l == "Extract to \"report (Copy)/\"")
			);
			assert!(zip_labels.iter().any(|l| l == "Extract To…"));
			#[cfg(feature = "hatchzip")]
			assert!(
				zip_labels
					.iter()
					.any(|l| l == "Extract with HatchZip (Large Files)…")
			);

			gtk::prelude::WidgetExt::activate_action(&window, "win.extract-subfolder", None).unwrap();
			wait_until("archive extracted to subfolder", || {
				fixture.join("report (Copy)/report (Copy).txt").is_file()
					&& find_item_pos(&browser, "report (Copy).txt").is_some()
					&& find_item_pos(&browser, "Created").is_some()
					&& browser.operation.borrow().is_none()
					&& browser.loading.borrow().is_none()
			})
			.await;

			// Cut report (Copy).txt and Paste into Created/.
			let copy_pos = find_item_pos(&browser, "report (Copy).txt").unwrap();
			assert!(browser.selection.select_item(copy_pos, true));
			gtk::prelude::WidgetExt::activate_action(&window, "win.cut", None).unwrap();
			let created_pos = find_item_pos(&browser, "Created").unwrap();
			assert!(browser.selection.select_item(created_pos, true));
			gtk::prelude::WidgetExt::activate_action(&window, "win.paste-into", None).unwrap();
			wait_until("cut+paste-into moved file", || {
				fixture.join("Created/report (Copy).txt").is_file()
					&& !fixture.join("report (Copy).txt").exists()
					&& browser.operation.borrow().is_none()
					&& browser.loading.borrow().is_none()
			})
			.await;

			// Open and close Properties, Share, Open With, and Compress dialogs cleanly.
			let report_pos = find_item_pos(&browser, "report.txt").unwrap();
			assert!(browser.selection.select_item(report_pos, true));
			for action in [
				"win.properties",
				"win.share",
				"win.open-with",
				"win.compress-prompt",
			] {
				gtk::prelude::WidgetExt::activate_action(&window, action, None).unwrap();
				wait_until(action, || window.visible_dialog().is_some()).await;
				window.visible_dialog().unwrap().close();
				wait_until("dialog closed", || window.visible_dialog().is_none()).await;
			}

			// Delete Permanently on report (Copy).zip.
			let zip_pos = find_item_pos(&browser, "report (Copy).zip").unwrap();
			assert!(browser.selection.select_item(zip_pos, true));
			gtk::prelude::WidgetExt::activate_action(&window, "win.delete-permanently", None).unwrap();
			wait_until("delete permanently dialog", || {
				window.visible_dialog().is_some()
			})
			.await;
			let del_dialog = window
				.visible_dialog()
				.and_downcast::<adw::AlertDialog>()
				.unwrap();
			let del_btn = find_button_by_label(del_dialog.upcast_ref(), "Delete Permanently").unwrap();
			wait_until("delete button ready", || {
				del_btn.is_mapped() && del_btn.is_sensitive()
			})
			.await;
			del_btn.activate();
			wait_until("zip permanently deleted", || {
				!fixture.join("report (Copy).zip").exists()
					&& browser.operation.borrow().is_none()
					&& browser.loading.borrow().is_none()
			})
			.await;
			assert!(!root.join("data/Trash/files/report (Copy).zip").exists());

			// Clean up extracted folder before continuing original count/trash steps.
			browser.submit(
				kairo_fs::Job::Delete(vec![fixture.join("report (Copy)")]),
				1,
				"Deleting",
			);
			wait_until("cleanup delete completed", || {
				browser.operation.borrow().is_none() && browser.loading.borrow().is_none()
			})
			.await;

			#[cfg(feature = "hatchzip")]
			{
				// Toggle "Use HatchZip for Large Archives" app setting cleanly.
				assert!(!browser.prefer_hatchzip.get());
				gtk::prelude::WidgetExt::activate_action(&window, "win.hatchzip-large", None).unwrap();
				assert!(browser.prefer_hatchzip.get());
				assert!(settings::Preferences::load().large);
				gtk::prelude::WidgetExt::activate_action(&window, "win.hatchzip-large", None).unwrap();
				assert!(!browser.prefer_hatchzip.get());

				// Create an archive, inspect its Disk Space Plan via HatchZip dialog, and extract it.
				let hz_zip = fixture.join("hz-sample.zip");
				browser.submit(
					kairo_fs::Job::Compress {
						sources: vec![fixture.join("Created/report (Copy).txt")],
						archive: hz_zip.clone(),
						format: kairo_fs::ArchiveFormat::Zip,
					},
					1,
					"Compressing",
				);
				wait_until("hz-sample.zip created", || {
					hz_zip.is_file()
						&& find_item_pos(&browser, "hz-sample.zip").is_some()
						&& browser.operation.borrow().is_none()
						&& browser.loading.borrow().is_none()
				})
				.await;

				let hz_pos = find_item_pos(&browser, "hz-sample.zip").unwrap();
				assert!(browser.selection.select_item(hz_pos, true));
				gtk::prelude::WidgetExt::activate_action(&window, "win.hatchzip-large", None).unwrap();
				browser.save_preferences(|p| p.threshold = 0);
				gtk::prelude::WidgetExt::activate_action(&window, "win.extract-here", None).unwrap();
				wait_until("hatchzip dialog opened", || {
					window.visible_dialog().is_some()
				})
				.await;
				let hz_dialog = window.visible_dialog().unwrap();
				wait_until("hatchzip disk space plan rendered", || {
					find_label_matching(hz_dialog.upcast_ref(), "Disk Space Plan").is_some()
						&& (find_label_matching(hz_dialog.upcast_ref(), "Ready — fits on disk").is_some()
							|| find_label_matching(hz_dialog.upcast_ref(), "Fits on disk").is_some())
				})
				.await;
				let hz_extract_btn = find_button_by_label(hz_dialog.upcast_ref(), "Extract").unwrap();
				wait_until("hatchzip extract button sensitive", || {
					hz_extract_btn.is_sensitive() && hz_extract_btn.is_mapped()
				})
				.await;
				let custom_output = fixture.join("HatchZip custom destination");
				let destination = find_widget_by_type::<gtk::Entry>(hz_dialog.upcast_ref()).unwrap();
				destination.set_text(custom_output.to_str().unwrap());
				assert!(
					!hz_extract_btn.is_sensitive(),
					"an uncommitted destination must disable Extract"
				);
				destination.emit_activate();
				wait_until("HatchZip replanned the new destination", || {
					hz_extract_btn.is_sensitive()
				})
				.await;
				let expected_out = kairo_fs::hatchzip_inspect(&hz_zip, Some(&custom_output), None)
					.unwrap()
					.output;

				let undo_before = browser.shared.undo.borrow().len();
				hz_extract_btn.activate();
				wait_until("hatchzip extraction completed", || {
					window.visible_dialog().is_none()
						&& !hz_zip.exists()
						&& expected_out.join("report (Copy).txt").is_file()
						&& browser.operation.borrow().is_none()
						&& browser.loading.borrow().is_none()
				})
				.await;
				assert_eq!(
					fs::read(expected_out.join("report (Copy).txt")).unwrap(),
					b"kairo"
				);
				assert!(undo_before > 1);
				// Only the compression that created this consumed archive is obsolete.
				assert_eq!(browser.shared.undo.borrow().len(), undo_before - 1);
				let cleanup_target = if expected_out == *fixture {
					expected_out.join("report (Copy).txt")
				} else {
					expected_out
				};
				browser.submit(
					kairo_fs::Job::Delete(vec![cleanup_target.clone()]),
					1,
					"Deleting",
				);
				wait_until("hatchzip cleanup completed", || {
					!cleanup_target.exists()
						&& browser.operation.borrow().is_none()
						&& browser.loading.borrow().is_none()
				})
				.await;
			}

			// Test sudo authentication popup (wrong password -> retry -> Enter -> browse protected folder & edit protected file -> lock).
			{
				use std::os::unix::fs::PermissionsExt;
				let locked_dir = fixture.join("locked");
				let locked_inside = locked_dir.join("inside.txt");
				fs::create_dir_all(&locked_dir).unwrap();
				fs::write(&locked_inside, b"inside").unwrap();
				fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
				if fs::read_dir(&locked_dir).is_err() {
					let locked_file = fixture.join("secret.txt");
					fs::write(&locked_file, b"original-secret").unwrap();
					fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o000)).unwrap();

					let helper_bin = std::env::current_exe()
						.unwrap()
						.parent()
						.unwrap()
						.parent()
						.unwrap()
						.join("kairo");
					assert!(
						helper_bin.is_file(),
						"expected built kairo binary at {}",
						helper_bin.display()
					);

					let fake_sudo_dir = root.join("fake-sudo-dir.sh");
					let script_dir = format!(
						"#!/usr/bin/env bash\n\
						if [ \"$1\" = \"-n\" ]; then exit 1; fi\n\
						printf '__KAIRO_SUDO_PROMPT__\\n' >&2\n\
						IFS= read -r pass\n\
						if [ \"$pass\" != \"kairo-pass\" ]; then\n\
						  printf 'Sorry, try again.\\n__KAIRO_SUDO_PROMPT__\\n' >&2\n\
						  IFS= read -r _ || true\n\
						  exit 1\n\
						fi\n\
						chmod 0755 \"{}\"\n\
						shift 4\n\
						if [ \"$1\" = \"--\" ]; then shift; fi\n\
						exec \"$@\"\n",
						locked_dir.display()
					);
					fs::write(&fake_sudo_dir, script_dir).unwrap();
					fs::set_permissions(&fake_sudo_dir, fs::Permissions::from_mode(0o755)).unwrap();
					sudo::set_test_sudo_override(Some((helper_bin.clone(), fake_sudo_dir)));

					browser.navigate(gio::File::for_path(&locked_dir), None);
					wait_until("sudo password dialog shown", || {
						window.visible_dialog().is_some()
					})
					.await;
					let auth_dialog = window.visible_dialog().unwrap();
					let pass_entry =
						find_widget_by_type::<gtk::PasswordEntry>(auth_dialog.upcast_ref()).unwrap();

					pass_entry.set_text("wrong-pass");
					pass_entry.emit_activate();
					wait_until("wrong password error shown", || {
						find_label_matching(auth_dialog.upcast_ref(), "Incorrect password").is_some()
					})
					.await;
					assert!(window.visible_dialog().is_some());
					assert!(pass_entry.text().is_empty());

					pass_entry.set_text("kairo-pass");
					pass_entry.emit_activate();
					wait_until("sudo dialog closed and protected folder opened", || {
						window.visible_dialog().is_none()
							&& browser
								.current()
								.is_some_and(|c| c.equal(&gio::File::for_path(&locked_dir)))
							&& browser.selection.n_items() == 1
							&& browser.admin_button.is_visible()
					})
					.await;

					// Lock admin, go back, and verify opening a protected file prompts for sudo and opens the editor.
					gtk::prelude::WidgetExt::activate_action(&window, "win.lock-admin", None).unwrap();
					assert!(!browser.admin_button.is_visible());

					let fake_sudo_file = root.join("fake-sudo-file.sh");
					let script_file = format!(
						"#!/usr/bin/env bash\n\
						if [ \"$1\" = \"-n\" ]; then exit 1; fi\n\
						printf '__KAIRO_SUDO_PROMPT__\\n' >&2\n\
						IFS= read -r pass\n\
						if [ \"$pass\" != \"kairo-pass\" ]; then\n\
						  printf 'Sorry, try again.\\n__KAIRO_SUDO_PROMPT__\\n' >&2\n\
						  IFS= read -r _ || true\n\
						  exit 1\n\
						fi\n\
						chmod 0644 \"{}\"\n\
						shift 4\n\
						if [ \"$1\" = \"--\" ]; then shift; fi\n\
						exec \"$@\"\n",
						locked_file.display()
					);
					fs::write(&fake_sudo_file, script_file).unwrap();
					fs::set_permissions(&fake_sudo_file, fs::Permissions::from_mode(0o755)).unwrap();
					sudo::set_test_sudo_override(Some((helper_bin, fake_sudo_file)));

					gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
					wait_until("back in fixture", || {
						browser.current().is_some_and(|c| c.equal(&folder))
							&& browser.loading.borrow().is_none()
					})
					.await;
					let secret_pos = find_item_pos(&browser, "secret.txt").unwrap();
					browser.activate(secret_pos);
					wait_until("sudo password dialog shown for file", || {
						window.visible_dialog().is_some()
					})
					.await;
					let file_auth_dialog = window.visible_dialog().unwrap();
					let file_pass_entry =
						find_widget_by_type::<gtk::PasswordEntry>(file_auth_dialog.upcast_ref()).unwrap();
					file_pass_entry.set_text("kairo-pass");
					file_pass_entry.emit_activate();
					wait_until("protected file editor opened", || {
						window
							.visible_dialog()
							.is_some_and(|d| find_widget_by_type::<gtk::TextView>(d.upcast_ref()).is_some())
					})
					.await;
					let editor_dialog = window.visible_dialog().unwrap();
					let text_view = find_widget_by_type::<gtk::TextView>(editor_dialog.upcast_ref()).unwrap();
					text_view.buffer().set_text("updated-secret");
					let save_btn = find_button_by_label(editor_dialog.upcast_ref(), "Save").unwrap();
					wait_until("save button ready", || {
						save_btn.is_mapped() && save_btn.is_sensitive()
					})
					.await;
					save_btn.activate();
					wait_until("protected file saved on disk", || {
						fs::read(&locked_file).ok().as_deref() == Some(b"updated-secret")
					})
					.await;
					editor_dialog.close();
					wait_until("editor closed", || window.visible_dialog().is_none()).await;

					// Lock administrator mode and clean up test artifacts.
					let preview_dir = root.join("admin-preview");
					fs::create_dir(&preview_dir).unwrap();
					fs::write(preview_dir.join("preview.bin"), [0xff]).unwrap();
					browser
						.admin_temp_dirs
						.borrow_mut()
						.push(preview_dir.clone());

					gtk::prelude::WidgetExt::activate_action(&window, "win.lock-admin", None).unwrap();
					assert!(!browser.admin_button.is_visible());
					assert!(!preview_dir.exists());
					assert!(browser.admin_temp_dirs.borrow().is_empty());
					sudo::set_test_sudo_override(None);
					browser.submit(
						kairo_fs::Job::Delete(vec![locked_dir, locked_file]),
						2,
						"Deleting",
					);
					wait_until("sudo test fixtures deleted", || {
						browser.operation.borrow().is_none() && browser.loading.borrow().is_none()
					})
					.await;
				} else {
					fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
					fs::remove_dir_all(&locked_dir).unwrap();
				}
			}

			let report = fixture.join("report.txt");
			browser.submit(
				kairo_fs::Job::Trash(vec![report.clone()]),
				1,
				"Moving to Trash",
			);
			wait_until("trash and refresh completed", || {
				browser.operation.borrow().is_none() && browser.loading.borrow().is_none()
			})
			.await;
			assert!(!report.exists());
			assert_eq!(
				fs::read(root.join("data/Trash/files/report.txt")).unwrap(),
				b"kairo"
			);

			window.set_default_size(620, 510);
			wait_until("compact sidebar breakpoint", || {
				browser.shared.split.is_collapsed()
			})
			.await;
			assert!(!browser.shared.split.shows_sidebar());
			browser.shared.split.set_show_sidebar(true);
			browser.navigate(gio::File::for_path(fixture.join("Folder")), None);
			wait_until(
				"sidebar closes after selecting a folder in compact view",
				|| !browser.shared.split.shows_sidebar(),
			)
			.await;

			window.close();
		});
	}

	#[test]
	#[ignore = "use KAIRO_BENCH=1 with tests/wayland.sh"]
	fn large_directory_on_wayland() {
		let root = PathBuf::from(std::env::var_os("KAIRO_TEST_ROOT").unwrap()).join("bench");
		fs::create_dir(&root).unwrap();
		adw::init().unwrap();
		let app = adw::Application::builder()
			.application_id("io.github.kairo.Benchmark")
			.flags(gio::ApplicationFlags::NON_UNIQUE)
			.build();
		app.register(gio::Cancellable::NONE).unwrap();
		glib::MainContext::default().block_on(async {
			let (window, b) = build(&app);
			window.present();
			wait_until("mapped benchmark", || b.grid.is_mapped()).await;
			for count in [1000, 10000, 100000] {
				let root = root.join(count.to_string());
				fs::create_dir(&root).unwrap();
				for i in 0..count {
					fs::File::create(root.join(format!("item-{i}.txt"))).unwrap();
				}
				b.entries.remove_all();
				let start = std::time::Instant::now();
				b.navigate(gio::File::for_path(&root), None);
				while b.selection.n_items() == 0 || !b.grid.is_mapped() {
					assert!(start.elapsed().as_secs() < 15);
					glib::timeout_future(std::time::Duration::from_millis(5)).await;
				}
				let first = start.elapsed();
				while b.loading.borrow().is_some()
					|| b.selection.n_items() != count
					|| b.sorted.pending() > 0
				{
					assert!(
						start.elapsed().as_secs() < 90,
						"listing stalled at {}",
						b.selection.n_items()
					);
					glib::timeout_future(std::time::Duration::from_millis(10)).await;
				}
				let rss = fs::read_to_string("/proc/self/status")
					.unwrap()
					.lines()
					.find(|l| l.starts_with("VmRSS"))
					.unwrap()
					.to_owned();
				println!(
					"Kairo UI {count} items · first {first:?} · sorted {:?} · {rss}",
					start.elapsed()
				);
				assert!(first.as_secs() < 3);
			}
			b.search_files("no-such-match-kairo", false);
			glib::timeout_future(std::time::Duration::from_millis(20)).await;
			let start = std::time::Instant::now();
			b.clear_search();
			assert!(!b.search_results.running.get());
			println!("Search cancellation {:?}", start.elapsed());
			window.close();
		});
	}
	async fn wait_until(stage: &str, condition: impl Fn() -> bool) {
		for _ in 0..200 {
			if condition() {
				return;
			}
			glib::timeout_future(Duration::from_millis(25)).await;
		}
		panic!("GTK state did not update within five seconds: {stage}");
	}

	fn find_item_pos(browser: &Browser, name: &str) -> Option<u32> {
		for index in 0..browser.selection.n_items() {
			if let Some(entry) = browser
				.selection
				.item(index)
				.and_downcast::<glib::BoxedAnyObject>()
				&& entry.borrow::<views::Entry>().info.display_name() == name
			{
				return Some(index);
			}
		}
		None
	}

	fn collect_menu_labels(model: &gio::MenuModel) -> Vec<String> {
		let mut labels = Vec::new();
		for idx in 0..model.n_items() {
			if let Some(label) = model
				.item_attribute_value(idx, "label", Some(glib::VariantTy::STRING))
				.and_then(|v| v.str().map(str::to_owned))
			{
				labels.push(label);
			}
			if let Some(sub) = model.item_link(idx, "submenu") {
				labels.extend(collect_menu_labels(&sub));
			}
			if let Some(section) = model.item_link(idx, "section") {
				labels.extend(collect_menu_labels(&section));
			}
		}
		labels
	}

	fn find_button_by_label(root: &gtk::Widget, target: &str) -> Option<gtk::Button> {
		if let Some(button) = root.downcast_ref::<gtk::Button>()
			&& button.label().as_deref() == Some(target)
		{
			return Some(button.clone());
		}
		let mut child = root.first_child();
		while let Some(widget) = child {
			if let Some(found) = find_button_by_label(&widget, target) {
				return Some(found);
			}
			child = widget.next_sibling();
		}
		None
	}

	fn find_widget_by_css(root: &gtk::Widget, css_name: &str) -> Option<gtk::Widget> {
		if root.css_name() == css_name {
			return Some(root.clone());
		}
		let mut child = root.first_child();
		while let Some(widget) = child {
			if let Some(found) = find_widget_by_css(&widget, css_name) {
				return Some(found);
			}
			child = widget.next_sibling();
		}
		None
	}

	fn find_widget_by_type<T: IsA<gtk::Widget>>(root: &gtk::Widget) -> Option<T> {
		if let Some(matched) = root.downcast_ref::<T>() {
			return Some(matched.clone());
		}
		let mut child = root.first_child();
		while let Some(widget) = child {
			if let Some(found) = find_widget_by_type::<T>(&widget) {
				return Some(found);
			}
			child = widget.next_sibling();
		}
		None
	}

	fn find_label_matching(root: &gtk::Widget, needle: &str) -> Option<gtk::Label> {
		if let Some(label) = root.downcast_ref::<gtk::Label>()
			&& label.is_visible()
			&& label.label().contains(needle)
		{
			return Some(label.clone());
		}
		let mut child = root.first_child();
		while let Some(widget) = child {
			if let Some(found) = find_label_matching(&widget, needle) {
				return Some(found);
			}
			child = widget.next_sibling();
		}
		None
	}
}
