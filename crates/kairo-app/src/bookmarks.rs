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

	let content = std::str::from_utf8(&data).map_err(|error| error.to_string())?;
	let mut bookmarks: Vec<gio::File> = Vec::new();
	for uri in content.lines() {
		let file = gio::File::for_uri(uri);
		if !uri.starts_with("file://") || !file.is_native() {
			return Err("A bookmark does not identify a local folder".into());
		}
		if !bookmarks.iter().any(|bookmark| bookmark.equal(&file)) {
			bookmarks.push(file);
		}
	}

	Ok(bookmarks)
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
