//! Decoders that can stop, have their position recorded in the journal, and
//! start again from that position in a later process. That is what lets the
//! engine free the archive bytes behind a large file while it is still being
//! extracted: once a position is durable, nothing before it is ever read
//! again.
//!
//! Stored data can restart at any byte. Deflate can restart at any block
//! boundary, the technique of zlib's `examples/zran.c`: a block boundary may
//! fall inside a byte, so the position is kept in bits, and the decoder
//! needs the 32 KiB of output before it, which back-references reach into.
//!
//! [`Gzip`] wraps the same raw inflate in gzip members: it parses their
//! headers, checks each trailer's CRC-32 and length, and can also restart at
//! the start of any member, where nothing from before is needed.

use std::ffi::CStr;
use std::io::{Read, Seek, SeekFrom};

use anyhow::{Context, Result, anyhow, bail};
use libz_rs_sys as z;

use super::storage::Reader;
use super::{Codec, DamagedData, Fault, Stream};

/// How much output from just before a resume point a decoder needs to start
/// there: the deflate window.
pub const WINDOW: usize = 32 * 1024;

const INPUT_BUF: usize = 1024 * 1024;

/// The longest file name or comment a gzip header may hold.
const MAX_GZIP_NAME: usize = 64 * 1024;

pub struct Decoder {
	inner: Inner,
}

enum Inner {
	Stored(Stored),
	Deflate(Inflate),
}

impl Decoder {
	/// Starts decoding `stream` at `bit`, counted in bits from the start of
	/// the archive: the start of the data, or a point an earlier run
	/// recorded. `window` is the output just before that point, up to
	/// [`WINDOW`] bytes.
	pub fn new(reader: Reader, stream: &Stream, bit: u64, window: &[u8]) -> Result<Self> {
		let end = stream.data_start + stream.packed;
		if bit / 8 < stream.data_start || bit / 8 > end {
			bail!("the journal's resume point lies outside the file's data");
		}
		let inner = match stream.codec {
			Codec::Stored => {
				if !bit.is_multiple_of(8) {
					bail!("the journal's resume point lies inside a byte of stored data");
				}
				Inner::Stored(Stored {
					reader,
					pos: bit / 8,
					end,
				})
			}
			Codec::Deflate => Inner::Deflate(Inflate::new(reader, bit, end, window, INPUT_BUF)?),
		};
		Ok(Self { inner })
	}

	/// Decodes into `buf`. Returns 0 only at the end of the data.
	pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
		match &mut self.inner {
			Inner::Stored(s) => s.read(buf),
			Inner::Deflate(d) => d.read(buf),
		}
	}

	/// Where decoding could restart, in bits from the start of the archive,
	/// if it can be stopped right after the output handed out so far.
	pub fn restart_point(&self) -> Option<u64> {
		match &self.inner {
			Inner::Stored(s) => Some(s.pos * 8),
			Inner::Deflate(d) => d.restart_point(),
		}
	}
}

struct Stored {
	reader: Reader,
	pos: u64,
	end: u64,
}

impl Stored {
	fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
		let n = (self.end - self.pos).min(buf.len() as u64) as usize;
		if n == 0 {
			return Ok(0);
		}
		self.reader.seek(SeekFrom::Start(self.pos))?;
		self
			.reader
			.read_exact(&mut buf[..n])
			.context("reading the archive")?;
		self.pos += n as u64;
		Ok(n)
	}
}

/// A raw inflate over the archive that reports block boundaries.
struct Inflate {
	/// Boxed because zlib's state keeps a pointer back to it.
	strm: Box<z::z_stream>,
	reader: Reader,
	input: Vec<u8>,
	/// The next archive offset to read into `input`.
	next_read: u64,
	end: u64,
	/// Archive offset of the first byte handed to zlib, and how many bytes
	/// it has taken since. Counted here because zlib's own `total_in` is 32
	/// bits on Windows.
	fed_from: u64,
	taken: u64,
	/// `data_type` after the last call, which says whether zlib stopped
	/// right after a block and how many bits it holds unread.
	data_type: i32,
	done: bool,
}

