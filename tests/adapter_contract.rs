//! `BlockingSocket` is a safe trait: a buggy adapter that over-reports its read
//! count must never surface uninitialized (or stale) heap memory.

use barehttp::config::Config;
use barehttp::{
  BlockingSocket, BlockingSocketFactory, DnsError, DnsResolver, HttpClient, IpAddr, SocketAddr, SocketError,
};

struct NoDns;

impl DnsResolver for NoDns {
  fn resolve(
    &self,
    _: &str,
  ) -> Result<Vec<IpAddr>, DnsError> {
    Err(DnsError::NoAddressesFound)
  }
}

/// Sends the head, then claims `CLAIM` body bytes it never wrote, then EOF.
struct OverReporting<const HEAD: u8> {
  reads: u8,
}

const SMALL: u8 = 0;
const LARGE: u8 = 1;
const UNTIL_CLOSE: u8 = 2;
const CLAIM: usize = 4096;

impl<const HEAD: u8> BlockingSocket for OverReporting<HEAD> {
  fn connect(
    &mut self,
    _: &SocketAddr,
    _: &str,
  ) -> Result<(), SocketError> {
    Ok(())
  }

  fn read(
    &mut self,
    buf: &mut [u8],
  ) -> Result<usize, SocketError> {
    self.reads += 1;
    if self.reads == 1 {
      let head: &[u8] = match HEAD {
        SMALL => b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n",
        LARGE => b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n",
        _ => b"HTTP/1.0 200 OK\r\n\r\n",
      };
      buf[..head.len()].copy_from_slice(head);
      return Ok(head.len());
    }
    if HEAD == UNTIL_CLOSE && self.reads > 2 {
      return Ok(0);
    }
    Ok(buf.len().min(CLAIM))
  }

  fn write(
    &mut self,
    buf: &[u8],
  ) -> Result<usize, SocketError> {
    Ok(buf.len())
  }

  fn shutdown(&mut self) -> Result<(), SocketError> {
    Ok(())
  }

  fn set_read_timeout(
    &mut self,
    _: u32,
  ) -> Result<(), SocketError> {
    Ok(())
  }

  fn set_write_timeout(
    &mut self,
    _: u32,
  ) -> Result<(), SocketError> {
    Ok(())
  }
}

impl<const HEAD: u8> BlockingSocketFactory for OverReporting<HEAD> {
  fn new() -> Result<Self, SocketError> {
    Ok(Self { reads: 0 })
  }
}

fn assert_zeroed<const HEAD: u8>(len: usize) {
  // Dirty the allocator so reused memory would be visible.
  for _ in 0..64 {
    std::hint::black_box(vec![b'S'; len + 64]);
  }
  let client: HttpClient<OverReporting<HEAD>, NoDns> = HttpClient::with_adapters(NoDns, Config::default());
  let response = client.get("http://127.0.0.1/").call().expect("response");
  assert_eq!(response.body().len(), len);
  assert!(response.body().iter().all(|&b| b == 0));
}

#[test]
fn over_reported_read_yields_zeros_not_heap_contents() {
  assert_zeroed::<SMALL>(CLAIM);
  assert_zeroed::<LARGE>(100_000);
  assert_zeroed::<UNTIL_CLOSE>(CLAIM);
}
