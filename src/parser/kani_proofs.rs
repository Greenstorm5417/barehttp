//! Bounded Kani proofs for pure parser helpers.
//!
//! Included from `parser` when built with `cargo kani` (`cfg(kani)`).
//! Run with `cargo kani --all-features` (see CONTRIBUTING.md).

use super::has_complete_headers;

#[kani::proof]
fn empty_has_no_complete_headers() {
  assert!(!has_complete_headers(&[]));
}

#[kani::proof]
fn crlf_crlf_is_complete() {
  assert!(has_complete_headers(b"\r\n\r\n"));
}

#[kani::proof]
fn lf_lf_is_complete() {
  assert!(has_complete_headers(b"\n\n"));
}

// Scanning longer or symbolic buffers does not finish under CBMC; see
// `header_end_tests` in `parser/mod.rs`.
