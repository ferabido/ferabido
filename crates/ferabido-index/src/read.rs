// SPDX-License-Identifier: MIT

//! Parsing the index file.

use ferabido_hash::{HashKind, Hasher, ObjectId};

use crate::entry::{Entry, Flags, Mode, Stage, Stat, Time, bits};
use crate::{CacheTree, Error, Index, varint};

/// Options for [`Index::from_bytes`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadOptions {
    /// Verify the trailing checksum (a null trailer, written with
    /// `index.skipHash`, is always accepted). Default: off, as git only
    /// verifies it in checks such as `fsck`.
    pub verify_checksum: bool,
    /// Threads for parsing the entries of an index with an offset table
    /// (`IEOT`, `index.threads`): 0 picks one per CPU, 1 parses in the
    /// calling thread only.
    pub threads: usize,
    /// Keep sparse directory entries instead of expanding them with the
    /// caller's tree reader ([`crate::IndexHooks::tree_reader`]).
    pub keep_sparse: bool,
}

impl ReadOptions {
    /// Options that verify the trailing checksum (for `fsck`-like checks).
    pub fn verified() -> Self {
        ReadOptions {
            verify_checksum: true,
            ..ReadOptions::default()
        }
    }
}

pub(crate) const SIGNATURE: &[u8; 4] = b"DIRC";
const HEADER_LEN: usize = 12;
/// ctime, mtime (2 x 32 bit each), dev, ino, mode, uid, gid, size.
const STAT_LEN: usize = 40;

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

pub(crate) fn parse(data: &[u8], kind: HashKind, opts: &ReadOptions) -> Result<Index, Error> {
    parse_split(data, kind, opts, &mut |_| Err(Error::SplitIndex))
}

/// [`parse`] for an index that may be split: `shared` returns the bytes
/// of the shared index with the given checksum.
pub(crate) fn parse_split(
    data: &[u8],
    kind: HashKind,
    opts: &ReadOptions,
    shared: &mut dyn FnMut(&ObjectId) -> Result<Vec<u8>, Error>,
) -> Result<Index, Error> {
    let mut link = None;
    let mut index = parse_one(data, kind, opts, &mut link)?;
    if let Some(link) = link {
        let base = if link.base_id.is_null() {
            Vec::new()
        } else {
            let bytes = shared(&link.base_id)?;
            let shared_index = parse_one(&bytes, kind, opts, &mut None)?;
            if shared_index.checksum != Some(link.base_id) {
                return Err(Error::Corrupt("shared index checksum"));
            }
            shared_index.entries
        };
        let own = std::mem::take(&mut index.entries);
        index.entries = crate::split::merge(own, base.clone(), &link)?;
        index.split = Some(crate::split::Split {
            base_id: link.base_id,
            base,
        });
    }
    crate::fsmonitor::apply_dirty(&mut index);
    Ok(index)
}

