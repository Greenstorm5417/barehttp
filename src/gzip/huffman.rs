//! Canonical Huffman decode tables from code lengths (RFC 1951 §3.2.2).
//!
//! Each alphabet is one flat `u32` array: a primary table indexed by the next
//! `root` stream bits, followed by subtables for longer codes. An entry already
//! holds everything its symbol needs (literal byte, or length/distance base plus
//! extra-bit count), so decoding a symbol is one or two loads:
//!
//! | bits   | meaning                                                             |
//! |--------|---------------------------------------------------------------------|
//! | 31     | [`LITERAL`]                                                         |
//! | 16..31 | literal byte, length / distance base, or subtable offset            |
//! | 15     | [`EXCEPTIONAL`]: subtable link, end of block, or unused code        |
//! | 14, 13 | [`SUBTABLE`], [`END_OF_BLOCK`]                                      |
//! | 8..12  | code bits in this table (subtable link: index width of the subtable)|
//! | 0..8   | bits to consume: code bits + extra bits (subtable link: root bits)  |

#![allow(clippy::indexing_slicing)] // `const fn` table code; bounds argued at each site

use alloc::vec::Vec;

pub(super) const LITERAL: u32 = 1 << 31;
pub(super) const EXCEPTIONAL: u32 = 1 << 15;
pub(super) const SUBTABLE: u32 = 1 << 14;
pub(super) const END_OF_BLOCK: u32 = 1 << 13;

/// Unused code point: exceptional, but neither a link nor end of block.
const INVALID: u32 = EXCEPTIONAL;

const MAX_BITS: usize = 15;

/// Primary index width for literal/length codes.
const LIT_ROOT: usize = 9;
/// Primary index width for distance codes.
const DIST_ROOT: usize = 8;

/// Table storage. zlib's `enough.c` puts the worst complete codes at 852 entries
/// (286 symbols, root 9) and 402 (32 symbols, root 8); the rest is headroom for
/// the two reserved literal symbols and for incomplete codes, whose last subtable
/// is padded. `build` fails cleanly if a hostile code still needs more.
const LIT_SIZE: usize = 1024;
const DIST_SIZE: usize = 512;

/// Symbol payloads for the literal/length alphabet (RFC 1951 §3.2.5), before the
/// code length is merged in. Also serves the code-length alphabet, whose symbols
/// 0..=18 come out as "literals".
static LIT_SYMBOLS: [u32; 288] = {
  let mut t = [INVALID; 288];
  let mut sym = 0;
  while sym < 256 {
    t[sym as usize] = LITERAL | (sym << 16);
    sym += 1;
  }
  t[256] = EXCEPTIONAL | END_OF_BLOCK;
  let mut base = 3;
  let mut i = 0;
  while i < 28 {
    let extra = if i < 8 {
      0
    } else {
      (i >> 2) - 1
    };
    t[257 + i as usize] = (base << 16) | extra;
    base += 1 << extra;
    i += 1;
  }
  t[285] = 258 << 16;
  t
};

/// Symbol payloads for the distance alphabet; 30 and 31 are reserved.
static DIST_SYMBOLS: [u32; 32] = {
  let mut t = [INVALID; 32];
  let mut base = 1;
  let mut i = 0;
  while i < 30 {
    let extra = if i < 4 {
      0
    } else {
      (i >> 1) - 1
    };
    t[i as usize] = (base << 16) | extra;
    base += 1 << extra;
    i += 1;
  }
  t
};

/// Fixed-block tables (RFC 1951 §3.2.6), built at compile time.
static FIXED_LIT: [u32; 512] = {
  let mut lens = [8u8; 288];
  let mut i = 144;
  while i < 280 {
    lens[i] = if i < 256 {
      9
    } else {
      7
    };
    i += 1;
  }
  let mut t = [0; 512];
  assert!(build(&mut t, &lens, &LIT_SYMBOLS, 9).is_some());
  t
};
static FIXED_DIST: [u32; 32] = {
  let mut t = [0; 32];
  assert!(build(&mut t, &[5; 32], &DIST_SYMBOLS, 5).is_some());
  t
};

/// Borrowed decode table for one alphabet.
#[derive(Clone, Copy)]
pub(super) struct Table<'a> {
  entries: &'a [u32],
  /// `(1 << root) - 1`.
  mask: usize,
}

impl Table<'_> {
  /// Entry for the next stream bits (lowest bit first).
  #[inline(always)]
  #[allow(clippy::cast_possible_truncation)] // masked to ≤ 9 bits
  pub(super) const fn root(
    self,
    bits: u64,
  ) -> u32 {
    // `build` fills all `1 << root` primary entries, so this is in range.
    self.entries[bits as usize & self.mask]
  }

  /// Follow a [`SUBTABLE`] link; `bits` must already be past the root bits.
  #[inline(always)]
  #[allow(clippy::cast_possible_truncation)] // masked to ≤ 7 bits
  pub(super) const fn sub(
    self,
    link: u32,
    bits: u64,
  ) -> u32 {
    let index = bits as usize & ((1 << code_bits(link)) - 1);
    // `build` only writes links to subtables it has fully filled.
    self.entries[(link >> 16) as usize + index]
  }
}

