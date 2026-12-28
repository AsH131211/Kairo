//! Our own decode of a 7z block that is LZMA2 and nothing else, as a
//! [`SolidWalker`]: from the block's start or from a chunk that resets the
//! dictionary, the block's output split into its files by the header's
//! sizes, each file's CRC-32 checked as it ends.
//!
//! sevenz-rust2's `BlockDecoder` can only begin at the start of a block, so
//! a block that restarts in the middle needs a chain of our own. This one
//! is small because only lzma-rust2's `Lzma2Reader::new` is used, which is
//! all a fresh decoder needs at a reset chunk: nothing from before it.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use lzma_rust2::Lzma2Reader;

use super::lzma2;
use super::targz::{BUF, CodecKind, Event, Profile, StreamPoint, TarAt};
use super::{Item, Kind, SolidWalker, WrongChecksum};
use crate::fsutil;
use crate::journal::Resume;

/// The longest link target read. Paths do not run past this on any system
/// that has them, and the size comes from an archive nobody vouches for.
const LINK_MAX: u64 = 64 * 1024;

/// A file of the block, in the order its data comes.
#[derive(Clone)]
pub(super) struct File {
	pub item: Item,
	/// The CRC-32 the header records, if it records one.
	pub crc: Option<u32>,
}

/// What the walk needs to know about a block.
#[derive(Clone)]
pub(super) struct Block {
	/// Where the LZMA2 stream begins in the archive, and its length.
	pub start: u64,
	pub len: u64,
	/// What the stream decodes to: the files' sizes added up.
	pub output: u64,
	/// The dictionary size the coder's property byte names.
	pub dict: u32,
	/// The stream's restart points, from [`lzma2::map`].
	pub points: Vec<lzma2::Point>,
	pub files: Vec<File>,
}

impl Block {
	/// What a walk from `from` (the start when `None`) would measure, as
	/// [`super::walk_scan`] measures a compressed tar, worked out from the
	/// header's sizes and the restart points alone: the output a 7z block
	/// decodes to is fixed by the header, and so is where every file of it
	/// begins. Points inside a link's target are passed over, as the walk
	/// reads a target whole. Packed bytes are counted from `from`, not from
	/// the archive's start.
	pub(super) fn profile(&self, from: Option<lzma2::Point>) -> Profile {
		let from = from.unwrap_or(lzma2::Point {
			packed: 0,
			output: 0,
		});
		let pad = |n: u64| n.next_multiple_of(4096) - n;
		let mut p = Profile::default();
		let (mut disk, mut last) = (0u64, 0u64);
		let mut take = |q: &lzma2::Point, disk: u64| {
			p.lead = p.lead.max(disk as i128 - (q.packed - from.packed) as i128);
			p.gap = p.gap.max(disk - last);
			last = disk;
		};
		let mut points = self
			.points
			.iter()
			.filter(|q| q.output > from.output)
			.peekable();
		let mut begins = 0u64;
		let mut links = 0u64;
		for f in &self.files {
			let (b, e) = (begins, begins + f.item.size);
			begins = e;
			// Done before the point: a walk from it starts with the file
			// the point is in, or with the first one that begins there.
			if b < from.output && e <= from.output {
				continue;
			}
			while points.next_if(|q| q.output < b).is_some() {}
			while let Some(q) = points.next_if(|q| q.output == b) {
				take(q, disk);
			}
			match f.item.kind {
				Kind::File => {
					let mut at = b.max(from.output);
					while let Some(q) = points.next_if(|q| q.output < e) {
						disk += q.output - at;
						at = q.output;
						take(q, disk);
					}
					disk += e - at + pad(f.item.size);
				}
				// Made at the very end, at their target's size.
				_ => links += f.item.size + pad(f.item.size),
			}
		}
		p.gap = p.gap.max(disk - last);
		p.files = disk;
		p.links = links;
		p
	}
}

/// The file being handed out.
struct Open {
	index: usize,
	left: u64,
	crc: crc32fast::Hasher,
}

/// The packed bytes the decoder reads, with a CRC-32 of those read since
/// the last restart point. lzma-rust2 reads each chunk's header and data
/// exactly, with nothing read ahead, so when the output reaches a point
/// the decoder has read up to the point's byte and not past it.
struct Tally<R> {
	inner: R,
	/// Archive offset of the next byte read from `inner`.
	pos: u64,
	crc: crc32fast::Hasher,
	/// A byte read from `inner` and counted, that the decoder has yet to be
	/// given: see [`peek`](Self::peek).
	peeked: Option<u8>,
	/// The chunk headers in what was read.
	chunks: Chunks,
}

