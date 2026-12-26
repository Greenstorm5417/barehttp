//! Raw DEFLATE inflate (RFC 1951).

use super::DecompressError;
use super::bit::BitReader;
use super::huffman::{self, DynamicTables, END_OF_BLOCK, EXCEPTIONAL, LITERAL, SUBTABLE, Table, total_bits, value};
use alloc::vec::Vec;

/// Code-length alphabet order (RFC 1951 §3.2.7).
const CL_ORDER: [u8; 19] = [
  16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Longest match (RFC 1951 §3.2.5).
const MAX_MATCH: usize = 258;
/// Matches are copied in blocks of this size, possibly overshooting their end.
const COPY_BLOCK: usize = 16;
/// Output room one [`decode_fast`] step may touch: two literals, a match, overshoot.
const FAST_ROOM: usize = 2 + MAX_MATCH + COPY_BLOCK;
/// Input bytes one [`decode_fast`] step may load (two 8-byte refills).
const FAST_INPUT: usize = 16;

/// Output is zero-initialised this much at a time, just ahead of the decoder:
/// the memory is still in cache when it is overwritten, and a lying size hint
/// cannot make us touch pages the stream never fills.
const WINDOW_STEP: usize = 32 * 1024;

/// Heuristic output capacity. Tiny members stay small; typical HTTP gzip is
/// well under 32:1, so larger members skip realloc during literal/match copies.
fn initial_capacity(
  data_len: usize,
  max_out: usize,
  hint: Option<usize>,
) -> usize {
  // Trusted-enough size hint (gzip ISIZE): exact allocation, no regrowth and no
  // slack. Bounded like a real bomb would be: `max_out` and DEFLATE's maximum
  // expansion (~1032:1), so a lying trailer cannot over-allocate further.
  if let Some(h) = hint
    && h <= max_out
    && h <= data_len.saturating_mul(1032)
  {
    return h;
  }
  let scaled = if data_len < 48 {
    data_len.saturating_mul(4).max(64)
  } else {
    data_len.saturating_mul(32).max(256)
  };
  scaled.min(max_out).min(64 * 1024)
}

/// Decoded bytes are `buf[..pos]`; the rest of `buf` is zeroed scratch.
struct Output<'a> {
  buf: &'a mut Vec<u8>,
  pos: usize,
  max: usize,
}

impl Output<'_> {
  /// Make `buf[pos..pos + n]` writable, or fail if that would pass the limit.
  #[inline]
  fn reserve(
    &mut self,
    n: usize,
  ) -> Result<(), DecompressError> {
    if n > self.buf.len() - self.pos {
      self.grow(n)?;
    }
    Ok(())
  }

  #[cold]
  fn grow(
    &mut self,
    n: usize,
  ) -> Result<(), DecompressError> {
    if n > self.max - self.pos {
      return Err(DecompressError::LimitExceeded);
    }
    let need = self.pos + n;
    let cap = self.buf.capacity();
    if need > cap {
      // Half again, not `Vec`'s doubling: less slack, and never past the limit.
      let target = need.max((cap + (cap >> 1)).min(self.max));
      self.buf.reserve_exact(target - self.buf.len());
    }
    self.extend_window(need);
    Ok(())
  }

  /// Zero up to [`WINDOW_STEP`] more bytes (at least up to `need`) of capacity.
  fn extend_window(
    &mut self,
    need: usize,
  ) {
    let len = (self.buf.len() + WINDOW_STEP)
      .min(self.buf.capacity())
      .min(self.max)
      .max(need);
    self.buf.resize(len, 0);
  }

  fn push_slice(
    &mut self,
    bytes: &[u8],
  ) -> Result<(), DecompressError> {
    self.reserve(bytes.len())?;
    let end = self.pos + bytes.len();
    if let Some(dst) = self.buf.get_mut(self.pos..end) {
      dst.copy_from_slice(bytes);
    }
    self.pos = end;
    Ok(())
  }

  #[inline]
  fn push(
    &mut self,
    byte: u8,
  ) -> Result<(), DecompressError> {
    self.reserve(1)?;
    if let Some(slot) = self.buf.get_mut(self.pos) {
      *slot = byte;
    }
    self.pos += 1;
    Ok(())
  }

  /// Copy a match, overshooting its end only within the zeroed scratch.
  fn copy_match(
    &mut self,
    distance: usize,
    length: usize,
  ) -> Result<(), DecompressError> {
    let src = self
      .pos
      .checked_sub(distance)
      .ok_or(DecompressError::InvalidInput)?;
    self.reserve(length)?;
    if self.buf.len() - self.pos >= length + COPY_BLOCK {
      copy_match_fast(self.buf, self.pos, distance, length);
      self.pos += length;
      return Ok(());
    }
    // `buf[src..pos]` repeats with period `distance`, so each round may copy
    // everything written so far.
    let end = self.pos + length;
    while self.pos < end {
      let n = (self.pos - src).min(end - self.pos);
      self.buf.copy_within(src..src + n, self.pos);
      self.pos += n;
    }
    Ok(())
  }
}