/// Total bits an entry consumes, extra bits included.
#[inline(always)]
pub(super) const fn total_bits(entry: u32) -> u32 {
  entry & 0xff
}

#[inline(always)]
const fn code_bits(entry: u32) -> u32 {
  (entry >> 8) & 0xf
}

/// Length or distance of a non-literal entry; `bits` still starts at its code.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)] // base < 2^15 plus at most 13 extra bits
pub(super) const fn value(
  entry: u32,
  bits: u64,
) -> usize {
  let extra = (bits & ((1 << total_bits(entry)) - 1)) >> code_bits(entry);
  (entry >> 16) as usize + extra as usize
}

pub(super) const FIXED: (Table<'static>, Table<'static>) = (
  Table {
    entries: &FIXED_LIT,
    mask: FIXED_LIT.len() - 1,
  },
  Table {
    entries: &FIXED_DIST,
    mask: FIXED_DIST.len() - 1,
  },
);

/// Storage for the dynamic tables, reused by every block of a stream: literal
/// table first, distance table from [`LIT_SIZE`] on. A `Vec`, so the 6 KiB are
/// zeroed on the heap and never pass through the stack.
pub(super) struct DynamicTables(Vec<u32>);

impl DynamicTables {
  pub(super) fn new() -> Self {
    Self(alloc::vec![0; LIT_SIZE + DIST_SIZE])
  }

  /// Code-length alphabet (RFC 1951 §3.2.7). Borrows the literal storage.
  pub(super) fn code_lengths(
    &mut self,
    lens: &[u8; 19],
  ) -> Option<Table<'_>> {
    let (lit, _) = self.0.split_at_mut(LIT_SIZE);
    let mask = build(lit, lens, &LIT_SYMBOLS, 7)?;
    Some(Table { entries: lit, mask })
  }

  /// Literal/length and distance tables for one dynamic block.
  pub(super) fn block(
    &mut self,
    lit_lens: &[u8],
    dist_lens: &[u8],
  ) -> Option<(Table<'_>, Table<'_>)> {
    let (lit, dist) = self.0.split_at_mut(LIT_SIZE);
    let lit_mask = build(lit, lit_lens, &LIT_SYMBOLS, LIT_ROOT)?;
    let dist_mask = build(dist, dist_lens, &DIST_SYMBOLS, DIST_ROOT)?;
    Some((
      Table {
        entries: lit,
        mask: lit_mask,
      },
      Table {
        entries: dist,
        mask: dist_mask,
      },
    ))
  }
}

/// Build one alphabet into `table` and return its primary index mask.
///
/// `None` when the lengths are over-subscribed (no such prefix code exists) or
/// do not fit. Incomplete codes are accepted; hitting an unassigned code yields
/// an [`INVALID`] entry at decode time.
#[allow(clippy::cast_possible_truncation, clippy::cast_lossless)] // lengths ≤ 15, table offsets < 2^11
const fn build(
  table: &mut [u32],
  lens: &[u8],
  symbols: &[u32],
  max_root: usize,
) -> Option<usize> {
  if lens.len() > symbols.len() || lens.len() > 288 {
    return None;
  }
  let mut count = [0u16; MAX_BITS + 1];
  let mut i = 0;
  while i < lens.len() {
    if lens[i] as usize > MAX_BITS {
      return None;
    }
    count[lens[i] as usize] += 1;
    i += 1;
  }

  // Symbols ordered by (length, value): canonical code order. Kraft check on the way.
  let mut offsets = [0u16; MAX_BITS + 2];
  let mut space = 1i32;
  let mut max_len = 1;
  let mut len = 1;
  while len <= MAX_BITS {
    space = (space << 1) - count[len] as i32;
    if space < 0 {
      return None;
    }
    if count[len] != 0 {
      max_len = len;
    }
    offsets[len + 1] = offsets[len] + count[len];
    len += 1;
  }
  let used = offsets[MAX_BITS + 1] as usize;
  let mut sorted = [0u16; 288];
  i = 0;
  while i < lens.len() {
    let l = lens[i] as usize;
    if l != 0 {
      sorted[offsets[l] as usize] = i as u16;
      offsets[l] += 1;
    }
    i += 1;
  }

  let root = if max_len < max_root {
    max_len
  } else {
    max_root
  };
  let root_size = 1usize << root;
  if root_size > table.len() {
    return None;
  }
  // The primary table starts as one unassigned slot and doubles with the code
  // length: copying the lower half repeats every shorter code (and every gap) at
  // its new period, so each symbol is stored just once.
  table[0] = INVALID;
  let mut filled = 1usize;
  let incomplete = space != 0;

  let mut end = root_size;
  let mut sub_start = 0;
  // Low `root` bits of the codes in the open subtable (none yet).
  let mut sub_prefix = usize::MAX;
  // Canonical code, bit-reversed so it matches LSB-first stream bits.
  let mut code = 0usize;
  let mut next = 0;
  len = 1;
  while next < used {
    while count[len] == 0 {
      len += 1;
    }
    while filled < root_size && filled >> len == 0 {
      filled = double(table, filled);
    }
    let payload = symbols[sorted[next] as usize];
    if len <= root {
      table[code] = payload + len as u32 * 0x101;
    } else {
      let prefix = code & (root_size - 1);
      if prefix != sub_prefix {
        // Open the smallest subtable that the remaining codes can fill.
        sub_prefix = prefix;
        sub_start = end;
        let mut sub_bits = len - root;
        let mut left = 1i32 << sub_bits;
        while root + sub_bits < max_len {
          left -= count[root + sub_bits] as i32;
          if left <= 0 {
            break;
          }
          sub_bits += 1;
          left <<= 1;
        }
        end += 1 << sub_bits;
        if end > table.len() {
          return None;
        }
        if incomplete {
          fill(table, sub_start, end, 1, INVALID);
        }
        table[prefix] = ((sub_start as u32) << 16) | EXCEPTIONAL | SUBTABLE | ((sub_bits as u32) << 8) | root as u32;
      }
      let sub_len = len - root;
      let entry = payload + sub_len as u32 * 0x101;
      fill(table, sub_start + (code >> root), end, 1 << sub_len, entry);
    }
    count[len] -= 1;
    next += 1;

    // Increment the reversed code: carry runs from bit `len - 1` downwards.
    let mut bit = 1usize << (len - 1);
    while code & bit != 0 {
      code ^= bit;
      bit >>= 1;
    }
    code |= bit;
  }
  // Only an alphabet without any codes gets here with doubling left to do.
  while filled < root_size {
    filled = double(table, filled);
  }
  Some(root_size - 1)
}

