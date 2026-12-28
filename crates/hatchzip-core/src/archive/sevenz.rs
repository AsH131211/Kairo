//! 7z keeps its header at the end, like ZIP, and stores its packed data as
//! blocks in order. A solid block is decoded from its start, so the unit is
//! the whole block, and it is freed once all its files are out.
//!
//! An LZMA2 block may hold chunks that reset the dictionary, where decoding
//! can start afresh. A large block that is LZMA2 and nothing else and has
//! such chunks can be extracted as a stream ([`Format::solid_unit`]): front
//! to back, by our own decoder in `sevenz_walk`, while the engine frees its
//! bytes behind the last chunk a crash could restart at. Every other block
//! is decoded whole by sevenz-rust2, and freed once all its files are out.

use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use sevenz_rust2::{
	Archive, ArchiveEntry, ArchiveWriter, Block, BlockDecoder, Password, SIGNATURE_HEADER_SIZE,
};

use super::lzma2;
use super::sevenz_walk;
use super::storage::{Reader, Storage, Tail};
use super::targz::Profile;
use super::{
	BlockRestarts, Format, Item, Kind, Opened, PasswordNeeded, Proof, Restarts, Sink, SolidStream,
	SolidWalker, Unit, Unmapped, Unsupported, Worker, WrongChecksum, WrongPassword, is_symlink_mode,
	safe_path,
};
use crate::fsutil;
use crate::journal::Resume;

/// Files with no data (directories, empty files) live only in the header.
/// They get a unit of their own that starts where the header does, so it's
/// done first and truncating it frees nothing that's still needed.
const NO_DATA: usize = usize::MAX;

const AES: &[u8] = &[0x06, 0xF1, 0x07, 0x01];
const BCJ2: &[u8] = &[0x03, 0x03, 0x01, 0x1B];

struct SevenZ {
	storage: Arc<Storage>,
	archive: Archive,
	password: Password,
	checks: Checks,
	/// By block: its files, as the header numbers them.
	spans: Vec<Range<usize>>,
	/// The point a resumed run continues the block it names from.
	resume: Option<Resume>,
	/// By block: the stream it can be extracted as, worked out the first
	/// time the engine asks, since that reads the block's packed data.
	streams: Vec<OnceLock<Option<BlockStream>>>,
}

/// A block that is LZMA2 and nothing else, with restart points, extracted
/// front to back: see [`Format::solid_unit`].
struct BlockStream {
	storage: Arc<Storage>,
	block: sevenz_walk::Block,
	profile: Profile,
	/// What the last walk that reached the end read between restart
	/// points: the engine's checking walk, which the extracting walk from
	/// the same place is then held to.
	sums: Arc<Mutex<Option<sevenz_walk::Sums>>>,
}

impl SolidStream for BlockStream {
	fn profile(&self) -> &Profile {
		&self.profile
	}

	fn walk(&self, from: Option<&Resume>) -> Result<Box<dyn SolidWalker>> {
		// The packed data lies before the saved tail, as for the workers.
		let reader = self.storage.reader(None);
		let began = from.map_or(self.block.start, |r| r.bit / 8);
		// The engine walks the block once to check it, then again to
		// extract it. The first leaves what it read; the second, from the
		// same place, takes that and must read the same.
		let checked = self
			.sums
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.take()
			.filter(|s| s.from == began);
		let walker = sevenz_walk::Walker::new(reader, self.block.clone(), from)?;
		Ok(Box::new(match checked {
			Some(sums) => walker.expecting(sums.ranges),
			None => walker.recording(self.sums.clone()),
		}))
	}

	/// Nothing decoded the block when it was opened: the profile is worked
	/// out from its header and chunk map.
	fn verified(&self) -> bool {
		false
	}
}

/// The CRC-32 checks HatchZip makes itself, taken out of `archive` so that
/// sevenz-rust2 does not make them: see [`take_over_checks`].
struct Checks {
	/// By file, as the header numbers them: the CRC-32 the archive records.
	crcs: Vec<Option<u64>>,
	/// By block: what a failure to decode it proves, if its checks are here.
	proofs: Vec<Option<Proof>>,
}