/// Inflate a raw DEFLATE stream into `out` (cleared first; capacity reused).
///
/// Returns bytes of `data` consumed. `hint` is an untrusted guess at the output
/// size. On error `out` may hold a partial payload.
pub(super) fn inflate(
  data: &[u8],
  max_out: usize,
  out: &mut Vec<u8>,
  hint: Option<usize>,
) -> Result<usize, DecompressError> {
  out.clear();
  out.reserve_exact(initial_capacity(data.len(), max_out, hint));
  let mut output = Output {
    buf: out,
    pos: 0,
    max: max_out,
  };
  let result = inflate_blocks(data, &mut output);
  let len = output.pos;
  out.truncate(len);
  result
}

fn inflate_blocks(
  data: &[u8],
  out: &mut Output<'_>,
) -> Result<usize, DecompressError> {
  let mut bits = BitReader::new(data);
  // Lazy: fixed/stored-only members never allocate dynamic tables.
  let mut tables: Option<DynamicTables> = None;
  loop {
    let last = bits.get_bits(1)? != 0;
    match bits.get_bits(2)? {
      0 => inflate_stored(&mut bits, out)?,
      1 => {
        let (lit, dist) = huffman::FIXED;
        inflate_compressed(&mut bits, out, lit, dist)?;
      },
      2 => {
        let storage = tables.get_or_insert_with(DynamicTables::new);
        let (lit, dist) = read_dynamic_tables(&mut bits, storage)?;
        inflate_compressed(&mut bits, out, lit, dist)?;
      },
      _ => return Err(DecompressError::InvalidInput),
    }
    if last {
      bits.align_to_byte();
      return Ok(bits.byte_pos());
    }
  }
}

fn inflate_stored(
  bits: &mut BitReader<'_>,
  out: &mut Output<'_>,
) -> Result<(), DecompressError> {
  let &[l0, l1, n0, n1] = bits.take_bytes(4)? else {
    return Err(DecompressError::InvalidInput);
  };
  let stored_len = u16::from_le_bytes([l0, l1]);
  if stored_len != !u16::from_le_bytes([n0, n1]) {
    return Err(DecompressError::InvalidInput);
  }
  let len = usize::from(stored_len);
  // Limit before input: an over-long block is `LimitExceeded` even if truncated.
  if len > out.max - out.pos {
    return Err(DecompressError::LimitExceeded);
  }
  out.push_slice(bits.take_bytes(len)?)
}

