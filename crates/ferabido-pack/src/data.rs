// SPDX-License-Identifier: MIT

//! The `.pack` file: header, entry headers and zlib streams.

use std::path::{Path, PathBuf};

use ferabido_hash::{HashKind, Hasher, ObjectId};
use flate2::{Decompress, FlushDecompress, Status};

use crate::delta::read_size;
use crate::mmap::FileData;
use crate::{Error, ObjectKind};

/// What [`PackData::read_sparse`] reads of an entry at most: its header and
/// the start of its zlib stream.
pub const SPARSE_MAX: usize = 2048;

/// What [`PackData::read_sparse`] reads when only the type is wanted: more
/// than any entry header takes.
const HEADER_MAX: usize = 64;

/// Size of the pack header (`PACK`, version, object count).
pub const PACK_HEADER_LEN: u64 = 12;

/// What an entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A whole object.
    Base(ObjectKind),
    /// A delta against the entry at `base_offset` in the same pack.
    OfsDelta {
        /// Offset of the base entry.
        base_offset: u64,
    },
    /// A delta against the object `base`.
    RefDelta {
        /// Id of the base object.
        base: ObjectId,
    },
}

/// A decoded entry header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryHeader {
    /// Offset of the entry (its first header byte).
    pub offset: u64,
    /// Object or delta.
    pub kind: EntryKind,
    /// Inflated size: of the object, or of the delta data.
    pub size: u64,
    /// Offset of the zlib stream.
    pub data_offset: u64,
}

/// A validated `.pack` file.
pub struct PackData {
    data: FileData,
    path: PathBuf,
    kind: HashKind,
    version: u32,
    num_objects: u32,
    /// The pack opened again for positional reads ([`PackData::read_sparse`]).
    file: std::sync::OnceLock<Option<std::fs::File>>,
}

impl PackData {
    /// Let go of the pages of the mapped file read so far (see
    /// [`crate::Pack::release_pages`]).
    pub(crate) fn release_pages(&self) {
        self.data.release();
    }

    /// [`PackData::release_pages`] for the bytes `start..end`.
    pub(crate) fn release_range(&self, start: u64, end: u64) {
        self.data.release_range(start, end);
    }

    /// Open the pack at `path` and check its header.
    pub fn open(path: impl AsRef<Path>, kind: HashKind) -> Result<PackData, Error> {
        let path = path.as_ref();
        let data = FileData::open(path).map_err(|e| Error::io(path, e))?;
        PackData::parse(data, path.to_path_buf(), kind)
    }

    /// Parse a pack held in memory; `path` is only used in messages.
    pub fn from_bytes(
        bytes: Vec<u8>,
        path: impl Into<PathBuf>,
        kind: HashKind,
    ) -> Result<PackData, Error> {
        PackData::parse(FileData::Owned(bytes), path.into(), kind)
    }

    fn parse(data: FileData, path: PathBuf, kind: HashKind) -> Result<PackData, Error> {
        let b = data.as_slice();
        if b.len() < PACK_HEADER_LEN as usize || &b[..4] != b"PACK" {
            return Err(Error::NotAPack { path });
        }
        let version = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
        if version != 2 && version != 3 {
            return Err(Error::PackVersion { path, version });
        }
        if b.len() < PACK_HEADER_LEN as usize + kind.byte_len() {
            return Err(Error::NotAPack { path });
        }
        let num_objects = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
        Ok(PackData {
            data,
            path,
            kind,
            version,
            num_objects,
            file: std::sync::OnceLock::new(),
        })
    }

    /// Path of the `.pack` file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Hash algorithm of the pack.
    pub fn hash_kind(&self) -> HashKind {
        self.kind
    }

    /// Pack version (2 or 3).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Object count from the header.
    pub fn num_objects(&self) -> u32 {
        self.num_objects
    }

