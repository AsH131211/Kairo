//! LZMA2 chunk headers, followed without decoding anything.
//!
//! An LZMA2 stream is a list of chunks and a zero byte. Every chunk's header
//! gives its packed and unpacked length, so the list can be followed without
//! decoding. A chunk that resets the dictionary borrows nothing from the
//! output before it: a fresh decoder started there gives the bytes one that
//! came from the stream's start would give. Those chunks are the only places
//! inside a 7z solid block where decoding can restart with nothing saved,
//! and [`map`] finds them. It only reads.
//!
//! The headers lie a chunk apart, 64 KiB of packed data at most, so reaching
//! them all means reading about as much as the stream holds, whichever way
//! it is read. [`map`] reads the stream once, front to back, and a
//! [`Budget`] can end the walk early; the [`Map`] then says how far it got.
//!
//! The bytes come from an archive nobody vouches for. Sizes are added with
//! checks, the [`Budget`] caps how many headers are followed, and the points
//! kept in memory are capped as well.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

/// The most chunk headers one [`Budget`] covers. A chunk holds at most 2 MiB
/// of output and 64 KiB packed, so this covers at most 256 GiB of packed
/// data; 7-Zip 26.05 wrote a chunk per 48 KB of data that does not compress,
/// about 200 GB in all. A stream of the smallest chunks the format allows
/// reaches it in 16 MiB, which is what it is for.
pub const MAX_CHUNKS: u64 = 1 << 22;

/// The most restart points kept for one stream: 16 MiB of them. Left to
/// choose the spacing, 7-Zip 26.05 put them 1 MiB of output apart at its
/// lowest level and 128 MiB apart at its default.
pub const MAX_POINTS: usize = 1 << 20;

/// How much work a walk may do: how many more chunk headers may be read,
/// and a question asked before every read of the archive that ends the walk
/// when the answer is yes. One budget is shared by every stream of an
/// archive, so many blocks cannot multiply the work.
pub struct Budget<'a> {
	chunks: u64,
	stop: &'a dyn Fn() -> bool,
}

impl Default for Budget<'_> {
	fn default() -> Self {
		Self::of(MAX_CHUNKS)
	}
}

impl<'a> Budget<'a> {
	pub fn of(chunks: u64) -> Self {
		Self {
			chunks,
			stop: &|| false,
		}
	}

	/// Ends the walk once `stop` answers yes: a time limit, or a caller that
	/// no longer wants the answer. It is asked before each read, of
	/// [`WINDOW`] bytes at most, and a read under way is not interrupted.
	pub fn until(self, stop: &'a dyn Fn() -> bool) -> Self {
		Self { stop, ..self }
	}

	fn take(&mut self) -> bool {
		match self.chunks.checked_sub(1) {
			Some(left) => {
				self.chunks = left;
				true
			}
			None => false,
		}
	}
}

/// A chunk that resets the dictionary, other than the one a stream starts
/// with. Both offsets count from the stream's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
	/// Where the chunk's control byte lies in the packed stream.
	pub packed: u64,
	/// Where its output begins in the stream's output.
	pub output: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Map {
	/// In stream order. Empty when the only dictionary reset is the one at
	/// the start, which every stream has.
	pub points: Vec<Point>,
	pub chunks: u64,
	pub packed_len: u64,
	pub output_len: u64,
	/// The output of the chunks that were followed, counted from the
	/// stream's start: `output_len` for a complete map.
	pub output_seen: u64,
	/// Whether the walk reached the stream's end. If the [`Budget`] ended
	/// it before that, `points` and `chunks` cover `output_seen` bytes of
	/// output and nothing is known about the rest, not even that it is a
	/// valid stream.
	pub complete: bool,
}

impl Map {
	/// The longest stretch of output that must be decoded in one go: between
	/// two neighbouring points, before the earliest one, or after the last
	/// one. For a map that is not complete this covers only what was seen,
	/// so the stream's longest stretch is this or longer.
	pub fn widest(&self) -> u64 {
		let mut from = 0;
		let mut widest = 0;
		for end in self
			.points
			.iter()
			.map(|p| p.output)
			.chain([self.output_seen])
		{
			widest = widest.max(end.saturating_sub(from));
			from = end;
		}
		widest
	}
}