/// Dynamic block header (RFC 1951 §3.2.7).
fn read_dynamic_tables<'t>(
  bits: &mut BitReader<'_>,
  tables: &'t mut DynamicTables,
) -> Result<(Table<'t>, Table<'t>), DecompressError> {
  let lit_n = bits.get_bits(5)? + 257;
  let total = lit_n + bits.get_bits(5)? + 1;
  let cl_n = bits.get_bits(4)? + 4;

  let mut cl_lens = [0u8; 19];
  for &sym in CL_ORDER.iter().take(cl_n) {
    let len = bits.get_bits(3)?;
    if let Some(slot) = cl_lens.get_mut(usize::from(sym)) {
      *slot = u8::try_from(len).unwrap_or(0);
    }
  }
  let cl = tables
    .code_lengths(&cl_lens)
    .ok_or(DecompressError::InvalidInput)?;

  // At most 288 literal/length and 32 distance lengths.
  let mut lens = [0u8; 320];
  let mut n = 0;
  while n < total {
    // A code and its repeat count take at most 7 + 7 bits.
    if bits.available() < 14 {
      bits.refill();
    }
    let entry = cl.root(bits.peek());
    if entry & LITERAL == 0 || total_bits(entry) > bits.available() {
      return Err(DecompressError::InvalidInput);
    }
    bits.consume(total_bits(entry));
    let sym = literal(entry);
    if sym < 16 {
      if let Some(slot) = lens.get_mut(n) {
        *slot = sym;
      }
      n += 1;
      continue;
    }
    let (len, repeat) = match sym {
      16 => {
        let prev = n.checked_sub(1).and_then(|p| lens.get(p).copied());
        (prev.ok_or(DecompressError::InvalidInput)?, bits.get_bits(2)? + 3)
      },
      17 => (0, bits.get_bits(3)? + 3),
      _ => (0, bits.get_bits(7)? + 11),
    };
    if repeat > total - n {
      return Err(DecompressError::InvalidInput);
    }
    if let Some(run) = lens.get_mut(n..n + repeat) {
      run.fill(len);
    }
    n += repeat;
  }

  let (lit_lens, dist_lens) = lens
    .get(..total)
    .and_then(|l| l.split_at_checked(lit_n))
    .ok_or(DecompressError::InvalidInput)?;
  tables
    .block(lit_lens, dist_lens)
    .ok_or(DecompressError::InvalidInput)
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation)] // the literal is exactly bits 16..24
const fn literal(entry: u32) -> u8 {
  (entry >> 16) as u8
}

/// Huffman-coded block body: [`decode_fast`] while there is slack on both sides,
/// single careful symbols near either edge.
fn inflate_compressed(
  bits: &mut BitReader<'_>,
  out: &mut Output<'_>,
  lit: Table<'_>,
  dist: Table<'_>,
) -> Result<(), DecompressError> {
  loop {
    if out.buf.len() - out.pos < FAST_ROOM && out.buf.len() < out.buf.capacity().min(out.max) {
      out.extend_window(0);
    }
    if out.buf.len() - out.pos >= FAST_ROOM && decode_fast(bits, out.buf, &mut out.pos, lit, dist)? {
      return Ok(());
    }

    push_buffered_literals(bits, out, lit);
    let entry = next_entry(bits, lit)?;
    if entry & LITERAL != 0 {
      bits.consume(total_bits(entry));
      out.push(literal(entry))?;
      continue;
    }
    if entry & END_OF_BLOCK != 0 {
      bits.consume(total_bits(entry));
      return Ok(());
    }
    let length = value(entry, bits.peek());
    bits.consume(total_bits(entry));
    let dist_entry = next_entry(bits, dist)?;
    let distance = value(dist_entry, bits.peek());
    bits.consume(total_bits(dist_entry));
    out.copy_match(distance, length)?;
  }
}

/// Literals near an edge, as long as one refill and the current window last.
/// Small bodies are decoded almost entirely here. Anything else, errors included,
/// is left for the caller to look up again.
#[inline]
fn push_buffered_literals(
  bits: &mut BitReader<'_>,
  out: &mut Output<'_>,
  lit: Table<'_>,
) {
  bits.refill();
  let mut entry = lit.root(bits.peek());
  while entry & LITERAL != 0
    && total_bits(entry) <= bits.available()
    && let Some(slot) = out.buf.get_mut(out.pos)
  {
    *slot = literal(entry);
    out.pos += 1;
    bits.consume(total_bits(entry));
    entry = lit.root(bits.peek());
  }
}

/// Next valid entry, with all the bits it consumes known to be buffered.
#[inline]
fn next_entry(
  bits: &mut BitReader<'_>,
  table: Table<'_>,
) -> Result<u32, DecompressError> {
  bits.refill();
  let mut entry = table.root(bits.peek());
  if entry & SUBTABLE != 0 {
    if total_bits(entry) > bits.available() {
      return Err(DecompressError::InvalidInput);
    }
    bits.consume(total_bits(entry));
    entry = table.sub(entry, bits.peek());
  }
  let unused_code = entry & (EXCEPTIONAL | END_OF_BLOCK) == EXCEPTIONAL;
  if unused_code || total_bits(entry) > bits.available() {
    return Err(DecompressError::InvalidInput);
  }
  Ok(entry)
}

