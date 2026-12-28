use std::{
	ffi::{OsStr, OsString},
	fs::{self, DirBuilder, OpenOptions},
	io::{self, BufRead, BufReader, BufWriter, Read, Write},
	os::fd::{AsRawFd, RawFd},
	os::unix::{
		ffi::{OsStrExt, OsStringExt},
		fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown},
	},
	path::{Path, PathBuf},
	process::{Child, ChildStdin, ChildStdout, Command, Stdio},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
		mpsc,
	},
	thread,
	time::{Duration, Instant},
};

use gio::{glib, prelude::*};
use zeroize::Zeroize;

use crate::{
	archive::ArchiveFormat,
	operations::{Job, Outcome, rename_exclusive, run_blocking},
	stats::{StatsProgress, StatsSnapshot, scan_stats},
};

const SUDO_PROMPT: &str = "__KAIRO_SUDO_PROMPT__";
const HELPER_READY: &str = "KAIRO_HELPER_READY";
const MAX_FRAME_LEN: usize = 64 * 1024 * 1024 + 4096;

#[derive(Clone, Debug)]
pub struct HelperEntry {
	pub name: OsString,
	pub display_name: String,
	pub file_type: u8,
	pub is_hidden: bool,
	pub is_symlink: bool,
	pub size: i64,
	pub content_type: Option<String>,
	pub icon_str: Option<String>,
	pub modified: u64,
	pub created: u64,
	pub accessed: u64,
	pub mode: Option<u32>,
	pub blocks: Option<u64>,
	pub owner: Option<String>,
	pub group: Option<String>,
	pub link_target: Option<OsString>,
	pub target_is_dir: bool,
	pub target_exists: bool,
}

impl HelperEntry {
	fn from_info(path: Option<&Path>, info: &gio::FileInfo) -> Self {
		let (link_target, target_is_dir, target_exists) = if info.is_symlink() {
			if let Some(path) = path {
				let target = fs::read_link(path).ok();
				let meta = fs::metadata(path);
				(
					target.map(PathBuf::into_os_string),
					meta.as_ref().is_ok_and(|m| m.is_dir()),
					meta.is_ok(),
				)
			} else {
				(None, false, false)
			}
		} else {
			(None, false, true)
		};

		Self {
			name: info.name().into_os_string(),
			display_name: info.display_name().to_string(),
			file_type: file_type_to_u8(info.file_type()),
			is_hidden: info.is_hidden(),
			is_symlink: info.is_symlink(),
			size: info.size(),
			content_type: info.content_type().map(|s| s.to_string()),
			icon_str: info
				.icon()
				.and_then(|icon| icon.to_string())
				.map(|s| s.to_string()),
			modified: info.attribute_uint64("time::modified"),
			created: info.attribute_uint64("time::created"),
			accessed: info.attribute_uint64("time::access"),
			mode: info
				.has_attribute("unix::mode")
				.then(|| info.attribute_uint32("unix::mode")),
			blocks: info
				.has_attribute("unix::blocks")
				.then(|| info.attribute_uint64("unix::blocks")),
			owner: info.attribute_string("owner::user").map(|s| s.to_string()),
			group: info.attribute_string("owner::group").map(|s| s.to_string()),
			link_target,
			target_is_dir,
			target_exists,
		}
	}

	pub fn to_file_info(&self) -> gio::FileInfo {
		let info = gio::FileInfo::new();
		info.set_name(&self.name);
		info.set_display_name(&self.display_name);
		info.set_file_type(u8_to_file_type(self.file_type));
		info.set_is_hidden(self.is_hidden);
		info.set_is_symlink(self.is_symlink);
		info.set_size(self.size);
		if let Some(content_type) = &self.content_type {
			info.set_content_type(content_type);
		}
		if let Some(icon_str) = &self.icon_str
			&& let Ok(icon) = gio::Icon::for_string(icon_str)
		{
			info.set_icon(&icon);
		}
		if self.modified > 0 {
			info.set_attribute_uint64("time::modified", self.modified);
			if let Ok(dt) = glib::DateTime::from_unix_utc(self.modified as i64) {
				info.set_modification_date_time(&dt);
			}
		}
		if self.created > 0 {
			info.set_attribute_uint64("time::created", self.created);
		}
		if self.accessed > 0 {
			info.set_attribute_uint64("time::access", self.accessed);
		}
		if let Some(mode) = self.mode {
			info.set_attribute_uint32("unix::mode", mode);
		}
		if let Some(blocks) = self.blocks {
			info.set_attribute_uint64("unix::blocks", blocks);
		}
		if let Some(owner) = &self.owner {
			info.set_attribute_string("owner::user", owner);
		}
		if let Some(group) = &self.group {
			info.set_attribute_string("owner::group", group);
		}
		info
	}
}

#[derive(Debug)]
pub enum AuthError {
	WrongPassword,
	Failed(String),
}

pub fn default_sudo_binary() -> Option<PathBuf> {
	for candidate in ["/usr/bin/sudo", "/bin/sudo"] {
		let path = Path::new(candidate);
		if path.is_file() {
			return Some(path.to_path_buf());
		}
	}
	None
}

struct SessionPipe {
	child: Child,
	stdin: ChildStdin,
	stdout: BufReader<ChildStdout>,
}

impl SessionPipe {
	fn stop(self) {
		let Self {
			mut child,
			stdin,
			stdout,
		} = self;
		drop(stdin);
		drop(stdout);
		for _ in 0..10 {
			if let Ok(Some(_)) = child.try_wait() {
				return;
			}
			thread::sleep(Duration::from_millis(15));
		}
		stop_child(&mut child);
	}
}

fn stop_child(child: &mut Child) {
	let _ = child.kill();
	let _ = child.wait();
}

fn set_nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
	let fd = pipe.as_raw_fd();
	// The pipe owns fd for both fcntl calls.
	let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
	if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

struct Interruptible<'a, T> {
	io: &'a mut T,
	fd: RawFd,
	closed: &'a AtomicBool,
}

