use super::actions::FileWork;
use super::*;
use kairo_fs::{Conflict, Job, Progress};
use std::sync::{atomic::Ordering as AtomicOrder, mpsc};
use std::{
	collections::VecDeque,
	fs, io,
	io::Write,
	os::unix::{
		ffi::{OsStrExt, OsStringExt},
		fs::OpenOptionsExt,
	},
};

type Callback = Box<dyn FnOnce(bool)>;
pub(super) struct Pending {
	pub work: FileWork,
	pub total: usize,
	pub label: &'static str,
	pub callback: Callback,
	id: String,
	pub record: Option<PathBuf>,
}
pub(super) type Queue = RefCell<VecDeque<Pending>>;

pub(super) fn folder() -> PathBuf {
	std::env::var_os("XDG_STATE_HOME")
		.map(PathBuf::from)
		.filter(|p| p.is_absolute())
		.unwrap_or_else(|| glib::home_dir().join(".local/state"))
		.join("kairo/queue")
}

pub(super) fn save(path: &std::path::Path, job: &Job) -> io::Result<()> {
	let (kind, folder, sources): (&str, &PathBuf, &[PathBuf]) = match job {
		Job::Transfer {
			folder,
			sources,
			moving,
		} => (if *moving { "move" } else { "copy" }, folder, sources),
		Job::Compress {
			sources,
			archive,
			format,
		} => (format.key(), archive, sources),
		Job::Extract {
			archive,
			destination,
			create_subfolder,
		} => (
			if *create_subfolder {
				"subfolder"
			} else {
				"extract"
			},
			destination,
			std::slice::from_ref(archive),
		),
		Job::ExtractAll {
			archives,
			destination,
		} => ("all", destination, archives),
		_ => return Err(io::ErrorKind::InvalidInput.into()),
	};
	fs::create_dir_all(path.parent().unwrap())?;
	let mut bytes = kind.as_bytes().to_vec();
	bytes.push(0);
	for file in std::iter::once(folder).chain(sources) {
		bytes.extend_from_slice(file.as_os_str().as_bytes());
		bytes.push(0);
	}
	let tmp = path.with_extension("tmp");
	let mut file = fs::OpenOptions::new()
		.create_new(true)
		.write(true)
		.mode(0o600)
		.open(&tmp)?;
	file.write_all(&bytes)?;
	file.sync_all()?;
	fs::rename(tmp, path)?;
	fs::File::open(path.parent().unwrap())?.sync_all()
}

fn load(path: &std::path::Path) -> Option<Job> {
	let data = fs::read(path).ok()?;
	let mut paths = data
		.strip_suffix(&[0])?
		.split(|&b| b == 0)
		.map(|b| PathBuf::from(std::ffi::OsString::from_vec(b.to_vec())));
	let first = paths.next()?;
	let (kind, folder) = if first.is_absolute() {
		("copy", first)
	} else {
		(first.to_str()?, paths.next()?)
	};
	let sources: Vec<_> = paths.collect();
	if sources.is_empty() || !folder.is_absolute() || sources.iter().any(|p| !p.is_absolute()) {
		return None;
	}
	Some(match kind {
		"copy" | "move" => Job::Transfer {
			folder,
			sources,
			moving: kind == "move",
		},
		"all" => Job::ExtractAll {
			destination: folder,
			archives: sources,
		},
		"subfolder" | "extract" if sources.len() == 1 => Job::Extract {
			archive: sources[0].clone(),
			destination: folder,
			create_subfolder: kind == "subfolder",
		},
		_ => Job::Compress {
			archive: folder,
			sources,
			format: kairo_fs::ArchiveFormat::from_key(kind)?,
		},
	})
}

fn describe(job: &Job) -> String {
	let (label, paths, dest): (&str, &[PathBuf], &PathBuf) = match job {
		Job::Transfer {
			sources,
			folder,
			moving,
		} => (if *moving { "Move" } else { "Copy" }, sources, folder),
		Job::Duplicate { sources, folder } => ("Duplicate", sources, folder),
		Job::Compress {
			sources, archive, ..
		} => ("Compress", sources, archive),
		Job::ExtractAll {
			archives,
			destination,
		} => ("Extract", archives, destination),
		Job::Extract {
			archive,
			destination,
			..
		} => ("Extract", std::slice::from_ref(archive), destination),
		_ => return "File operation".into(),
	};
	format!(
		"{label} {} → {}",
		paths
			.iter()
			.map(|p| p.display().to_string())
			.collect::<Vec<_>>()
			.join(", "),
		dest.display()
	)
}