/// Parses the archive. `point` is where a resumed run left a block it was
/// extracting as a stream; it is checked against the header before anything
/// is touched, and the files of that block before it are left out of the
/// block's unit, since the point claims them.
pub fn open(
	storage: &Arc<Storage>,
	tail: Option<Arc<Tail>>,
	password: Option<&str>,
	point: Option<&Resume>,
) -> Result<Opened> {
	use sevenz_rust2::Error;

	let resuming = tail.as_ref().map(|t| t.start);
	let mut reader = storage.reader(tail);
	let password = password.map_or_else(Password::empty, Password::new);
	let archive = Archive::read(&mut reader, &password).map_err(|e| match e {
		Error::PasswordRequired => anyhow::Error::new(PasswordNeeded),
		Error::BadSignature(_) | Error::UnsupportedVersion { .. } => {
			anyhow!("not a readable 7z archive: {e}")
		}
		// sevenz-rust2 0.24.2 refuses a block with no packed stream while
		// reading the header; 0.24.1 let it through to our own checks. Both
		// are the same damage, so they read the same.
		Error::Other(m)
			if m == "Block has no packed streams"
				|| m == "no packed streams, can't read encoded header" =>
		{
			inconsistent()
		}
		// An encrypted header that won't parse is almost always the wrong
		// password; damage can't be told apart from it.
		_ if !password.is_empty() => anyhow::Error::new(WrongPassword),
		e => anyhow!("not a readable 7z archive: {e}"),
	})?;

	if archive.files.iter().any(|f| f.is_anti_item()) {
		bail!("this 7z archive contains deletion records (anti-items), which are not supported");
	}

	// Decoding finds an unknown method only when its block is reached, after
	// the blocks behind it were committed and their bytes freed. Refuse it
	// here instead, while the archive is still whole.
	refuse_unsupported_methods(&archive, resuming.is_none())?;

	let (starts, data_end) = block_starts(&archive)?;
	if resuming.is_none() {
		check_layout(&archive, &mut reader, data_end)?;
		storage.refuse_parts_past(archive_end(&mut reader)?)?;
	}
	let tail_start = resuming.unwrap_or(data_end);

	let mut covered = vec![false; archive.files.len()];
	let mut units = Vec::with_capacity(archive.blocks.len() + 1);
	let mut spans = Vec::with_capacity(archive.blocks.len());
	for (block, &start) in starts.iter().enumerate() {
		// Exactly the slice the decoder will walk, so items line up with
		// what it hands back.
		let first = archive.stream_map.block_first_file_index[block];
		let count = BlockDecoder::new(1, block, &archive, &password, &mut reader).entry_count();
		spans.push(first..first + count);
		let files = archive
			.files
			.get(first..first + count)
			.ok_or_else(inconsistent)?;
		let end = starts.get(block + 1).copied().unwrap_or(data_end);
		if start == end {
			// No packed bytes, so the block starts where the next one does,
			// and committing it would truncate that block's data. All it can
			// hold is empty files, which are made like those of no block.
			if files.iter().any(|f| f.size() > 0) {
				return Err(inconsistent());
			}
			continue;
		}
		covered[first..first + count].fill(true);
		let items = files.iter().map(item).collect::<Result<_>>()?;
		let encrypted = archive.blocks[block]
			.coders
			.iter()
			.any(|c| c.encoder_method_id() == AES);
		units.push(Unit {
			start,
			key: block,
			items,
			encrypted,
		});
	}
	let empty: Vec<Item> = archive
		.files
		.iter()
		.zip(&covered)
		.filter(|(_, covered)| !**covered)
		.map(|(f, _)| item(f))
		.collect::<Result<_>>()?;
	if !empty.is_empty() {
		units.push(Unit {
			start: tail_start,
			key: NO_DATA,
			items: empty,
			encrypted: false,
		});
	}

	if let Some(r) = point {
		trim_resumed(&archive, &mut reader, &mut units, r)?;
	}

	let mut archive = archive;
	let checks = take_over_checks(&mut archive, &spans);
	let streams = archive.blocks.iter().map(|_| OnceLock::new()).collect();
	Ok(Opened {
		name: "7z",
		format: Box::new(SevenZ {
			storage: storage.clone(),
			archive,
			password,
			checks,
			spans,
			resume: point.cloned(),
			streams,
		}),
		units,
		tail_start,
	})
}

/// Checks a resume point against the block it names, before anything is
/// touched, and leaves the files it claims out of that block's unit. Only
/// what the header and one archive byte can tell is checked here: the block
/// is LZMA2 alone, the point lies in its packed data on a chunk that resets
/// the dictionary, and it falls in or between its files as the header lays
/// them out. That the chunks from there reach the block's end is checked
/// when the block's stream is made, which a resumed run asks for first.
fn trim_resumed(
	archive: &Archive,
	reader: &mut Reader,
	units: &mut [Unit],
	r: &Resume,
) -> Result<()> {
	let refuse = || anyhow!("the journal's resume point does not match the 7z archive");
	sevenz_walk::point_of(r)?;
	let unit = units
		.iter_mut()
		.find(|u| u.start == r.unit && u.key != NO_DATA)
		.ok_or_else(refuse)?;
	let s = lzma2_stream(archive, unit.key).map_err(|_| refuse())?;
	let byte = r.bit / 8;
	if !r.bit.is_multiple_of(8) || byte < s.start || byte - s.start >= s.len {
		return Err(refuse());
	}
	let mut control = [0u8];
	reader
		.seek(SeekFrom::Start(byte))
		.and_then(|_| reader.read_exact(&mut control))
		.context("reading the 7z archive")?;
	if !(control[0] == 0x01 || control[0] >= 0xE0) {
		return Err(refuse());
	}
	let done = sevenz_walk::first_left(&unit.items, r)?;
	unit.items.drain(..done);
	Ok(())
}

/// Whether a block in these methods fails to decode, once its decoder is
/// built, only when its data is damaged, and what such a failure looks
/// like ([`super::read_fault`]). Zstandard, Brotli and LZ4 can refuse valid
/// data while reading it, such as a window larger than the decoder allows,
/// and an encrypted block fails the same way with a wrong password, so
/// those are never taken for damaged. The decoders that are vouched for
/// can still run out of memory while reading, which they report as
/// something else than damaged data, except the bzip2 crate, which then
/// says its input ended early: a bzip2 block that ends early proves nothing.
fn vouched(block: &Block) -> Option<Proof> {
	use sevenz_rust2::EncoderMethod as Method;
	let filters = [
		Method::ID_DELTA,
		Method::ID_BCJ_X86,
		Method::ID_BCJ_PPC,
		Method::ID_BCJ_IA64,
		Method::ID_BCJ_ARM,
		Method::ID_BCJ_ARM64,
		Method::ID_BCJ_ARM_THUMB,
		Method::ID_BCJ_SPARC,
		Method::ID_BCJ_RISCV,
		Method::ID_BCJ2,
	];
	let codecs = [
		Method::ID_COPY,
		Method::ID_LZMA,
		Method::ID_LZMA2,
		Method::ID_BZIP2,
		Method::ID_DEFLATE,
		Method::ID_PPMD,
	];
	let ids = || block.coders.iter().map(|c| c.encoder_method_id());
	ids()
		.all(|id| filters.contains(&id) || codecs.contains(&id))
		.then(|| Proof {
			end: !ids().any(|id| id == Method::ID_BZIP2),
		})
}

