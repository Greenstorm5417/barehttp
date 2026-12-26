//! LSB-first bit reader (RFC 1951 §3.1.1).

use super::DecompressError;

/// Pulls bits from a byte slice; data elements packed LSB-first within each byte.
///
/// `Copy` so the hot inflate loop can work on a register-allocated local and
/// write it back once.
#[derive(Clone, Copy)]
pub(super) struct BitReader<'a> {
  data: &'a [u8],
  /// Next unread byte index into `data`.
  pos: usize,
  /// Bits at `bitcnt` and above are either zero or a preview of `data[pos..]`,
  /// so OR-ing those same bytes in again on the next refill is harmless.
  bitbuf: u64,
  /// Valid low bits of `bitbuf` (≤ 63).
  bitcnt: u32,
}

impl<'a> BitReader<'a> {
  pub(super) const fn new(data: &'a [u8]) -> Self {
    Self {
      data,
      pos: 0,
      bitbuf: 0,
      bitcnt: 0,
    }
  }

  /// Byte offset of the next unread input byte (whole buffered bytes given back).
  pub(super) const fn byte_pos(&self) -> usize {
    self.pos - (self.bitcnt >> 3) as usize
  }

  /// Top up to at least 56 bits, or to everything left near the end of input.
  #[inline(always)]
  pub(super) fn refill(&mut self) {
    if !self.refill_word() {
      while self.bitcnt < 56 {
        let Some(&byte) = self.data.get(self.pos) else {
          break;
        };
        self.bitbuf |= u64::from(byte) << self.bitcnt;
        self.pos += 1;
        self.bitcnt += 8;
      }
    }
  }

  /// Branch-free top up to at least 56 bits. `false` (and no change) when fewer
  /// than 8 input bytes remain.
  #[inline(always)]
  pub(super) fn refill_word(&mut self) -> bool {
    let Some(word) = self.data.get(self.pos..).and_then(<[u8]>::first_chunk::<8>) else {
      return false;
    };
    self.bitbuf |= u64::from_le_bytes(*word) << self.bitcnt;
    self.pos += ((63 - self.bitcnt) >> 3) as usize;
    self.bitcnt |= 0x38;
    true
  }

  /// Whether at least `n` input bytes are not yet buffered.
  #[inline(always)]
  pub(super) const fn has_bytes(
    &self,
    n: usize,
  ) -> bool {
    self.data.len() - self.pos >= n
  }

  /// Buffered bits, next stream bit lowest. Only the low [`Self::available`] are real.
  #[inline(always)]
  pub(super) const fn peek(&self) -> u64 {
    self.bitbuf
  }

  #[inline(always)]
  pub(super) const fn available(&self) -> u32 {
    self.bitcnt
  }

  /// Drop `n` bits the caller knows are buffered (`n <= available()`).
  #[inline(always)]
  pub(super) const fn consume(
    &mut self,
    n: u32,
  ) {
    self.bitbuf >>= n;
    self.bitcnt -= n;
  }

  /// Read `n` ≤ 32 bits as an integer (LSB of the value = first bit in the stream).
  #[inline]
  pub(super) fn get_bits(
    &mut self,
    n: u32,
  ) -> Result<usize, DecompressError> {
    if self.bitcnt < n {
      self.refill();
      if self.bitcnt < n {
        return Err(DecompressError::InvalidInput);
      }
    }
    #[allow(clippy::cast_possible_truncation)] // masked to n ≤ 32 bits
    let v = (self.bitbuf & ((1u64 << n) - 1)) as usize;
    self.consume(n);
    Ok(v)
  }

  /// Discard bits up to the next byte boundary (RFC 1951 §3.2.4).
  pub(super) const fn align_to_byte(&mut self) {
    self.consume(self.bitcnt & 7);
  }

  /// Take `len` whole bytes, starting at the next byte boundary.
  pub(super) fn take_bytes(
    &mut self,
    len: usize,
  ) -> Result<&'a [u8], DecompressError> {
    self.align_to_byte();
    self.pos = self.byte_pos();
    self.bitbuf = 0;
    self.bitcnt = 0;
    let bytes = self
      .data
      .get(self.pos..)
      .and_then(|rest| rest.get(..len))
      .ok_or(DecompressError::InvalidInput)?;
    self.pos += len;
    Ok(bytes)
  }
}