/// The LZMA2 chunk headers among the bytes a walk reads, followed as they
/// pass, so where each chunk starts is known from this read of the archive
/// and not only from the chunk map, which read it separately. A chunk's
/// data is passed over by the sizes in its header.
struct Chunks {
	/// Archive offset of the next chunk header.
	next: u64,
	/// Offset in the block's output where that chunk's output begins: the
	/// unpacked sizes of the chunks before it added up.
	next_out: u64,
	/// The bytes of that header read so far.
	header: [u8; 6],
	have: usize,
}

impl Chunks {
	fn feed(&mut self, at: u64, bytes: &[u8]) {
		let mut i = 0;
		while i < bytes.len() {
			let pos = at + i as u64;
			if self.have == 0 && pos < self.next {
				i += (self.next - pos).min((bytes.len() - i) as u64) as usize;
				continue;
			}
			self.header[self.have] = bytes[i];
			self.have += 1;
			i += 1;
			if let Some((data, output)) = self.sizes() {
				self.next += self.have as u64 + data;
				self.next_out += output;
				self.have = 0;
			}
		}
	}

	/// How long the chunk's data is in the archive, and how much output it
	/// decodes to, once its header is complete. A control byte LZMA2 does
	/// not define ends the header there: the decoder fails on it anyway.
	fn sizes(&self) -> Option<(u64, u64)> {
		let h = &self.header;
		let size = |k: usize| ((u64::from(h[k]) << 8) | u64::from(h[k + 1])) + 1;
		match (h[0], self.have) {
			(0x01 | 0x02, 3) => Some((size(1), size(1))),
			(0x80..=0xBF, 5) | (0xC0..=0xFF, 6) => {
				Some((size(3), (u64::from(h[0] & 0x1F) << 16) + size(1)))
			}
			(0x01 | 0x02 | 0x80..=0xFF, _) => None,
			_ => Some((0, 0)),
		}
	}

	/// Whether the byte at `at`, just read, is the control byte of a chunk
	/// header by this parse, and that chunk's output begins at `output`.
	fn header_begins(&self, at: u64, output: u64) -> bool {
		self.have == 1 && self.next == at && self.next_out == output
	}
}

impl<R: Read> Tally<R> {
	/// The next byte, read once: the decoder is handed this same byte by
	/// its next read, so what is checked here is what it decodes.
	fn peek(&mut self) -> io::Result<u8> {
		if let Some(b) = self.peeked {
			return Ok(b);
		}
		let mut b = [0u8];
		self.inner.read_exact(&mut b)?;
		self.crc.update(&b);
		self.chunks.feed(self.pos, &b);
		self.pos += 1;
		self.peeked = Some(b[0]);
		Ok(b[0])
	}
}

impl<R: Read> Read for Tally<R> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if let (Some(b), Some(first)) = (self.peeked, buf.first_mut()) {
			*first = b;
			self.peeked = None;
			return Ok(1);
		}
		let n = self.inner.read(buf)?;
		self.crc.update(&buf[..n]);
		self.chunks.feed(self.pos, &buf[..n]);
		self.pos += n as u64;
		Ok(n)
	}
}

/// The packed bytes between a walk's restart points as one walk read them:
/// for each point it passed, the point's archive byte and the CRC-32 of the
/// packed bytes from the point before (or where the walk began) up to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Sums {
	/// The archive byte the walk began at.
	pub from: u64,
	pub ranges: Vec<(u64, u32)>,
}

/// The extracting walk read other packed bytes before a restart point than
/// the walk that checked the block did. What it decoded from them is in the
/// files written since the last point, so the point is not taken and the
/// archive is not freed up to it.
#[derive(Debug)]
pub struct ReadChanged;

impl std::fmt::Display for ReadChanged {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(
			"the archive read differently while it was extracted than when it was checked a \
             moment before: the disk or the system's cache returned other bytes. Nothing more \
             was released. Check the drive, then run the same command again",
		)
	}
}

impl std::error::Error for ReadChanged {}

