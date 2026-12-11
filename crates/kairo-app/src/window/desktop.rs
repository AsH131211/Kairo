use std::{
	cell::RefCell,
	env,
	ffi::OsString,
	os::unix::fs::PermissionsExt,
	path::{Path, PathBuf},
	process::{Command, Stdio},
	thread,
};

use adw::prelude::*;
use gtk::{gdk, glib};

#[derive(Clone, Debug)]
pub(super) struct ClipboardPayload {
	pub files: Vec<gio::File>,
	pub moving: bool,
}

thread_local! {
	static LOCAL_CLIPBOARD: RefCell<Option<(gdk::ContentProvider, ClipboardPayload)>> = const { RefCell::new(None) };
}

pub(super) fn set_text_clipboard(text: &str) {
	if let Some(clipboard) = system_clipboard() {
		clipboard.set_text(text);
	}
}

pub(super) fn set_clipboard_files(files: Vec<gio::File>, moving: bool) {
	let Some(clipboard) = system_clipboard() else {
		return;
	};
	let uris: Vec<String> = files.iter().map(|file| file.uri().into()).collect();

	let mut gnome = String::from(if moving { "cut" } else { "copy" });
	for uri in &uris {
		gnome.push('\n');
		gnome.push_str(uri);
	}
	let uri_list = format!("{}\r\n", uris.join("\r\n"));

	let provider = gdk::ContentProvider::new_union(&[
		gdk::ContentProvider::for_bytes(
			"x-special/gnome-copied-files",
			&glib::Bytes::from_owned(gnome.into_bytes()),
		),
		gdk::ContentProvider::for_bytes(
			"text/uri-list",
			&glib::Bytes::from_owned(uri_list.into_bytes()),
		),
	]);
	LOCAL_CLIPBOARD.with(|slot| {
		*slot.borrow_mut() = Some((provider.clone(), ClipboardPayload { files, moving }));
	});
	if clipboard.set_content(Some(&provider)).is_err() {
		LOCAL_CLIPBOARD.with(|slot| slot.borrow_mut().take());
	}
}

fn local_file_clipboard(clipboard: &gdk::Clipboard) -> Option<ClipboardPayload> {
	LOCAL_CLIPBOARD.with(|slot| {
		let mut slot = slot.borrow_mut();
		if let Some((provider, payload)) = slot.as_ref()
			&& clipboard.content().as_ref() == Some(provider)
		{
			return Some(payload.clone());
		}
		*slot = None;
		None
	})
}

pub(super) fn has_local_clipboard_files() -> bool {
	system_clipboard()
		.and_then(|clipboard| local_file_clipboard(&clipboard))
		.is_some_and(|payload| !payload.files.is_empty())
}

pub(super) async fn read_clipboard_files() -> Option<ClipboardPayload> {
	let clipboard = system_clipboard()?;
	if let Some(payload) = local_file_clipboard(&clipboard) {
		return Some(payload);
	}

	if clipboard
		.formats()
		.contain_mime_type("x-special/gnome-copied-files")
		&& let Ok((stream, _)) = clipboard
			.read_future(&["x-special/gnome-copied-files"], glib::Priority::DEFAULT)
			.await
		&& let Some(payload) = read_gnome_copied_files(&stream).await
	{
		return Some(payload);
	}

	if clipboard.formats().contain_mime_type("text/uri-list")
		&& let Ok((stream, _)) = clipboard
			.read_future(&["text/uri-list"], glib::Priority::DEFAULT)
			.await
		&& let Some(payload) = read_uri_list(&stream).await
	{
		return Some(payload);
	}

	None
}

pub(super) fn clear_cut_clipboard(files: &[gio::File]) {
	if let Some(clipboard) = system_clipboard()
		&& local_file_clipboard(&clipboard)
			.is_some_and(|payload| payload.moving && payload.files == files)
	{
		let _ = clipboard.set_content(None::<&gdk::ContentProvider>);
	}
}

pub(super) fn location_file(value: &str) -> gio::File {
	if let Some(path) = value.strip_prefix("~/") {
		let mut home = glib::home_dir().into_os_string();
		home.push("/");
		home.push(path);
		gio::File::for_path(home)
	} else {
		gio::File::for_parse_name(value)
	}
}

fn clipboard_files(lines: std::str::Lines<'_>) -> Vec<gio::File> {
	lines
		.map(str::trim)
		.filter(|line| !line.is_empty() && !line.starts_with('#'))
		.map(gio::File::for_uri)
		.filter(|file| {
			file.path().is_some()
				|| [
					"afc", "gphoto2", "mtp", "smb", "sftp", "ftp", "ftps", "dav", "davs", "nfs",
				]
				.iter()
				.any(|scheme| file.has_uri_scheme(scheme))
		})
		.collect()
}

