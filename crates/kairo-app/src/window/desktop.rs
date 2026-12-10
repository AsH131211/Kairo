use std::{
	cell::RefCell,
	env,
	path::{Path, PathBuf},
	process::{Command, Stdio},
	thread,
};

use adw::prelude::*;
use gtk::{gdk, glib};

#[derive(Clone, Debug)]
pub(super) struct ClipboardPayload {
	pub paths: Vec<PathBuf>,
	pub moving: bool,
}

thread_local! {
	static LOCAL_CLIPBOARD: RefCell<Option<ClipboardPayload>> = const { RefCell::new(None) };
}

pub(super) fn set_text_clipboard(text: &str) {
	if let Some(clipboard) = system_clipboard() {
		clipboard.set_text(text);
	}
}

pub(super) fn set_file_clipboard(paths: &[PathBuf], moving: bool) {
	LOCAL_CLIPBOARD.with(|slot| {
		*slot.borrow_mut() = Some(ClipboardPayload {
			paths: paths.to_vec(),
			moving,
		});
	});

	let Some(clipboard) = system_clipboard() else {
		return;
	};
	let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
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
	let _ = clipboard.set_content(Some(&provider));
}

pub(super) fn has_clipboard_files() -> bool {
	if LOCAL_CLIPBOARD.with(|slot| slot.borrow().as_ref().is_some_and(|p| !p.paths.is_empty())) {
		return true;
	}
	let Some(clipboard) = system_clipboard() else {
		return false;
	};
	let formats = clipboard.formats();
	formats.contain_mime_type("x-special/gnome-copied-files")
		|| formats.contain_mime_type("text/uri-list")
}

pub(super) async fn read_clipboard_files() -> Option<ClipboardPayload> {
	let local = LOCAL_CLIPBOARD.with(|slot| slot.borrow().clone());
	let Some(clipboard) = system_clipboard() else {
		return local;
	};
	if clipboard.is_local()
		&& let Some(payload) = local
	{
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

	local
}

pub(super) fn clear_cut_clipboard() {
	LOCAL_CLIPBOARD.with(|slot| {
		let mut slot = slot.borrow_mut();
		if slot.as_ref().is_some_and(|payload| payload.moving) {
			*slot = None;
		}
	});
	if let Some(clipboard) = system_clipboard()
		&& clipboard.is_local()
	{
		let _ = clipboard.set_content(None::<&gdk::ContentProvider>);
	}
}

async fn read_gnome_copied_files(stream: &gio::InputStream) -> Option<ClipboardPayload> {
	let text = read_stream_utf8(stream).await?;
	let mut lines = text.lines();
	let action = lines.next()?.trim();
	let moving = action == "cut";
	if action != "cut" && action != "copy" {
		return None;
	}
	let paths: Vec<PathBuf> = lines
		.map(str::trim)
		.filter(|line| !line.is_empty())
		.filter_map(|uri| gio::File::for_uri(uri).path())
		.collect();
	if paths.is_empty() {
		None
	} else {
		Some(ClipboardPayload { paths, moving })
	}
}

async fn read_uri_list(stream: &gio::InputStream) -> Option<ClipboardPayload> {
	let text = read_stream_utf8(stream).await?;
	let paths: Vec<PathBuf> = text
		.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty() && !line.starts_with('#'))
		.filter_map(|uri| gio::File::for_uri(uri).path())
		.collect();
	if paths.is_empty() {
		None
	} else {
		Some(ClipboardPayload {
			paths,
			moving: false,
		})
	}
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
	let program = resolve_terminal().ok_or_else(|| {
		"No terminal emulator found (set $TERMINAL or install kitty, alacritty, or gnome-terminal)"
			.to_owned()
	})?;
	let cmd = build_terminal_command(&program, dir);
	spawn_detached(cmd)
}

pub(super) fn open_sudoedit(path: &Path) -> Result<(), String> {
	let program = resolve_terminal().ok_or_else(|| {
		"No terminal emulator found (set $TERMINAL or install kitty, alacritty, or gnome-terminal)"
			.to_owned()
	})?;
	let dir = path.parent().unwrap_or_else(|| Path::new("/"));
	let mut cmd = build_terminal_command(&program, dir);
	let name = Path::new(&program)
		.file_name()
		.and_then(|n| n.to_str())
		.unwrap_or(&program);
	match name {
		"kitty" | "wezterm" | "foot" => {}
		"gnome-terminal" | "ptyxis" | "kgx" => {
			cmd.arg("--");
		}
		_ => {
			cmd.arg("-e");
		}
	}
	cmd.arg("sudoedit").arg("--").arg(path);
	spawn_detached(cmd)
}

pub(super) fn resolve_terminal() -> Option<String> {
	for var in ["KAIRO_TERMINAL", "TERMINAL"] {
		if let Some(value) = env::var_os(var)
			&& let Some(text) = value.to_str()
		{
			let candidate = text.trim();
			if !candidate.is_empty() && find_executable(candidate).is_some() {
				return Some(candidate.to_owned());
			}
		}
	}

	if let Some(schema) = gio::SettingsSchemaSource::default()
		.and_then(|source| source.lookup("org.gnome.desktop.default-applications.terminal", true))
	{
		let settings = gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None);
		let exec = settings.string("exec");
		let candidate = exec.trim();
		if !candidate.is_empty() && find_executable(candidate).is_some() {
			return Some(candidate.to_owned());
		}
	}

	for candidate in [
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
	] {
		if find_executable(candidate).is_some() {
			return Some(candidate.to_owned());
		}
	}

	None
}

pub(super) fn build_terminal_command(program: &str, dir: &Path) -> Command {
	let name = Path::new(program)
		.file_name()
		.and_then(|n| n.to_str())
		.unwrap_or(program);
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
	cmd
}

pub(super) fn find_executable(program: &str) -> Option<PathBuf> {
	let path = Path::new(program);
	if path.components().count() > 1 {
		return path.is_file().then(|| path.to_path_buf());
	}
	let path_env = env::var_os("PATH")?;
	for dir in env::split_paths(&path_env) {
		let candidate = dir.join(program);
		if candidate.is_file() {
			return Some(candidate);
		}
	}
	None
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

	use super::build_terminal_command;

	#[test]
	fn terminal_command_sets_working_directory_flags() {
		let dir = Path::new("/tmp/kairo-dir");
		let args = |prog: &str| -> Vec<String> {
			build_terminal_command(prog, dir)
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
			build_terminal_command("xterm", dir).get_current_dir(),
			Some(dir)
		);
	}
}