fn parse_one(
    data: &[u8],
    kind: HashKind,
    opts: &ReadOptions,
    link: &mut Option<crate::split::Link>,
) -> Result<Index, Error> {
    let hash_len = kind.byte_len();
    if data.len() < HEADER_LEN + hash_len {
        return Err(Error::TooSmall);
    }
    if &data[..4] != SIGNATURE {
        // git prints the signature as read in host byte order.
        return Err(Error::BadSignature(u32::from_ne_bytes([
            data[0], data[1], data[2], data[3],
        ])));
    }
    let version = be32(&data[4..8]);
    if !(2..=4).contains(&version) {
        return Err(Error::BadVersion(version));
    }
    let body_end = data.len() - hash_len;
    let trailer = &data[body_end..];
    let checksum = if trailer.iter().all(|&b| b == 0) {
        None
    } else {
        let id = ObjectId::from_bytes(kind, trailer).map_err(|_| Error::Corrupt("trailer"))?;
        if opts.verify_checksum {
            let mut hasher = Hasher::new_checksum(kind);
            hasher.update(&data[..body_end]);
            // A collision attack on the index checksum is just a mismatch.
            let actual = hasher.finalize().unwrap_or_else(|e| e.id);
            if actual != id {
                return Err(Error::BadChecksum);
            }
        }
        Some(id)
    };
    let count = be32(&data[8..12]) as usize;
    let body = &data[..body_end];

    let mut index = Index::new(kind);
    index.version = version;
    index.checksum = checksum;

    let blocks = offset_table(body, kind, count)
        .filter(|b| b.len() > 1)
        .or_else(|| scan_blocks(body, kind, version, count, opts.threads));
    let (entries, mut pos) = match blocks {
        Some(blocks) if opts.threads != 1 => {
            parse_threaded(body, kind, version, &blocks, opts.threads)?
        }
        _ => {
            let min_entry = STAT_LEN + kind.byte_len() + 2;
            let mut entries = Vec::with_capacity(count.min(body.len() / min_entry));
            let end = parse_entries(
                &mut |e| entries.push(e),
                body,
                HEADER_LEN,
                count,
                kind,
                version,
                false,
            )?;
            (entries, end)
        }
    };
    index.entries = entries;

    while pos < body.len() {
        let header = body
            .get(pos..pos + 8)
            .ok_or(Error::Corrupt("truncated extension"))?;
        let sig: [u8; 4] = header[..4].try_into().expect("4 bytes");
        let size = be32(&header[4..]) as usize;
        pos += 8;
        // git ignores an optional extension running past the end of the
        // file, and with it everything after it. Required extensions are
        // refused below anyway.
        if size > body.len() - pos && sig[0].is_ascii_uppercase() {
            ferabido_trace::trace!(
                ferabido_trace::TRACE,
                "index: {} extension size {size} exceeds the file, ignored",
                String::from_utf8_lossy(&sig)
            );
            index.ignored.push(sig);
            break;
        }
        let ext = &body[pos..(pos + size).min(body.len())];
        pos = (pos + size).min(body.len());
        match &sig {
            b"TREE" => index.tree = CacheTree::parse(ext, kind),
            b"REUC" => index.resolve_undo = Some(crate::index::parse_resolve_undo(ext, kind)),
            b"link" => {
                *link = Some(
                    crate::split::Link::parse(ext, kind).ok_or(Error::Corrupt("link extension"))?,
                );
            }
            b"sdir" => index.sparse = true,
            // Written anew from the entries when asked for.
            b"EOIE" | b"IEOT" => {}
            // An untracked cache ferabido cannot parse is dropped.
            b"UNTR" => match crate::UntrackedCache::parse(ext, kind) {
                Some(uc) => index.untracked = Some(uc),
                None => index.dropped.push(sig),
            },
            b"FSMN" => match crate::fsmonitor::parse(ext) {
                Some((token, dirty)) => {
                    index.fsmonitor = Some(token);
                    index.fsmonitor_dirty = Some(dirty);
                }
                None => index.dropped.push(sig),
            },
            _ if sig[0].is_ascii_uppercase() => index.ignored.push(sig),
            _ => return Err(Error::UnknownExtension(sig)),
        }
    }
    Ok(index)
}

/// Whether the index `data` holds a submodule (a gitlink entry) or a
/// `.gitmodules` entry, in any stage, found by a walk over the entry
/// headers that builds no entries. `None` when the walk cannot tell: a
/// split index (its entries live partly in the shared index), a sparse
/// index (a sparse directory may hide a gitlink), anything unusual in the
/// file. Callers then read the index in full.
pub(crate) fn mentions_submodules(data: &[u8], kind: HashKind) -> Option<bool> {
    const GITMODULES: &[u8] = b".gitmodules";
    let mut found = false;
    let mut sparse = false;
    let sdir = walk_headers(data, kind, |mode, _, path| {
        match mode >> 12 {
            0o16 => found = true,
            // A sparse directory entry.
            0o04 => sparse = true,
            _ => {}
        }
        found |= path == GITMODULES;
    })?;
    (!sparse && !sdir).then_some(found)
}

/// Whether the index `data` holds an entry of a conflict (stage 1 to 3),
/// found by a walk over the entry headers that builds no entries (see
/// [`mentions_submodules`]). `None` when the walk cannot tell (a split
/// index, anything unusual in the file).
pub(crate) fn has_conflict_entries(data: &[u8], kind: HashKind) -> Option<bool> {
    let mut found = false;
    walk_headers(data, kind, |_, flags, _| {
        found |= flags & bits::STAGE_MASK != 0;
    })?;
    Some(found)
}

