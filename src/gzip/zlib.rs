//! Zlib wrapper (RFC 1950) for HTTP `Content-Encoding: deflate`.

use super::DecompressError;
use super::inflate::inflate;
use alloc::vec::Vec;

const CM_DEFLATE: u8 = 8;
const FDICT: u8 = 0x20;

fn split_deflate(data: &[u8]) -> Result<&[u8], DecompressError> {
  let cmf = *data.first().ok_or(DecompressError::InvalidInput)?;
  let flg = *data.get(1).ok_or(DecompressError::InvalidInput)?;
  if cmf & 0x0f != CM_DEFLATE {
    return Err(DecompressError::InvalidInput);
  }
  let check = (u16::from(cmf) << 8) | u16::from(flg);
  if check % 31 != 0 {
    return Err(DecompressError::InvalidInput);
  }
  if flg & FDICT != 0 {
    return Err(DecompressError::InvalidInput);
  }
  data.get(2..).ok_or(DecompressError::InvalidInput)
}

fn check_adler(
  data: &[u8],
  trailer_off: usize,
  out: &[u8],
) -> Result<(), DecompressError> {
  let trailer = data
    .get(trailer_off..trailer_off.saturating_add(4))
    .ok_or(DecompressError::InvalidInput)?;
  let b0 = *trailer.first().ok_or(DecompressError::InvalidInput)?;
  let b1 = *trailer.get(1).ok_or(DecompressError::InvalidInput)?;
  let b2 = *trailer.get(2).ok_or(DecompressError::InvalidInput)?;
  let b3 = *trailer.get(3).ok_or(DecompressError::InvalidInput)?;
  let got = u32::from_be_bytes([b0, b1, b2, b3]);
  if got != adler32(out) {
    return Err(DecompressError::InvalidInput);
  }
  Ok(())
}

/// Adler-32 (RFC 1950 §8.2).
fn adler32(data: &[u8]) -> u32 {
  const MOD: u32 = 65_521;
  const LANES: usize = 32;
  // Largest multiple of LANES within zlib's NMAX (5552): `b` cannot overflow
  // before the modulo.
  const BLOCK: usize = 5536;
  let mut a = 1u32;
  let mut b = 0u32;
  for block in data.chunks(BLOCK) {
    let (chunks, rem) = block.as_chunks::<LANES>();
    // Per-column byte sums; at most 173 chunks * 255, which fits `u16`. Keeping
    // the position weights out of the loop is what lets it vectorize well.
    let mut columns = [0u16; LANES];
    for chunk in chunks {
      b += a * 32;
      a += chunk.iter().map(|&byte| u32::from(byte)).sum::<u32>();
      for (column, &byte) in columns.iter_mut().zip(chunk) {
        *column += u16::from(byte);
      }
    }
    // Within its chunk, a byte counts once for itself and once per byte after it.
    for (&column, weight) in columns.iter().zip((1..=32u32).rev()) {
      b += u32::from(column) * weight;
    }
    for &byte in rem {
      a += u32::from(byte);
      b += a;
    }
    a %= MOD;
    b %= MOD;
  }
  (b << 16) | a
}

/// Decompress a zlib-wrapped DEFLATE stream into `out` (cleared first; capacity reused).
pub(super) fn decompress(
  data: &[u8],
  max_out: usize,
  out: &mut Vec<u8>,
) -> Result<(), DecompressError> {
  // Drop stale bytes before the header checks can fail.
  out.clear();
  let deflate = split_deflate(data)?;
  let consumed = inflate(deflate, max_out, out, None)?;
  let trailer_off = consumed
    .checked_add(2)
    .ok_or(DecompressError::InvalidInput)?;
  check_adler(data, trailer_off, out)
}

#[cfg(test)]
mod adler_tests {
  use super::adler32;

  #[test]
  fn adler32_matches_bytewise_definition() {
    let data: alloc::vec::Vec<u8> = (0..12_000u32)
      .map(|i| {
        if i < 6000 {
          0xff
        } else {
          i.to_le_bytes()[0]
        }
      })
      .collect();
    for len in (0..100).chain([5535, 5536, 5537, 11_072, 12_000]) {
      let buf = data.get(..len).unwrap_or(&[]);
      let (mut a, mut b) = (1u32, 0u32);
      for &byte in buf {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
      }
      assert_eq!(adler32(buf), (b << 16) | a, "len {len}");
    }
  }
}
