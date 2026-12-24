// SPDX-License-Identifier: Apache-2.0

//! Large-library storage-ownership benchmark and equivalence fixtures.
//!
//! Ignored by default; run explicitly with:
//! `cargo test -p swarmotter-core --test ownership_bench -- --ignored --nocapture`

use std::path::PathBuf;
use std::time::Instant;

use swarmotter_core::hash::{InfoHash, TorrentKey};
use swarmotter_core::storage::StoragePathOwnership;

const TORRENTS: usize = 3_257;
const FILES: usize = 22_404;

fn fixture() -> Vec<StoragePathOwnership> {
    let mut ownerships = Vec::with_capacity(TORRENTS * 2);
    let mut remaining = FILES;
    for index in 0..TORRENTS {
        let files = if remaining >= 7 { 7 } else { remaining };
        remaining -= files;
        let mut hash = [0u8; 20];
        hash[..8].copy_from_slice(&(index as u64).to_be_bytes());
        hash[8..16].copy_from_slice(&((index as u64).wrapping_mul(31)).to_be_bytes());
        let key = TorrentKey::v1(InfoHash::from_bytes(hash));
        let base = PathBuf::from(format!("/data/downloads/{index}"));
        let payload_paths = (0..files)
            .map(|file| base.join(format!("torrent-{index}/file-{file}.bin")))
            .collect::<Vec<_>>();
        let resume_path = PathBuf::from(format!("/data/state/{index}.swarmotter.resume"));
        ownerships.push(StoragePathOwnership {
            key,
            base_dir: base.clone(),
            payload_paths: payload_paths.clone(),
            resume_path: resume_path.clone(),
        });
        ownerships.push(StoragePathOwnership {
            key,
            base_dir: base,
            payload_paths,
            resume_path,
        });
    }
    assert_eq!(ownerships.len(), TORRENTS * 2);
    ownerships
}

#[test]
#[ignore = "explicit large-library pairwise benchmark"]
fn benchmark_pairwise_ownership_scan() {
    let ownerships = fixture();
    let started = Instant::now();
    let mut comparisons = 0usize;
    for index in 0..ownerships.len() {
        for other in ownerships.iter().skip(index + 1) {
            assert!(!ownerships[index].conflicts_with(other));
            comparisons += 1;
        }
    }
    eprintln!(
        "pairwise ownership scan: {} ownerships, {} comparisons, {:?}",
        ownerships.len(),
        comparisons,
        started.elapsed()
    );
}

#[test]
#[ignore = "explicit large-library indexed benchmark"]
fn benchmark_indexed_ownership_scan() {
    let ownerships = fixture();
    let started = Instant::now();
    swarmotter_core::storage::ensure_compatible_ownerships(&ownerships).unwrap();
    eprintln!(
        "indexed ownership scan: {} ownerships, {:?}",
        ownerships.len(),
        started.elapsed()
    );
}