    /// The whole file.
    pub fn bytes(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// Offset where the trailing checksum starts (end of the entries).
    pub fn entries_end(&self) -> u64 {
        (self.bytes().len() - self.kind.byte_len()) as u64
    }

    /// The trailing checksum.
    pub fn checksum(&self) -> &[u8] {
        &self.bytes()[self.entries_end() as usize..]
    }

    /// Hash everything before the trailer and compare with it.
    pub fn verify_checksum(&self) -> Result<(), Error> {
        let end = self.entries_end() as usize;
        let mut hasher = Hasher::new_checksum(self.kind);
        for (i, chunk) in self.bytes()[..end].chunks(1 << 20).enumerate() {
            let at = (i as u64) << 20;
            self.data.touch(at, at + chunk.len() as u64);
            hasher.update(chunk);
        }
        match hasher.finalize() {
            Ok(id) if id.as_bytes() == self.checksum() => Ok(()),
            _ => Err(Error::Checksum {
                path: self.path.clone(),
            }),
        }
    }

    /// The entries region (header to trailer), bounds-checked from `offset`.
    fn entry_bytes(&self, offset: u64) -> Result<&[u8], Error> {
        if offset < PACK_HEADER_LEN || offset >= self.entries_end() {
            return Err(Error::OffsetBeyondPack);
        }
        self.data.touch(offset, offset);
        Ok(&self.bytes()[offset as usize..self.entries_end() as usize])
    }

    /// Record that the bytes `start..end` of the file were read (see
    /// [`crate::set_window_policy`]).
    pub(crate) fn touch(&self, start: u64, end: u64) {
        self.data.touch(start, end);
    }

    /// Decode the entry header at `offset`.
    pub fn entry_header(&self, offset: u64) -> Result<EntryHeader, Error> {
        let b = self.entry_bytes(offset)?;
        self.decode_header(b, offset)
    }

    /// Decode the entry header at the start of `b`, the bytes of the entry
    /// at `offset`.
    fn decode_header(&self, b: &[u8], offset: u64) -> Result<EntryHeader, Error> {
        let first = *b.first().ok_or(Error::BadObjectHeader)?;
        let ty = (first >> 4) & 7;
        let mut size = (first & 0x0f) as u64;
        let mut pos = 1usize;
        if first & 0x80 != 0 {
            let mut rest_pos = pos;
            let rest = read_size(b, &mut rest_pos).ok_or(Error::BadObjectHeader)?;
            if rest > (u64::MAX >> 4) {
                return Err(Error::BadObjectHeader);
            }
            size |= rest << 4;
            pos = rest_pos;
        }
        let kind = match ty {
            1 => EntryKind::Base(ObjectKind::Commit),
            2 => EntryKind::Base(ObjectKind::Tree),
            3 => EntryKind::Base(ObjectKind::Blob),
            4 => EntryKind::Base(ObjectKind::Tag),
            6 => {
                let mut c = *b.get(pos).ok_or(Error::BadObjectHeader)?;
                pos += 1;
                let mut rel = (c & 0x7f) as u64;
                while c & 0x80 != 0 {
                    c = *b.get(pos).ok_or(Error::BadObjectHeader)?;
                    pos += 1;
                    rel = rel
                        .checked_add(1)
                        .and_then(|r| r.checked_mul(128))
                        .and_then(|r| r.checked_add((c & 0x7f) as u64))
                        .ok_or_else(|| self.bad_base_offset(offset))?;
                }
                if rel == 0 || rel > offset {
                    return Err(self.bad_base_offset(offset));
                }
                EntryKind::OfsDelta {
                    base_offset: offset - rel,
                }
            }
            7 => {
                let h = self.kind.byte_len();
                let raw = b.get(pos..pos + h).ok_or(Error::BadObjectHeader)?;
                pos += h;
                EntryKind::RefDelta {
                    base: ObjectId::from_bytes(self.kind, raw).expect("length checked"),
                }
            }
            _ => {
                return Err(Error::UnknownType {
                    ty,
                    offset,
                    path: self.path.clone(),
                });
            }
        };
        Ok(EntryHeader {
            offset,
            kind,
            size,
            data_offset: offset + pos as u64,
        })
    }

    fn bad_base_offset(&self, offset: u64) -> Error {
        Error::DeltaBaseOffset {
            offset,
            path: self.path.clone(),
        }
    }

    /// The object of the whole (not deltified) entry at `offset`, read
    /// with one positional read of the file instead of through the
    /// mapping: for a few objects scattered over a large pack that is
    /// cheaper than faulting in the 64 KiB around each of them, and it
    /// leaves the resident size alone. With `with_data` false only the
    /// type is wanted and the data comes back empty.
    ///
    /// `None` for what this does not handle (a delta, an object of more than
    /// [`SPARSE_MAX`] bytes, an entry that does not inflate within what was
    /// read, a pack held in memory, a platform without positional reads):
    /// the caller reads the object the usual way, which also reports any
    /// problem.
    pub fn read_sparse(&self, offset: u64, with_data: bool) -> Option<(ObjectKind, Vec<u8>)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            if offset < PACK_HEADER_LEN || offset >= self.entries_end() {
                return None;
            }
            let file = self
                .file
                .get_or_init(|| match self.data {
                    FileData::Mapped(..) => std::fs::File::open(&self.path).ok(),
                    FileData::Owned(_) => None,
                })
                .as_ref()?;
            let room = usize::try_from(self.entries_end() - offset)
                .unwrap_or(usize::MAX)
                .min(if with_data { SPARSE_MAX } else { HEADER_MAX });
            let mut buf = [0u8; SPARSE_MAX];
            let mut have = 0;
            while have < room {
                match file.read_at(&mut buf[have..room], offset + have as u64) {
                    Ok(0) => break,
                    Ok(n) => have += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return None,
                }
            }
            let b = &buf[..have];
            let h = self.decode_header(b, offset).ok()?;
            let EntryKind::Base(kind) = h.kind else {
                return None;
            };
            if !with_data {
                return Some((kind, Vec::new()));
            }
            let size = usize::try_from(h.size).ok()?;
            let start = usize::try_from(h.data_offset - offset).ok()?;
            if size > SPARSE_MAX || start >= b.len() {
                return None;
            }
            let (data, _) = inflate_exact(&b[start..], size, offset).ok()?;
            Some((kind, data))
        }
        #[cfg(not(unix))]
        {
            let _ = (offset, with_data);
            None
        }
    }

    /// Inflate the data of entry `h`, which must produce exactly `h.size`
    /// bytes. Returns the data and the compressed length consumed.
    pub fn inflate(&self, h: &EntryHeader) -> Result<(Vec<u8>, u64), Error> {
        let input = self.entry_bytes(h.data_offset)?;
        let size = usize::try_from(h.size).map_err(|_| Error::BadObjectHeader)?;
        let (data, used) = inflate_exact(input, size, h.offset)?;
        self.data.touch(h.data_offset, h.data_offset + used);
        Ok((data, used))
    }

    /// The leading bytes of the object stored whole in entry `h`, without
    /// inflating the rest when they are enough (a history walk shown
    /// `--oneline` uses the headers and the subject of a commit, less
    /// than half of an average one).
    ///
    /// `enough` is called with the first `first` bytes of the object
    /// (all of a smaller object) and whether those are all of it; when it
    /// returns `false` (or `first` is 0), it is called with the whole
    /// object and `true`. Returns what the last call returned. `false`
    /// also for an entry this does not handle: too large, or one that
    /// does not inflate cleanly to its size. The caller then reads the
    /// object the usual way, which reports the problem.
    ///
    /// The first bytes are decoded without zlib ([`crate::inflate_head`]:
    /// for some hundred bytes zlib's set-up costs more than the
    /// decoding), and neither the end of the stream nor its checksum is
    /// looked at then.
    pub fn with_head(
        &self,
        h: &EntryHeader,
        first: usize,
        enough: &mut dyn FnMut(&[u8], bool) -> bool,
    ) -> bool {
        let Ok(input) = self.entry_bytes(h.data_offset) else {
            return false;
        };
        let size = match usize::try_from(h.size) {
            Ok(size) if size <= SCRATCH_MAX => size,
            _ => return false,
        };
        with_inflater(|d, scratch| {
            let limit = first.min(size);
            if limit > 0 {
                scratch.clear();
                scratch.resize(limit, 0);
                if crate::inflate_head::inflate_head(input, scratch).is_some() {
                    if enough(scratch, limit == size) {
                        return true;
                    }
                    if limit == size {
                        // That was all of it.
                        return false;
                    }
                }
            }
            scratch.clear();
            inflate_with(d, input, size, h.offset, scratch).is_ok() && enough(scratch, true)
        })
    }

    /// Inflate at most `limit` bytes of the data of entry `h` (for reading
    /// the sizes at the start of a delta without inflating all of it).
    pub fn inflate_prefix(&self, h: &EntryHeader, limit: usize) -> Result<Vec<u8>, Error> {
        let input = self.entry_bytes(h.data_offset)?;
        if limit <= 64 && (h.size as usize) > limit {
            let mut head = [0u8; 64];
            if crate::inflate_head::inflate_head(input, &mut head[..limit]).is_some() {
                return Ok(head[..limit].to_vec());
            }
        }
        with_inflater(|d, _| {
            let mut out = Vec::with_capacity(limit);
            loop {
                let consumed = d.total_in() as usize;
                let before = out.len();
                let status = d
                    .decompress_vec(&input[consumed..], &mut out, FlushDecompress::None)
                    .map_err(zlib_error)?;
                if status == Status::StreamEnd || out.len() == limit {
                    return Ok(out);
                }
                if out.len() == before && d.total_in() as usize == consumed {
                    return Err(Error::InflateTruncated);
                }
            }
        })
    }
}