impl<T> Interruptible<'_, T> {
	fn retry<R>(
		&mut self,
		events: libc::c_short,
		mut operation: impl FnMut(&mut T) -> io::Result<R>,
	) -> io::Result<R> {
		while !self.closed.load(Ordering::Acquire) {
			match operation(self.io) {
				Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
					let mut descriptor = libc::pollfd {
						fd: self.fd,
						events,
						revents: 0,
					};
					// The stream keeps fd open for the duration of this call.
					if unsafe { libc::poll(&mut descriptor, 1, 50) } == -1 {
						let error = io::Error::last_os_error();
						if error.kind() != io::ErrorKind::Interrupted {
							return Err(error);
						}
					}
				}
				result => return result,
			}
		}
		Err(io::Error::new(
			io::ErrorKind::BrokenPipe,
			"Administrator session is closed",
		))
	}
}

impl<T: Read> Read for Interruptible<'_, T> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		self.retry(libc::POLLIN, |reader| reader.read(buf))
	}
}

impl<T: Write> Write for Interruptible<'_, T> {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.retry(libc::POLLOUT, |writer| writer.write(buf))
	}

	fn flush(&mut self) -> io::Result<()> {
		self.retry(libc::POLLOUT, Write::flush)
	}
}

pub struct AdminSession {
	pipe: Arc<Mutex<Option<SessionPipe>>>,
	closed: AtomicBool,
}

impl Drop for AdminSession {
	fn drop(&mut self) {
		self.close();
	}
}

enum AuthEvent {
	Ready(BufReader<ChildStdout>),
	Prompt,
	WrongPassword,
	OutputClosed,
	ErrorClosed(Option<String>),
	Failed(String),
}

impl AdminSession {
	fn new(mut child: Child, stdin: ChildStdin, stdout: BufReader<ChildStdout>) -> io::Result<Self> {
		if let Err(error) = set_nonblocking(&stdin).and_then(|()| set_nonblocking(stdout.get_ref())) {
			drop((stdin, stdout));
			stop_child(&mut child);
			return Err(error);
		}
		Ok(Self {
			pipe: Arc::new(Mutex::new(Some(SessionPipe {
				child,
				stdin,
				stdout,
			}))),
			closed: AtomicBool::new(false),
		})
	}

	pub fn close(&self) {
		if self.closed.swap(true, Ordering::AcqRel) {
			return;
		}
		let pipe = self.pipe.clone();
		thread::spawn(move || {
			if let Some(session) = pipe
				.lock()
				.unwrap_or_else(|error| error.into_inner())
				.take()
			{
				session.stop();
			}
		});
	}

	pub fn is_alive(&self) -> bool {
		!self.closed.load(Ordering::Acquire)
	}