/// Takes the CRC-32 checks of every block [`vouched`] for out of `archive`,
/// for [`Checked`] to make. sevenz-rust2's own check answers a mismatch in
/// place of the entry's last read, which loses the bytes of that read, and
/// fails every read after it, so one file with a wrong checksum would end
/// its whole block. A solid block whose decoder never faulted still decodes
/// after such a file, and each file after it has a checksum of its own to
/// be judged by.
///
/// A block is taken over only if every file with data in it has a checksum:
/// then its files' checks cover all of its output, and the block's own,
/// which sevenz-rust2 would report inside its last file, adds nothing. Any
/// other block of several files is left to sevenz-rust2 and never taken for
/// damaged. A block of one file stays with sevenz-rust2 as well, which
/// checks it as a whole however the archive records the checksum: that
/// check hands out every byte before it reports, and nothing follows the
/// file. `spans` gives the files of each block.
fn take_over_checks(archive: &mut Archive, spans: &[std::ops::Range<usize>]) -> Checks {
	let mut crcs = vec![None; archive.files.len()];
	let mut proofs = vec![None; archive.blocks.len()];
	for (block, span) in spans.iter().enumerate() {
		let Some(proof) = vouched(&archive.blocks[block]) else {
			continue;
		};
		let Some(files) = archive.files.get_mut(span.clone()) else {
			continue;
		};
		if files.iter().filter(|f| f.has_stream).count() == 1 {
			proofs[block] = Some(proof);
			continue;
		}
		if !files.iter().all(|f| f.has_crc || !f.has_stream) {
			continue;
		}
		for (file, crc) in files.iter_mut().zip(&mut crcs[span.clone()]) {
			if file.has_stream {
				*crc = Some(file.crc);
				file.has_crc = false;
			}
		}
		archive.blocks[block].has_crc = false;
		proofs[block] = Some(proof);
	}
	Checks { crcs, proofs }
}

/// An entry's data as the block's decoder hands it out, with its CRC-32
/// taken on the way. A mismatch is reported once every byte has been
/// handed on, as the error of the read that would have said the data is
/// over, and leaves the decoder under it as it is.
///
/// The check is settled as soon as the entry's last byte is out, and the
/// decoder is never asked for more. sevenz-rust2 reads one byte past the
/// last entry of a block to make sure nothing follows, which decodes the
/// end of the stream; a fault there belongs to no entry. It still fails
/// the block, after the entries are handed out, as an ordinary error.
struct Checked<'a> {
	data: &'a mut dyn Read,
	crc: crc32fast::Hasher,
	expected: u64,
	/// The bytes of the entry not handed out yet.
	left: u64,
	/// Whether the data ended, and then whether it matched.
	ended: Option<bool>,
	/// Whether the reader was told how the data ended.
	told: bool,
}

impl<'a> Checked<'a> {
	fn new(data: &'a mut dyn Read, expected: u64, size: u64) -> Self {
		Self {
			data,
			crc: crc32fast::Hasher::new(),
			expected,
			left: size,
			ended: None,
			told: false,
		}
	}

	/// Reads whatever the sink left unread, so the checksum is of the whole
	/// entry, and says whether it matched.
	fn finish(mut self) -> io::Result<()> {
		if self.told {
			// The sink read to the end and has dealt with what it was told.
			return Ok(());
		}
		let mut rest = [0u8; 8192];
		while self.read(&mut rest)? > 0 {}
		Ok(())
	}

	fn settle(&mut self) {
		self.ended = Some(u64::from(self.crc.clone().finalize()) == self.expected);
	}
}

impl Read for Checked<'_> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if buf.is_empty() {
			return Ok(0);
		}
		if self.ended.is_none() {
			let want = buf
				.len()
				.min(usize::try_from(self.left).unwrap_or(usize::MAX));
			let n = match want {
				0 => 0,
				_ => self.data.read(&mut buf[..want])?,
			};
			self.crc.update(&buf[..n]);
			self.left -= n as u64;
			if n == 0 || self.left == 0 {
				self.settle();
			}
			if n > 0 {
				return Ok(n);
			}
		}
		self.told = true;
		match self.ended {
			Some(true) => Ok(0),
			_ => Err(io::Error::new(io::ErrorKind::InvalidData, WrongChecksum)),
		}
	}
}

fn inconsistent() -> anyhow::Error {
	anyhow!("this 7z archive's header is inconsistent")
}

/// Refuses a coder this build cannot decode, naming it. `fresh` says the
/// archive has not been touched yet, which a resumed run cannot claim.
fn refuse_unsupported_methods(archive: &Archive, fresh: bool) -> Result<()> {
	for coder in archive.blocks.iter().flat_map(|block| &block.coders) {
		let id = coder.encoder_method_id();
		if coder_supported(id) {
			continue;
		}
		return Err(Unsupported(unsupported_method(id, fresh)).into());
	}
	Ok(())
}

