use gio::prelude::*;

#[derive(Default, Clone)]
pub struct History {
	folders: Vec<gio::File>,
	cursor: usize,
}

impl History {
	pub fn current(&self) -> Option<&gio::File> {
		self.folders.get(self.cursor)
	}

	pub fn neighbor(&self, offset: isize) -> Option<(usize, gio::File)> {
		let index = self.cursor.checked_add_signed(offset)?;
		Some((index, self.folders.get(index)?.clone()))
	}

	pub fn commit(&mut self, folder: gio::File, index: Option<usize>) {
		if let Some(index) = index {
			self.cursor = index;
		} else if self.current().is_none_or(|current| !current.equal(&folder)) {
			self.folders.truncate(self.cursor + 1);
			self.folders.push(folder);
			self.cursor = self.folders.len() - 1;
		}
	}
}