/// The block decodes to less or more than its files hold: its data is
/// damaged, as a failed checksum says.
#[derive(Debug)]
pub struct WrongLength(&'static str);

impl std::fmt::Display for WrongLength {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.0)
	}
}

impl std::error::Error for WrongLength {}

pub(super) struct Walker<R: Read> {
	decoder: Lzma2Reader<io::Take<Tally<R>>>,
	/// Where the walk began in the archive, and what it read up to each
	/// point it passed.
	sums: Sums,
	/// What the checking walk read: before each point is taken, the packed
	/// bytes up to it must be the same. Both walks pass the same points in
	/// the same order, so the next one to compare is at `expected`.
	expect: Option<Vec<(u64, u32)>>,
	expected: usize,
	/// Where a walk that expects nothing leaves what it read once it ends.
	store: Option<Arc<Mutex<Option<Sums>>>>,
	block: Block,
	/// Offset in the block's output where each file begins.
	starts: Vec<u64>,
	buf: Vec<u8>,
	/// Offset in the block's output of the next byte.
	out: u64,
	next_file: usize,
	/// A file a resumed run continues: how much of it is written and the
	/// CRC-32 of that, used when the file is started.
	resumed: Option<(u64, u32)>,
	open: Option<Open>,
	next_point: usize,
	/// The point the last `Point` event stood for.
	at: Option<lzma2::Point>,
	ended: bool,
}

impl<R: Read + Seek> Walker<R> {
	/// Decodes `block` from its start, or from the point `from` names. A
	/// resume point that does not match the block is refused before
	/// anything is read.
	pub(super) fn new(mut reader: R, block: Block, from: Option<&Resume>) -> Result<Self> {
		let mut starts = Vec::with_capacity(block.files.len());
		let mut total = 0u64;
		for f in &block.files {
			starts.push(total);
			total = total
				.checked_add(f.item.size)
				.ok_or_else(|| anyhow!("this 7z archive's header is inconsistent"))?;
		}
		if total != block.output {
			bail!("this 7z archive's header is inconsistent");
		}

		let (mut packed, mut out, mut next_file) = (0, 0, 0);
		let mut resumed = None;
		if let Some(r) = from {
			let s = point_of(r)?;
			packed = (r.bit / 8).checked_sub(block.start).ok_or_else(mismatch)?;
			if r.bit % 8 != 0
				|| !block
					.points
					.iter()
					.any(|p| p.packed == packed && p.output == s.tar_pos)
			{
				return Err(mismatch());
			}
			out = s.tar_pos;
			next_file = first_left(block.files.iter().map(|f| &f.item), r)?;
			if matches!(s.at, TarAt::File { .. }) {
				resumed = Some((r.written, r.crc));
			}
		}
		let next_point = block.points.partition_point(|p| p.output <= out);

		let began = block
			.start
			.checked_add(packed)
			.ok_or_else(|| anyhow!("this 7z archive's header is inconsistent"))?;
		reader
			.seek(SeekFrom::Start(began))
			.context("reading the 7z block")?;
		let tally = Tally {
			inner: reader,
			pos: began,
			crc: crc32fast::Hasher::new(),
			peeked: None,
			// A walk begins at a chunk header: the block's start, or a
			// resume point, which the decoder then requires to reset the
			// dictionary.
			chunks: Chunks {
				next: began,
				next_out: out,
				header: [0; 6],
				have: 0,
			},
		};
		let decoder = Lzma2Reader::new(tally.take(block.len - packed), block.dict, None);
		Ok(Self {
			decoder,
			sums: Sums {
				from: began,
				ranges: Vec::new(),
			},
			expect: None,
			expected: 0,
			store: None,
			block,
			starts,
			buf: vec![0; BUF],
			out,
			next_file,
			resumed,
			open: None,
			next_point,
			at: None,
			ended: false,
		})
	}

	/// A walk that leaves what it read in `store` once it reaches the end,
	/// for a later walk from the same place to be checked against.
	pub(super) fn recording(mut self, store: Arc<Mutex<Option<Sums>>>) -> Self {
		self.store = Some(store);
		self
	}

	/// A walk that refuses a restart point unless the packed bytes up to it
	/// are the ones `ranges`, from an earlier walk, says.
	pub(super) fn expecting(mut self, ranges: Vec<(u64, u32)>) -> Self {
		self.expect = Some(ranges);
		self
	}

