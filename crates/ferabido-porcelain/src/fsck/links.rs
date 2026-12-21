// SPDX-License-Identifier: MIT
//! The links of all objects of a run, stored compactly.
//!
//! A repository has billions of links: every version of a tree links all
//! of its entries, and a directory of thousands of entries changes one
//! entry per commit. A short list is stored as it is. A long one is cut
//! into pieces where the content says so (after a value whose mix has its
//! low bits zero), so that two versions of a tree that differ in one entry
//! are cut alike everywhere else; each piece is stored once. The list of
//! the numbers of the pieces is cut the same way while it is long, so a
//! long list is a small tree of shared pieces.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// Lists of up to this many values are stored as they are.
const SHORT: usize = 16;
/// A piece of links ends after a link whose mix has these bits zero (16
/// links on average)...
const CUT_LINKS: u32 = 15;
/// ...a piece of piece numbers after 8 numbers on average. (On
/// homebrew-core, 2.2 billion links take 72 million numbers in 3 million
/// pieces; longer pieces or lists kept whole took 103 million.)
const CUT_PIECES: u32 = 7;
/// A piece ends after this many values whatever they are.
const MAX_PIECE: usize = 512;
/// A stored length: the number of values, and from this bit up the level
/// of what they are (0: links, n: pieces of level n).
const LEVEL_SHIFT: u32 = 28;
const LEN_MASK: u32 = (1 << LEVEL_SHIFT) - 1;

/// Numbers in a growing store, in blocks of a fixed size: a vector would
/// hold the old and the grown copy at once every time it grows.
#[derive(Default)]
struct Blocks {
    blocks: Vec<Vec<u32>>,
    len: usize,
}

impl Blocks {
    /// Numbers per block (1 MiB).
    const BLOCK: usize = 1 << 18;

    fn push_all(&mut self, values: &[u32]) -> u32 {
        let start = self.len;
        for &v in values {
            if self.len % Self::BLOCK == 0 {
                self.blocks.push(Vec::with_capacity(Self::BLOCK));
            }
            if let Some(b) = self.blocks.last_mut() {
                b.push(v);
            }
            self.len += 1;
        }
        assert!(self.len <= u32::MAX as usize, "too many links");
        start as u32
    }

    fn get(&self, i: usize) -> u32 {
        self.blocks[i / Self::BLOCK][i % Self::BLOCK]
    }

    fn eq_at(&self, start: usize, values: &[u32]) -> bool {
        values
            .iter()
            .enumerate()
            .all(|(i, &v)| self.get(start + i) == v)
    }
}

/// A hasher for keys that are hashes already.
#[derive(Default)]
struct Ident(u64);