impl Inflate {
	/// `input` is the size of the input buffer: [`INPUT_BUF`], except in
	/// tests that make every boundary fall across a refill.
	fn new(mut reader: Reader, bit: u64, end: u64, window: &[u8], input: usize) -> Result<Self> {
		let byte = bit / 8;
		let skip = (bit % 8) as u32;
		// A point inside a byte: the bits below `skip` belong to the block
		// before, the rest are fed in by hand.
		let partial = if skip == 0 {
			None
		} else {
			let mut b = [0u8];
			reader.seek(SeekFrom::Start(byte))?;
			reader.read_exact(&mut b).context("reading the archive")?;
			Some(b[0] >> skip)
		};
		let start = if partial.is_some() { byte + 1 } else { byte };
		let mut strm = Box::new(z::z_stream::default());
		// Negative window bits: raw deflate, no zlib or gzip wrapper.
		let ret = unsafe {
			z::inflateInit2_(
				&mut *strm,
				-15,
				z::zlibVersion(),
				size_of::<z::z_stream>() as i32,
			)
		};
		if ret != z::Z_OK {
			bail!("starting the deflate decoder failed ({ret})");
		}
		// Constructed right away so that every error below still ends the
		// decoder.
		let mut me = Self {
			strm,
			reader,
			input: vec![0; input],
			next_read: start,
			end,
			fed_from: start,
			taken: 0,
			data_type: 0,
			done: false,
		};
		if let Some(bits) = partial {
			let ret = unsafe { z::inflatePrime(&mut *me.strm, (8 - skip) as i32, i32::from(bits)) };
			if ret != z::Z_OK {
				bail!("resuming the deflate decoder failed ({ret})");
			}
		}
		if !window.is_empty() {
			let ret =
				unsafe { z::inflateSetDictionary(&mut *me.strm, window.as_ptr(), window.len() as u32) };
			if ret != z::Z_OK {
				bail!("resuming the deflate decoder failed ({ret})");
			}
		}
		Ok(me)
	}

	/// Fills the input buffer if zlib has taken all of it.
	fn refill(&mut self) -> Result<()> {
		if self.strm.avail_in == 0 && self.next_read < self.end {
			let n = (self.end - self.next_read).min(self.input.len() as u64) as usize;
			self.reader.seek(SeekFrom::Start(self.next_read))?;
			self
				.reader
				.read_exact(&mut self.input[..n])
				.context("reading the archive")?;
			self.next_read += n as u64;
			self.strm.next_in = self.input.as_ptr();
			self.strm.avail_in = n as u32;
		}
		Ok(())
	}

	/// The archive offset of the next byte zlib has not taken.
	fn pos(&self) -> u64 {
		self.fed_from + self.taken
	}

	/// Takes one byte of input past zlib, for the gzip framing between
	/// deflate streams. `None` at the end of the archive.
	fn raw_byte(&mut self) -> Result<Option<u8>> {
		self.refill()?;
		if self.strm.avail_in == 0 {
			return Ok(None);
		}
		// SAFETY: `avail_in` bytes from `next_in` lie inside `self.input`.
		let b = unsafe { *self.strm.next_in };
		self.strm.next_in = unsafe { self.strm.next_in.add(1) };
		self.strm.avail_in -= 1;
		self.taken += 1;
		Ok(Some(b))
	}