	/// Whether a restart point lies exactly here, and if so, takes it.
	fn point_here(&mut self) -> Result<bool> {
		while self
			.block
			.points
			.get(self.next_point)
			.is_some_and(|p| p.output < self.out)
		{
			self.next_point += 1;
		}
		let p = match self.block.points.get(self.next_point) {
			Some(p) if p.output == self.out => *p,
			_ => return Ok(false),
		};
		let at = self.block.start + p.packed;
		let tally = self.decoder.inner_mut().get_mut();
		if tally.pos != at {
			bail!(
				"the 7z block's decoder stopped at byte {} of the archive, not at the restart \
                 point at byte {at}",
				tally.pos
			);
		}
		let sum = std::mem::take(&mut tally.crc).finalize();
		if let Some(ranges) = &self.expect {
			if ranges.get(self.expected) != Some(&(at, sum)) {
				return Err(anyhow::Error::new(ReadChanged));
			}
			self.expected += 1;
		}
		// The chunk map says a chunk that resets the dictionary starts
		// here, but it read the archive separately. The decoder's own read
		// has to agree, or a resume from here would not decode.
		// It also has to be where a chunk starts by the walk's own parse of
		// the headers, in the archive and in the output: a byte inside a
		// stored chunk's data can be 0x01, and the decoder reads an LZMA
		// chunk whole before it hands out any of its output, so a map one
		// byte short in the output still finds the packed position right.
		// The walk's own output is at the point already (`p.output == out`).
		let control = tally.peek().context("reading the 7z block")?;
		if !tally.chunks.header_begins(at, p.output) || !(control == 0x01 || control >= 0xE0) {
			return Err(anyhow::Error::new(ReadChanged));
		}
		self.sums.ranges.push((at, sum));
		self.at = Some(p);
		self.next_point += 1;
		Ok(true)
	}

	pub(super) fn next(&mut self, max: usize) -> Result<Event<'_>> {
		if let Some(open) = &self.open {
			if open.left == 0 {
				let open = self.open.take().expect("checked above");
				let file = &self.block.files[open.index];
				if file.crc.is_some_and(|crc| crc != open.crc.finalize()) {
					return Err(anyhow::Error::new(WrongChecksum))
						.with_context(|| format!("checking '{}'", file.item.path.display()));
				}
				return Ok(Event::FileEnd);
			}
			if self.point_here()? {
				return Ok(Event::Point);
			}
			let open = self.open.as_mut().expect("checked above");
			let mut n = max.min(self.buf.len()).min(clamp(open.left));
			if let Some(p) = self.block.points.get(self.next_point) {
				n = n.min(clamp(p.output - self.out));
			}
			let n = self
				.decoder
				.read(&mut self.buf[..n.max(1)])
				.context("decoding a 7z block")?;
			if n == 0 {
				return Err(WrongLength("the 7z block ends before its files do").into());
			}
			open.crc.update(&self.buf[..n]);
			open.left -= n as u64;
			self.out += n as u64;
			return Ok(Event::Data(&self.buf[..n]));
		}

