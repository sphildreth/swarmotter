# Third-Party Licenses

This file tracks third-party dependencies and licenses used by SwarmOtter.
SwarmOtter source code is licensed under the Apache License, Version 2.0 (see
`LICENSE`). Each direct dependency must be compatible with Apache-2.0.

## Dependency review requirements

Before adding a dependency, review it for:

- License compatibility with Apache-2.0.
- Maintenance quality (actively maintained, no known unpatched issues).
- Security posture (supply-chain risk, auditability).
- Whether it increases project complexity without justified benefit.
- Whether it affects torrent traffic containment. A dependency that creates
  network traffic outside the network containment layer must not be used for
  torrent operations.

Record significant dependency additions or removals here, and create an ADR in
`design/adr/` when the dependency is significant. See ADR-0009 for the
foundational dependency stack rationale.

## Direct dependencies

| Crate | Version | License | Justification |
|-------|---------|---------|---------------|
| tokio | 1 | MIT | Async runtime for daemon and networking |
| bytes | 1 | MIT | Efficient byte buffers for peer/storage I/O |
| serde | 1 | MIT/Apache-2.0 | API and config serialization |
| serde_json | 1 | MIT/Apache-2.0 | API JSON responses |
| toml | 0.8 | MIT/Apache-2.0 | Configuration file parsing |
| thiserror | 1 | MIT/Apache-2.0 | Typed domain error enums |
| tracing | 0.1 | MIT | Structured logging |
| tracing-subscriber | 0.3 | MIT | Log output formatting |
| axum | 0.8 | MIT | Async HTTP API framework (control plane only) |
| tower | 0.5 | MIT | Tower service/middleware for axum |
| hyper | 1 | MIT | HTTP server under axum and HTTP/1 client codec over binder-provided contained streams; its client connector/pool is not used |
| hyper-util | 0.1 | MIT | Tokio I/O adapter for Hyper over an already-connected contained TCP/TLS stream; no connector is enabled or used |
| http-body-util | 0.1 | MIT | Empty GET request bodies and framed decoded-body streaming for the bounded contained HTTP client |
| sha1 | 0.11 | BSD-3-Clause | Info-hash and piece-hash computation (pure Rust) |
| sha2 | 0.11 | MIT/Apache-2.0 | SHA-256 computation for BEP 52 v2 and hybrid torrent identity and piece-layer validation (pure Rust) |
| rusqlite | 0.41 | MIT | Maintained Rust bindings for the local SQLite durable-state store; it creates no network traffic |
| SQLite (bundled by `libsqlite3-sys`) | 3.x | Public Domain | Embedded local durable-state engine, bundled so supported deployments do not depend on a host SQLite package |
| hex | 0.4 | MIT/Apache-2.0 | Hex encoding/decoding |
| url | 2 | MIT/Apache-2.0 | Magnet link and tracker URL parsing |
| getrandom | 0.3 | MIT/Apache-2.0 | OS-backed randomness for control-plane session identifiers and DNS transaction IDs; no network traffic |
| once_cell | 1 | MIT/Apache-2.0 | Lazy statics |
| async-trait | 0.1 | MIT/Apache-2.0 | Async trait object dispatch |
| futures-util | 0.3 | MIT/Apache-2.0 | Async stream utilities for SSE/WebSocket |
| tokio-stream | 0.1 | MIT | Broadcast stream adapters for events |
| clap | 4 | MIT/Apache-2.0 | CLI argument parsing |
| libc | 0.2 | MIT/Apache-2.0 | Linux interface discovery and `SO_BINDTODEVICE` socket binding |
| socket2 | 0.6 | MIT/Apache-2.0 | Constructing interface-bound TCP/UDP sockets before handing them to Tokio |
| tokio-rustls | 0.26 | MIT/Apache-2.0 | TLS handshake over binder-provided contained TCP sockets for tracker and webseed HTTPS |
| rustls | 0.23 | Apache-2.0/MIT/ISC | Validating TLS implementation with the ring crypto provider for the contained HTTP client |
| webpki-roots | 1 | MPL-2.0 | Root CA trust store for contained HTTPS tracker and webseed certificate validation |

### Dev-dependencies (test-only)

| Crate | Version | License | Justification |
|-------|---------|---------|---------------|
| rcgen | 0.14 | MIT/Apache-2.0 | Self-signed certificate generation for the local HTTPS tracker fixture only |

## Documentation tooling and vendored assets

| Component | Version | License | Justification |
|-----------|---------|---------|---------------|
| mdBook | 0.5.0 | MPL-2.0 | Build-time user-guide site generator for `docs/` |
| mdbook-mermaid | 0.17.0 | MPL-2.0 | Build-time mdBook preprocessor for Mermaid diagrams |
| `assets/mermaid.min.js` | Bundled by mdbook-mermaid 0.17.0 | MIT | Browser runtime for rendered Mermaid diagrams in the published user guide |
| `assets/mermaid-init.js` | Bundled by mdbook-mermaid 0.17.0 | MPL-2.0 | Theme-aware Mermaid initialization script for mdBook |
| `crates/swarmotter-web/assets/vendor/tabulator` | 6.5.0 | MIT | Vendored browser grid used by the Web UI torrent list for sorting, column filtering, and table refresh behavior |
| Inter workspace fonts | 4.001 | SIL OFL-1.1 | Locally served Latin WOFF2 subsets of Regular, Medium, SemiBold and Bold. The license and copyright notice accompany the fonts in `crates/swarmotter-web/assets/fonts/LICENSE.txt`. |
| Noto Sans Mono | 2.014 | SIL OFL-1.1 | Embedded Latin WOFF2 subset for logs, structured data and URI fields. The copyright and license accompany Inter in the workspace font license. |

## Operating-system runtime dependencies

| Component | Provisioning | License | Justification |
|-----------|--------------|---------|---------------|
| `iproute2` | Debian-family runtime package | GPL-2.0-only in Debian bookworm package metadata | Supplies the `ip route get` process used to validate strict Linux route and DNS paths. It is not linked into SwarmOtter or used to create torrent sockets. |
| `iproute` | RPM-family runtime package | GPL-2.0-or-later AND NIST-PD in Fedora package metadata | Supplies the same `ip` utility for RPM installations without changing torrent socket ownership. |

Native packages declare this dependency and the official container installs it
from the base distribution. Distribution package metadata and notices remain
the source of truth for the exact packaged version and component licenses.
Release SBOM and native-package metadata are authoritative for transitive
operating-system packages in a specific artifact.

## Network containment note

None of the direct dependencies above create torrent data-plane network
traffic on their own. All torrent-related sockets (peers, trackers, DHT, PEX,
webseeds, magnet metadata) are created through SwarmOtter's central network
containment layer. `axum` uses Hyper on the control plane. The data
plane uses only Hyper's HTTP/1 codec and `hyper-util` Tokio adapter over a stream
already resolved and connected by `NetworkBinder`; no Hyper connector,
resolver, pool, or general client is enabled. The vendored Tabulator browser
asset only renders API data already returned to the Web UI.

## Notes

- This file does not constitute legal advice.
- Transitive dependency licenses are resolved by `cargo`; review the full tree
  before distribution. All listed licenses are compatible with Apache-2.0.