fn unsupported_method(id: &[u8], fresh: bool) -> anyhow::Error {
	let what = match sevenz_rust2::EncoderMethod::by_id(id) {
		Some(method) => format!("the {} compression method", method.name()),
		None => format!(
			"a compression method this build does not know ({})",
			id.iter()
				.map(|b| format!("{b:02X}"))
				.collect::<Vec<_>>()
				.join(" ")
		),
	};
	// A resumed run already freed what it extracted, so only a fresh one can
	// say nothing was modified.
	let untouched = if fresh { " Nothing was modified" } else { "" };
	anyhow!("this 7z archive uses {what}, which this build does not decode.{untouched}")
}

/// The methods sevenz-rust2's decoder builds with the features this crate
/// turns on, kept in step with its `add_decoder` and `BlockDecoder`. Each
/// gated entry follows a `sevenz-*` feature in `Cargo.toml`.
fn coder_supported(id: &[u8]) -> bool {
	use sevenz_rust2::EncoderMethod as Method;
	if id == Method::ID_COPY
		|| id == Method::ID_LZMA
		|| id == Method::ID_LZMA2
		|| id == Method::ID_DELTA
		|| id == Method::ID_BCJ_X86
		|| id == Method::ID_BCJ_PPC
		|| id == Method::ID_BCJ_IA64
		|| id == Method::ID_BCJ_ARM
		|| id == Method::ID_BCJ_ARM64
		|| id == Method::ID_BCJ_ARM_THUMB
		|| id == Method::ID_BCJ_SPARC
		|| id == Method::ID_BCJ_RISCV
		|| id == Method::ID_BCJ2
	{
		return true;
	}
	#[cfg(feature = "sevenz-aes256")]
	if id == Method::ID_AES256_SHA256 {
		return true;
	}
	#[cfg(feature = "sevenz-bzip2")]
	if id == Method::ID_BZIP2 {
		return true;
	}
	#[cfg(feature = "sevenz-brotli")]
	if id == Method::ID_BROTLI {
		return true;
	}
	#[cfg(feature = "sevenz-deflate")]
	if id == Method::ID_DEFLATE {
		return true;
	}
	#[cfg(feature = "sevenz-lz4")]
	if id == Method::ID_LZ4 {
		return true;
	}
	#[cfg(feature = "sevenz-ppmd")]
	if id == Method::ID_PPMD {
		return true;
	}
	#[cfg(feature = "sevenz-zstd")]
	if id == Method::ID_ZSTD {
		return true;
	}
	false
}

/// Where each block's packed data begins, and where the packed data of the
/// last one ends. A block's data runs up to the start of the next.
fn block_starts(archive: &Archive) -> Result<(Vec<u64>, u64)> {
	let packed = SIGNATURE_HEADER_SIZE
		.checked_add(archive.pack_pos())
		.ok_or_else(inconsistent)?;
	let data_end = archive
		.pack_sizes()
		.iter()
		.try_fold(packed, |end, &size| end.checked_add(size))
		.ok_or_else(inconsistent)?;
	let offsets = archive.stream_map.pack_stream_offsets();
	let starts = archive
		.stream_map
		.block_first_pack_stream_index()
		.iter()
		.map(|&first| offsets.get(first).map(|o| packed + o))
		.collect::<Option<Vec<u64>>>()
		.filter(|s| s.len() == archive.blocks.len())
		.ok_or_else(inconsistent)?;
	Ok((starts, data_end))
}

/// Refuses layouts that extracting in place would break. A resumed run reads
/// the header again after blocks are truncated, so the header, and the
/// packed data of an encoded one, must lie in the tail saved before anything
/// is truncated. Packed streams that no block uses are refused as well: they
/// would go with the last block, and nothing checks what they hold.
fn check_layout(archive: &Archive, reader: &mut Reader, data_end: u64) -> Result<()> {
	let first_pack = archive.stream_map.block_first_pack_stream_index();
	let mut used = 0;
	for (block, &first) in archive.blocks.iter().zip(first_pack) {
		if first != used {
			return Err(inconsistent());
		}
		used += packed_streams(block);
	}
	if used > archive.pack_sizes().len() {
		return Err(inconsistent());
	}
	if used < archive.pack_sizes().len() {
		bail!(
			"this 7z archive holds packed data that no block uses, which cannot be extracted in \
             place safely. Nothing was modified"
		);
	}
	if header_starts(reader)?.into_iter().any(|at| at < data_end) {
		bail!(
			"the header of this 7z archive lies among its packed data instead of after it, so \
             extracting in place would destroy it before the extraction completes. Nothing was \
             modified"
		);
	}
	Ok(())
}

/// How many packed streams a block reads. sevenz-rust2 keeps the count to
/// itself, but every coder it decodes has one input and one output except
/// BCJ2, which has four inputs. All outputs but the last feed another coder.
fn packed_streams(block: &Block) -> usize {
	let inputs: usize = block
		.coders
		.iter()
		.map(|c| if c.encoder_method_id() == BCJ2 { 4 } else { 1 })
		.sum();
	inputs + 1 - block.coders.len()
}

