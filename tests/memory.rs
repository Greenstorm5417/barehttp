//! Peak-heap bounds for the client thread (counting allocator, loopback only).
//!
//! These pin the properties that keep memory use low: uploads are not copied and
//! bodies of unknown size do not balloon while they arrive.

#[path = "support/mod.rs"]
mod support;

use barehttp::config::Config;
use barehttp::{HttpClient, Response};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Read;
use std::net::TcpStream;
use support::{host_from_request, read_request, spawn_server, write_all};

/// Tracks live and peak requested bytes, per thread, so the server is not counted.
struct Counting;

thread_local! {
  static LIVE: Cell<isize> = const { Cell::new(0) };
  static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn track(delta: isize) {
  let _ = LIVE.try_with(|live| {
    live.set(live.get() + delta);
    let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
  });
}

// SAFETY: every call is forwarded unchanged to `System`; the counters never allocate.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(
    &self,
    layout: Layout,
  ) -> *mut u8 {
    track(layout.size() as isize);
    // SAFETY: same contract as the caller's.
    unsafe { System.alloc(layout) }
  }

  unsafe fn alloc_zeroed(
    &self,
    layout: Layout,
  ) -> *mut u8 {
    track(layout.size() as isize);
    // SAFETY: same contract as the caller's.
    unsafe { System.alloc_zeroed(layout) }
  }

  unsafe fn dealloc(
    &self,
    ptr: *mut u8,
    layout: Layout,
  ) {
    track(-(layout.size() as isize));
    // SAFETY: same contract as the caller's.
    unsafe { System.dealloc(ptr, layout) }
  }

  unsafe fn realloc(
    &self,
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
  ) -> *mut u8 {
    track(new_size as isize - layout.size() as isize);
    // SAFETY: same contract as the caller's.
    unsafe { System.realloc(ptr, layout, new_size) }
  }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Peak heap growth on this thread while `f` runs, and its result.
fn peak<T>(f: impl FnOnce() -> T) -> (usize, T) {
  let base = LIVE.get();
  PEAK.set(base);
  let out = f();
  (usize::try_from(PEAK.get() - base).unwrap(), out)
}

fn pattern(len: usize) -> Vec<u8> {
  (0..len).map(|i| (i * 31 + (i >> 8)) as u8).collect()
}

fn client() -> HttpClient<barehttp::OsBlockingSocket, barehttp::OsDnsResolver> {
  HttpClient::with_config(Config::builder().max_idle_per_host(0).build())
}

/// Request head and body, for requests with a `Content-Length`.
fn read_upload(stream: &mut TcpStream) -> (String, Vec<u8>) {
  let mut got = read_request(stream);
  let split = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
  let mut body = got.split_off(split);
  let head = String::from_utf8(got).unwrap();
  let len = head
    .lines()
    .find_map(|l| {
      l.to_ascii_lowercase()
        .strip_prefix("content-length:")?
        .trim()
        .parse()
        .ok()
    })
    .unwrap_or(0usize);
  let filled = body.len();
  body.resize(len, 0);
  stream.read_exact(&mut body[filled..]).unwrap();
  (head, body)
}

#[test]
fn send_does_not_copy_the_body() {
  let payload = pattern(1_000_000);
  let expected = payload.clone();
  let (addr, _jh) = spawn_server(1, move |mut stream| {
    let (head, body) = read_upload(&mut stream);
    let ok = head.starts_with("POST ") && body == expected;
    let reply: &[u8] = if ok {
      b"same"
    } else {
      b"diff"
    };
    write_all(
      &mut stream,
      b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n",
    );
    write_all(&mut stream, reply);
  });

  let client = client();
  let url = format!("http://{addr}/");
  let (heap, resp) = peak(|| client.post(&url).send(&payload).unwrap());
  assert_eq!(resp.body(), b"same");
  assert!(heap < 64 * 1024, "sending 1 MB took {heap} bytes of heap");
}

