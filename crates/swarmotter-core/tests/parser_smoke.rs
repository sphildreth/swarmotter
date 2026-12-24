// SPDX-License-Identifier: Apache-2.0

//! Deterministic random-input smoke coverage for the untrusted parsers.
//!
//! This is not a substitute for coverage-guided fuzzing, but it runs on every
//! test invocation (including CI) without a nightly toolchain and exercises
//! the bencoded metainfo, magnet, and feed parsers for panic-free behavior.

use swarmotter_core::magnet::Magnet;
use swarmotter_core::meta::{parse_torrent, MAX_TORRENT_METADATA_BYTES};
use swarmotter_core::rss::parse_feed_str;

struct XorShift(u64);

impl XorShift {
    fn next_byte(&mut self, modulus: u64) -> u8 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % modulus) as u8
    }
}

#[test]
fn random_bytes_never_panic_the_untrusted_parsers() {
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    for length in 0..=2048usize {
        let mut bytes = vec![0u8; length];
        for byte in &mut bytes {
            *byte = rng.next_byte(256);
        }
        let _ = parse_torrent(&bytes);

        let mut text = String::with_capacity(length);
        for _ in 0..length {
            text.push(char::from(b' ' + rng.next_byte(95)));
        }
        let _ = Magnet::parse(&text);
        let _ = parse_feed_str(&text, 32);
    }
    let oversized = vec![b'd'; MAX_TORRENT_METADATA_BYTES.saturating_add(1)];
    assert!(parse_torrent(&oversized).is_err());
}
