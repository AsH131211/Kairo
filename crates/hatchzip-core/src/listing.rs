//! Checking an archive from its listing alone, before the archive is on
//! disk: a caller that reads an index itself, such as a ZIP central
//! directory fetched over the network, hands over each unit's offset and
//! its entries' names, sizes and kinds. [`Listing::new`] refuses what
//! opening a fresh archive refuses about its entries, and
//! [`Listing::plan`] answers whether the extraction would fit, with the
//! same replay [`session::plan`] runs.
//!
//! Nothing here opens, creates or writes a file. What only the archive's
//! bytes can show (overlapping ZIP entries, a damaged stream, a wrong
//! password, a format's own refusals) is still checked when the archive is
//! opened with [`session::open`], as for any other.
//!
//! Names follow one rule for every format, [`safe_path`], which is stricter
//! than the ZIP and tar parsers in a few cases: a ZIP name such as `a/../b`
//! or `C:/x`, which the ZIP parser resolves to `b` and `x`, is refused here,
//! and so is a tar folder entry whose name leaves the output folder, such as
//! `../x/`, which the tar parser skips. A listing never accepts a name that
//! opening the archive refuses.

use std::path::Path;

use anyhow::{Result, bail};

use crate::archive::{self, Item, Kind, Unit, safe_path};
use crate::engine::{self, CaseClashes};
use crate::fsutil;
use crate::session::{self, SpacePlan};

/// What an entry is, as the archive's index records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
	File,
	Dir,
	/// Its size is the length of the link target, as tar and ZIP count it.
	Symlink,
	/// A hard link to the entry stored under this name, checked like
	/// [`Entry::name`]. Its own size is ignored: it is counted at its
	/// target's size, since links are copied where the filesystem can't
	/// hard link.
	HardLink(String),
	/// A sparse file, such as a GNU tar sparse entry. Refused.
	Sparse,
	/// Anything else the index can record, such as a device or a FIFO,
	/// named for the message. Refused, as the tar parser refuses it.
	Other(String),
}

/// One entry as the archive's index names it.
#[derive(Clone, Debug)]
pub struct Entry {
	/// The name as stored, separators and all. It goes through
	/// [`safe_path`], so `..`, NUL bytes and drive letters are refused and
	/// leading slashes dropped.
	pub name: String,
	/// The size once extracted.
	pub size: u64,
	pub kind: EntryKind,
}

/// A byte range of the archive that decodes on its own: a ZIP entry from
/// its local header, a 7z solid block, a tar entry from its first header.
#[derive(Clone, Debug)]
pub struct ListedUnit {
	/// Where the unit's bytes begin in the archive.
	pub start: u64,
	pub entries: Vec<Entry>,
}

/// An archive's units, checked as a fresh extraction checks them.
pub struct Listing {
	/// Highest offset first, as the engine extracts them.
	units: Vec<Unit>,
	len: u64,
	tail_start: u64,
	case_clashes: CaseClashes,
}

impl Listing {
	/// Checks the units of an archive `len` bytes long whose index, and
	/// whatever else follows the last unit, starts at `tail_start`.
	///
	/// Refused here, with the same messages as when the archive is opened:
	/// a name that leaves the output folder, a name this system can't
	/// create (a device name or a trailing dot on Windows, a name longer
	/// than the filesystem allows), an entry listed twice, a file or link
	/// where another entry needs a folder, a hard link to anything but a
	/// file in the listing, sparse files, devices and other entries that
	/// can't be created, names ending in `.hatchzip-part` or the progress
	/// file suffixes, data past the end of the archive, two units at one
	/// offset, sizes no disk holds and more than 1 GB after the last unit.
	/// Names that differ only in case depend on the destination: see
	/// [`Listing::check_destination`].
	pub fn new(len: u64, tail_start: u64, units: Vec<ListedUnit>) -> Result<Self> {
		let mut checked = Vec::with_capacity(units.len());
		for (key, unit) in units.into_iter().enumerate() {
			let mut items = Vec::with_capacity(unit.entries.len());
			for entry in unit.entries {
				if let Some(item) = item(entry)? {
					items.push(item);
				}
			}
			checked.push(Unit {
				start: unit.start,
				key,
				items,
				encrypted: false,
			});
		}
		archive::size_links(checked.iter_mut().flat_map(|u| &mut u.items));
		engine::check_tail(len, tail_start)?;
		engine::check_units(&mut checked, len, tail_start, len)?;
		// A unit left empty, such as one holding only `./`, is one the
		// parsers never make: its bytes go with the unit below it.
		checked.retain(|u| !u.items.is_empty());
		let case_clashes = engine::check_layout(&checked)?;
		Ok(Self {
			units: checked,
			len,
			tail_start,
			case_clashes,
		})
	}

	/// The units as the engine sees them: highest offset first, with
	/// relative paths.
	pub fn units(&self) -> &[Unit] {
		&self.units
	}

	/// Refuses `out` as the output folder when a fresh extraction into it
	/// would be refused for what the listing holds: names that differ only
	/// in case where the folder they meet in isn't known to keep them
	/// apart, a full path longer than this system allows, a link on the way
	/// to an entry, and a destination that can't become a folder. A
	/// relative `out` is resolved against the current folder first, as an
	/// extraction resolves it. Files already at the entries' paths are not
	/// looked at: whether those are replaced is the extraction's choice.
	///
	/// A folder the person named may itself be a link. One the caller
	/// worked out, such as from the archive's name, goes through
	/// [`Listing::check_default_destination`] instead.
	pub fn check_destination(&self, out: &Path) -> Result<()> {
		let out = std::path::absolute(out)?;
		self.case_clashes.check(&out)?;
		session::check_path_lengths(&self.units, &out)?;
		session::no_links_on_the_way(&self.units, &out)?;
		session::check_destination(&out, false)
	}