	/// After the end of a deflate stream: hands back the whole bytes zlib
	/// pulled into its bit buffer without using them, so that [`pos`] is the
	/// first byte after the deflate data.
	///
	/// [`pos`]: Self::pos
	fn give_back_unused(&mut self) {
		// zlib skips to a byte boundary after the last block, so what it
		// holds is whole bytes. zlib-rs was seen to hold none, at every
		// member end of the unit tests with buffers down to one byte; zlib
		// may, so this stays.
		let unused = (self.data_type & 63) as u64 / 8;
		// SAFETY: `next_in` points into `self.input`.
		let in_buffer = unsafe { self.strm.next_in.offset_from(self.input.as_ptr()) } as u64;
		if unused <= in_buffer {
			self.strm.next_in = unsafe { self.strm.next_in.sub(unused as usize) };
			self.strm.avail_in += unused as u32;
			self.taken -= unused;
		} else {
			// They came from an earlier fill of the buffer: read them again.
			let at = self.pos() - unused;
			self.fed_from = at;
			self.taken = 0;
			self.next_read = at;
			self.strm.avail_in = 0;
		}
	}

	/// Starts a new raw deflate stream at [`pos`](Self::pos), keeping the
	/// input already read.
	fn restart(&mut self) -> Result<()> {
		let ret = unsafe { z::inflateReset(&mut *self.strm) };
		if ret != z::Z_OK {
			bail!("restarting the deflate decoder failed ({ret})");
		}
		self.done = false;
		self.data_type = 0;
		Ok(())
	}

	/// The output just before the current position that the rest of the
	/// stream may refer back to, up to [`WINDOW`] bytes.
	fn window(&self) -> Result<Vec<u8>> {
		let mut window = vec![0; WINDOW];
		let mut len = 0u32;
		// SAFETY: the buffer holds WINDOW bytes, the most zlib ever copies.
		let ret = unsafe { z::inflateGetDictionary(&*self.strm, window.as_mut_ptr(), &mut len) };
		if ret != z::Z_OK || len as usize > WINDOW {
			bail!("reading the deflate window failed ({ret})");
		}
		window.truncate(len as usize);
		Ok(window)
	}

	fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
		if self.done || buf.is_empty() {
			return Ok(0);
		}
		let len = buf.len().min(u32::MAX as usize);
		let buf = &mut buf[..len];
		loop {
			self.refill()?;
			let avail_in = self.strm.avail_in;
			self.strm.next_out = buf.as_mut_ptr();
			self.strm.avail_out = buf.len() as u32;
			// Z_BLOCK makes inflate return at every block boundary, the only
			// places a deflate stream can be resumed from.
			let ret = unsafe { z::inflate(&mut *self.strm, z::Z_BLOCK) };
			self.taken += u64::from(avail_in - self.strm.avail_in);
			let produced = buf.len() - self.strm.avail_out as usize;
			self.data_type = self.strm.data_type;
			match ret {
				z::Z_STREAM_END => {
					self.done = true;
					return Ok(produced);
				}
				z::Z_OK => {}
				z::Z_BUF_ERROR if self.strm.avail_in == 0 && self.next_read >= self.end => {
					return Err(DamagedData::because("its compressed data ends early"));
				}
				z::Z_BUF_ERROR => {}
				_ => return Err(self.failure(ret)),
			}
			if produced > 0 {
				if self.data_type & 192 == 192 {
					// The last block just ended. zlib reports the end of the
					// stream on the next call, which outputs nothing; taking
					// it now lets a gzip member end on this read, so the
					// start of the next one is a point to resume from.
					self.finish()?;
				}
				return Ok(produced);
			}
		}
	}

	fn finish(&mut self) -> Result<()> {
		let mut scratch = [0u8; 1];
		let avail_in = self.strm.avail_in;
		self.strm.next_out = scratch.as_mut_ptr();
		self.strm.avail_out = 1;
		let ret = unsafe { z::inflate(&mut *self.strm, z::Z_BLOCK) };
		self.taken += u64::from(avail_in - self.strm.avail_in);
		self.data_type = self.strm.data_type;
		match ret {
			z::Z_STREAM_END if self.strm.avail_out == 1 => {
				self.done = true;
				Ok(())
			}
			_ => Err(self.failure(ret)),
		}
	}

	/// Why inflate stopped. Only a data error says the stream itself is
	/// damaged; running out of memory, say, reads the same but is not.
	fn failure(&self, ret: i32) -> anyhow::Error {
		let e = anyhow!("its compressed data is damaged ({})", self.message());
		if ret == z::Z_DATA_ERROR {
			DamagedData::of(e, Fault::Decode)
		} else {
			e
		}
	}

	fn restart_point(&self) -> Option<u64> {
		// 128: stopped right after a block ended. 64: that was the last one,
		// so there is nothing to restart into.
		if self.done || self.data_type & 128 == 0 || self.data_type & 64 != 0 {
			return None;
		}
		// The low bits count bits zlib took from the input but hasn't used:
		// the tail end of the bytes it took last.
		let held = (self.data_type & 63) as u64;
		Some((self.fed_from + self.taken) * 8 - held)
	}

	fn message(&self) -> String {
		if self.strm.msg.is_null() {
			return "unknown error".into();
		}
		unsafe { CStr::from_ptr(self.strm.msg) }
			.to_string_lossy()
			.into_owned()
	}
}