/// Calls `f` with the mode, the flags and the path of every entry of the
/// index `data`, walking the entry headers without building entries.
/// Returns whether the index is a sparse index (`sdir` extension); `None`
/// when the walk cannot go through the file: a split index (its entries
/// live partly in the shared index) or anything unusual; `f` may have
/// seen some entries then.
fn walk_headers(data: &[u8], kind: HashKind, mut f: impl FnMut(u32, u16, &[u8])) -> Option<bool> {
    let hash_len = kind.byte_len();
    if data.len() < HEADER_LEN + hash_len || &data[..4] != SIGNATURE {
        return None;
    }
    let version = be32(&data[4..8]);
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = be32(&data[8..12]) as usize;
    let body = &data[..data.len() - hash_len];
    let min_entry = STAT_LEN + hash_len + 2;
    let mut pos = HEADER_LEN;
    let mut prev_path: Vec<u8> = Vec::new();
    for _ in 0..count {
        let start = pos;
        let fixed = body.get(start..start + min_entry)?;
        let mode = be32(&fixed[24..]);
        let flags = be16(&fixed[STAT_LEN + hash_len..]);
        pos = start + min_entry;
        if flags & bits::EXTENDED != 0 {
            pos += 2;
        }
        let rest = body.get(pos..)?;
        if version == 4 {
            let (strip, used) = varint::decode(rest)?;
            let keep = prev_path.len().checked_sub(strip)?;
            let name = &rest[used..];
            let nul = name.iter().position(|&b| b == 0)?;
            prev_path.truncate(keep);
            prev_path.extend_from_slice(&name[..nul]);
            f(mode, flags, &prev_path);
            pos += used + nul + 1;
        } else {
            let name_len = usize::from(flags & bits::NAME_MASK);
            let len = if name_len < usize::from(bits::NAME_MASK) {
                (rest.get(name_len) == Some(&0)).then_some(name_len)?
            } else {
                rest.iter().position(|&b| b == 0)?
            };
            f(mode, flags, &rest[..len]);
            pos = start + ((pos - start + len + 8) & !7);
        }
    }
    // The extensions: a split index is beyond this walk.
    let mut sdir = false;
    while pos < body.len() {
        let header = body.get(pos..pos + 8)?;
        match &header[..4] {
            b"link" => return None,
            b"sdir" => sdir = true,
            _ => {}
        }
        pos = pos.checked_add(8 + be32(&header[4..]) as usize)?;
    }
    (pos == body.len()).then_some(sdir)
}

/// Parses `count` entries starting at `pos`; returns them and the position
/// after the last one. In version 4 the first entry of an offset table
/// `block` strips all of a previous path that is not known here.
fn parse_entries(
    entries: &mut impl FnMut(Entry),
    body: &[u8],
    mut pos: usize,
    count: usize,
    kind: HashKind,
    version: u32,
    block: bool,
) -> Result<usize, Error> {
    let hash_len = kind.byte_len();
    // Every entry takes at least STAT_LEN + hash + 2 bytes (v4: + 2 more).
    let min_entry = STAT_LEN + hash_len + 2;
    let mut prev_path: Vec<u8> = Vec::new();
    for i in 0..count {
        let start = pos;
        let fixed = body
            .get(start..start + min_entry)
            .ok_or(Error::Corrupt("truncated entry"))?;
        let w = |i: usize| be32(&fixed[i * 4..]);
        let stat = Stat {
            ctime: Time {
                secs: w(0),
                nsecs: w(1),
            },
            mtime: Time {
                secs: w(2),
                nsecs: w(3),
            },
            dev: w(4),
            ino: w(5),
            uid: w(7),
            gid: w(8),
            size: w(9),
        };
        let mode = Mode(w(6));
        let id = ObjectId::from_bytes(kind, &fixed[STAT_LEN..STAT_LEN + hash_len])
            .map_err(|_| Error::Corrupt("object id"))?;
        let raw_flags = be16(&fixed[STAT_LEN + hash_len..]);
        pos = start + min_entry;
        let mut flags = Flags {
            assume_valid: raw_flags & bits::ASSUME_VALID != 0,
            ..Flags::default()
        };
        if raw_flags & bits::EXTENDED != 0 {
            let ext = be16(
                body.get(pos..pos + 2)
                    .ok_or(Error::Corrupt("truncated entry"))?,
            );
            pos += 2;
            if ext & !bits::EXTENDED_KNOWN != 0 {
                return Err(Error::UnknownEntryFormat(u32::from(ext) << 16));
            }
            flags.skip_worktree = ext & bits::SKIP_WORKTREE != 0;
            flags.intent_to_add = ext & bits::INTENT_TO_ADD != 0;
        }
        let stage = Stage::new(((raw_flags & bits::STAGE_MASK) >> bits::STAGE_SHIFT) as u8)
            .expect("two bits");
        let name_len = usize::from(raw_flags & bits::NAME_MASK);

        let path = if version == 4 {
            let (strip, used) = varint::decode(body.get(pos..).unwrap_or_default())
                .ok_or(Error::Corrupt("path prefix"))?;
            pos += used;
            if strip > prev_path.len() && !(block && i == 0) {
                return Err(Error::Corrupt("path prefix"));
            }
            let keep = prev_path.len().saturating_sub(strip);
            let nul = body[pos..]
                .iter()
                .position(|&b| b == 0)
                .ok_or(Error::Corrupt("unterminated path"))?;
            let mut path = Vec::with_capacity(keep + nul);
            path.extend_from_slice(&prev_path[..keep]);
            path.extend_from_slice(&body[pos..pos + nul]);
            pos += nul + 1;
            prev_path.clone_from(&path);
            std::sync::Arc::<[u8]>::from(path)
        } else {
            let rest = &body[pos..];
            let len = if name_len < usize::from(bits::NAME_MASK) {
                if rest.get(name_len) != Some(&0) {
                    return Err(Error::Corrupt("path length"));
                }
                name_len
            } else {
                rest.iter()
                    .position(|&b| b == 0)
                    .ok_or(Error::Corrupt("unterminated path"))?
            };
            let path = std::sync::Arc::<[u8]>::from(&rest[..len]);
            // 1 to 8 NUL bytes pad the entry to a multiple of eight.
            let entry_len = (pos - start + len + 8) & !7;
            if start + entry_len > body.len() {
                return Err(Error::Corrupt("truncated entry"));
            }
            pos = start + entry_len;
            path
        };
        entries(Entry {
            stat,
            mode,
            id,
            flags,
            stage,
            path,
            base: 0,
            fsm_valid: false,
            read_stat: crate::entry::stat_signature(&stat),
            uptodate: 0,
        });
    }
    Ok(pos)
}