	pub fn try_nopasswd(exe: &Path, sudo_bin: &Path) -> Option<Self> {
		let mut cmd = Command::new(sudo_bin);
		cmd
			.arg("-n")
			.arg("--")
			.arg(exe)
			.arg("--kairo-fs-helper")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::null());
		let mut child = cmd.spawn().ok()?;
		let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
			stop_child(&mut child);
			return None;
		};

		let (tx, rx) = mpsc::channel();
		thread::spawn(move || {
			let mut reader = BufReader::new(stdout);
			let mut line = String::new();
			if reader.read_line(&mut line).is_ok() && line.trim() == HELPER_READY {
				let _ = tx.send(Some(reader));
			} else {
				let _ = tx.send(None);
			}
		});

		match rx.recv_timeout(Duration::from_secs(3)) {
			Ok(Some(reader)) => Self::new(child, stdin, reader).ok(),
			_ => {
				let _ = child.kill();
				let _ = child.wait();
				None
			}
		}
	}

	pub fn authenticate(
		exe: &Path,
		sudo_bin: &Path,
		password: &mut Vec<u8>,
	) -> Result<Self, AuthError> {
		// Keep the whole password and its delimiter small enough for a new Linux pipe.
		if password.len() >= libc::PIPE_BUF || password.contains(&b'\n') {
			password.zeroize();
			return Err(AuthError::Failed(
				"The sudo password is too long or contains a newline".into(),
			));
		}
		let mut cmd = Command::new(sudo_bin);
		cmd
			.arg("-S")
			.arg("-k")
			.arg("-p")
			.arg(format!("{SUDO_PROMPT}\n"))
			.arg("--")
			.arg(exe)
			.arg("--kairo-fs-helper")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped());

		let spawn_res = cmd.spawn();
		let mut child = match spawn_res {
			Ok(child) => child,
			Err(error) => {
				password.zeroize();
				return Err(AuthError::Failed(error.to_string()));
			}
		};

		let (Some(mut stdin), Some(stdout), Some(stderr)) =
			(child.stdin.take(), child.stdout.take(), child.stderr.take())
		else {
			password.zeroize();
			stop_child(&mut child);
			return Err(AuthError::Failed("Could not open sudo pipes".into()));
		};

		let (tx, rx) = mpsc::channel();
		let tx_out = tx.clone();
		thread::spawn(move || {
			let mut reader = BufReader::new(stdout);
			let mut line = String::new();
			match reader.read_line(&mut line) {
				Ok(n) if n > 0 && line.trim() == HELPER_READY => {
					let _ = tx_out.send(AuthEvent::Ready(reader));
				}
				Ok(0) => {
					let _ = tx_out.send(AuthEvent::OutputClosed);
				}
				Ok(_) => {
					let _ = tx_out.send(AuthEvent::Failed(
						"Unexpected response from sudo helper".into(),
					));
				}
				Err(error) => {
					let _ = tx_out.send(AuthEvent::Failed(error.to_string()));
				}
			}
		});

		thread::spawn(move || {
			let mut reader = BufReader::new(stderr);
			let mut line = String::new();
			let mut last_err = None;
			loop {
				line.clear();
				match reader.read_line(&mut line) {
					Ok(0) => break,
					Ok(_) => {
						let trimmed = line.trim();
						if trimmed == SUDO_PROMPT {
							let _ = tx.send(AuthEvent::Prompt);
						} else if !trimmed.is_empty() {
							let lower = trimmed.to_ascii_lowercase();
							if lower.contains("sorry, try again")
								|| lower.contains("incorrect password")
								|| lower.contains("authentication failure")
							{
								let _ = tx.send(AuthEvent::WrongPassword);
							}
							last_err = Some(trimmed.to_owned());
						}
					}
					Err(_) => break,
				}
			}
			// This reader continues to drain stderr for the lifetime of a successful session.
			let _ = tx.send(AuthEvent::ErrorClosed(last_err));
		});

		let deadline = Instant::now() + Duration::from_secs(30);
		let mut password_sent = false;
		let mut output_closed = false;
		let mut error_closed = None;
		let result = loop {
			match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
				Ok(AuthEvent::Ready(reader)) => break Ok(reader),
				Ok(AuthEvent::Prompt) if password_sent => break Err(AuthError::WrongPassword),
				Ok(AuthEvent::Prompt) => {
					// sudo may start the helper without a prompt. Only answer a real prompt.
					let write = stdin
						.write_all(password)
						.and_then(|()| stdin.write_all(b"\n"));
					password.zeroize();
					if let Err(error) = write {
						break Err(AuthError::Failed(error.to_string()));
					}
					password_sent = true;
				}
				Ok(AuthEvent::WrongPassword) => break Err(AuthError::WrongPassword),
				Ok(AuthEvent::OutputClosed) => output_closed = true,
				Ok(AuthEvent::ErrorClosed(error)) => error_closed = Some(error),
				Ok(AuthEvent::Failed(error)) => break Err(AuthError::Failed(error)),
				Err(_) => {
					break Err(AuthError::Failed(
						"Timed out waiting for sudo authentication".into(),
					));
				}
			}
			if output_closed && let Some(error) = error_closed.take() {
				break Err(AuthError::Failed(error.unwrap_or_else(|| {
					"Authentication failed before helper started".into()
				})));
			}
		};
		password.zeroize();
		match result {
			Ok(reader) => {
				Self::new(child, stdin, reader).map_err(|error| AuthError::Failed(error.to_string()))
			}
			Err(error) => {
				drop(stdin);
				stop_child(&mut child);
				Err(error)
			}
		}
	}

	fn request(&self, req: &Request) -> Result<Response, String> {
		if !self.is_alive() {
			return Err("Administrator session is closed".into());
		}
		let mut guard = self
			.pipe
			.lock()
			.map_err(|_| "Administrator session lock poisoned".to_owned())?;
		let Some(pipe) = guard.as_mut().filter(|_| self.is_alive()) else {
			return Err("Administrator session is closed".into());
		};
		let mut input = Interruptible {
			fd: pipe.stdin.as_raw_fd(),
			io: &mut pipe.stdin,
			closed: &self.closed,
		};
		let result = write_frame(&mut input, &zeroize::Zeroizing::new(req.encode()))
			.and_then(|()| input.flush())
			.and_then(|()| {
				read_frame(&mut Interruptible {
					fd: pipe.stdout.get_ref().as_raw_fd(),
					io: &mut pipe.stdout,
					closed: &self.closed,
				})
			});
		if !self.is_alive() {
			return Err("Administrator session is closed".into());
		}
		match result {
			Ok(Some(frame)) => Response::decode(&frame),
			Ok(None) => {
				self.close();
				Err("Administrator session ended unexpectedly".into())
			}
			Err(error) => {
				self.close();
				Err(format!("Administrator session disconnected · {error}"))
			}
		}
	}

	pub async fn list(self: &Arc<Self>, path: PathBuf) -> Result<Vec<gio::FileInfo>, String> {
		let session = self.clone();
		let entries = gio::spawn_blocking(move || match session.request(&Request::ListDir(path))? {
			Response::Entries(entries) => Ok(entries),
			Response::Error { message, .. } => Err(message),
			_ => Err("Unexpected response from administrator helper".into()),
		})
		.await
		.map_err(|_| "Administrator helper task aborted".to_owned())??;
		Ok(entries.into_iter().map(|e| e.to_file_info()).collect())
	}

	pub async fn stat(self: &Arc<Self>, path: PathBuf) -> Result<HelperEntry, String> {
		let session = self.clone();
		gio::spawn_blocking(move || match session.request(&Request::Stat(path))? {
			Response::Entry(entry) => Ok(entry),
			Response::Error { message, .. } => Err(message),
			_ => Err("Unexpected response from administrator helper".into()),
		})
		.await
		.map_err(|_| "Administrator helper task aborted".to_owned())?
	}

	pub async fn read_file(
		self: &Arc<Self>,
		path: PathBuf,
		max_bytes: usize,
	) -> Result<Vec<u8>, String> {
		let session = self.clone();
		gio::spawn_blocking(
			move || match session.request(&Request::ReadFile { path, max_bytes })? {
				Response::Bytes(data) => Ok(data),
				Response::Error { message, .. } => Err(message),
				_ => Err("Unexpected response from administrator helper".into()),
			},
		)
		.await
		.map_err(|_| "Administrator helper task aborted".to_owned())?
	}

	pub async fn write_file(self: &Arc<Self>, path: PathBuf, data: Vec<u8>) -> Result<(), String> {
		let session = self.clone();
		gio::spawn_blocking(
			move || match session.request(&Request::WriteFile { path, data })? {
				Response::Ok => Ok(()),
				Response::Error { message, .. } => Err(message),
				_ => Err("Unexpected response from administrator helper".into()),
			},
		)
		.await
		.map_err(|_| "Administrator helper task aborted".to_owned())?
	}

	pub fn scan_stats_blocking(
		&self,
		paths: Vec<PathBuf>,
		include_roots: bool,
	) -> Result<StatsSnapshot, String> {
		match self.request(&Request::ScanStats {
			paths,
			include_roots,
		})? {
			Response::Stats(snap) => Ok(snap),
			Response::Error { message, .. } => Err(message),
			_ => Err("Unexpected response from administrator helper".into()),
		}
	}

	pub async fn run_job(self: &Arc<Self>, job: Job) -> Outcome {
		let session = self.clone();
		match gio::spawn_blocking(move || session.request(&Request::RunJob(job))).await {
			Ok(Ok(Response::JobDone(outcome))) => outcome,
			Ok(Ok(Response::Error {
				message,
				permission_denied,
			})) => Outcome {
				notice: None,
				completed: 0,
				error: Some(message),
				permission_denied,
			},
			Ok(Ok(_)) => Outcome {
				notice: None,
				completed: 0,
				error: Some("Unexpected response from administrator helper".into()),
				permission_denied: false,
			},
			Ok(Err(error)) => Outcome {
				notice: None,
				completed: 0,
				error: Some(error),
				permission_denied: false,
			},
			Err(_) => Outcome {
				notice: None,
				completed: 0,
				error: Some("Administrator helper task aborted".into()),
				permission_denied: false,
			},
		}
	}
}

