//! A `.zst`-compressed tar is a sequence of independent zstd frames, each
//! holding the next stretch of one tar. A frame decodes only from its start,
//! so a frame boundary is a resume point that needs no decoder state and no
//! window, exactly like a gzip member start, and the engine frees the frames
//! behind the decoder by punching them away at those points. The tar parser
//! is the one every compressed tar shares, see `targz`.
//!
//! The `zstd` CLI writes one frame however many threads it uses, so most
//! `.tar.zst` files have no boundary at all and cannot free anything while
//! they decode. They are refused for in-place extraction with a message
//! naming `--keep-archive`, which decodes them whole and leaves the archive
//! as it was. `pzstd` and concatenated files write several frames and free
//! space as they go.
//!
//! The frames are parsed here, block by block, before anything is decoded:
//! their offsets, whether each carries the XXH64 checksum, and the window its
//! header declares. The `zstd` crate then decodes one bounded frame at a
//! time, so a decoder that lies about its input cannot read into the next
//! frame, and every frame's checksum is verified before its bytes can be
//! punched.

use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};

use super::storage::{Reader, Storage};
use super::targz::{self, CodecKind, Event, Feed, Profile, StreamPoint, TarAt, TarStream};
use super::{
	Format, Item, Kind, Opened, Sink, SolidStream, SolidWalker, Unit, Unsupported, Worker,
};
use crate::journal::Resume;

pub const NAME: &str = "tar.zst";

/// Decoded output is handed out in pieces of at most this much, as targz
/// does.
const BUF: usize = targz::BUF;

/// The largest window a frame may name. It is allocated whole while the
/// frame decodes; zstd's presets top out at 128 MiB, and `--long=31` asks
/// for 2 GiB, which this refuses before anything is touched.
const MAX_WINDOW: u64 = 1 << 30;

const FRAME_MAGIC: u32 = 0xFD2F_B528;
/// Skippable frames use the low nibble of this magic, `0x184D2A50` through
/// `0x184D2A5F`. `pzstd` writes one before every frame and the seekable
/// format puts its table in one at the end.
const SKIPPABLE_MAGIC: u32 = 0x184D_2A50;

/// One zstd frame, as the container describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Frame {
	/// Where the frame's magic begins: what a resume point records.
	start: u64,
	/// First byte after the frame, checksum included.
	end: u64,
	/// Whether the frame header says the XXH64 checksum follows its last
	/// block.
	checksum: bool,
	/// The window the header declares, in bytes.
	window: u64,
	/// The dictionary the header names, if any.
	dictionary: Option<u32>,
}