impl Drop for Inflate {
	fn drop(&mut self) {
		unsafe {
			z::inflateEnd(&mut *self.strm);
		}
	}
}

/// Where a gzip stream can be decoded from again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GzPoint {
	/// In bits from the start of the archive.
	pub bit: u64,
	/// `bit` is where a member's header begins, so nothing from before is
	/// needed. Otherwise it is a deflate block boundary inside a member.
	pub member_start: bool,
	/// CRC-32 and length of the member's output before the point, which its
	/// trailer is checked against.
	pub crc: u32,
	pub len: u64,
	/// The member's output just before the point, up to [`WINDOW`] bytes.
	pub window: Vec<u8>,
}

impl GzPoint {
	pub fn start() -> Self {
		Self {
			bit: 0,
			member_start: true,
			crc: 0,
			len: 0,
			window: Vec::new(),
		}
	}
}

/// A gzip stream of one or more members (RFC 1952), decoded from the front
/// or from a [`GzPoint`]. Each member's CRC-32 and length are checked against
/// its trailer as it ends; `read` returns 0 only once every member is
/// verified.
pub struct Gzip {
	z: Inflate,
	/// Inside a member's deflate data, rather than before a header.
	in_member: bool,
	crc: crc32fast::Hasher,
	len: u64,
	done: bool,
}

impl Gzip {
	/// Decodes the gzip stream that fills the archive up to `end`, from `at`.
	pub fn new(reader: Reader, end: u64, at: &GzPoint) -> Result<Self> {
		Self::with_input(reader, end, at, INPUT_BUF)
	}

	fn with_input(reader: Reader, end: u64, at: &GzPoint, input: usize) -> Result<Self> {
		if at.bit / 8 > end || (at.member_start && !at.bit.is_multiple_of(8)) {
			bail!("the journal's resume point lies outside the compressed data");
		}
		let window: &[u8] = if at.member_start { &[] } else { &at.window };
		Ok(Self {
			z: Inflate::new(reader, at.bit, end, window, input)?,
			in_member: !at.member_start,
			crc: crc32fast::Hasher::new_with_initial(at.crc),
			len: at.len,
			done: false,
		})
	}