/// Decode until the block ends (`true`) or input / output slack runs out (`false`).
///
/// No per-symbol end-of-input or limit checks: a refill leaves ≥ 56 bits, and one
/// length + distance pair needs at most 15 + 5 + 15 + 13 = 48.
#[allow(clippy::indexing_slicing)] // `pos + FAST_ROOM <= buf.len()` holds at the top of each step
fn decode_fast(
  bits_io: &mut BitReader<'_>,
  buf: &mut [u8],
  pos_io: &mut usize,
  lit: Table<'_>,
  dist: Table<'_>,
) -> Result<bool, DecompressError> {
  // Work on locals so the hot state lives in registers.
  let mut bits = *bits_io;
  let mut pos = *pos_io;
  let mut done = false;
  while buf.len() - pos >= FAST_ROOM && bits.has_bytes(FAST_INPUT) {
    bits.refill_word();
    let mut entry = lit.root(bits.peek());
    if entry & LITERAL != 0 {
      // Up to three literals per refill (≤ 15 bits each).
      buf[pos] = literal(entry);
      pos += 1;
      bits.consume(total_bits(entry));
      entry = lit.root(bits.peek());
      if entry & LITERAL != 0 {
        buf[pos] = literal(entry);
        pos += 1;
        bits.consume(total_bits(entry));
        entry = lit.root(bits.peek());
        if entry & LITERAL != 0 {
          buf[pos] = literal(entry);
          pos += 1;
          bits.consume(total_bits(entry));
          continue;
        }
      }
      // Only adds bits above the ones `entry` was looked up with.
      bits.refill_word();
    }
    if entry & EXCEPTIONAL != 0 {
      if entry & SUBTABLE != 0 {
        bits.consume(total_bits(entry));
        entry = lit.sub(entry, bits.peek());
        if entry & LITERAL != 0 {
          buf[pos] = literal(entry);
          pos += 1;
          bits.consume(total_bits(entry));
          continue;
        }
      }
      if entry & END_OF_BLOCK != 0 {
        bits.consume(total_bits(entry));
        done = true;
        break;
      }
      if entry & EXCEPTIONAL != 0 {
        return Err(DecompressError::InvalidInput);
      }
    }
    let length = value(entry, bits.peek());
    bits.consume(total_bits(entry));

    entry = dist.root(bits.peek());
    if entry & EXCEPTIONAL != 0 {
      if entry & SUBTABLE != 0 {
        bits.consume(total_bits(entry));
        entry = dist.sub(entry, bits.peek());
      }
      if entry & EXCEPTIONAL != 0 {
        return Err(DecompressError::InvalidInput);
      }
    }
    let distance = value(entry, bits.peek());
    bits.consume(total_bits(entry));
    if distance > pos {
      return Err(DecompressError::InvalidInput);
    }
    copy_match_fast(buf, pos, distance, length);
    pos += length;
  }
  *bits_io = bits;
  *pos_io = pos;
  Ok(done)
}

/// Copy a match in whole [`COPY_BLOCK`]s; may write up to `COPY_BLOCK - 1` bytes
/// past its end, which later output overwrites.
#[inline(always)]
#[allow(clippy::indexing_slicing)] // caller guarantees `distance <= pos` and FAST_ROOM
fn copy_match_fast(
  buf: &mut [u8],
  pos: usize,
  distance: usize,
  length: usize,
) {
  let end = pos + length;
  let mut src = pos - distance;
  let mut dst = pos;
  if distance >= COPY_BLOCK {
    while dst < end {
      let mut block = [0u8; COPY_BLOCK];
      block.copy_from_slice(&buf[src..src + COPY_BLOCK]);
      buf[dst..dst + COPY_BLOCK].copy_from_slice(&block);
      src += COPY_BLOCK;
      dst += COPY_BLOCK;
    }
  } else if distance == 1 {
    // Byte runs are long in practice (blank or zeroed regions): plain memset.
    let byte = buf[src];
    buf[pos..end].fill(byte);
  } else {
    // Short period: lay out one block of the repeating pattern, then stamp it at
    // the largest multiple of the period that fits.
    let mut block = [0u8; COPY_BLOCK];
    let mut step = 0;
    while step + distance <= COPY_BLOCK {
      step += distance;
    }
    let mut from = 0;
    for slot in &mut block {
      *slot = buf[src + from];
      from += 1;
      if from == distance {
        from = 0;
      }
    }
    while dst < end {
      buf[dst..dst + COPY_BLOCK].copy_from_slice(&block);
      dst += step;
    }
  }
}