/// The blocks (offset, entry count) of the Index Entry Offset Table, found
/// through the End Of Index Entries extension, if both are present and
/// consistent with the file.
fn offset_table(body: &[u8], kind: HashKind, count: usize) -> Option<Vec<(usize, usize)>> {
    let hash_len = kind.byte_len();
    // EOIE is the last extension: header, 32-bit offset, hash.
    let eoie_len = 8 + 4 + hash_len;
    let eoie = body.len().checked_sub(eoie_len)?;
    let ext = &body[eoie..];
    if &ext[..4] != b"EOIE" || be32(&ext[4..8]) as usize != 4 + hash_len {
        return None;
    }
    let entries_end = be32(&ext[8..12]) as usize;
    if !(HEADER_LEN..=eoie).contains(&entries_end) {
        return None;
    }
    // The hash covers the signature and size of every extension before it.
    let mut hasher = Hasher::new_checksum(kind);
    let mut pos = entries_end;
    let mut ieot = None;
    while pos < eoie {
        let header = body.get(pos..pos + 8)?;
        let size = be32(&header[4..]) as usize;
        hasher.update(header);
        if &header[..4] == b"IEOT" {
            ieot = body.get(pos + 8..pos + 8 + size);
        }
        pos = pos.checked_add(8 + size)?;
    }
    let id = hasher.finalize().unwrap_or_else(|e| e.id);
    if pos != eoie || id.as_bytes() != &ext[12..] {
        return None;
    }
    let ieot = ieot?;
    if ieot.len() < 4 || be32(ieot) != 1 || (ieot.len() - 4) % 8 != 0 {
        return None;
    }
    let blocks: Vec<(usize, usize)> = ieot[4..]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| (be32(c) as usize, be32(&c[4..]) as usize))
        .collect();
    let total: usize = blocks.iter().map(|b| b.1).sum();
    let ordered = blocks.windows(2).all(|w| w[0].0 < w[1].0);
    (total == count && ordered && blocks.first()?.0 == HEADER_LEN).then_some(blocks)
}

/// Entries per part at least when an index without an offset table is cut
/// into parts by [`scan_blocks`].
const SCAN_PER_PART: usize = 8192;
/// Most parts [`scan_blocks`] cuts an index into.
const SCAN_MAX_PARTS: usize = 8;