#[derive(Debug)]
pub enum Error {
	/// The archive could not be read.
	Read(io::Error),
	/// The bytes are not an LZMA2 stream of the length and output given.
	Invalid(&'static str),
	/// More chunks or restart points than are followed.
	TooLong,
}

impl fmt::Display for Error {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Error::Read(e) => write!(f, "reading the LZMA2 chunk headers: {e}"),
			Error::Invalid(what) => write!(f, "the LZMA2 data is not valid: {what}"),
			Error::TooLong => f.write_str("the LZMA2 data has more chunks than are followed"),
		}
	}
}

impl std::error::Error for Error {}

/// The dictionary size a 7z LZMA2 coder's property byte names, as the xz
/// format defines it: one bit of mantissa, five of exponent.
pub fn dict_size(props: u8) -> Option<u32> {
	match u32::from(props) {
		40 => Some(u32::MAX),
		bits @ 0..40 => Some((2 | (bits & 1)) << (bits / 2 + 11)),
		_ => None,
	}
}

/// Whether a chunk's LZMA properties byte (`lc`, `lp`, `pb`) is one an LZMA2
/// decoder accepts: `lc + lp` may not exceed 4.
fn props_valid(props: u8) -> bool {
	if props > (4 * 5 + 4) * 9 + 8 {
		return false;
	}
	let rest = props % (9 * 5);
	rest / 9 + rest % 9 <= 4
}

/// The longest chunk header: control, two sizes, properties.
const HEADER: usize = 6;

/// How much is read at once. The stream is read whole, in order, in pieces
/// of this size, and the headers are picked out of them. Reading only the
/// headers, with a seek to each, was measured to take about 10 times as long
/// on a block that is not in the page cache (docs/formats.md): every header
/// is then a read of its own from the disk, a chunk after the last. It is
/// also the most that is read between two questions to the [`Budget`].
pub const WINDOW: usize = 256 * 1024;

/// The stream's bytes around the last header read. It only moves forward.
struct Window {
	buf: Vec<u8>,
	/// Offset in the stream of `buf[0]`.
	at: u64,
	have: usize,
}

impl Window {
	/// Reads on until the `want` bytes at `pos` are held, and says whether
	/// they are: `false` when the budget ended the walk before a read. The
	/// caller has checked that the bytes lie inside the stream, which is
	/// `len` bytes from `start` in `reader`, and never asks for a `pos`
	/// before one it asked for earlier.
	fn reach<R: Read + Seek>(
		&mut self,
		reader: &mut R,
		(start, len): (u64, u64),
		(pos, want): (u64, usize),
		budget: &Budget,
	) -> Result<bool, Error> {
		loop {
			let end = self.at + self.have as u64;
			if pos.saturating_add(want as u64) <= end {
				return Ok(true);
			}
			if (budget.stop)() {
				return Ok(false);
			}
			// A header that lies across the end of what is held keeps its
			// bytes; anything else held is chunk data and is dropped.
			let keep = end.saturating_sub(pos).min(self.have as u64) as usize;
			self.buf.copy_within(self.have - keep..self.have, 0);
			self.at = end - keep as u64;
			self.have = keep;
			let fill = (len - end).min((WINDOW - keep) as u64) as usize + keep;
			let from = start
				.checked_add(end)
				.ok_or(Error::Invalid("it lies past the end of any file"))?;
			reader.seek(SeekFrom::Start(from)).map_err(Error::Read)?;
			while self.have < fill {
				match reader.read(&mut self.buf[self.have..fill]) {
					Ok(0) => break,
					Ok(n) => self.have += n,
					Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
					Err(e) => return Err(Error::Read(e)),
				}
			}
			if self.have == keep {
				return Err(Error::Invalid("the archive ends before it does"));
			}
		}
	}

	/// The `want` bytes at `pos`, which [`reach`](Self::reach) said are held.
	fn bytes(&self, pos: u64, want: usize) -> &[u8] {
		let skip = (pos - self.at) as usize;
		&self.buf[skip..skip + want]
	}
}