/// Repeat `table[..len]` right after itself and return the new length.
const fn double(
  table: &mut [u32],
  len: usize,
) -> usize {
  let (low, rest) = table.split_at_mut(len);
  let (high, _) = rest.split_at_mut(len);
  high.copy_from_slice(low);
  len << 1
}

/// `table[at..end].step_by(step) = entry` (callers keep `end <= table.len()`).
///
/// Narrowing to `end` first lets the compiler drop the per-store bounds check.
#[inline(always)]
const fn fill(
  table: &mut [u32],
  mut at: usize,
  end: usize,
  step: usize,
  entry: u32,
) {
  let (slots, _) = table.split_at_mut(end);
  while at < slots.len() {
    slots[at] = entry;
    at += step;
  }
}

#[cfg(test)]
mod huffman_tests {
  #![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
  use super::*;

  fn decode(
    t: Table<'_>,
    bits: u64,
  ) -> u32 {
    let e = t.root(bits);
    if e & SUBTABLE == 0 {
      return e;
    }
    t.sub(e, bits >> total_bits(e))
  }

  /// Every code of every length must decode to its own symbol whatever follows it.
  #[test]
  fn subtables_decode_every_code() {
    // Complete code using all lengths 1..=15 (two of the longest).
    let mut lens: Vec<u8> = (1..=15).collect();
    lens.push(15);
    let mut tables = DynamicTables::new();
    let (lit, _) = tables.block(&lens, &[]).unwrap();
    for (sym, &len) in lens.iter().enumerate() {
      // Canonical codes here are `len - 1` ones then a zero (all ones for the last).
      let code = if sym == 15 {
        0x7fff
      } else {
        (1u64 << sym) - 1
      };
      for tail in [0u64, u64::MAX] {
        let e = decode(lit, code | (tail << len));
        assert_eq!(e & LITERAL, LITERAL);
        assert_eq!((e >> 16) & 0xff, sym as u32);
      }
    }
  }

  #[test]
  fn rejects_oversubscribed_and_flags_unassigned() {
    let mut tables = DynamicTables::new();
    assert!(tables.block(&[1, 1, 1], &[]).is_none());
    // Single 1-bit distance code (legal, incomplete): `0` decodes, `1` is invalid.
    let (_, dist) = tables.block(&[1, 1], &[1]).unwrap();
    assert_eq!(value(dist.root(0), 0), 1);
    assert_eq!(dist.root(1), INVALID);
    // No codes at all: everything is invalid.
    let (_, none) = tables.block(&[1, 1], &[0]).unwrap();
    assert_eq!((none.root(0), none.root(1)), (INVALID, INVALID));
  }

  #[test]
  fn symbol_payloads_match_rfc_tables() {
    assert_eq!(LIT_SYMBOLS[257], 3 << 16);
    assert_eq!(LIT_SYMBOLS[265], (11 << 16) | 1);
    assert_eq!(LIT_SYMBOLS[284], (227 << 16) | 5);
    assert_eq!(LIT_SYMBOLS[285], 258 << 16);
    assert_eq!(DIST_SYMBOLS[4], (5 << 16) | 1);
    assert_eq!(DIST_SYMBOLS[29], (24577 << 16) | 0xd);
    assert_eq!(DIST_SYMBOLS[30], INVALID);
  }
}