/// Cuts the entries of a version 2 or 3 index that has no offset table into
/// parts for several threads: a quick walk over the entry headers finds
/// where entries start, since the length of an entry follows from its name
/// length. `None` when the index is too small or the threads are not
/// wanted, and when anything looks odd (long names, a truncated entry, a
/// count that does not fit): the sequential parse then finds and reports
/// the error.
fn scan_blocks(
    body: &[u8],
    kind: HashKind,
    version: u32,
    count: usize,
    threads: usize,
) -> Option<Vec<(usize, usize)>> {
    if version == 4 || threads == 1 || count < 2 * SCAN_PER_PART {
        return None;
    }
    let cpus = if threads == 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    } else {
        threads
    };
    let parts = cpus.min(SCAN_MAX_PARTS).min(count / SCAN_PER_PART);
    if parts < 2 {
        return None;
    }
    let hash_len = kind.byte_len();
    let min_entry = STAT_LEN + hash_len + 2;
    let per_part = count.div_ceil(parts);
    let mut blocks = Vec::with_capacity(parts);
    let mut pos = HEADER_LEN;
    let mut left = count;
    while left > 0 {
        let n = per_part.min(left);
        blocks.push((pos, n));
        for _ in 0..n {
            let flags = be16(body.get(pos + STAT_LEN + hash_len..pos + min_entry)?);
            let name_len = usize::from(flags & bits::NAME_MASK);
            if name_len == usize::from(bits::NAME_MASK) {
                return None;
            }
            let header = if flags & bits::EXTENDED != 0 {
                min_entry + 2
            } else {
                min_entry
            };
            pos += (header + name_len + 8) & !7;
            if pos > body.len() {
                return None;
            }
        }
        left -= n;
    }
    Some(blocks)
}

/// Parses the entries block by block on several threads. Each thread
/// writes its entries straight into their places in the result.
fn parse_threaded(
    body: &[u8],
    kind: HashKind,
    version: u32,
    blocks: &[(usize, usize)],
    threads: usize,
) -> Result<(Vec<Entry>, usize), Error> {
    let threads = match threads {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
        n => n,
    }
    .clamp(1, blocks.len());
    let per_thread = blocks.len().div_ceil(threads);
    let total: usize = blocks.iter().map(|b| b.1).sum();
    let mut entries: Vec<Entry> = Vec::with_capacity(total);
    // (Result of the last block's end, entries written) per thread.
    type Part = (Result<usize, Error>, usize);
    let results: Vec<Part> = {
        let mut rest = &mut entries.spare_capacity_mut()[..total];
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for chunk in blocks.chunks(per_thread) {
                let room: usize = chunk.iter().map(|b| b.1).sum();
                let (mine, tail) = rest.split_at_mut(room);
                rest = tail;
                handles.push(s.spawn(move || -> Part {
                    let mut written = 0;
                    let mut end = Ok(0);
                    for &(offset, count) in chunk {
                        let mut sink = |e: Entry| {
                            mine[written].write(e);
                            written += 1;
                        };
                        end = parse_entries(&mut sink, body, offset, count, kind, version, true);
                        if end.is_err() {
                            break;
                        }
                    }
                    (end, written)
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or((Err(Error::Corrupt("entry block")), 0)))
                .collect::<Vec<Part>>()
        })
    };
    if let Some(bad) = results.iter().position(|r| r.0.is_err()) {
        // Free what the threads wrote, then report the first error in
        // file order.
        let spare = entries.spare_capacity_mut();
        let mut at = 0;
        for (chunk, (_, written)) in blocks.chunks(per_thread).zip(&results) {
            for slot in &mut spare[at..at + written] {
                // SAFETY: the thread wrote exactly the first `written`
                // slots of its range and nothing else touched them.
                unsafe { slot.assume_init_drop() };
            }
            at += chunk.iter().map(|b| b.1).sum::<usize>();
        }
        return Err(results
            .into_iter()
            .nth(bad)
            .and_then(|r| r.0.err())
            .unwrap_or(Error::Corrupt("entry block")));
    }
    // SAFETY: every thread parsed all the entries of its blocks (no error),
    // so the first `total` slots, which are the threads' ranges one after
    // the other, are all written.
    unsafe { entries.set_len(total) };
    let end = results
        .last()
        .and_then(|r| r.0.as_ref().ok().copied())
        .unwrap_or(HEADER_LEN);
    Ok((entries, end))
}
