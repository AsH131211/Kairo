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
