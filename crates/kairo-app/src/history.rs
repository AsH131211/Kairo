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

#[cfg(test)]
mod tests {
	use super::History;

	#[test]
	fn history_commits_only_visits_and_discards_forward_branches() {
		let mut history = History::default();
		let a = gio::File::for_path("/a");
		let b = gio::File::for_path("/b");
		let c = gio::File::for_path("/c");

		history.commit(a.clone(), None);
		history.commit(b.clone(), None);
		let (index, folder) = history.neighbor(-1).unwrap();
		assert_eq!(history.current(), Some(&b));
		history.commit(folder, Some(index));
		assert_eq!(history.current(), Some(&a));
		assert_eq!(history.neighbor(1).unwrap().1, b);

		history.commit(gio::File::for_path("/a"), None);
		assert!(history.neighbor(1).is_some());
		history.commit(c.clone(), None);
		assert!(history.neighbor(1).is_none());
		assert_eq!(history.neighbor(-1).unwrap().1, a);
	}
}