	/// [`Listing::check_destination`] for an output folder the caller
	/// worked out rather than one the person named: a link there is
	/// refused, as [`session::open`] refuses one at the folder it names
	/// after the archive.
	pub fn check_default_destination(&self, out: &Path) -> Result<()> {
		session::refuse_linked_default(&std::path::absolute(out)?)?;
		self.check_destination(out)
	}

	/// `(peak, end)` as [`Job::space_needed`](crate::engine::Job::space_needed)
	/// returns it for a fresh extraction. Every unit is counted as held
	/// whole until it commits: a large entry that could free its own bytes
	/// while it streams needs its data offsets, which a listing doesn't
	/// have. So `peak` is never below what `hatchzip check` asks for the
	/// same archive, and can be above it for one large stored or deflated
	/// entry on a filesystem that punches holes.
	pub fn space_needed(&self, reclaims: bool) -> (u64, i128) {
		let tail = self.len - self.tail_start;
		engine::replay(&self.units, self.len, tail, true, reclaims, |_, _| None)
	}

	/// The space plan for extracting into `out` an archive that sits, or
	/// will sit, in `archive_dir`, after [`Listing::check_destination`].
	/// The archive is assumed to be on that disk already: a caller that
	/// still has to download it there needs its length free on top.
	pub fn plan(
		&self,
		out: &Path,
		archive_dir: &Path,
		keep_free: u64,
		keep_archive: bool,
	) -> Result<SpacePlan> {
		let out = std::path::absolute(out)?;
		self.check_destination(&out)?;
		let reclaims = fsutil::same_filesystem(archive_dir, &out);
		let free = fsutil::available_space(&out)?;
		let (normal_needs, normal_end) = self.space_needed(false);
		let (in_place_needs, in_place_end) = self.space_needed(reclaims);
		// The saved index is deleted at the end, when the archive is kept too.
		let tail = (self.len - self.tail_start) as i128;
		let normal_end = normal_end - if reclaims { tail } else { 0 };
		let (needed, end) = if keep_archive {
			(normal_needs, normal_end)
		} else {
			(in_place_needs, in_place_end)
		};
		let fits = fits_with_margin(free, needed, keep_free);
		Ok(SpacePlan {
			free,
			needed,
			keep_free,
			fits,
			free_after: (free as i128 - end).max(0) as u64,
			keep_archive,
			normal_needs,
			in_place_needs,
			either: true,
			reclaims,
			solid_block_bound: !fits
				&& !keep_archive
				&& self
					.units
					.iter()
					.any(|u| u.items.len() > 1 && u.size() > free),
			archive_kept_whole: false,
		})
	}
}

/// A caller supplies `keep_free` directly, without the CLI's size parser.
/// Adding it to `needed` must never wrap: a wrapped margin would report a
/// fit when the disk plainly cannot hold the files and the margin.
fn fits_with_margin(free: u64, needed: u64, keep_free: u64) -> bool {
	free >= needed.saturating_add(keep_free)
}

/// The entry as the engine extracts it, or `None` for a folder entry that
/// names the output folder itself, such as the `./` at the top of many
/// tarballs.
fn item(entry: Entry) -> Result<Option<Item>> {
	let Entry { name, size, kind } = entry;
	let kind = match kind {
		EntryKind::File => Kind::File,
		EntryKind::Dir => Kind::Dir,
		EntryKind::Symlink => Kind::Symlink,
		EntryKind::HardLink(target) => {
			let Some(target) = safe_path(&target) else {
				bail!("hard link '{name}' points outside the destination folder; extraction refused");
			};
			Kind::HardLink(target)
		}
		EntryKind::Sparse => bail!("'{name}' is a sparse file, which is not supported"),
		EntryKind::Other(what) => {
			bail!("'{name}' is a {what} entry, which cannot be created")
		}
	};
	let Some(path) = safe_path(&name) else {
		let itself = name.split(['/', '\\']).all(|p| p.is_empty() || p == ".");
		if kind == Kind::Dir && itself {
			return Ok(None);
		}
		bail!("'{name}' would be written outside the destination folder; extraction refused");
	};
	Ok(Some(Item {
		path,
		size,
		kind,
		mode: None,
		mtime: None,
	}))
}

/// Builds a listing from bare paths, for callers that only want the name
/// checks: every name an entry of size 0 in a unit of its own, a folder
/// when it ends in `/` or `\`, a file otherwise.
pub fn check_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<()> {
	let units: Vec<ListedUnit> = names
		.into_iter()
		.enumerate()
		.map(|(i, name)| ListedUnit {
			start: i as u64,
			entries: vec![Entry {
				name: name.to_owned(),
				size: 0,
				kind: if name.ends_with(['/', '\\']) {
					EntryKind::Dir
				} else {
					EntryKind::File
				},
			}],
		})
		.collect();
	let len = units.len() as u64 + 1;
	Listing::new(len, len - 1, units).map(|_| ())
}