fn zlib_error(e: flate2::DecompressError) -> Error {
    Error::Inflate {
        detail: e.message().unwrap_or("invalid data").to_string(),
    }
}

/// Inflate one zlib stream from the start of `input` into exactly `size`
/// bytes. Returns the data and the number of compressed bytes consumed.
pub(crate) fn inflate_exact(
    input: &[u8],
    size: usize,
    offset: u64,
) -> Result<(Vec<u8>, u64), Error> {
    with_inflater(|d, scratch| {
        if size > SCRATCH_MAX {
            let mut out = Vec::new();
            let consumed = inflate_with(d, input, size, offset, &mut out)?;
            return Ok((out, consumed));
        }
        // A small object: inflate it into the scratch buffer, which has
        // the spare room, and hand out a copy of exactly its size.
        scratch.clear();
        let consumed = inflate_with(d, input, size, offset, scratch)?;
        Ok((scratch.as_slice().to_vec(), consumed))
    })
}

/// Output room beyond the expected size. zlib decodes through its fast
/// loop only while this much output space is left (zlib-rs: 260 bytes);
/// below that every symbol goes through the general state machine. With a
/// buffer of exactly the object's size that was the last 260 bytes of
/// every object: about a third of an average commit and all of a small
/// tree or delta.
const INFLATE_SLACK: usize = 288;