/// Reads every frame from `from` (0 for the whole archive, or a resumed
/// run's frame start) to the end, skipping skippable frames. Damage here is
/// found before anything is touched.
fn parse_frames<R: Read + Seek>(reader: &mut R, len: u64, from: u64) -> Result<Vec<Frame>> {
	fn taken<R: Read + Seek>(reader: &mut R, at: u64, buf: &mut [u8]) -> Result<()> {
		reader.seek(SeekFrom::Start(at))?;
		reader.read_exact(buf).map_err(|e| {
			anyhow::anyhow!("the archive is shorter than its zstd frame says; it is damaged: {e}")
		})
	}

	fn u32_at<R: Read + Seek>(reader: &mut R, at: u64) -> Result<u32> {
		let mut b = [0u8; 4];
		taken(reader, at, &mut b)?;
		Ok(u32::from_le_bytes(b))
	}

	fn le<R: Read + Seek>(reader: &mut R, at: u64, n: usize) -> Result<u64> {
		let mut b = [0u8; 8];
		taken(reader, at, &mut b[..n])?;
		Ok(u64::from_le_bytes(b))
	}

	if from > len {
		bail!("the journal's resume point is past the end of the archive");
	}
	let mut at = from;
	let mut frames = Vec::new();
	while at < len {
		if len - at < 4 {
			bail!(
				"the archive ends {} bytes into a zstd frame header; it is truncated",
				len - at
			);
		}
		let magic = u32_at(reader, at)?;
		if magic & 0xFFFF_FFF0 == SKIPPABLE_MAGIC {
			if frames.is_empty() && from > 0 {
				bail!(
					"the journal's resume point does not name a zstd frame header; the archive \
                     will not be modified"
				);
			}
			if len - at < 8 {
				bail!("the archive ends inside a skippable zstd frame; it is truncated");
			}
			let size = u64::from(u32_at(reader, at + 4)?);
			at = at
				.checked_add(8 + size)
				.filter(|end| *end <= len)
				.ok_or_else(|| {
					anyhow::anyhow!(
						"a skippable zstd frame says it holds {size} bytes, more than the \
                         archive has; it is truncated"
					)
				})?;
			continue;
		}
		if magic != FRAME_MAGIC {
			if from > 0 && frames.is_empty() {
				bail!(
					"the journal's resume point does not name a zstd frame header; the archive \
                     will not be modified"
				);
			}
			bail!("the bytes at offset {at} are not a zstd frame header; the archive is damaged");
		}
		if len - at < 5 {
			bail!("the archive ends inside a zstd frame header; it is truncated");
		}

		let mut header = [0u8; 14];
		let n = (len - at - 4).min(header.len() as u64) as usize;
		taken(reader, at + 4, &mut header[..n])?;
		let descriptor = header[0];
		if descriptor & 0x18 != 0 {
			bail!("a zstd frame header sets a reserved bit; the archive is damaged");
		}
		let single = descriptor & 0x20 != 0;
		let checksum = descriptor & 0x04 != 0;
		let dict_size = [0usize, 1, 2, 4][(descriptor & 0x03) as usize];
		let fcs_size = match descriptor >> 6 {
			0 if single => 1,
			0 => 0,
			1 => 2,
			2 => 4,
			_ => 8,
		};

		let mut pos = at + 5;
		let window = if single {
			0 // Filled in from the content size below.
		} else {
			if n < 2 {
				bail!("the archive ends inside a zstd frame header; it is truncated");
			}
			let wd = header[1];
			pos += 1;
			let exp = u64::from(wd >> 3);
			let mant = u64::from(wd & 0x07);
			(1u64 << (10 + exp)) + (mant << (exp + 7))
		};
		let dictionary = match dict_size {
			0 => None,
			1 | 2 | 4 => {
				let id = le(reader, pos, dict_size)?;
				pos += dict_size as u64;
				u32::try_from(id).ok().filter(|id| *id != 0)
			}
			_ => unreachable!(),
		};
		let content = if fcs_size == 0 {
			None
		} else {
			let value = le(reader, pos, fcs_size)?;
			pos += fcs_size as u64;
			Some(if fcs_size == 2 { value + 256 } else { value })
		};
		let window = if single {
			content.ok_or_else(|| {
				anyhow::anyhow!("a zstd frame declares a single segment but no content size")
			})?
		} else {
			window
		};

		loop {
			if pos + 3 > len {
				bail!("the archive ends inside a zstd frame; it is truncated");
			}
			let mut h = [0u8; 3];
			taken(reader, pos, &mut h)?;
			let header = u32::from_le_bytes([h[0], h[1], h[2], 0]);
			pos += 3;
			let last = header & 1 != 0;
			let kind = (header >> 1) & 0x03;
			let size = u64::from(header >> 3);
			let data = match kind {
				0 | 2 => size,
				1 => 1,
				_ => bail!("a zstd frame uses a reserved block type; the archive is damaged"),
			};
			pos = pos
				.checked_add(data)
				.filter(|end| *end <= len)
				.ok_or_else(|| {
					anyhow::anyhow!(
						"a zstd block says it holds {data} bytes, more than the archive has; it is \
                     truncated"
					)
				})?;
			if last {
				break;
			}
		}
		if checksum {
			pos = pos
				.checked_add(4)
				.filter(|end| *end <= len)
				.ok_or_else(|| {
					anyhow::anyhow!("the archive ends before a zstd frame's checksum; it is truncated")
				})?;
		}
		frames.push(Frame {
			start: at,
			end: pos,
			checksum,
			window,
			dictionary,
		});
		at = pos;
	}
	if frames.is_empty() {
		bail!(
			"the archive holds no zstd frame{}",
			if from > 0 {
				" from the journal's resume point; it will not be modified"
			} else {
				""
			}
		);
	}
	Ok(frames)
}