		if self.next_file == self.block.files.len() {
			if !self.ended {
				let mut more = [0u8; 1];
				if self
					.decoder
					.read(&mut more)
					.context("decoding a 7z block")?
					!= 0
				{
					return Err(WrongLength("the 7z block holds more than its files").into());
				}
				self.ended = true;
				if let Some(store) = &self.store {
					*store.lock().unwrap_or_else(|e| e.into_inner()) = Some(self.sums.clone());
				}
			}
			return Ok(Event::End);
		}
		if self.point_here()? {
			return Ok(Event::Point);
		}
		let index = self.next_file;
		self.next_file += 1;
		let item = self.block.files[index].item.clone();
		match item.kind {
			Kind::File => {
				let (done, crc) = self.resumed.take().unwrap_or((0, 0));
				self.open = Some(Open {
					index,
					left: item.size - done,
					crc: crc32fast::Hasher::new_with_initial(crc),
				});
				Ok(Event::Entry {
					item,
					link: None,
					done,
				})
			}
			Kind::Symlink => {
				if item.size > LINK_MAX {
					bail!(
						"the link '{}' has a target of {} bytes, which is too long",
						item.path.display(),
						item.size
					);
				}
				let mut target = vec![0; item.size as usize];
				self
					.decoder
					.read_exact(&mut target)
					.context("decoding a 7z block")?;
				self.out += item.size;
				let crc = self.block.files[index].crc;
				if crc.is_some_and(|crc| crc != crc32fast::hash(&target)) {
					return Err(anyhow::Error::new(WrongChecksum))
						.with_context(|| format!("checking '{}'", item.path.display()));
				}
				Ok(Event::Entry {
					item,
					link: Some(target),
					done: 0,
				})
			}
			Kind::Dir | Kind::HardLink(_) => {
				if item.size != 0 {
					bail!("this 7z archive's header is inconsistent");
				}
				Ok(Event::Entry {
					item,
					link: None,
					done: 0,
				})
			}
		}
	}

	/// The resume point at the `Point` event just returned. Its `unit` is
	/// left for the engine to fill in.
	pub(super) fn point(&self) -> Result<Resume> {
		let p = self
			.at
			.ok_or_else(|| anyhow!("the 7z block cannot be resumed here"))?;
		let (written, crc, at) = match &self.open {
			Some(open) => {
				let item = &self.block.files[open.index].item;
				let data_start = self.starts[open.index];
				(
					self.out - data_start,
					open.crc.clone().finalize(),
					TarAt::File {
						path: item.path.clone(),
						size: item.size,
						mode: item.mode,
						mtime: item.mtime.and_then(fsutil::epoch_secs),
						data_start,
					},
				)
			}
			None => (0, 0, TarAt::Boundary),
		};
		let bit = self
			.block
			.start
			.checked_add(p.packed)
			.and_then(|byte| byte.checked_mul(8))
			.ok_or_else(|| anyhow!("the 7z block lies past the end of any file"))?;
		Ok(Resume {
			unit: 0,
			written,
			bit,
			crc,
			stream: Some(Box::new(StreamPoint {
				kind: CodecKind::SevenZ,
				member_start: false,
				member_crc: 0,
				member_len: 0,
				window: Vec::new(),
				block: 0,
				level: None,
				combined_crc: None,
				tar_pos: p.output,
				at,
			})),
		})
	}

	pub(super) fn point_byte(&self) -> Option<u64> {
		self.at.map(|p| self.block.start + p.packed)
	}
}

/// The 7z part of a resume point, refused if the point is any other
/// codec's.
pub(super) fn point_of(r: &Resume) -> Result<&StreamPoint> {
	r.stream
		.as_deref()
		.filter(|s| s.kind == CodecKind::SevenZ)
		.ok_or_else(|| anyhow!("the journal's resume point does not belong to a 7z block"))
}

fn mismatch() -> anyhow::Error {
	anyhow!("the journal's resume point does not match the 7z block")
}

/// Which of a block's files, `items` in the order their data comes, a walk
/// from `r` hands out first: the file the point lies inside, or the first
/// one that begins exactly at it. The files before it are done, and the
/// point claims them. Anything else about the point that does not agree
/// with these files refuses it.
pub(super) fn first_left<'a>(
	items: impl IntoIterator<Item = &'a Item>,
	r: &Resume,
) -> Result<usize> {
	let s = point_of(r)?;
	let out = s.tar_pos;
	let mut begins = 0u64;
	for (i, item) in items.into_iter().enumerate() {
		match &s.at {
			TarAt::Boundary if r.written == 0 && begins == out => return Ok(i),
			TarAt::File {
				path,
				size,
				data_start,
				..
			} if begins == *data_start
				&& item.path == *path
				&& item.size == *size
				&& item.kind == Kind::File =>
			{
				if out.checked_sub(*data_start) != Some(r.written) || r.written >= *size {
					return Err(mismatch());
				}
				return Ok(i);
			}
			_ => {}
		}
		begins = begins.checked_add(item.size).ok_or_else(mismatch)?;
	}
	Err(mismatch())
}

fn clamp(n: u64) -> usize {
	usize::try_from(n).unwrap_or(usize::MAX)
}

impl<R: Read + Seek> SolidWalker for Walker<R> {
	fn next(&mut self, max: usize) -> Result<Event<'_>> {
		self.next(max)
	}

	fn point(&self) -> Result<Resume> {
		self.point()
	}

	fn point_byte(&self) -> Option<u64> {
		self.point_byte()
	}
}