/// The one packed stream of a block that is LZMA2 and nothing else.
#[derive(Debug)]
struct Lzma2Stream {
	/// Where it begins in the archive.
	start: u64,
	len: u64,
	/// What it decodes to, which for such a block is the block's files one
	/// after another.
	output: u64,
}

/// Where the LZMA2 data of `block` lies, if LZMA2 is all the block is, and
/// otherwise why its restart points are not looked for. A filter or AES
/// around LZMA2 leaves the chunk headers where they are (or encrypts them),
/// but what a restart then needs beyond the chunk is not worked out here.
fn lzma2_stream(archive: &Archive, block: usize) -> Result<Lzma2Stream, Unmapped> {
	use sevenz_rust2::EncoderMethod as Method;
	let coders = &archive.blocks.get(block).ok_or(Unmapped::Invalid)?.coders;
	let has = |id: &[u8]| coders.iter().any(|c| c.encoder_method_id() == id);
	if has(AES) {
		return Err(Unmapped::Encrypted);
	}
	if has(BCJ2) {
		return Err(Unmapped::Bcj2);
	}
	let filter = |id: &[u8]| {
		[
			Method::ID_DELTA,
			Method::ID_BCJ_X86,
			Method::ID_BCJ_PPC,
			Method::ID_BCJ_IA64,
			Method::ID_BCJ_ARM,
			Method::ID_BCJ_ARM64,
			Method::ID_BCJ_ARM_THUMB,
			Method::ID_BCJ_SPARC,
			Method::ID_BCJ_RISCV,
		]
		.contains(&id)
	};
	let lzma2_or_filter = |c: &sevenz_rust2::Coder| {
		let id = c.encoder_method_id();
		id == Method::ID_LZMA2 || filter(id)
	};
	let coder = match coders.as_slice() {
		[coder] if coder.encoder_method_id() == Method::ID_LZMA2 => coder,
		_ if has(Method::ID_LZMA) => return Err(Unmapped::Lzma),
		_ if has(Method::ID_LZMA2) && coders.iter().all(lzma2_or_filter) => {
			return Err(Unmapped::Filter);
		}
		_ => return Err(Unmapped::OtherMethod),
	};
	// A dictionary size the format does not define: no decoder takes it.
	coder
		.properties()
		.first()
		.and_then(|&props| lzma2::dict_size(props))
		.ok_or(Unmapped::Invalid)?;
	let index = *archive
		.stream_map
		.block_first_pack_stream_index()
		.get(block)
		.ok_or(Unmapped::Invalid)?;
	let offset = archive.stream_map.pack_stream_offsets().get(index);
	let start = offset
		.and_then(|o| o.checked_add(archive.pack_pos()))
		.and_then(|o| o.checked_add(SIGNATURE_HEADER_SIZE))
		.ok_or(Unmapped::Invalid)?;
	let len = *archive.pack_sizes().get(index).ok_or(Unmapped::Invalid)?;
	Ok(Lzma2Stream {
		start,
		len,
		output: archive.blocks[block].get_unpack_size_at_index(0),
	})
}

/// A block's coders by name, in the order 7-Zip lists them: the reverse of
/// the order the header stores them in.
fn method_names(block: &Block) -> String {
	let names: Vec<String> = block
		.coders
		.iter()
		.rev()
		.map(|c| {
			let id = c.encoder_method_id();
			match sevenz_rust2::EncoderMethod::by_id(id) {
				Some(method) => method.name().to_string(),
				None => id.iter().map(|b| format!("{b:02X}")).collect(),
			}
		})
		.collect();
	names.join(" ")
}

/// Where the header begins, and for an encoded header, where its packed
/// data begins, read from the start header the way sevenz-rust2 reads it.
fn header_starts(reader: &mut Reader) -> Result<Vec<u64>> {
	const ENCODED_HEADER: u8 = 0x17;
	const PACK_INFO: u8 = 0x06;
	let mut start = [0u8; SIGNATURE_HEADER_SIZE as usize];
	reader.seek(SeekFrom::Start(0))?;
	reader.read_exact(&mut start)?;
	if start[8..].iter().all(|&b| b == 0) {
		// sevenz-rust2 then searches the end of the file for anything that
		// parses as a header, which may well be inside a block.
		bail!(
			"the start header of this 7z archive is blank, as an interrupted write leaves it, so \
             it cannot be extracted in place safely. Nothing was modified"
		);
	}
	let offset = u64::from_le_bytes(start[12..20].try_into().expect("8 bytes"));
	let header = SIGNATURE_HEADER_SIZE
		.checked_add(offset)
		.ok_or_else(inconsistent)?;
	let mut found = vec![header];
	let mut kind = [0u8; 2];
	reader.seek(SeekFrom::Start(header))?;
	reader.read_exact(&mut kind)?;
	if kind == [ENCODED_HEADER, PACK_INFO] {
		let pos = number(reader)?;
		found.push(
			SIGNATURE_HEADER_SIZE
				.checked_add(pos)
				.ok_or_else(inconsistent)?,
		);
	}
	Ok(found)
}

/// Where the archive ends by its start header: its header is last, and the
/// start header says where that header is and how long. Anything after it
/// is not the archive's.
fn archive_end(reader: &mut Reader) -> Result<u64> {
	let mut start = [0u8; SIGNATURE_HEADER_SIZE as usize];
	reader.seek(SeekFrom::Start(0))?;
	reader.read_exact(&mut start)?;
	let offset = u64::from_le_bytes(start[12..20].try_into().expect("8 bytes"));
	let size = u64::from_le_bytes(start[20..28].try_into().expect("8 bytes"));
	SIGNATURE_HEADER_SIZE
		.checked_add(offset)
		.and_then(|at| at.checked_add(size))
		.ok_or_else(inconsistent)
}