async fn read_gnome_copied_files(stream: &gio::InputStream) -> Option<ClipboardPayload> {
	let text = read_stream_utf8(stream).await?;
	let mut lines = text.lines();
	let moving = match lines.next()?.trim() {
		"cut" => true,
		"copy" => false,
		_ => return None,
	};
	let files = clipboard_files(lines);
	(!files.is_empty()).then_some(ClipboardPayload { files, moving })
}

async fn read_uri_list(stream: &gio::InputStream) -> Option<ClipboardPayload> {
	let text = read_stream_utf8(stream).await?;
	let files = clipboard_files(text.lines());
	(!files.is_empty()).then_some(ClipboardPayload {
		files,
		moving: false,
	})
}

async fn read_stream_utf8(stream: &gio::InputStream) -> Option<String> {
	let mut bytes = Vec::new();
	loop {
		let Ok(chunk) = stream
			.read_bytes_future(8192, glib::Priority::DEFAULT)
			.await
		else {
			return None;
		};
		if chunk.is_empty() {
			break;
		}
		bytes.extend_from_slice(&chunk);
		if bytes.len() > 1024 * 1024 {
			return None;
		}
	}
	String::from_utf8(bytes).ok()
}

fn system_clipboard() -> Option<gdk::Clipboard> {
	gdk::Display::default().map(|display| display.clipboard())
}

pub(super) fn open_terminal(dir: &Path) -> Result<(), String> {
	let terminal = resolve_terminal().ok_or(NO_TERMINAL)?;
	let cmd = build_terminal_command(&terminal.program, dir, &terminal.args);
	spawn_detached(cmd)
}

const NO_TERMINAL: &str =
	"No terminal emulator found (set $TERMINAL or install kitty, alacritty, or gnome-terminal)";

pub(super) fn open_sudoedit(path: &Path) -> Result<(), String> {
	let terminal = resolve_terminal().ok_or(NO_TERMINAL)?;
	spawn_detached(build_sudoedit_command(&terminal, path))
}

fn build_sudoedit_command(terminal: &Terminal, path: &Path) -> Command {
	let dir = path.parent().unwrap_or_else(|| Path::new("/"));
	let mut cmd = build_terminal_command(&terminal.program, dir, &terminal.args);
	match terminal_name(&terminal.program) {
		"xdg-terminal-exec" | "kitty" => {}
		"gnome-terminal" | "ptyxis" | "kgx" | "wezterm" | "foot" => {
			cmd.arg("--");
		}
		"lxterminal" => {
			// LXTerminal takes a shell-parsed string rather than an argument vector.
			let mut command_line = OsString::from("sudoedit -- ");
			command_line.push(glib::shell_quote(path));
			cmd.arg("-e").arg(command_line);
			return cmd;
		}
		"xfce4-terminal" | "tilix" | "mate-terminal" => {
			cmd.arg("-x");
		}
		_ => {
			cmd.arg("-e");
		}
	}
	cmd.arg("sudoedit").arg("--").arg(path);
	cmd
}

struct Terminal {
	program: PathBuf,
	args: Vec<OsString>,
}

fn configured_terminal(value: &str) -> Option<Terminal> {
	let mut argv = glib::shell_parse_argv(value).ok()?.into_iter();
	let program = find_executable(argv.next()?.to_str()?)?;
	Some(Terminal {
		program,
		args: argv.collect(),
	})
}

fn resolve_terminal() -> Option<Terminal> {
	for var in ["KAIRO_TERMINAL", "TERMINAL"] {
		if let Ok(value) = env::var(var)
			&& let Some(terminal) = configured_terminal(&value)
		{
			return Some(terminal);
		}
	}

	if let Some(schema) = gio::SettingsSchemaSource::default()
		.and_then(|source| source.lookup("org.gnome.desktop.default-applications.terminal", true))
		&& schema.has_key("exec")
	{
		let settings = gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None);
		if let Some(terminal) = configured_terminal(&settings.string("exec")) {
			return Some(terminal);
		}
	}

	[
		"xdg-terminal-exec",
		"ptyxis",
		"kgx",
		"gnome-terminal",
		"kitty",
		"alacritty",
		"ghostty",
		"wezterm",
		"foot",
		"konsole",
		"xfce4-terminal",
		"tilix",
		"mate-terminal",
		"lxterminal",
		"urxvt",
		"xterm",
	]
	.into_iter()
	.find_map(|program| {
		find_executable(program).map(|program| Terminal {
			program,
			args: Vec::new(),
		})
	})
}

fn terminal_name(program: &Path) -> &str {
	program
		.file_name()
		.and_then(|name| name.to_str())
		.unwrap_or_default()
}