	/// Decodes into `buf`. Returns 0 only at the end of the stream.
	pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
		if buf.is_empty() {
			return Ok(0);
		}
		loop {
			if self.done {
				return Ok(0);
			}
			if !self.in_member {
				if !self.header()? {
					self.done = true;
					return Ok(0);
				}
				self.in_member = true;
				self.crc = crc32fast::Hasher::new();
				self.len = 0;
			}
			let n = self.z.read(buf)?;
			self.crc.update(&buf[..n]);
			self.len += n as u64;
			if self.z.done {
				self.z.give_back_unused();
				self.trailer()?;
				self.z.restart()?;
				self.in_member = false;
			}
			if n > 0 {
				return Ok(n);
			}
		}
	}

	/// Where decoding could restart, in bits, if it is stopped right after
	/// the output handed out so far, and whether that is a member's start.
	/// Cheap; [`restart_point`](Self::restart_point) adds the window.
	pub fn restart_bit(&self) -> Option<(u64, bool)> {
		if self.done {
			None
		} else if !self.in_member {
			Some((self.z.pos() * 8, true))
		} else {
			self.z.restart_point().map(|bit| (bit, false))
		}
	}

	pub fn restart_point(&self) -> Result<Option<GzPoint>> {
		let Some((bit, member_start)) = self.restart_bit() else {
			return Ok(None);
		};
		if member_start {
			return Ok(Some(GzPoint {
				bit,
				..GzPoint::start()
			}));
		}
		Ok(Some(GzPoint {
			bit,
			member_start,
			crc: self.crc.clone().finalize(),
			len: self.len,
			window: self.z.window()?,
		}))
	}

	fn byte(&mut self) -> Result<u8> {
		self
			.z
			.raw_byte()?
			.ok_or_else(|| anyhow!("the compressed data ends early"))
	}

	/// Parses a member header. Returns false at the end of the stream: the
	/// end of the archive, or zeros up to it, which some tools pad with.
	fn header(&mut self) -> Result<bool> {
		let at = self.z.pos();
		let Some(first) = self.z.raw_byte()? else {
			return Ok(false);
		};
		if first == 0 {
			while let Some(b) = self.z.raw_byte()? {
				if b != 0 {
					bail!("unexpected data follows the compressed data at byte {at}");
				}
			}
			return Ok(false);
		}
		let unexpected = || anyhow!("unexpected data follows the compressed data at byte {at}");
		if first != 0x1F {
			return Err(unexpected());
		}
		// Only the header's CRC needs its bytes, so they are hashed as they
		// come instead of kept.
		let mut head = crc32fast::Hasher::new();
		head.update(&[first]);
		// The second magic byte, then the method, which is always deflate.
		for want in [0x8B, 8] {
			match self.z.raw_byte()? {
				Some(b) if b == want => head.update(&[b]),
				_ => return Err(unexpected()),
			}
		}
		let mut fixed = [0u8; 7];
		for b in &mut fixed {
			*b = self.byte()?;
		}
		head.update(&fixed);
		let flags = fixed[0];
		if flags & 0xE0 != 0 {
			bail!("the gzip member at byte {at} uses header flags that are not defined");
		}
		if flags & 4 != 0 {
			let (a, b) = (self.byte()?, self.byte()?);
			head.update(&[a, b]);
			for _ in 0..u16::from_le_bytes([a, b]) {
				let b = self.byte()?;
				head.update(&[b]);
			}
		}
		// The file name, then the comment, each ending in a zero byte. Real
		// ones are short; a longer one is refused rather than read to the
		// end of the archive.
		for flag in [8, 16] {
			if flags & flag != 0 {
				let mut len = 0;
				loop {
					let b = self.byte()?;
					head.update(&[b]);
					if b == 0 {
						break;
					}
					len += 1;
					if len > MAX_GZIP_NAME {
						bail!(
							"the gzip member at byte {at} has a file name or comment longer \
                             than 64 KB, which is not supported"
						);
					}
				}
			}
		}
		if flags & 2 != 0 {
			let check = u16::from_le_bytes([self.byte()?, self.byte()?]);
			if check != head.finalize() as u16 {
				bail!("the gzip member at byte {at} has a damaged header (CRC mismatch)");
			}
		}
		Ok(true)
	}

	fn trailer(&mut self) -> Result<()> {
		let mut t = [0u8; 8];
		for b in &mut t {
			*b = self.byte()?;
		}
		if u32::from_le_bytes([t[0], t[1], t[2], t[3]]) != self.crc.clone().finalize() {
			bail!("the decompressed data is damaged (CRC mismatch)");
		}
		// ISIZE is the length modulo 2^32.
		if u32::from_le_bytes([t[4], t[5], t[6], t[7]]) != self.len as u32 {
			bail!("the decompressed data is damaged (length mismatch)");
		}
		Ok(())
	}
}