pub fn helper_main() -> glib::ExitCode {
	let stdin = io::stdin();
	let stdout = io::stdout();
	let mut reader = BufReader::new(stdin.lock());
	let mut writer = BufWriter::new(stdout.lock());

	if writer
		.write_all(format!("{HELPER_READY}\n").as_bytes())
		.and_then(|()| writer.flush())
		.is_err()
	{
		return glib::ExitCode::FAILURE;
	}

	serve_loop(&mut reader, &mut writer);
	glib::ExitCode::SUCCESS
}

pub fn serve_loop(reader: &mut impl Read, writer: &mut impl Write) {
	let context = glib::MainContext::new();
	while let Ok(Some(frame)) = read_frame(reader) {
		let req = match Request::decode(&zeroize::Zeroizing::new(frame)) {
			Ok(req) => req,
			Err(error) => {
				let resp = Response::Error {
					message: error,
					permission_denied: false,
				};
				if write_frame(writer, &resp.encode()).is_err() || writer.flush().is_err() {
					break;
				}
				continue;
			}
		};
		if matches!(req, Request::Shutdown) {
			let _ = write_frame(writer, &Response::Ok.encode());
			let _ = writer.flush();
			break;
		}
		let resp = handle_request(&context, req);
		if write_frame(writer, &resp.encode()).is_err() || writer.flush().is_err() {
			break;
		}
	}
}

fn handle_request(context: &glib::MainContext, req: Request) -> Response {
	match req {
		Request::ListDir(path) => {
			let file = gio::File::for_path(&path);
			match context.block_on(crate::list(&file)) {
				Ok(entries) => {
					let mapped = entries
						.iter()
						.map(|info| {
							let child = path.join(info.name());
							HelperEntry::from_info(Some(&child), info)
						})
						.collect();
					Response::Entries(mapped)
				}
				Err(error) => Response::Error {
					permission_denied: error.matches(gio::IOErrorEnum::PermissionDenied),
					message: error.to_string(),
				},
			}
		}
		Request::Stat(path) => {
			let file = gio::File::for_path(&path);
			match file.query_info(
				"standard::*,time::*,unix::*,owner::*",
				gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
				gio::Cancellable::NONE,
			) {
				Ok(info) => Response::Entry(HelperEntry::from_info(Some(&path), &info)),
				Err(error) => Response::Error {
					permission_denied: error.matches(gio::IOErrorEnum::PermissionDenied),
					message: error.to_string(),
				},
			}
		}
		Request::ReadFile { path, max_bytes } => match read_file_bounded(&path, max_bytes) {
			Ok(bytes) => Response::Bytes(bytes),
			Err(error) => Response::Error {
				permission_denied: error.kind() == io::ErrorKind::PermissionDenied,
				message: error.to_string(),
			},
		},
		Request::WriteFile { path, data } => match write_file_preserving(&path, &data) {
			Ok(()) => Response::Ok,
			Err(error) => Response::Error {
				permission_denied: error.kind() == io::ErrorKind::PermissionDenied,
				message: error.to_string(),
			},
		},
		Request::ScanStats {
			paths,
			include_roots,
		} => {
			let progress = Arc::new(StatsProgress::default());
			scan_stats(paths, &gio::Cancellable::new(), &progress, include_roots);
			Response::Stats(progress.snapshot())
		}
		Request::RunJob(job) => Response::JobDone(run_blocking(job)),
		Request::Shutdown => Response::Ok,
	}
}

fn read_file_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
	let meta = fs::metadata(path)?;
	if !meta.is_file() {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"Target is not a regular file",
		));
	}
	if meta.len() > max_bytes as u64 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			format!(
				"File exceeds the {} limit",
				glib::format_size(max_bytes as u64)
			),
		));
	}
	let file = fs::File::open(path)?;
	let mut buf = Vec::with_capacity(meta.len() as usize);
	file.take(max_bytes as u64 + 1).read_to_end(&mut buf)?;
	if buf.len() > max_bytes {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"File exceeded read size limit",
		));
	}
	Ok(buf)
}