fn build_terminal_command(program: &Path, dir: &Path, args: &[OsString]) -> Command {
	let name = terminal_name(program);
	let mut cmd = Command::new(program);
	cmd.current_dir(dir);
	match name {
		"kitty" => {
			cmd.arg("--directory").arg(dir);
		}
		"alacritty" | "foot" | "ptyxis" | "kgx" | "tilix" | "mate-terminal" | "lxterminal" => {
			cmd.arg("--working-directory").arg(dir);
		}
		"gnome-terminal" | "xfce4-terminal" => {
			let mut arg = std::ffi::OsString::from("--working-directory=");
			arg.push(dir.as_os_str());
			cmd.arg(arg);
		}
		"konsole" => {
			cmd.arg("--workdir").arg(dir);
		}
		"wezterm" => {
			cmd.arg("start").arg("--cwd").arg(dir);
		}
		_ => {}
	}
	cmd.args(args);
	cmd
}

pub(super) fn find_executable(program: &str) -> Option<PathBuf> {
	let executable = |path: &Path| {
		path
			.metadata()
			.is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
			.then(|| std::path::absolute(path).ok())
			.flatten()
	};
	if program.contains('/') {
		return executable(Path::new(program));
	}
	env::split_paths(&env::var_os("PATH")?).find_map(|dir| executable(&dir.join(program)))
}

pub(super) fn spawn_detached(mut cmd: Command) -> Result<(), String> {
	cmd
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	let mut child = cmd.spawn().map_err(|error| error.to_string())?;
	thread::spawn(move || {
		let _ = child.wait();
	});
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::{ffi::OsStr, path::Path};

	use super::{
		Terminal, build_sudoedit_command, build_terminal_command, configured_terminal, find_executable,
		location_file,
	};
	use adw::prelude::*;

	#[test]
	fn terminal_lookup_keeps_configured_arguments_and_rejects_non_executables() {
		let exe = std::env::current_exe().unwrap();
		let quoted = gtk::glib::shell_quote(&exe);
		let terminal = configured_terminal(&format!(
			"{} --window --title 'two words'",
			quoted.to_string_lossy()
		))
		.unwrap();
		assert_eq!(terminal.program, exe);
		assert_eq!(terminal.args, ["--window", "--title", "two words"]);
		let dir = std::env::temp_dir().join(format!("kairo-test-{}", gtk::glib::uuid_string_random()));
		std::fs::create_dir(&dir).unwrap();
		let regular = dir.join("terminal");
		std::fs::write(&regular, b"non executable").unwrap();
		let result = find_executable(regular.to_str().unwrap());
		std::fs::remove_dir_all(dir).unwrap();
		assert!(result.is_none());
	}

	#[test]
	fn expands_home_and_passes_sudoedit_as_xdg_terminal_argv() {
		assert_eq!(
			location_file("~/Documents").path().unwrap(),
			gtk::glib::home_dir().join("Documents"),
		);
		let terminal = Terminal {
			program: "xdg-terminal-exec".into(),
			args: vec![],
		};
		let command = build_sudoedit_command(&terminal, Path::new("/tmp/a file"));
		assert_eq!(
			command.get_args().collect::<Vec<_>>(),
			["sudoedit", "--", "/tmp/a file"]
		);
	}

	#[test]
	fn lxterminal_round_trips_paths_with_spaces_and_quotes() {
		let path = Path::new("/tmp/a file with 'quotes'");
		let terminal = Terminal {
			program: "lxterminal".into(),
			args: Vec::new(),
		};
		let cmd = build_sudoedit_command(&terminal, path);
		let command_line = cmd.get_args().last().unwrap();
		let argv = gtk::glib::shell_parse_argv(command_line).unwrap();
		assert_eq!(argv[0], "sudoedit");
		assert_eq!(argv[1], "--");
		assert_eq!(argv[2], path.as_os_str());
		assert_eq!(argv.len(), 3);
	}

	#[test]
	fn terminal_command_sets_working_directory_flags() {
		let dir = Path::new("/tmp/kairo-dir");
		let args = |prog: &str| -> Vec<String> {
			build_terminal_command(Path::new(prog), dir, &[])
				.get_args()
				.map(OsStr::to_string_lossy)
				.map(|s| s.into_owned())
				.collect()
		};

		assert_eq!(args("kitty"), vec!["--directory", "/tmp/kairo-dir"]);
		assert_eq!(
			args("alacritty"),
			vec!["--working-directory", "/tmp/kairo-dir"]
		);
		assert_eq!(
			args("gnome-terminal"),
			vec!["--working-directory=/tmp/kairo-dir"]
		);
		assert_eq!(args("konsole"), vec!["--workdir", "/tmp/kairo-dir"]);
		assert_eq!(args("wezterm"), vec!["start", "--cwd", "/tmp/kairo-dir"]);
		assert_eq!(
			build_terminal_command(Path::new("xterm"), dir, &[]).get_current_dir(),
			Some(dir)
		);
	}
}