impl Hasher for Ident {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only u64 keys")
    }
    fn write_u32(&mut self, v: u32) {
        // The table takes its control bits from the top.
        self.0 = u64::from(v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// Where the links of one object are: what [`Links::add`] returns.
#[derive(Clone, Copy, Default)]
pub(super) struct Span {
    start: u32,
    len: u32,
}

impl Span {
    fn level(self) -> u32 {
        self.len >> LEVEL_SHIFT
    }
}

/// The links of all objects.
#[derive(Default)]
pub(super) struct Links {
    /// Short lists and the pieces, one after the other.
    values: Blocks,
    /// Per piece: where it starts in `values`, its length and its level
    /// (1: links, n: numbers of pieces of level n - 1).
    piece_start: Vec<u32>,
    piece_len: Vec<u16>,
    piece_level: Vec<u8>,
    /// The pieces by 32 bits of the hash of their content and level (a
    /// piece whose bits are taken by another one is stored again).
    by_hash: HashMap<u32, u32, BuildHasherDefault<Ident>>,
    /// The lists of piece numbers being built.
    scratch: [Vec<u32>; 2],
}

impl Links {
    /// Store `codes`; `pieces`: whether a long list may be cut into
    /// shared pieces (else it is stored as it is, at consecutive indexes,
    /// see [`Links::raw_index`]).
    pub(super) fn add(&mut self, codes: &[u32], pieces: bool) -> Span {
        assert!(codes.len() <= LEN_MASK as usize, "too many links");
        if !pieces || codes.len() <= SHORT {
            return Span {
                start: self.values.push_all(codes),
                len: codes.len() as u32,
            };
        }
        let [mut cur, mut next] = std::mem::take(&mut self.scratch);
        cur.clear();
        self.cut(codes, 1, &mut cur);
        let mut level = 1;
        while cur.len() > SHORT {
            next.clear();
            self.cut(&cur, level + 1, &mut next);
            std::mem::swap(&mut cur, &mut next);
            level += 1;
        }
        let span = Span {
            start: self.values.push_all(&cur),
            len: cur.len() as u32 | level << LEVEL_SHIFT,
        };
        self.scratch = [cur, next];
        span
    }

    /// Cut `values` into pieces of `level`, their numbers to `out`.
    fn cut(&mut self, values: &[u32], level: u32, out: &mut Vec<u32>) {
        let mask = if level == 1 { CUT_LINKS } else { CUT_PIECES };
        let mut from = 0;
        let mut h = u64::from(level);
        for (i, &v) in values.iter().enumerate() {
            h = (h.rotate_left(5) ^ u64::from(v)).wrapping_mul(0x517c_c1b7_2722_0a95);
            let end = i + 1;
            if (v.wrapping_mul(0x9e37_79b1) >> 26) & mask == 0
                || end - from == MAX_PIECE
                || end == values.len()
            {
                out.push(self.piece(&values[from..end], level, h));
                from = end;
                h = u64::from(level);
            }
        }
    }

    /// The number of the piece with these values, stored if new.
    fn piece(&mut self, values: &[u32], level: u32, h: u64) -> u32 {
        let h = h ^ (values.len() as u64) << 48;
        let h = (h >> 32) as u32 ^ h as u32;
        if let Some(&p) = self.by_hash.get(&h) {
            let i = p as usize;
            if u32::from(self.piece_level[i]) == level
                && usize::from(self.piece_len[i]) == values.len()
                && self.values.eq_at(self.piece_start[i] as usize, values)
            {
                return p;
            }
        }
        let p = self.piece_start.len() as u32;
        let start = self.values.push_all(values);
        self.piece_start.push(start);
        self.piece_len.push(values.len() as u16);
        self.piece_level.push(level as u8);
        // A colliding hash keeps the piece stored first.
        self.by_hash.entry(h).or_insert(p);
        p
    }

    /// Call `f` with the links of `span`, in order.
    pub(super) fn for_each(&self, span: Span, f: &mut impl FnMut(u32)) {
        let start = span.start as usize;
        let level = span.level();
        for i in start..start + (span.len & LEN_MASK) as usize {
            let v = self.values.get(i);
            if level == 0 {
                f(v);
            } else {
                self.piece_each(v as usize, f);
            }
        }
    }

    fn piece_each(&self, p: usize, f: &mut impl FnMut(u32)) {
        let at = self.piece_start[p] as usize;
        let leaf = self.piece_level[p] == 1;
        for i in at..at + usize::from(self.piece_len[p]) {
            let v = self.values.get(i);
            if leaf {
                f(v);
            } else {
                self.piece_each(v as usize, f);
            }
        }
    }

    /// Call `f` with the links of `span` in order, but skip the pieces
    /// marked in `seen` and mark the others: a piece met again names the
    /// same objects, which a walk has handled already.
    pub(super) fn for_each_new(&self, span: Span, seen: &mut Vec<bool>, f: &mut impl FnMut(u32)) {
        let level = span.level();
        if level != 0 && seen.len() < self.piece_start.len() {
            seen.resize(self.piece_start.len(), false);
        }
        let start = span.start as usize;
        for i in start..start + (span.len & LEN_MASK) as usize {
            let v = self.values.get(i);
            if level == 0 {
                f(v);
            } else {
                self.piece_new(v as usize, seen, f);
            }
        }
    }

    fn piece_new(&self, p: usize, seen: &mut [bool], f: &mut impl FnMut(u32)) {
        if std::mem::replace(&mut seen[p], true) {
            return;
        }
        let at = self.piece_start[p] as usize;
        let leaf = self.piece_level[p] == 1;
        for i in at..at + usize::from(self.piece_len[p]) {
            let v = self.values.get(i);
            if leaf {
                f(v);
            } else {
                self.piece_new(v as usize, seen, f);
            }
        }
    }

    /// The index of link `i` of a span stored as it is.
    pub(super) fn raw_index(span: Span, i: usize) -> usize {
        debug_assert!(span.level() == 0);
        span.start as usize + i
    }

    /// The pieces are not looked up after the links are stored.
    pub(super) fn done_adding(&mut self) {
        self.by_hash = HashMap::default();
        self.scratch = Default::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(seed: u32, n: usize) -> Vec<u32> {
        (0..n as u32)
            .map(|i| (i ^ seed).wrapping_mul(2_654_435_761) >> 2)
            .collect()
    }

    fn all(l: &Links, s: Span) -> Vec<u32> {
        let mut out = Vec::new();
        l.for_each(s, &mut |c| out.push(c));
        out
    }

    #[test]
    fn lists_come_back_in_order() {
        let mut l = Links::default();
        let a = codes(1, 3);
        let b = codes(2, 50_000);
        let mut c = b.clone();
        c[25_000] ^= 1;
        c.insert(10, 7);
        let empty: Vec<u32> = Vec::new();
        let sa = l.add(&a, true);
        let sb = l.add(&b, true);
        assert!(sb.level() >= 2);
        let before = l.values.len;
        let sc = l.add(&c, true);
        let stored = l.values.len - before;
        let se = l.add(&empty, true);
        let sr = l.add(&b, false);
        l.done_adding();
        assert_eq!(all(&l, sa), a);
        assert_eq!(all(&l, sb), b);
        assert_eq!(all(&l, sc), c);
        assert!(all(&l, se).is_empty());
        assert_eq!(all(&l, sr), b);
        assert_eq!(Links::raw_index(sr, 3), sr.start as usize + 3);
        // The second version shares all but a few pieces with the first.
        assert!(stored < 8 * MAX_PIECE, "{stored}");
        // A walk meets the shared pieces once.
        let mut seen = Vec::new();
        let mut met = Vec::new();
        l.for_each_new(sb, &mut seen, &mut |c| met.push(c));
        assert_eq!(met, b);
        met.clear();
        l.for_each_new(sc, &mut seen, &mut |c| met.push(c));
        assert!(
            !met.is_empty() && met.len() < 4 * MAX_PIECE,
            "{}",
            met.len()
        );
        assert!(met.contains(&7) && met.contains(&c[25_001]));
        met.clear();
        l.for_each_new(sa, &mut seen, &mut |c| met.push(c));
        assert_eq!(met, a);
    }

    #[test]
    fn a_run_without_cuts_is_cut_at_the_maximum() {
        let mut l = Links::default();
        // The same code over and over: never a cut by content.
        let same = vec![1u32; 3 * MAX_PIECE + 5];
        let s = l.add(&same, true);
        assert_eq!(all(&l, s), same);
        assert!(l.values.len <= MAX_PIECE + 5 + 4);
    }
}