/// What the format refuses about a parsed stream before anything is
/// decoded. A window over the cap or a dictionary is valid zstd that this
/// build cannot extract in place.
fn policy(frames: &[Frame]) -> Result<()> {
	if frames.is_empty() {
		bail!("the archive holds no zstd frame");
	}
	for f in frames {
		if let Some(id) = f.dictionary {
			bail!(
				"a frame of the archive needs the zstd dictionary {id}, and dictionaries are \
                 not supported"
			);
		}
		if f.window > MAX_WINDOW {
			bail!(
				"a frame of the archive needs a {} window, beyond the {} limit, so it cannot be \
                 decoded here. Recompress it without --long, or extract it with another program",
				crate::human(f.window),
				crate::human(MAX_WINDOW)
			);
		}
	}
	Ok(())
}

/// The container with what the format refuses about it, and a resumed
/// run's walk.
pub struct Solid {
	storage: Arc<Storage>,
	frames: Vec<Frame>,
	/// How many frames came before the first one here. A fresh run starts at
	/// 0; a resumed one starts after the frames an earlier run punched away,
	/// so the stream is still known to have had more than one.
	from_index: u64,
	from: Option<Resume>,
	profile: Profile,
}

impl Solid {
	fn new(storage: Arc<Storage>, from: Option<&Resume>) -> Result<Self> {
		let (from_byte, from_index) = match from {
			None => (0, 0),
			Some(r) => {
				let s = r.stream.as_ref().ok_or_else(|| {
					anyhow!("the journal's resume point does not belong to a compressed tar")
				})?;
				if s.kind != CodecKind::Zstd {
					bail!(
						"the journal's resume point belongs to {} tar, not this archive's",
						match s.kind {
							CodecKind::Gzip => "a gzip member of a",
							CodecKind::Bzip2 => "a bzip2 block of a",
							CodecKind::Xz => "an xz block of a",
							CodecKind::Zstd => "a zstd frame of a",
							CodecKind::SevenZ => "a 7z block of a",
						}
					);
				}
				if r.bit % 8 != 0 {
					bail!(
						"the journal's resume point is not on a zstd frame boundary; the archive \
                         will not be modified"
					);
				}
				(r.bit / 8, s.block)
			}
		};
		let frames = {
			let mut reader = storage.reader(None);
			parse_frames(&mut reader, storage.original_len(), from_byte)
				.context("reading the zstd stream's structure")?
		};
		// A resume reads the same container, so it meets the same refusals;
		// a journal that names a frame this build cannot decode fails here
		// rather than halfway into the stream.
		policy(&frames).map_err(|e| anyhow::Error::new(Unsupported(e)))?;
		Ok(Self {
			storage,
			frames,
			from_index,
			from: from.cloned(),
			profile: Profile::default(),
		})
	}

	/// Walks the whole of what `from` leaves, or the whole archive.
	pub fn walk(&self, from: Option<&Resume>) -> Result<Walker> {
		Walker::new(self, from)
	}
}

/// Whether the zstd stream opens with a tar header, reading only as far as
/// the first one. Used to tell a plain `.zst` of one file from a compressed
/// tar before either is offered.
pub(crate) fn holds_tar(storage: &Arc<Storage>) -> Result<bool> {
	let solid = Solid::new(storage.clone(), None)?;
	let mut feed = ZstdFeed::new(storage.clone(), solid.frames.clone(), 0, 0);
	let mut first = [0u8; 512];
	let mut n = 0;
	while n < first.len() {
		match feed.fill(&mut first[n..])? {
			0 => break,
			k => n += k,
		}
	}
	Ok(first[..n].len() >= 263 && &first[257..262] == b"ustar")
}

