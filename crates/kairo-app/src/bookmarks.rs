use std::io;

use adw::prelude::*;
use gtk::glib;

fn path() -> std::path::PathBuf {
	glib::user_config_dir().join("kairo/bookmarks")
}

pub async fn load() -> Result<Vec<gio::File>, String> {
	let file = gio::File::for_path(path());
	let data = match file.load_contents_future().await {
		Ok((data, _)) => data,
		Err(error) if error.matches(gio::IOErrorEnum::NotFound) => return Ok(Vec::new()),
		Err(error) => return Err(error.to_string()),
	};

	Ok(parse(&data))
}
fn parse(data: &[u8]) -> Vec<gio::File> {
	let mut skipped = 0;
	let mut bookmarks: Vec<gio::File> = Vec::new();
	for line in data.split(|&c| c == b'\n') {
		let Ok(uri) = std::str::from_utf8(line).map(str::trim) else {
			skipped += 1;
			continue;
		};
		if uri.is_empty() {
			continue;
		}
		if !(uri.starts_with("file:///") || uri.starts_with("file://localhost/")) || uri.contains('\0')
		{
			skipped += 1;
			continue;
		}
		let file = gio::File::for_uri(uri);
		if !file.is_native() || file.path().is_none() {
			skipped += 1;
			continue;
		}
		if !bookmarks.iter().any(|bookmark| bookmark.equal(&file)) {
			bookmarks.push(file);
		}
	}

	if skipped > 0 {
		eprintln!("Skipped {skipped} invalid or non-local bookmarks");
	}
	bookmarks
}

pub async fn save(bookmarks: &[gio::File]) -> Result<(), String> {
	let path = path();
	let parent = path.parent().unwrap().to_path_buf();
	gio::spawn_blocking(move || std::fs::create_dir_all(parent))
		.await
		.map_err(|_| io::Error::other("The bookmarks worker stopped unexpectedly"))
		.and_then(|result| result)
		.map_err(|error| error.to_string())?;

	let mut content = String::new();
	for bookmark in bookmarks {
		content.push_str(&bookmark.uri());
		content.push('\n');
	}
	gio::File::for_path(path)
		.replace_contents_future(
			content.into_bytes(),
			None,
			false,
			gio::FileCreateFlags::PRIVATE | gio::FileCreateFlags::REPLACE_DESTINATION,
		)
		.await
		.map(|_| ())
		.map_err(|(_, error)| error.to_string())
}

#[test]
fn malformed_lines_do_not_hide_local_bookmarks() {
	let files = parse(b" file:///tmp/a \n\nhttp://remote\n\xff\nfile:///tmp/a\nfile:///tmp/b\n");
	assert_eq!(files.len(), 2);
	assert_eq!(files[1].path().unwrap(), std::path::Path::new("/tmp/b"));
}