/// Follows the chunk headers of the LZMA2 stream that is `len` bytes at
/// `start` in `reader`, and returns where decoding can restart.
///
/// The stream is accepted only if a decoder could accept it too: it starts
/// with a dictionary reset, every reset is followed by new properties before
/// LZMA data, every chunk lies inside the stream, the end marker is its last
/// byte, and the chunks' output adds up to exactly `output`.
///
/// If the budget ends the walk before the stream's end, the map covers the
/// chunks followed until then and says so ([`Map::complete`]). Running out
/// of chunk headers or points is [`Error::TooLong`] and gives no map.
pub fn map<R: Read + Seek>(
	reader: &mut R,
	start: u64,
	len: u64,
	output: u64,
	budget: &mut Budget,
) -> Result<Map, Error> {
	// What the next chunk must reset, as 7-Zip's and xz's decoders track it.
	#[derive(PartialEq)]
	enum Need {
		Dictionary,
		Properties,
		Nothing,
	}

	let mut window = Window {
		buf: vec![0; WINDOW.min(usize::try_from(len).unwrap_or(WINDOW))],
		at: 0,
		have: 0,
	};
	let mut points = Vec::new();
	let mut need = Need::Dictionary;
	let (mut pos, mut out, mut chunks) = (0u64, 0u64, 0u64);
	loop {
		if !budget.take() {
			return Err(Error::TooLong);
		}
		let left = len
			.checked_sub(pos)
			.filter(|left| *left > 0)
			.ok_or(Error::Invalid("it has no end marker"))?;
		let want = left.min(HEADER as u64) as usize;
		if !window.reach(reader, (start, len), (pos, want), budget)? {
			return Ok(Map {
				points,
				chunks,
				packed_len: len,
				output_len: output,
				output_seen: out,
				complete: false,
			});
		}
		let mut header = [0u8; HEADER];
		header[..want].copy_from_slice(window.bytes(pos, want));
		let control = header[0];
		if control == 0x00 {
			if left != 1 {
				return Err(Error::Invalid("it goes on after its end marker"));
			}
			break;
		}
		let size = |at: usize| (u64::from(header[at]) << 8) + u64::from(header[at + 1]) + 1;
		let resets_dictionary = control == 0x01 || control >= 0xE0;
		let (header_len, unpacked, packed) = match control {
			0x01 | 0x02 => {
				if control == 0x01 {
					need = Need::Properties;
				} else if need == Need::Dictionary {
					return Err(Error::Invalid("it does not start with a dictionary reset"));
				}
				(3, size(1), size(1))
			}
			0x80.. => {
				if !resets_dictionary && need == Need::Dictionary {
					return Err(Error::Invalid("it does not start with a dictionary reset"));
				}
				let header_len = if control >= 0xC0 {
					if want == HEADER && !props_valid(header[5]) {
						return Err(Error::Invalid("a chunk has properties LZMA does not allow"));
					}
					6
				} else if need != Need::Nothing {
					return Err(Error::Invalid(
						"a chunk after a dictionary reset has no properties",
					));
				} else {
					5
				};
				need = Need::Nothing;
				let unpacked = (u64::from(control & 0x1F) << 16) + size(1);
				(header_len, unpacked, size(3))
			}
			_ => return Err(Error::Invalid("a chunk has a reserved control byte")),
		};
		// Strictly inside: the end marker still has to follow.
		let next = pos
			.checked_add(header_len)
			.and_then(|at| at.checked_add(packed))
			.filter(|next| *next < len)
			.ok_or(Error::Invalid("a chunk runs past its end"))?;
		if resets_dictionary && pos != 0 {
			if points.len() == MAX_POINTS {
				return Err(Error::TooLong);
			}
			points.push(Point {
				packed: pos,
				output: out,
			});
		}
		out = out
			.checked_add(unpacked)
			.filter(|out| *out <= output)
			.ok_or(Error::Invalid("it decodes to more than the block declares"))?;
		pos = next;
		chunks += 1;
	}
	if out != output {
		return Err(Error::Invalid("it decodes to less than the block declares"));
	}
	Ok(Map {
		points,
		chunks,
		packed_len: len,
		output_len: output,
		output_seen: out,
		complete: true,
	})
}