#[test]
fn borrowed_body_is_dropped_by_a_302() {
  let (addr, _jh) = spawn_server(2, |mut stream| {
    let (head, body) = read_upload(&mut stream);
    if head.starts_with("POST /start") && body == b"payload" {
      let host = host_from_request(&head);
      let reply =
        format!("HTTP/1.1 302 Found\r\nLocation: http://{host}/done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
      write_all(&mut stream, reply.as_bytes());
    } else if head.starts_with("GET /done") && body.is_empty() {
      write_all(
        &mut stream,
        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone",
      );
    } else {
      write_all(
        &mut stream,
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      );
    }
  });

  let resp = client()
    .post(format!("http://{addr}/start"))
    .send(b"payload")
    .unwrap();
  assert_eq!(resp.status_code(), 200);
  assert_eq!(resp.body(), b"done");
}

/// GET `wire` and check that the peak stays within `5/3` of the body plus one read.
fn assert_bounded_download(
  wire: Vec<u8>,
  body: &[u8],
) {
  let (addr, _jh) = spawn_server(1, move |mut stream| {
    let _ = read_request(&mut stream);
    write_all(&mut stream, &wire);
  });
  let client = client();
  let url = format!("http://{addr}/");
  let (heap, resp) = peak(|| client.get(&url).call().unwrap());
  assert!(resp.body() == body, "body mismatch");
  let bound = body.len() * 5 / 3 + 32 * 1024;
  assert!(
    heap <= bound,
    "{} byte body peaked at {heap}, bound {bound}",
    body.len()
  );
}

#[test]
fn large_chunked_bodies_stay_bounded() {
  // One chunk far above the per-read cap, and many ordinary ones.
  for (len, chunk) in [(300_000, 300_000), (300_000, 7_000), (1_100_000, 16_384)] {
    let body = pattern(len);
    let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    for part in body.chunks(chunk) {
      wire.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
      wire.extend_from_slice(part);
      wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"0\r\n\r\n");
    assert_bounded_download(wire, &body);
  }
}

#[test]
fn large_until_close_and_content_length_bodies_stay_bounded() {
  let body = pattern(300_000);
  let mut until_close = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
  until_close.extend_from_slice(&body);
  assert_bounded_download(until_close, &body);

  let mut sized = b"HTTP/1.1 200 OK\r\nContent-Length: 300000\r\nConnection: close\r\n\r\n".to_vec();
  sized.extend_from_slice(&body);
  assert_bounded_download(sized, &body);
}

#[test]
fn absent_and_present_trailers_compare_and_clone() {
  let plain = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n";
  let with = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\nX-Sum: 1\r\n\r\n";
  let a = Response::parse(plain).unwrap();
  let b = Response::parse(with).unwrap();
  assert!(a.trailers().is_empty());
  assert_eq!(b.trailers().get("x-sum"), Some("1"));
  assert_eq!(b.clone().trailers().get("x-sum"), Some("1"));
  assert_eq!(a, a.clone());
  assert_ne!(a, b);
}

/// Raw-block zstd frame, with or without a declared content size.
#[cfg(feature = "zstd")]
fn zstd_frame(
  body: &[u8],
  declared: Option<u32>,
) -> Vec<u8> {
  let mut out = vec![0x28, 0xb5, 0x2f, 0xfd];
  match declared {
    // Single segment, 4-byte content size.
    Some(size) => {
      out.push(0xa0);
      out.extend_from_slice(&size.to_le_bytes());
    },
    // No content size; 128 KiB window.
    None => out.extend_from_slice(&[0x00, 0x38]),
  }
  let mut parts = body.chunks(100_000).peekable();
  while let Some(part) = parts.next() {
    let header = (part.len() as u32) << 3 | u32::from(parts.peek().is_none());
    out.extend_from_slice(&header.to_le_bytes()[..3]);
    out.extend_from_slice(part);
  }
  out
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_sized_unsized_and_misdeclared() {
  let parse = |frame: Vec<u8>| {
    let mut wire = format!(
      "HTTP/1.1 200 OK\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\n\r\n",
      frame.len()
    )
    .into_bytes();
    wire.extend_from_slice(&frame);
    Response::parse(&wire)
  };
  let body = pattern(250_000);
  for declared in [Some(250_000), None] {
    let resp = parse(zstd_frame(&body, declared)).unwrap();
    assert!(resp.body() == body.as_slice(), "declared {declared:?}");
  }
  // The declared size must match what the frame really holds.
  assert!(parse(zstd_frame(&body, Some(250_001))).is_err());
  assert!(parse(zstd_frame(&body, Some(249_999))).is_err());
}