fn write_file_preserving(path: &Path, data: &[u8]) -> io::Result<()> {
	let existing = match fs::symlink_metadata(path) {
		Ok(meta) => Some(meta),
		Err(error) if error.kind() == io::ErrorKind::NotFound => None,
		Err(error) => return Err(error),
	};

	if let Some(meta) = &existing
		&& (meta.file_type().is_symlink() || meta.nlink() > 1)
	{
		let mut file = OpenOptions::new().write(true).truncate(true).open(path)?;
		file.write_all(data)?;
		file.sync_all()?;
		return Ok(());
	}

	let parent = path.parent().ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::InvalidInput,
			"Destination has no parent folder",
		)
	})?;
	let staging = parent.join(format!(".kairo-save-{}", glib::uuid_string_random()));
	DirBuilder::new().mode(0o700).create(&staging)?;
	let staged = staging.join("payload");

	let res = (|| -> io::Result<()> {
		{
			let mut out = OpenOptions::new()
				.write(true)
				.create_new(true)
				.open(&staged)?;
			out.write_all(data)?;
			out.sync_all()?;
		}
		if let Some(meta) = &existing {
			let mode = meta.permissions().mode() & 0o7777;
			fs::set_permissions(&staged, fs::Permissions::from_mode(mode))?;
			chown(&staged, Some(meta.uid()), Some(meta.gid()))?;
			fs::rename(&staged, path)?;
		} else {
			fs::set_permissions(&staged, fs::Permissions::from_mode(0o644))?;
			rename_exclusive(&staged, path)?;
		}
		Ok(())
	})();

	let _ = fs::remove_file(&staged);
	let _ = fs::remove_dir(&staging);
	res
}

enum Request {
	ListDir(PathBuf),
	Stat(PathBuf),
	ReadFile {
		path: PathBuf,
		max_bytes: usize,
	},
	WriteFile {
		path: PathBuf,
		data: Vec<u8>,
	},
	ScanStats {
		paths: Vec<PathBuf>,
		include_roots: bool,
	},
	RunJob(Job),
	Shutdown,
}

#[derive(Debug)]
enum Response {
	Entries(Vec<HelperEntry>),
	Entry(HelperEntry),
	Bytes(Vec<u8>),
	Stats(StatsSnapshot),
	JobDone(Outcome),
	Ok,
	Error {
		message: String,
		permission_denied: bool,
	},
}

#[derive(Default)]
struct Encoder {
	buf: Vec<u8>,
}

impl Encoder {
	fn u8(&mut self, v: u8) {
		self.buf.push(v);
	}

	fn bool(&mut self, v: bool) {
		self.u8(u8::from(v));
	}

	fn u32(&mut self, v: u32) {
		self.buf.extend_from_slice(&v.to_be_bytes());
	}

	fn u64(&mut self, v: u64) {
		self.buf.extend_from_slice(&v.to_be_bytes());
	}

	fn i64(&mut self, v: i64) {
		self.buf.extend_from_slice(&v.to_be_bytes());
	}

	fn bytes(&mut self, b: &[u8]) {
		self.u32(b.len() as u32);
		self.buf.extend_from_slice(b);
	}

	fn str(&mut self, s: &str) {
		self.bytes(s.as_bytes());
	}

	fn os(&mut self, s: &OsStr) {
		self.bytes(s.as_bytes());
	}

	fn path(&mut self, p: &Path) {
		self.os(p.as_os_str());
	}

	fn paths(&mut self, ps: &[PathBuf]) {
		self.u32(ps.len() as u32);
		for p in ps {
			self.path(p);
		}
	}

	fn opt_str(&mut self, s: Option<&str>) {
		self.bool(s.is_some());
		if let Some(s) = s {
			self.str(s);
		}
	}

	fn opt_os(&mut self, s: Option<&OsStr>) {
		self.bool(s.is_some());
		if let Some(s) = s {
			self.os(s);
		}
	}

	fn opt_u32(&mut self, v: Option<u32>) {
		self.bool(v.is_some());
		if let Some(v) = v {
			self.u32(v);
		}
	}

	fn opt_u64(&mut self, v: Option<u64>) {
		self.bool(v.is_some());
		if let Some(v) = v {
			self.u64(v);
		}
	}

	fn entry(&mut self, e: &HelperEntry) {
		self.os(&e.name);
		self.str(&e.display_name);
		self.u8(e.file_type);
		self.bool(e.is_hidden);
		self.bool(e.is_symlink);
		self.i64(e.size);
		self.opt_str(e.content_type.as_deref());
		self.opt_str(e.icon_str.as_deref());
		self.u64(e.modified);
		self.u64(e.created);
		self.u64(e.accessed);
		self.opt_u32(e.mode);
		self.opt_u64(e.blocks);
		self.opt_str(e.owner.as_deref());
		self.opt_str(e.group.as_deref());
		self.opt_os(e.link_target.as_deref());
		self.bool(e.target_is_dir);
		self.bool(e.target_exists);
	}
}

struct Decoder<'a> {
	data: &'a [u8],
	pos: usize,
}

impl<'a> Decoder<'a> {
	fn new(data: &'a [u8]) -> Self {
		Self { data, pos: 0 }
	}

	fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
		if self.pos + n > self.data.len() {
			return Err("Truncated helper frame".into());
		}
		let slice = &self.data[self.pos..self.pos + n];
		self.pos += n;
		Ok(slice)
	}

	fn u8(&mut self) -> Result<u8, String> {
		Ok(self.take(1)?[0])
	}

	fn bool(&mut self) -> Result<bool, String> {
		Ok(self.u8()? != 0)
	}

	fn u32(&mut self) -> Result<u32, String> {
		Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
	}

	fn u64(&mut self) -> Result<u64, String> {
		Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
	}

	fn i64(&mut self) -> Result<i64, String> {
		Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
	}

	fn bytes(&mut self) -> Result<Vec<u8>, String> {
		let len = self.u32()? as usize;
		Ok(self.take(len)?.to_vec())
	}

	fn str(&mut self) -> Result<String, String> {
		let bytes = self.bytes()?;
		String::from_utf8(bytes).map_err(|e| e.to_string())
	}

	fn os(&mut self) -> Result<OsString, String> {
		Ok(OsString::from_vec(self.bytes()?))
	}

	fn path(&mut self) -> Result<PathBuf, String> {
		Ok(PathBuf::from(self.os()?))
	}

	fn paths(&mut self) -> Result<Vec<PathBuf>, String> {
		let count = self.u32()? as usize;
		let mut out = Vec::with_capacity(count.min(1024));
		for _ in 0..count {
			out.push(self.path()?);
		}
		Ok(out)
	}

	fn opt_str(&mut self) -> Result<Option<String>, String> {
		if self.bool()? {
			Ok(Some(self.str()?))
		} else {
			Ok(None)
		}
	}

	fn opt_os(&mut self) -> Result<Option<OsString>, String> {
		if self.bool()? {
			Ok(Some(self.os()?))
		} else {
			Ok(None)
		}
	}

	fn opt_u32(&mut self) -> Result<Option<u32>, String> {
		if self.bool()? {
			Ok(Some(self.u32()?))
		} else {
			Ok(None)
		}
	}

	fn opt_u64(&mut self) -> Result<Option<u64>, String> {
		if self.bool()? {
			Ok(Some(self.u64()?))
		} else {
			Ok(None)
		}
	}

	fn entry(&mut self) -> Result<HelperEntry, String> {
		Ok(HelperEntry {
			name: self.os()?,
			display_name: self.str()?,
			file_type: self.u8()?,
			is_hidden: self.bool()?,
			is_symlink: self.bool()?,
			size: self.i64()?,
			content_type: self.opt_str()?,
			icon_str: self.opt_str()?,
			modified: self.u64()?,
			created: self.u64()?,
			accessed: self.u64()?,
			mode: self.opt_u32()?,
			blocks: self.opt_u64()?,
			owner: self.opt_str()?,
			group: self.opt_str()?,
			link_target: self.opt_os()?,
			target_is_dir: self.bool()?,
			target_exists: self.bool()?,
		})
	}
}