pub(super) fn persist(work: &FileWork, id: &str) -> io::Result<Option<PathBuf>> {
	if let FileWork::Local(
		job @ (Job::Transfer { .. }
		| Job::Extract { .. }
		| Job::ExtractAll { .. }
		| Job::Compress { .. }),
	) = work
	{
		let path = folder().join(id);
		save(&path, job)?;
		Ok(Some(path))
	} else {
		Ok(None)
	}
}
pub(super) fn new_id() -> String {
	format!("{}-{}.copy", std::process::id(), glib::uuid_string_random())
}

type Pane = std::rc::Weak<Browser>;
thread_local! {
 static PANES:RefCell<Vec<Pane>>=const{RefCell::new(Vec::new())};
}
pub(super) fn register(browser: &Rc<Browser>) {
	PANES.with_borrow_mut(|panes| {
		panes.retain(|p| p.strong_count() > 0);
		panes.push(Rc::downgrade(browser))
	});
}
fn panes() -> Vec<Rc<Browser>> {
	PANES.with_borrow(|panes| panes.iter().filter_map(Pane::upgrade).collect())
}

fn paths(work: &FileWork) -> Vec<gio::File> {
	let native = |p: &PathBuf| gio::File::for_path(p);
	match work {
		FileWork::DeviceCopy { sources, folder } => {
			sources.iter().cloned().chain([folder.clone()]).collect()
		}
		FileWork::Local(job) => match job {
			Job::Transfer {
				sources, folder, ..
			}
			| Job::Duplicate { sources, folder } => sources.iter().chain([folder]).map(native).collect(),
			Job::Compress {
				sources, archive, ..
			} => sources.iter().chain([archive]).map(native).collect(),
			Job::ExtractAll {
				archives,
				destination,
			} => archives.iter().chain([destination]).map(native).collect(),
			Job::Extract {
				archive,
				destination,
				..
			} => vec![native(archive), native(destination)],
			#[cfg(feature = "hatchzip")]
			Job::HatchzipExtract {
				archive,
				destination,
				..
			} => vec![native(archive), native(destination)],
			Job::Rename { source, name } => vec![
				native(source),
				native(source)
					.parent()
					.unwrap_or_else(|| native(source))
					.child(name),
			],
			Job::Create { folder, name, .. } => vec![native(folder).child(name)],
			Job::Delete(items) | Job::Trash(items) => items.iter().map(native).collect(),
			Job::SetPermissions { path, .. } => vec![native(path)],
		},
		FileWork::EmptyTrash(_) | FileWork::RestoreTrash(_) | FileWork::Undo(_) => Vec::new(),
	}
}
pub(super) fn conflicts(work: &FileWork) -> bool {
	let requested = paths(work);
	panes().iter().any(|pane| {
		pane.running.borrow().as_ref().is_some_and(|r| {
			r.paths.is_empty()
				|| requested.is_empty()
				|| r.paths.iter().any(|p| {
					requested
						.iter()
						.any(|q| p.equal(q) || p.has_prefix(q) || q.has_prefix(p))
				})
		})
	})
}
pub(super) struct Running {
	paths: Vec<gio::File>,
	progress: Arc<Progress>,
	pausable: bool,
}
impl Running {
	pub fn new(work: &FileWork, progress: Arc<Progress>) -> Self {
		Self {
			paths: paths(work),
			progress,
			pausable: matches!(
				work,
				FileWork::DeviceCopy { .. } | FileWork::Local(Job::Transfer { .. } | Job::Duplicate { .. })
			),
		}
	}
}
pub(super) fn wake() {
	for b in panes() {
		if b.operation.borrow().is_some() {
			continue;
		}
		let ready = b
			.queue
			.borrow()
			.front()
			.is_some_and(|p| !conflicts(&p.work));
		if ready {
			let pending = b.queue.borrow_mut().pop_front().unwrap();
			b.start_work(
				pending.work,
				pending.total,
				pending.label,
				pending.callback,
				pending.record,
			);
		}
	}
}