/// Walks the archive from `from`, or from its start, listing what is left
/// and measuring it. Damage anywhere is found here, before anything is
/// touched.
pub fn open(storage: &Arc<Storage>, from: Option<&Resume>) -> Result<Opened> {
	let name = storage
		.primary()
		.file_name()
		.unwrap_or_default()
		.to_string_lossy()
		.into_owned();
	storage.expect_reads(
		storage
			.original_len()
			.saturating_sub(from.map_or(0, |r| r.bit / 8)),
	);
	let read = (|| -> Result<(Solid, Vec<Item>, Profile)> {
		let solid = Solid::new(storage.clone(), from)?;
		let (items, profile) = super::scan(storage, &solid, from)?;
		Ok((solid, items, profile))
	})();
	// Unsupported is not damage: the archive is valid, this build just does
	// not extract it. Everything else that stops the read is damage.
	let (mut solid, items, profile) = read
		.map_err(|e| {
			if e.is::<Unsupported>()
				|| e
					.downcast_ref::<std::io::Error>()
					.is_some_and(|io| io.kind() == io::ErrorKind::Unsupported)
			{
				e
			} else {
				anyhow::Error::new(super::Damaged(e))
			}
		})
		.with_context(|| format!("checking {name} (nothing was changed)"))?;
	solid.profile = profile;
	Ok(Opened {
		name: NAME,
		format: Box::new(TarZst { solid }),
		// Even with no entries left there is one unit, so that a resume point
		// past the last entry still belongs to something.
		units: vec![Unit {
			start: 0,
			key: 0,
			items,
			encrypted: false,
		}],
		// Nothing is saved: the stream is never truncated from the end.
		tail_start: storage.original_len(),
	})
}

struct TarZst {
	solid: Solid,
}

impl Format for TarZst {
	fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
		Ok(Box::new(TarZstWorker { solid: &self.solid }))
	}

	fn solid(&self) -> Option<&dyn SolidStream> {
		Some(&self.solid)
	}

	fn refuses_in_place(&self) -> Option<String> {
		let frames = &self.solid.frames;
		// On a resume, frames before the point were punched away, but the
		// count they contributed is in the journal.
		let whole = self.solid.from_index + (frames.len() as u64) < 2;
		let unchecked = frames.iter().any(|f| !f.checksum);
		Some(match (whole, unchecked) {
			(true, true) => String::from(
				"the archive's whole tar is inside one zstd frame and its frames carry no \
                 checksum, so nothing of it can be freed as it is extracted",
			),
			(true, false) => String::from(
				"the archive's whole tar is inside one zstd frame, so nothing of the archive \
                 can be freed as it is extracted",
			),
			(false, true) => String::from(
				"the archive's zstd frames do not all carry a checksum, so damage inside them \
                 could not be detected before the bytes behind are freed",
			),
			(false, false) => return None,
		})
	}
}

impl SolidStream for Solid {
	fn profile(&self) -> &Profile {
		&self.profile
	}

	fn walk(&self, from: Option<&Resume>) -> Result<Box<dyn SolidWalker>> {
		Ok(Box::new(self.walk(from)?))
	}
}

/// The compressed bytes of one frame and nothing else: a decoder that lies
/// about how much of the frame it has decoded cannot read into the next one.
struct Bytes {
	reader: Reader,
	left: u64,
}

impl Read for Bytes {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let cap = self.left.min(buf.len() as u64) as usize;
		if cap == 0 {
			return Ok(0);
		}
		let n = self.reader.read(&mut buf[..cap])?;
		if n == 0 && self.left > 0 {
			return Err(io::Error::new(
				io::ErrorKind::UnexpectedEof,
				"the archive is shorter than its frames say",
			));
		}
		self.left -= n as u64;
		Ok(n)
	}
}

/// The window the decoder may allocate for a frame, as a log. The header's
/// size was already checked against the cap; this keeps a decoder that reads
/// a different header from growing past it.
fn window_log(window: u64) -> u32 {
	let mut log = 10;
	while (1u64 << log) < window && log < 30 {
		log += 1;
	}
	log
}

/// The zstd side of a walk: it decodes one frame at a time into the tar
/// parser, and verifies each frame's checksum before the next frame starts.
struct ZstdFeed {
	frames: Vec<Frame>,
	storage: Arc<Storage>,
	/// Absolute index of `frames[0]`, so points keep counting across a
	/// resume.
	base: u64,
	/// Which frame to decode, relative to `frames`.
	frame: usize,
	decoder: Option<zstd::stream::read::Decoder<'static, BufReader<Bytes>>>,
	/// A byte the end-of-frame probe read, handed out on the next fill.
	pending: Option<u8>,
	ended: bool,
}

