//! CRC-32 (RFC 1952 appendix; poly `0xEDB88320`).

/// `ZEROS_N[k][b]` = CRC register after byte `b` followed by `first + k` zero bytes.
#[allow(clippy::indexing_slicing, clippy::cast_possible_truncation)] // const table init
const fn make_tables(first: usize) -> [[u32; 256]; 8] {
  let mut tables = [[0u32; 256]; 8];
  let mut byte = 0usize;
  while byte < 256 {
    let mut c = byte as u32;
    let mut zeros = 0;
    while zeros < first + 8 {
      let mut bit = 0;
      while bit < 8 {
        c = if c & 1 != 0 {
          0xedb8_8320 ^ (c >> 1)
        } else {
          c >> 1
        };
        bit += 1;
      }
      if zeros >= first {
        tables[zeros - first][byte] = c;
      }
      zeros += 1;
    }
    byte += 1;
  }
  tables
}

/// Advance the register over the word itself (slice-by-8).
static WORD: [[u32; 256]; 8] = make_tables(0);
/// Advance the register over a word and the three after it (one [`LANES`] stride).
static STRIDE: [[u32; 256]; 8] = make_tables(24);

/// Interleaved words per step of the bulk loop.
const LANES: usize = 4;

/// Eight independent lookups: one per byte of `word`.
#[inline(always)]
#[allow(clippy::indexing_slicing)] // every index is masked to a byte
const fn lookup(
  tables: &[[u32; 256]; 8],
  word: u64,
) -> u32 {
  tables[7][(word & 0xff) as usize]
    ^ tables[6][((word >> 8) & 0xff) as usize]
    ^ tables[5][((word >> 16) & 0xff) as usize]
    ^ tables[4][((word >> 24) & 0xff) as usize]
    ^ tables[3][((word >> 32) & 0xff) as usize]
    ^ tables[2][((word >> 40) & 0xff) as usize]
    ^ tables[1][((word >> 48) & 0xff) as usize]
    ^ tables[0][(word >> 56) as usize]
}

/// CRC of `buf` with running value `crc` (init `0`; pre/post conditioning inside).
#[allow(clippy::indexing_slicing, clippy::cast_possible_truncation)]
fn update_crc(
  crc: u32,
  buf: &[u8],
) -> u32 {
  let mut c = !crc;
  let (mut words, rem) = buf.as_chunks::<8>();

  // Bulk: four registers, each covering every fourth word, so the CPU overlaps
  // four dependency chains. The last block folds them back into one register.
  let (blocks, _) = words.as_chunks::<LANES>();
  if let Some((last, body)) = blocks.split_last() {
    let mut lanes = [c, 0, 0, 0];
    for block in body {
      for (lane, word) in lanes.iter_mut().zip(block) {
        *lane = lookup(&STRIDE, u64::from_le_bytes(*word) ^ u64::from(*lane));
      }
    }
    c = 0;
    for (lane, word) in lanes.iter().zip(last) {
      c = lookup(&WORD, u64::from_le_bytes(*word) ^ u64::from(*lane ^ c));
    }
    words = &words[blocks.len() * LANES..];
  }

  for word in words {
    c = lookup(&WORD, u64::from_le_bytes(*word) ^ u64::from(c));
  }
  for &byte in rem {
    c = WORD[0][((c ^ u32::from(byte)) & 0xff) as usize] ^ (c >> 8);
  }
  !c
}

/// CRC-32 of `buf`.
pub(super) fn crc32(buf: &[u8]) -> u32 {
  update_crc(0, buf)
}

#[cfg(test)]
mod tests {
  #![allow(clippy::cast_possible_truncation)]
  use super::{WORD, update_crc};

  fn bytewise(buf: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in buf {
      c = WORD[0]
        .get(((c ^ u32::from(b)) & 0xff) as usize)
        .copied()
        .unwrap_or(0)
        ^ (c >> 8);
    }
    c ^ 0xffff_ffff
  }

  #[test]
  fn bulk_loop_matches_bytewise_at_every_length_and_split() {
    let data: alloc::vec::Vec<u8> = (0u32..300)
      .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
      .collect();
    // Exhaustive natively; sampled under Miri, which interprets every byte step.
    let step = if cfg!(miri) {
      23
    } else {
      1
    };
    for len in (0..data.len()).step_by(step) {
      let buf = data.get(..len).unwrap_or(&[]);
      assert_eq!(update_crc(0, buf), bytewise(buf), "len {len}");
      let (a, b) = buf.split_at(len >> 1);
      assert_eq!(update_crc(update_crc(0, a), b), bytewise(buf), "split {len}");
    }
  }
}