pub(super) type Request = (PathBuf, mpsc::Sender<(Conflict, bool)>);
pub(super) fn resolver(
	progress: &mut Progress,
	cancel: gio::Cancellable,
) -> mpsc::Receiver<Request> {
	let (tx, rx) = mpsc::channel::<Request>();
	let saved = std::sync::Mutex::new(None);
	progress.on_conflict(move |path| {
		if let Some(choice) = *saved.lock().unwrap() {
			return choice;
		}
		let (reply, receive) = mpsc::channel();
		if tx.send((path, reply)).is_err() {
			return Conflict::Cancel;
		}
		while !cancel.is_cancelled() {
			match receive.recv_timeout(std::time::Duration::from_millis(100)) {
				Ok((choice, all)) => {
					if all {
						*saved.lock().unwrap() = Some(choice)
					}
					return choice;
				}
				Err(mpsc::RecvTimeoutError::Disconnected) => break,
				Err(_) => {}
			}
		}
		Conflict::Cancel
	});
	rx
}
pub(super) fn resolve(browser: &Rc<Browser>, (path, reply): Request) {
	let Some(window) = browser.window.upgrade() else {
		return;
	};
	let dialog = adw::AlertDialog::builder()
		.heading("An item already exists")
		.body(format!(
			"{} already exists. Replace keeps the previous item beside it under a copy name.",
			path.display()
		))
		.build();
	let all = gtk::CheckButton::with_label("Apply to all conflicts in this transfer");
	dialog.set_extra_child(Some(&all));
	dialog.add_responses(&[
		("cancel", "Cancel"),
		("skip", "Skip"),
		("both", "Keep Both"),
		("replace", "Replace"),
	]);
	dialog.set_close_response("cancel");
	dialog.set_default_response(Some("both"));
	dialog.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
	glib::spawn_future_local(async move {
		let answer = dialog.choose_future(Some(&window)).await;
		let choice = match answer.as_str() {
			"skip" => Conflict::Skip,
			"both" => Conflict::KeepBoth,
			"replace" => Conflict::Replace,
			_ => Conflict::Cancel,
		};
		let _ = reply.send((choice, all.is_active()));
	});
}

impl Pending {
	pub fn remove_record(&self) {
		if let Some(path) = &self.record {
			let _ = fs::remove_file(path);
		}
	}
}

