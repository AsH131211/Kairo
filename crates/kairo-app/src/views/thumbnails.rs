use adw::prelude::*;
use gtk::{gdk, gdk_pixbuf::Pixbuf, glib};
use std::{
	cell::RefCell,
	collections::VecDeque,
	path::{Path, PathBuf},
};

type Key = (PathBuf, u64, u32, i64);
struct Request {
	key: Key,
	icon: glib::WeakRef<gtk::Image>,
	item: glib::WeakRef<gtk::ListItem>,
	entry: glib::WeakRef<glib::BoxedAnyObject>,
}
impl Request {
	fn visible(&self) -> Option<gtk::Image> {
		let object = self.entry.upgrade()?;
		(self.item.upgrade()?.item()? == object.upcast::<glib::Object>())
			.then(|| self.icon.upgrade())
			.flatten()
	}
}
#[derive(Default)]
struct Cache {
	ready: VecDeque<(Key, gdk::Texture)>,
	pending: VecDeque<Request>,
	running: usize,
}
thread_local! {static CACHE:RefCell<Cache>=RefCell::default();}
pub(super) fn request(
	path: &Path,
	info: &gio::FileInfo,
	icon: &gtk::Image,
	item: &gtk::ListItem,
	entry: &glib::BoxedAnyObject,
) {
	let key = (
		path.to_owned(),
		info.attribute_uint64("time::modified"),
		info.attribute_uint32("time::modified-usec"),
		info.size(),
	);
	let cached = CACHE.with_borrow_mut(|cache| {
		if let Some((_, texture)) = cache.ready.iter().find(|(k, _)| *k == key) {
			return Some(texture.clone());
		}
		if cache.pending.len() >= 512 {
			cache.pending.pop_front();
		}
		cache.pending.push_back(Request {
			key,
			icon: icon.downgrade(),
			item: item.downgrade(),
			entry: entry.downgrade(),
		});
		None
	});
	if let Some(texture) = cached {
		icon.set_paintable(Some(&texture))
	} else {
		dispatch()
	}
}
fn dispatch() {
	while let Some(request) = CACHE.with_borrow_mut(|cache| {
		if cache.running >= 3 {
			return None;
		}
		while let Some(r) = cache.pending.pop_front() {
			if r.visible().is_some() {
				cache.running += 1;
				return Some(r);
			}
		}
		None
	}) {
		let path = request.key.0.clone();
		glib::spawn_future_local(async move {
			let result = gio::spawn_blocking(move || {
				let (format, w, h) = Pixbuf::file_info(&path)?;
				if !matches!(format.name().as_deref(), Some("png" | "jpeg"))
					|| w <= 0
					|| h <= 0
					|| i64::from(w) * i64::from(h) > 64_000_000
				{
					return None;
				}
				let pix = Pixbuf::from_file_at_scale(path, 128, 128, true).ok()?;
				Some((
					pix.width(),
					pix.height(),
					pix.rowstride(),
					pix.has_alpha(),
					pix.read_pixel_bytes(),
				))
			})
			.await;
			CACHE.with_borrow_mut(|cache| cache.running -= 1);
			if let Ok(Some((w, h, stride, alpha, bytes))) = result {
				let format = if alpha {
					gdk::MemoryFormat::R8g8b8a8
				} else {
					gdk::MemoryFormat::R8g8b8
				};
				let texture = gdk::MemoryTexture::new(w, h, format, &bytes, stride as usize);
				if let Some(icon) = request.visible() {
					icon.set_paintable(Some(&texture));
				}
				CACHE.with_borrow_mut(|cache| {
					if cache.ready.len() >= 128 {
						cache.ready.pop_front();
					}
					cache.ready.push_back((request.key, texture.upcast()));
				});
			}
			dispatch();
		});
	}
}