/// A 7z variable-length number: the leading one bits of the first byte say
/// how many bytes follow, and its remaining bits are the highest.
fn number(r: &mut impl Read) -> io::Result<u64> {
	let mut b = [0u8; 1];
	r.read_exact(&mut b)?;
	let first = b[0];
	let mut value = 0;
	for i in 0..8 {
		let mask = 0x80u8 >> i;
		if first & mask == 0 {
			return Ok(value | (u64::from(first & (mask - 1)) << (8 * i)));
		}
		r.read_exact(&mut b)?;
		value |= u64::from(b[0]) << (8 * i);
	}
	Ok(value)
}

fn item(f: &ArchiveEntry) -> Result<Item> {
	let path = safe_path(f.name()).ok_or_else(|| {
		anyhow!(
			"'{}' would be written outside the destination folder; extraction refused",
			f.name()
		)
	})?;
	let mode = if f.has_windows_attributes {
		super::unix_mode_from_attributes(f.windows_attributes())
	} else {
		None
	};
	let kind = if f.is_directory() {
		Kind::Dir
	} else if is_symlink_mode(mode) {
		Kind::Symlink
	} else {
		Kind::File
	};
	// A FILETIME, as in a ZIP's NTFS field. sevenz-rust2's own conversion
	// panics on a time `SystemTime` can't hold, which on Windows is any
	// from 2^63 on.
	let mtime = f
		.has_last_modified_date
		.then(|| u64::from(f.last_modified_date()))
		.and_then(fsutil::from_filetime);
	Ok(Item {
		path,
		size: f.size(),
		kind,
		mode,
		mtime,
	})
}

impl Format for SevenZ {
	fn worker(&self, threads: u32) -> Result<Box<dyn Worker + '_>> {
		Ok(Box::new(SevenZWorker {
			fmt: self,
			reader: self.storage.reader(None),
			threads,
		}))
	}

	fn damage_proof(&self, unit: &Unit) -> Option<Proof> {
		*self.checks.proofs.get(unit.key)?
	}

	/// A block that is LZMA2 and nothing else, whose chunks reset the
	/// dictionary somewhere after its start, and that is large enough for
	/// the engine to stream at all. Which of those blocks a run streams is
	/// the engine's choice. The archive as a whole is not a stream
	/// ([`Format::solid`] stays `None`).
	fn solid_unit(&self, unit: &Unit) -> Option<&dyn SolidStream> {
		let cell = self.streams.get(unit.key)?;
		cell
			.get_or_init(|| self.block_stream(unit))
			.as_ref()
			.map(|s| s as &dyn SolidStream)
	}

	fn restarts(&self, unit: &Unit, budget: &mut lzma2::Budget) -> Option<BlockRestarts> {
		let block = self.archive.blocks.get(unit.key)?;
		let index = *self
			.archive
			.stream_map
			.block_first_pack_stream_index()
			.get(unit.key)?;
		let packed = self
			.archive
			.pack_sizes()
			.iter()
			.skip(index)
			.take(packed_streams(block))
			.fold(0u64, |sum, &size| sum.saturating_add(size));
		// A block a run is half way through may have lost its start, so it
		// is followed from where the run stopped, and that point counts as
		// one of its restart points.
		let mapped = lzma2_stream(&self.archive, unit.key).and_then(|s| {
			let at = self.resume_point(unit, &s).ok_or(Unmapped::Invalid)?;
			Ok((s, at))
		});
		// What is reported is what was followed: from the point on.
		let (packed, unpacked) = match &mapped {
			Ok((s, Some(at))) => (s.len - at.packed, s.output - at.output),
			_ => (packed, unit.size()),
		};
		let restarts = match mapped {
			Err(why) => Restarts::Unmapped(why),
			// The packed data lies before the saved tail, so a reader
			// without one reads it, as the workers do.
			Ok((s, at)) => match lzma2::map(
				&mut self.storage.reader(None),
				s.start + at.map_or(0, |p| p.packed),
				s.len - at.map_or(0, |p| p.packed),
				s.output - at.map_or(0, |p| p.output),
				budget,
			) {
				Ok(map) if map.complete => Restarts::Mapped {
					points: map.points.len() as u64 + u64::from(at.is_some()),
					widest: map.widest(),
				},
				Ok(map) => Restarts::Partial {
					points: map.points.len() as u64 + u64::from(at.is_some()),
					output: map.output_seen,
				},
				Err(lzma2::Error::TooLong) => Restarts::Unmapped(Unmapped::TooLong),
				Err(lzma2::Error::Invalid(_)) => Restarts::Unmapped(Unmapped::Invalid),
				Err(lzma2::Error::Read(_)) => Restarts::Unmapped(Unmapped::Unreadable),
			},
		};
		Some(BlockRestarts {
			packed,
			unpacked,
			method: method_names(block),
			restarts,
		})
	}
}