impl Browser {
	pub(super) fn enqueue(
		&self,
		work: FileWork,
		total: usize,
		label: &'static str,
		callback: Callback,
		record: Option<PathBuf>,
	) {
		self.queue.borrow_mut().push_back(Pending {
			work,
			total,
			label,
			callback,
			id: new_id(),
			record,
		});
		self.toast("Queued · Manage in File Operations");
	}
	fn cancel_pending(&self, id: &str) {
		let mut queue = self.queue.borrow_mut();
		if let Some(i) = queue.iter().position(|p| p.id == id) {
			let pending = queue.remove(i).unwrap();
			drop(queue);
			pending.remove_record();
			(pending.callback)(false);
		}
	}
	pub(super) fn show_queue(self: &Rc<Self>) {
		let Some(window) = self.window.upgrade() else {
			return;
		};
		let dialog = adw::Dialog::builder()
			.title("File Operations")
			.content_width(480)
			.content_height(360)
			.build();
		let toolbar = adw::ToolbarView::new();
		toolbar.add_top_bar(&adw::HeaderBar::new());
		let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
		if let Some(cancel) = self.operation.borrow().clone() {
			let button = gtk::Button::with_label("Cancel running operation");
			button.connect_clicked(clone!(
				#[weak]
				dialog,
				move |_| {
					cancel.cancel();
					dialog.close();
				}
			));
			list.append(&button);
		}
		if let Some(r) = self.running.borrow().as_ref() {
			let current = gtk::Label::new(None);
			current.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
			self
				.progress
				.bind_property("text", &current, "label")
				.sync_create()
				.build();
			list.append(&current);
			let bar = gtk::ProgressBar::new();
			self
				.progress
				.bind_property("fraction", &bar, "fraction")
				.sync_create()
				.build();
			list.append(&bar);
			if r.pausable {
				let progress = r.progress.clone();
				let pause = gtk::Button::with_label(if progress.paused.load(AtomicOrder::Relaxed) {
					"Resume"
				} else {
					"Pause"
				});
				pause.connect_clicked(move |b| {
					let was = progress.paused.fetch_xor(true, AtomicOrder::Relaxed);
					b.set_label(if was { "Pause" } else { "Resume" });
				});
				list.append(&pause);
			}
		}
		let row = |text: String| {
			let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
			let label = gtk::Label::new(Some(&text));
			label.set_wrap(true);
			label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
			label.set_hexpand(true);
			row.append(&label);
			list.append(&row);
			row
		};
		for pending in self.queue.borrow().iter() {
			let r = row(match &pending.work {
				FileWork::Local(job) => describe(job),
				FileWork::DeviceCopy { folder, .. } => format!("Device copy → {}", folder.parse_name()),
				_ => pending.label.into(),
			});
			for (icon, delta) in [("go-up-symbolic", -1isize), ("go-down-symbolic", 1)] {
				let id = pending.id.clone();
				let button = gtk::Button::from_icon_name(icon);
				button.set_tooltip_text(Some(if delta < 0 { "Move up" } else { "Move down" }));
				button.connect_clicked(clone!(
					#[weak(rename_to=b)]
					self,
					#[weak]
					dialog,
					move |_| {
						let mut q = b.queue.borrow_mut();
						if let Some(i) = q.iter().position(|p| p.id == id)
							&& let Some(j) = i.checked_add_signed(delta)
							&& j < q.len()
						{
							q.swap(i, j);
						}
						drop(q);
						dialog.close();
						b.show_queue();
					}
				));
				r.append(&button);
			}
			let id = pending.id.clone();
			let button = gtk::Button::with_label("Cancel");
			button.connect_clicked(clone!(
				#[weak(rename_to=b)]
				self,
				#[weak]
				dialog,
				move |_| {
					b.cancel_pending(&id);
					dialog.close();
				}
			));
			r.append(&button);
		}
		if let Ok(entries) = fs::read_dir(folder()) {
			for entry in entries.flatten() {
				let path = entry.path();
				if path.extension().is_none_or(|s| s != "copy")
					|| !entry.file_type().is_ok_and(|t| t.is_file())
				{
					continue;
				}
				let Some((pid, _)) = path
					.file_name()
					.and_then(|s| s.to_str())
					.and_then(|s| s.split_once('-'))
				else {
					continue;
				};
				let Ok(pid) = pid.parse::<u32>() else {
					continue;
				};
				if !self.failed.borrow().contains(&path) && PathBuf::from(format!("/proc/{pid}")).exists() {
					continue;
				}
				let Some(job) = load(&path) else { continue };
				let r = row(describe(&job));
				let action = match &job {
					Job::Transfer { moving: true, .. } => "Retry move",
					Job::Transfer { .. } => "Resume copy",
					_ => "Retry",
				};
				for (text, resume) in [(action, true), ("Discard", false)] {
					let button = gtk::Button::with_label(text);
					button.connect_clicked(clone!(
						#[weak(rename_to=b)]
						self,
						#[weak]
						dialog,
						#[strong]
						path,
						#[strong]
						job,
						move |_| {
							if let Err(e) = fs::remove_file(&path) {
								b.toast(&e.to_string());
								return;
							}
							b.failed.borrow_mut().remove(&path);
							dialog.close();
							if resume {
								let total = match &job {
									Job::Transfer { sources, .. } => sources.len(),
									Job::ExtractAll { archives, .. } => archives.len(),
									_ => 1,
								};
								b.submit(job.clone(), total, "Retrying");
							}
						}
					));
					r.append(&button);
				}
			}
		}
		if list.first_child().is_none() {
			list.append(&gtk::Label::new(Some("No pending operations")));
		}
		toolbar.set_content(Some(&scroller(&list)));
		dialog.set_child(Some(&toolbar));
		dialog.present(Some(&window));
	}
}

#[test]
fn transfer_records_preserve_raw_paths_and_move_intent() {
	let path = std::env::temp_dir().join(glib::uuid_string_random().as_str());
	let sources = vec![PathBuf::from(std::ffi::OsString::from_vec(
		b"/a\xff\nb".to_vec(),
	))];
	let mut job = Job::Transfer {
		folder: "/dest".into(),
		sources: sources.clone(),
		moving: false,
	};
	save(&path, &job).unwrap();
	assert!(matches!(load(&path),Some(Job::Transfer{sources:s,moving:false,..}) if s==sources));
	fs::remove_file(&path).unwrap();
	if let Job::Transfer { moving, .. } = &mut job {
		*moving = true;
	}
	save(&path, &job).unwrap();
	assert!(matches!(
		load(&path),
		Some(Job::Transfer { moving: true, .. })
	));
	fs::remove_file(&path).unwrap();
}