impl Request {
	fn encode(&self) -> Vec<u8> {
		let mut enc = Encoder::default();
		match self {
			Self::ListDir(path) => {
				enc.u8(1);
				enc.path(path);
			}
			Self::Stat(path) => {
				enc.u8(2);
				enc.path(path);
			}
			Self::ReadFile { path, max_bytes } => {
				enc.u8(3);
				enc.path(path);
				enc.u64(*max_bytes as u64);
			}
			Self::WriteFile { path, data } => {
				enc.u8(4);
				enc.path(path);
				enc.bytes(data);
			}
			Self::ScanStats {
				paths,
				include_roots,
			} => {
				enc.u8(5);
				enc.paths(paths);
				enc.bool(*include_roots);
			}
			Self::Shutdown => {
				enc.u8(6);
			}
			Self::RunJob(job) => {
				enc.u8(7);
				encode_job(&mut enc, job);
			}
		}
		enc.buf
	}

	fn decode(data: &[u8]) -> Result<Self, String> {
		let mut dec = Decoder::new(data);
		match dec.u8()? {
			1 => Ok(Self::ListDir(dec.path()?)),
			2 => Ok(Self::Stat(dec.path()?)),
			3 => Ok(Self::ReadFile {
				path: dec.path()?,
				max_bytes: dec.u64()? as usize,
			}),
			4 => Ok(Self::WriteFile {
				path: dec.path()?,
				data: dec.bytes()?,
			}),
			5 => Ok(Self::ScanStats {
				paths: dec.paths()?,
				include_roots: dec.bool()?,
			}),
			6 => Ok(Self::Shutdown),
			7 => Ok(Self::RunJob(decode_job(&mut dec)?)),
			other => Err(format!("Unknown helper request tag {other}")),
		}
	}
}

impl Response {
	fn encode(&self) -> Vec<u8> {
		let mut enc = Encoder::default();
		match self {
			Self::Entries(entries) => {
				enc.u8(1);
				enc.u32(entries.len() as u32);
				for e in entries {
					e.entry(&mut enc);
				}
			}
			Self::Entry(entry) => {
				enc.u8(2);
				entry.entry(&mut enc);
			}
			Self::Bytes(bytes) => {
				enc.u8(3);
				enc.bytes(bytes);
			}
			Self::Stats(snap) => {
				enc.u8(4);
				enc.u64(snap.files);
				enc.u64(snap.folders);
				enc.u64(snap.symlinks);
				enc.u64(snap.total_bytes);
				enc.u64(snap.allocated_bytes);
				enc.u64(snap.unreadable);
				enc.bool(snap.done);
			}
			Self::JobDone(outcome) => {
				enc.u8(5);
				enc.u64(outcome.completed);
				enc.opt_str(outcome.error.as_deref());
				enc.bool(outcome.permission_denied);
				match &outcome.notice {
					None => enc.u8(0),
					Some(crate::Notice::Paused) => enc.u8(1),
					Some(crate::Notice::Finished(msg)) => {
						enc.u8(2);
						enc.str(msg);
					}
				}
			}
			Self::Ok => enc.u8(6),
			Self::Error {
				message,
				permission_denied,
			} => {
				enc.u8(7);
				enc.str(message);
				enc.bool(*permission_denied);
			}
		}
		enc.buf
	}

	fn decode(data: &[u8]) -> Result<Self, String> {
		let mut dec = Decoder::new(data);
		match dec.u8()? {
			1 => {
				let count = dec.u32()? as usize;
				let mut entries = Vec::with_capacity(count.min(1024));
				for _ in 0..count {
					entries.push(dec.entry()?);
				}
				Ok(Self::Entries(entries))
			}
			2 => Ok(Self::Entry(dec.entry()?)),
			3 => Ok(Self::Bytes(dec.bytes()?)),
			4 => Ok(Self::Stats(StatsSnapshot {
				files: dec.u64()?,
				folders: dec.u64()?,
				symlinks: dec.u64()?,
				total_bytes: dec.u64()?,
				allocated_bytes: dec.u64()?,
				unreadable: dec.u64()?,
				done: dec.bool()?,
			})),
			5 => Ok(Self::JobDone(Outcome {
				completed: dec.u64()?,
				error: dec.opt_str()?,
				permission_denied: dec.bool()?,
				notice: match dec.u8()? {
					0 => None,
					1 => Some(crate::Notice::Paused),
					2 => Some(crate::Notice::Finished(dec.str()?)),
					_ => return Err("Invalid operation notice".into()),
				},
			})),
			6 => Ok(Self::Ok),
			7 => Ok(Self::Error {
				message: dec.str()?,
				permission_denied: dec.bool()?,
			}),
			other => Err(format!("Unknown helper response tag {other}")),
		}
	}
}