impl SevenZ {
	/// Where in `s`, the LZMA2 data of `unit`'s block, a resumed run stopped
	/// (`Some(None)` if it did not stop in this block), or `None` if the
	/// journal's point does not lie in it.
	fn resume_point(&self, unit: &Unit, s: &Lzma2Stream) -> Option<Option<lzma2::Point>> {
		let Some(r) = self.resume.as_ref().filter(|r| r.unit == unit.start) else {
			return Some(None);
		};
		let point = lzma2::Point {
			packed: (r.bit / 8).checked_sub(s.start)?,
			output: sevenz_walk::point_of(r).ok()?.tar_pos,
		};
		(point.packed < s.len && point.output < s.output).then_some(Some(point))
	}

	/// The stream `unit`'s block is, if it can be one: see
	/// [`Format::solid_unit`]. A resumed block is mapped from its resume
	/// point, since the bytes before it may be gone; the point itself is
	/// then where the map starts, and has to be a chunk that resets the
	/// dictionary and from which the chunks reach exactly the block's end.
	fn block_stream(&self, unit: &Unit) -> Option<BlockStream> {
		let resumed = self.resume.as_ref().filter(|r| r.unit == unit.start);
		if resumed.is_none() && unit.size() < crate::engine::stream_threshold() {
			return None;
		}
		let s = lzma2_stream(&self.archive, unit.key).ok()?;
		let dict = lzma2::dict_size(
			*self.archive.blocks[unit.key].coders[0]
				.properties()
				.first()?,
		)?;
		let from = self.resume_point(unit, &s)?;
		let at = from.unwrap_or(lzma2::Point {
			packed: 0,
			output: 0,
		});
		let map = lzma2::map(
			&mut self.storage.reader(None),
			s.start.checked_add(at.packed)?,
			s.len.checked_sub(at.packed)?,
			s.output.checked_sub(at.output)?,
			&mut lzma2::Budget::default(),
		)
		.ok()
		.filter(|m| m.complete)?;
		let mut points: Vec<lzma2::Point> = from.into_iter().collect();
		points.extend(map.points.iter().map(|p| lzma2::Point {
			packed: p.packed + at.packed,
			output: p.output + at.output,
		}));
		// Nothing to restart at: freeing it waits for its end either way.
		if points.is_empty() {
			return None;
		}
		let span = self.spans.get(unit.key)?.clone();
		let entries = self.archive.files.get(span.clone())?;
		// A block of one file records its checksum as the block's, and one
		// of several files that `take_over_checks` left alone keeps them on
		// its files. Either way, each file's is the walk's to check.
		let block = &self.archive.blocks[unit.key];
		let alone = entries.iter().filter(|f| f.has_stream).count() == 1;
		let files = entries
			.iter()
			.zip(span)
			.map(|(f, i)| {
				let crc = (*self.checks.crcs.get(i)?)
					.or_else(|| f.has_crc.then_some(f.crc))
					.or_else(|| (alone && f.has_stream && block.has_crc).then_some(block.crc));
				Some(sevenz_walk::File {
					item: item(f).ok()?,
					crc: crc.map(|c| c as u32),
				})
			})
			.collect::<Option<Vec<_>>>()?;
		// LZMA2 has no checksum of its own, so a byte the walk hands out
		// unchecked could be freed wrong. Such a block is decoded whole, as
		// before, by sevenz-rust2.
		if files.iter().any(|f| f.item.size > 0 && f.crc.is_none()) {
			return None;
		}
		let block = sevenz_walk::Block {
			start: s.start,
			len: s.len,
			output: s.output,
			dict,
			points,
			files,
		};
		let profile = block.profile(from);
		Some(BlockStream {
			storage: self.storage.clone(),
			block,
			profile,
			sums: Arc::default(),
		})
	}
}

struct SevenZWorker<'a> {
	fmt: &'a SevenZ,
	reader: Reader,
	threads: u32,
}

impl Worker for SevenZWorker<'_> {
	/// sevenz-rust2 decodes LZMA2 on several threads when it is given more
	/// than one, and lzma-rust2 then reads the chunk headers ahead of the
	/// output, failing as soon as it meets one that is not valid.
	fn decodes_ahead(&self, unit: &Unit) -> bool {
		self.threads >= 2
			&& self.fmt.archive.blocks.get(unit.key).is_some_and(|b| {
				b.coders
					.iter()
					.any(|c| c.encoder_method_id() == sevenz_rust2::EncoderMethod::ID_LZMA2)
			})
	}

	fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
		if unit.key == NO_DATA {
			for item in &unit.items {
				sink.item(item, &mut io::empty())?;
			}
			return Ok(());
		}
		if unit.encrypted && self.fmt.password.is_empty() {
			return Err(PasswordNeeded.into());
		}
		let decoder = BlockDecoder::new(
			self.threads,
			unit.key,
			&self.fmt.archive,
			&self.fmt.password,
			&mut self.reader,
		);
		// The decoder's callback can only return its own error type, so the
		// sink's real error waits here and replaces the generic one.
		let mut failed = None;
		let first = self.fmt.archive.stream_map.block_first_file_index[unit.key];
		let mut items = unit.items.iter().zip(first..);
		decoder
			.for_each_entries(&mut |_entry, data: &mut dyn Read| {
				let (item, file) = items.next().expect("one item per block entry");
				let handed = match self.fmt.checks.crcs.get(file).copied().flatten() {
					Some(crc) => {
						let mut data = Checked::new(data, crc, item.size);
						// A sink that returns without reading to the end,
						// as one does for a folder, has not seen the check.
						sink.item(item, &mut data).and_then(|()| {
							data
								.finish()
								.with_context(|| format!("checking '{}'", item.path.display()))
						})
					}
					None => sink.item(item, data),
				};
				match handed {
					Ok(()) => Ok(true),
					Err(e) => {
						failed = Some(e);
						Ok(false)
					}
				}
			})
			.map_err(|e| anyhow!("{e}"))
			.context("decoding a 7z block")?;
		match failed {
			Some(e) => Err(e),
			None => Ok(()),
		}
	}
}