impl ZstdFeed {
	fn new(storage: Arc<Storage>, frames: Vec<Frame>, base: u64, frame: usize) -> Self {
		Self {
			frames,
			storage,
			base,
			frame,
			decoder: None,
			pending: None,
			ended: false,
		}
	}

	fn build(&self) -> Result<zstd::stream::read::Decoder<'static, BufReader<Bytes>>> {
		let f = &self.frames[self.frame];
		let mut reader = self.storage.reader(None);
		reader
			.seek(SeekFrom::Start(f.start))
			.with_context(|| format!("reading zstd frame {}", self.base + self.frame as u64 + 1))?;
		let bytes = Bytes {
			reader,
			left: f.end - f.start,
		};
		let mut decoder = zstd::stream::read::Decoder::new(bytes).with_context(|| {
			format!(
				"starting the decoder for zstd frame {}",
				self.base + self.frame as u64 + 1
			)
		})?;
		decoder
			.window_log_max(window_log(f.window))
			.with_context(|| {
				format!(
					"setting the window limit for zstd frame {}",
					self.base + self.frame as u64 + 1
				)
			})?;
		Ok(decoder.single_frame())
	}

	/// The frame just ended: consume and verify what is left of it, then
	/// move on. A checksum mismatch is an error here, before a point can be
	/// journaled.
	fn finish(&mut self) -> Result<()> {
		if let Some(mut decoder) = self.decoder.take() {
			decoder.finish_frame().with_context(|| {
				format!(
					"the archive's zstd frame {} is damaged or fails its checksum",
					self.base + self.frame as u64 + 1
				)
			})?;
		}
		self.frame += 1;
		self.ended = self.frame == self.frames.len();
		Ok(())
	}
}

impl Feed for ZstdFeed {
	fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
		if buf.is_empty() || self.ended {
			return Ok(0);
		}
		let mut start = 0;
		if let Some(byte) = self.pending.take() {
			buf[0] = byte;
			start = 1;
			if buf.len() == 1 {
				return Ok(1);
			}
		}
		loop {
			if self.decoder.is_none() {
				anyhow::ensure!(
					self.frame < self.frames.len(),
					"the walk asks for input past the last zstd frame"
				);
				self.decoder = Some(self.build()?);
			}
			let n = self
				.decoder
				.as_mut()
				.expect("the frame's decoder was just built")
				.read(&mut buf[start..])
				.with_context(|| {
					format!(
						"decoding zstd frame {}; the archive is damaged",
						self.base + self.frame as u64 + 1
					)
				})?;
			if n == 0 {
				// A frame with no output of its own. The tar parser must not
				// see an end here while frames remain, so go on in this fill.
				self.finish()?;
				if self.ended || start == buf.len() {
					return Ok(start);
				}
				continue;
			}
			// Read one byte ahead: when the frame ends at these bytes, the
			// checksum is verified now and `restartable` can announce the
			// point before the tar parser asks for the next frame.
			let mut probe = [0u8; 1];
			let more = self
				.decoder
				.as_mut()
				.expect("the frame's decoder is still open")
				.read(&mut probe)
				.with_context(|| {
					format!(
						"reading the end of zstd frame {}; the archive is damaged",
						self.base + self.frame as u64 + 1
					)
				})?;
			if more == 0 {
				self.finish()?;
			} else {
				self.pending = Some(probe[0]);
			}
			return Ok(start + n);
		}
	}

	fn restartable(&self) -> bool {
		// A frame boundary is the one place this stream restarts from, and
		// its checksum was just verified.
		self.decoder.is_none() && !self.ended
	}

	fn point(&self, tar_pos: u64, at: TarAt, written: u64) -> Result<Resume> {
		let f = self
			.frames
			.get(self.frame)
			.ok_or_else(|| anyhow!("the stream has no zstd frame a resume point could follow"))?;
		Ok(Resume {
			unit: 0,
			written,
			// Frame starts are whole bytes.
			bit: f.start * 8,
			crc: 0,
			stream: Some(Box::new(StreamPoint {
				kind: CodecKind::Zstd,
				member_start: false,
				member_crc: 0,
				member_len: 0,
				window: Vec::new(),
				block: self.base + self.frame as u64,
				level: None,
				combined_crc: None,
				tar_pos,
				at,
			})),
		})
	}

	fn point_byte(&self) -> Option<u64> {
		if self.ended {
			None
		} else {
			self.frames.get(self.frame).map(|f| f.start)
		}
	}
}