impl HelperEntry {
	fn entry(&self, enc: &mut Encoder) {
		enc.entry(self);
	}
}

fn encode_job(enc: &mut Encoder, job: &Job) {
	match job {
		Job::Create {
			folder,
			name,
			directory,
		} => {
			enc.u8(1);
			enc.path(folder);
			enc.str(name);
			enc.bool(*directory);
		}
		Job::Rename { source, name } => {
			enc.u8(2);
			enc.path(source);
			enc.str(name);
		}
		Job::Transfer {
			sources,
			folder,
			moving,
		} => {
			enc.u8(3);
			enc.paths(sources);
			enc.path(folder);
			enc.bool(*moving);
		}
		Job::Duplicate { sources, folder } => {
			enc.u8(4);
			enc.paths(sources);
			enc.path(folder);
		}
		Job::Trash(sources) => {
			enc.u8(5);
			enc.paths(sources);
		}
		Job::Delete(sources) => {
			enc.u8(6);
			enc.paths(sources);
		}
		Job::SetPermissions { path, mode } => {
			enc.u8(7);
			enc.path(path);
			enc.u32(*mode);
		}
		Job::Compress {
			sources,
			archive,
			format,
		} => {
			enc.u8(8);
			enc.paths(sources);
			enc.path(archive);
			enc.str(format.key());
		}
		Job::Extract {
			archive,
			destination,
			create_subfolder,
		} => {
			enc.u8(9);
			enc.path(archive);
			enc.path(destination);
			enc.bool(*create_subfolder);
		}
		Job::ExtractAll {
			archives,
			destination,
		} => {
			enc.u8(10);
			enc.paths(archives);
			enc.path(destination);
		}
		#[cfg(feature = "hatchzip")]
		Job::HatchzipExtract {
			archive,
			destination,
			keep_archive,
			replace_existing,
			password,
		} => {
			enc.u8(11);
			enc.path(archive);
			enc.path(destination);
			enc.bool(*keep_archive);
			enc.bool(*replace_existing);
			enc.opt_str(password.as_deref());
		}
	}
}

fn decode_job(dec: &mut Decoder<'_>) -> Result<Job, String> {
	match dec.u8()? {
		1 => Ok(Job::Create {
			folder: dec.path()?,
			name: dec.str()?,
			directory: dec.bool()?,
		}),
		2 => Ok(Job::Rename {
			source: dec.path()?,
			name: dec.str()?,
		}),
		3 => Ok(Job::Transfer {
			sources: dec.paths()?,
			folder: dec.path()?,
			moving: dec.bool()?,
		}),
		4 => Ok(Job::Duplicate {
			sources: dec.paths()?,
			folder: dec.path()?,
		}),
		5 => Ok(Job::Trash(dec.paths()?)),
		6 => Ok(Job::Delete(dec.paths()?)),
		7 => Ok(Job::SetPermissions {
			path: dec.path()?,
			mode: dec.u32()?,
		}),
		8 => {
			let sources = dec.paths()?;
			let archive = dec.path()?;
			let key = dec.str()?;
			let format =
				ArchiveFormat::from_key(&key).ok_or_else(|| format!("Unknown archive format {key}"))?;
			Ok(Job::Compress {
				sources,
				archive,
				format,
			})
		}
		9 => Ok(Job::Extract {
			archive: dec.path()?,
			destination: dec.path()?,
			create_subfolder: dec.bool()?,
		}),
		10 => Ok(Job::ExtractAll {
			archives: dec.paths()?,
			destination: dec.path()?,
		}),
		#[cfg(feature = "hatchzip")]
		11 => Ok(Job::HatchzipExtract {
			archive: dec.path()?,
			destination: dec.path()?,
			keep_archive: dec.bool()?,
			replace_existing: dec.bool()?,
			password: dec.opt_str()?.map(Into::into),
		}),
		other => Err(format!("Unknown job tag {other}")),
	}
}

fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
	if payload.len() > MAX_FRAME_LEN {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"Helper frame too large",
		));
	}
	w.write_all(&(payload.len() as u32).to_be_bytes())?;
	w.write_all(payload)?;
	Ok(())
}

fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
	let mut len_buf = [0u8; 4];
	match r.read_exact(&mut len_buf) {
		Ok(()) => {}
		Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
		Err(error) => return Err(error),
	}
	let len = u32::from_be_bytes(len_buf) as usize;
	if len > MAX_FRAME_LEN {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"Helper frame exceeds limit",
		));
	}
	let mut payload = vec![0u8; len];
	r.read_exact(&mut payload)?;
	Ok(Some(payload))
}

fn file_type_to_u8(kind: gio::FileType) -> u8 {
	match kind {
		gio::FileType::Regular => 1,
		gio::FileType::Directory => 2,
		gio::FileType::SymbolicLink => 3,
		gio::FileType::Special => 4,
		gio::FileType::Shortcut => 5,
		gio::FileType::Mountable => 6,
		_ => 0,
	}
}

fn u8_to_file_type(tag: u8) -> gio::FileType {
	match tag {
		1 => gio::FileType::Regular,
		2 => gio::FileType::Directory,
		3 => gio::FileType::SymbolicLink,
		4 => gio::FileType::Special,
		5 => gio::FileType::Shortcut,
		6 => gio::FileType::Mountable,
		_ => gio::FileType::Unknown,
	}
}

#[cfg(test)]
mod tests {
	use std::{
		ffi::OsString,
		fs,
		os::unix::{ffi::OsStringExt, fs::PermissionsExt},
		path::PathBuf,
	};
	use std::{
		sync::{Arc, mpsc},
		thread,
		time::Duration,
	};

	use gio::glib;

	use super::{
		AdminSession, AuthError, HELPER_READY, Request, Response, SUDO_PROMPT, handle_request,
	};
	use crate::Job;