/// A new header describing the blocks that start below `keep` and their
/// files, to be written at `keep`, and the start header that points at it.
///
/// sevenz-rust2's writer does the encoding. It is handed each kept block raw,
/// the way it copies blocks from one archive into another, but the copy goes
/// nowhere: the blocks already sit exactly where it would put them, right
/// after the start header. Only what it writes at `keep` and the start header
/// are kept, so nothing is read from the blocks and nothing is moved.
pub fn rebuild_header(storage: &Storage, tail: Arc<Tail>, keep: u64) -> Result<(Vec<u8>, Vec<u8>)> {
	let unusual = || {
		anyhow!(
			"the layout of this 7z archive cannot be restored. \
             Run extract to complete the extraction"
		)
	};
	let mut reader = storage.reader(Some(tail));
	let archive = Archive::read(&mut reader, &Password::empty())
		.map_err(|e| anyhow!("reading the saved 7z header: {e}"))?;
	// 7-Zip always starts the packed data right after the start header.
	// Anything else would leave a gap the writer doesn't know about.
	if archive.pack_pos() != 0 {
		return Err(unusual());
	}
	let (starts, data_end) = block_starts(&archive)?;
	let kept = starts.iter().take_while(|&&s| s < keep).count();
	if starts[kept..].iter().any(|&s| s < keep) {
		return Err(unusual());
	}
	// A block without packed bytes was never a unit of its own: `open` puts
	// its empty files with those of no block, which were done first.
	let kept: Vec<usize> = (0..kept)
		.filter(|&b| starts[b] < starts.get(b + 1).copied().unwrap_or(data_end))
		.collect();

	let encode = |e: sevenz_rust2::Error| anyhow!("writing the new 7z header: {e}");
	let mut w = ArchiveWriter::new(Sieve::new(keep)).map_err(encode)?;
	for &block in &kept {
		w.push_raw_block(&archive, block, &mut Nothing, |e| e.name().to_string())
			.map_err(encode)?;
	}
	// Files with no data that the engine counts as part of a kept block, as
	// in `open`. Ones outside every block were done first and are gone.
	for &block in &kept {
		let first = archive.stream_map.block_first_file_index[block];
		let count =
			BlockDecoder::new(1, block, &archive, &Password::empty(), &mut reader).entry_count();
		let files = archive
			.files
			.get(first..first + count)
			.ok_or_else(inconsistent)?;
		for f in files.iter().filter(|f| !f.has_stream) {
			w.push_archive_entry::<&[u8]>(f.clone(), None)
				.map_err(encode)?;
		}
	}
	let sieve = w.finish().context("writing the new 7z header")?;
	if Some(sieve.skipped) != keep.checked_sub(SIGNATURE_HEADER_SIZE) {
		return Err(unusual());
	}
	let start = sieve.start.ok_or_else(unusual)?;
	Ok((sieve.header, start))
}

/// Stands in for the archive as the source of raw blocks. The writer copies
/// from it into [`Sieve`], which drops those bytes, so what it reads doesn't
/// matter and it never touches the disk.
struct Nothing;

impl Read for Nothing {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		Ok(buf.len())
	}
}

impl io::Seek for Nothing {
	fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
		match to {
			io::SeekFrom::Start(p) => Ok(p),
			_ => Err(io::Error::other("only absolute seeks are expected")),
		}
	}
}

/// Where the writer's output goes: block copies below `keep` are counted and
/// dropped, the start header and everything from `keep` on are kept. Any
/// other write means the writer's layout differs from the archive's.
struct Sieve {
	keep: u64,
	pos: u64,
	skipped: u64,
	start: Option<Vec<u8>>,
	header: Vec<u8>,
}

impl Sieve {
	fn new(keep: u64) -> Self {
		Self {
			keep,
			pos: 0,
			skipped: 0,
			start: None,
			header: Vec::new(),
		}
	}
}

impl io::Write for Sieve {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		let end = self.pos + buf.len() as u64;
		if self.pos >= self.keep {
			let at = (self.pos - self.keep) as usize;
			if self.header.len() < at + buf.len() {
				self.header.resize(at + buf.len(), 0);
			}
			self.header[at..at + buf.len()].copy_from_slice(buf);
		} else if self.pos == 0 && end == SIGNATURE_HEADER_SIZE {
			self.start = Some(buf.to_vec());
		} else if self.pos >= SIGNATURE_HEADER_SIZE && end <= self.keep {
			self.skipped += buf.len() as u64;
		} else {
			return Err(io::Error::other(format!(
				"unexpected write of {} bytes at {}",
				buf.len(),
				self.pos
			)));
		}
		self.pos = end;
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

impl io::Seek for Sieve {
	fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
		self.pos = match to {
			io::SeekFrom::Start(p) => p,
			io::SeekFrom::Current(d) => self
				.pos
				.checked_add_signed(d)
				.ok_or_else(|| io::Error::other("bad seek"))?,
			io::SeekFrom::End(_) => return Err(io::Error::other("no end to seek from")),
		};
		Ok(self.pos)
	}
}