/// Objects up to this size are inflated into the thread's scratch buffer
/// and copied out, so that the spare room is not allocated (and kept) per
/// object. Larger ones get it in their own buffer, where it is small
/// against the size.
const SCRATCH_MAX: usize = 32 * 1024;

/// Run `f` with this thread's inflater, reset to the start of a zlib
/// stream (setting one up costs about as much as inflating a small
/// object), and its scratch buffer.
fn with_inflater<T>(f: impl FnOnce(&mut Decompress, &mut Vec<u8>) -> T) -> T {
    thread_local! {
        static INFLATER: std::cell::RefCell<Option<(Decompress, Vec<u8>)>> = const { std::cell::RefCell::new(None) };
    }
    let (mut d, mut scratch) = match INFLATER.with_borrow_mut(Option::take) {
        Some((mut d, scratch)) => {
            d.reset(true);
            (d, scratch)
        }
        None => (Decompress::new(true), Vec::new()),
    };
    let r = f(&mut d, &mut scratch);
    INFLATER.with_borrow_mut(|slot| *slot = Some((d, scratch)));
    r
}

/// Inflate the zlib stream at the start of `input` into the empty `out`,
/// which must come to exactly `size` bytes. Returns the number of
/// compressed bytes consumed.
fn inflate_with(
    d: &mut Decompress,
    input: &[u8],
    size: usize,
    offset: u64,
    out: &mut Vec<u8>,
) -> Result<u64, Error> {
    // The expected size plus the spare room (see [`INFLATE_SLACK`]; a
    // stream that runs into it is too long). zlib cannot expand by more
    // than about 1032:1; do not trust a huge size from a corrupt header
    // for the initial allocation.
    let room = size.saturating_add(INFLATE_SLACK);
    let first = room.min(input.len().saturating_mul(1032).saturating_add(64));
    out.reserve_exact(first);
    loop {
        if out.len() == out.capacity() {
            if out.len() > size {
                break;
            }
            let want = (room - out.len()).min(out.len().max(64 * 1024));
            out.reserve_exact(want);
        }
        let consumed = d.total_in() as usize;
        let before = out.len();
        let status = match d.decompress_vec(&input[consumed..], out, FlushDecompress::None) {
            Ok(s) => s,
            // Past the expected size it is the size that is wrong (a
            // buffer without spare room never got as far as the error).
            Err(_) if out.len() > size => break,
            Err(e) => return Err(zlib_error(e)),
        };
        if status == Status::StreamEnd {
            break;
        }
        // No progress with room left in the output: the input ran out.
        // (With the output full, loop to grow it or to report the overrun.)
        if out.len() == before && d.total_in() as usize == consumed && out.len() < out.capacity() {
            return Err(Error::InflateTruncated);
        }
    }
    if out.len() != size {
        return Err(Error::InflateSize {
            offset,
            expected: size as u64,
            // As counted with a single byte of spare room.
            actual: out.len().min(size.saturating_add(1)) as u64,
        });
    }
    Ok(d.total_in())
}

impl std::fmt::Debug for PackData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PackData")
            .field("path", &self.path)
            .field("version", &self.version)
            .field("objects", &self.num_objects)
            .finish()
    }
}