	#[test]
	fn authenticate_wipes_early_failure_and_sends_nothing_without_a_prompt() {
		let dir = std::env::temp_dir().join(format!("kairo-sudo-{}", glib::uuid_string_random()));
		fs::create_dir(&dir).unwrap();
		let mut password = b"private".to_vec();
		assert!(
			AdminSession::authenticate(
				PathBuf::from("/bin/true").as_path(),
				&dir.join("missing"),
				&mut password
			)
			.is_err()
		);
		assert!(password.is_empty());

		let fake = dir.join("no-prompt.sh");
		let report = dir.join("report");
		let body = format!(
			"#!/usr/bin/env bash\nprintf '{HELPER_READY}\\n'\nif IFS= read -r -t 0.05 value; then printf leaked; else printf clean; fi > '{}'\ncat >/dev/null\n",
			report.display(),
		);
		fs::write(&fake, body).unwrap();
		fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
		let mut password = b"private".to_vec();
		let session =
			AdminSession::authenticate(PathBuf::from("/bin/true").as_path(), &fake, &mut password)
				.unwrap();
		assert!(password.is_empty());
		let deadline = std::time::Instant::now() + Duration::from_secs(2);
		loop {
			if let Ok(report) = fs::read(&report)
				&& !report.is_empty()
			{
				assert_eq!(report, b"clean");
				break;
			}
			assert!(
				std::time::Instant::now() < deadline,
				"fake sudo did not run"
			);
			thread::sleep(Duration::from_millis(5));
		}
		session.close();
		fs::remove_dir_all(dir).unwrap();
	}

	#[test]
	fn helper_requests_handle_non_utf8_and_preserve_permissions() {
		let dir = std::env::temp_dir().join(format!("kairo-helper-{}", glib::uuid_string_random()));
		fs::create_dir(&dir).unwrap();
		let raw = OsString::from_vec(b"raw-\xff".to_vec());
		fs::write(dir.join(&raw), b"abc").unwrap();
		let doc = dir.join("config.txt");
		fs::write(&doc, b"old").unwrap();
		fs::set_permissions(&doc, fs::Permissions::from_mode(0o600)).unwrap();

		let context = glib::MainContext::new();
		let listed = match handle_request(&context, Request::ListDir(dir.clone())) {
			Response::Entries(entries) => entries,
			other => panic!("unexpected list response: {other:?}"),
		};
		assert_eq!(listed.len(), 2);
		let file_infos: Vec<_> = listed.into_iter().map(|e| e.to_file_info()).collect();
		assert!(file_infos.iter().any(|i| i.name().as_os_str() == raw));

		assert!(matches!(
			handle_request(
				&context,
				Request::WriteFile {
					path: doc.clone(),
					data: b"updated".to_vec(),
				}
			),
			Response::Ok
		));
		assert_eq!(fs::read(&doc).unwrap(), b"updated");
		assert_eq!(
			fs::metadata(&doc).unwrap().permissions().mode() & 0o777,
			0o600
		);

		let outcome = match handle_request(
			&context,
			Request::RunJob(Job::Rename {
				source: doc,
				name: "renamed.txt".into(),
			}),
		) {
			Response::JobDone(o) => o,
			_ => panic!("expected JobDone"),
		};
		assert_eq!(outcome.completed, 1);
		assert!(dir.join("renamed.txt").is_file());

		fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn authenticate_detects_wrong_password_zeroizes_and_succeeds_on_valid_password() {
		let dir = std::env::temp_dir().join(format!("kairo-sudo-{}", glib::uuid_string_random()));
		fs::create_dir(&dir).unwrap();
		let fake_sudo = dir.join("fake-sudo.sh");
		let script = format!(
			"#!/usr/bin/env bash\n\
			if [ \"$1\" = \"-n\" ]; then exit 1; fi\n\
			printf '{SUDO_PROMPT}\\n' >&2\n\
			IFS= read -r pass\n\
			if [ \"$pass\" != \"secret\" ]; then\n\
			  printf 'Sorry, try again.\\n{SUDO_PROMPT}\\n' >&2\n\
			  exit 1\n\
			fi\n\
			printf '{HELPER_READY}\\n'\n\
			cat >/dev/null\n"
		);
		fs::write(&fake_sudo, script).unwrap();
		fs::set_permissions(&fake_sudo, fs::Permissions::from_mode(0o755)).unwrap();

		let mut wrong = b"wrong-pass".to_vec();
		let err =
			AdminSession::authenticate(PathBuf::from("/bin/true").as_path(), &fake_sudo, &mut wrong)
				.err()
				.expect("wrong password must fail");
		assert!(matches!(err, AuthError::WrongPassword));
		assert!(wrong.is_empty());

		let mut right = b"secret".to_vec();
		let session =
			AdminSession::authenticate(PathBuf::from("/bin/true").as_path(), &fake_sudo, &mut right)
				.expect("correct password must succeed");
		assert!(right.is_empty());
		let session = Arc::new(session);
		assert!(session.is_alive());
		let worker_session = session.clone();
		let (done, result) = mpsc::channel();
		thread::spawn(move || {
			let _ = done.send(worker_session.request(&Request::Stat(PathBuf::from("/"))));
		});
		let started = std::time::Instant::now();
		while session.pipe.try_lock().is_ok() {
			assert!(
				started.elapsed() < Duration::from_secs(2),
				"request never started"
			);
			thread::sleep(Duration::from_millis(1));
		}
		let (closed, close_result) = mpsc::channel();
		let closing_session = session.clone();
		thread::spawn(move || {
			closing_session.close();
			let _ = closed.send(());
		});
		close_result.recv_timeout(Duration::from_secs(2)).unwrap();
		assert!(!session.is_alive());
		assert!(
			result
				.recv_timeout(Duration::from_secs(2))
				.unwrap()
				.is_err()
		);

		fs::remove_dir_all(&dir).unwrap();
	}
}