/// Walks the archive from `from`, or from its start, listing what is left
/// and measuring it. Damage anywhere is found here, before anything is
/// touched.
pub struct Walker {
	inner: TarStream<ZstdFeed>,
}

impl Walker {
	fn new(solid: &Solid, from: Option<&Resume>) -> Result<Self> {
		let feed = match from {
			None => ZstdFeed::new(solid.storage.clone(), solid.frames.clone(), 0, 0),
			Some(r) => {
				let s = r.stream.as_ref().ok_or_else(|| {
					anyhow!("the journal's resume point does not belong to a compressed tar")
				})?;
				if s.kind != CodecKind::Zstd {
					bail!(
						"the journal's resume point belongs to {} tar, not this archive's",
						match s.kind {
							CodecKind::Gzip => "a gzip member of a",
							CodecKind::Bzip2 => "a bzip2 block of a",
							CodecKind::Xz => "an xz block of a",
							CodecKind::Zstd => "a zstd frame of a",
							CodecKind::SevenZ => "a 7z block of a",
						}
					);
				}
				if solid.frames.first().is_none_or(|f| f.start != r.bit / 8) {
					bail!(
						"the journal's resume point is inconsistent; the archive will not be \
                         modified"
					);
				}
				if !matches!(s.at, TarAt::File { .. }) && r.written != 0 {
					bail!(
						"the journal's resume point claims a file is open where none is; \
                         the archive will not be modified"
					);
				}
				ZstdFeed::new(solid.storage.clone(), solid.frames.clone(), s.block, 0)
			}
		};
		Ok(Self {
			inner: TarStream::new(feed, from)?,
		})
	}

	fn next(&mut self, max: usize) -> Result<Event<'_>> {
		self.inner.next(max)
	}

	fn point(&self) -> Result<Resume> {
		self.inner.point()
	}

	fn point_byte(&self) -> Option<u64> {
		self.inner.point_byte()
	}
}

impl SolidWalker for Walker {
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

/// Decodes the whole stream in one go, for `test` and `--verify-first`. The
/// extraction itself goes through the engine's streaming path instead.
struct TarZstWorker<'a> {
	solid: &'a Solid,
}

impl Worker for TarZstWorker<'_> {
	fn extract(&mut self, _unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
		let mut w = self.solid.walk(self.solid.from.as_ref())?;
		loop {
			match w.next(BUF)? {
				Event::Entry { item, done, .. } if item.kind == Kind::File => {
					// A resumed run's open file: only its rest is here.
					let left = Item {
						size: item.size - done,
						..item
					};
					let mut data = FileData {
						walker: &mut w,
						ended: false,
					};
					sink.item(&left, &mut data)?;
					let mut rest = [0u8; 4096];
					while data.read(&mut rest)? > 0 {}
				}
				Event::Entry { item, link, .. } => {
					sink.item(&item, &mut io::Cursor::new(link.unwrap_or_default()))?;
				}
				Event::Data(_) | Event::FileEnd | Event::Point => {}
				Event::End => return Ok(()),
			}
		}
	}
}

/// One file's data, read through the walker.
struct FileData<'a> {
	walker: &'a mut Walker,
	ended: bool,
}

impl Read for FileData<'_> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		while !self.ended && !buf.is_empty() {
			match self.walker.next(buf.len()) {
				Ok(Event::Data(d)) => {
					buf[..d.len()].copy_from_slice(d);
					return Ok(d.len());
				}
				Ok(Event::Point) => {}
				Ok(Event::FileEnd) => self.ended = true,
				Ok(_) => return Err(io::Error::other("the tar entry ended unexpectedly")),
				Err(e) => return Err(io::Error::other(format!("{e:#}"))),
			}
		}
		Ok(0)
	}
}
