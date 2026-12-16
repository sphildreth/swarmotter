# ADR-0095: Opt-In Transmission Storage Directory Overrides

## Status

Accepted

## Context

The Transmission RPC compatibility adapter accepts client-supplied
`download-dir` / `download_dir` fields on `torrent-add` and location mutations
through `torrent-set` and `torrent-set-location`. Those fields were translated
into per-torrent storage overrides, which can redirect completed payloads to a
host path that does not exist or is not writable inside the daemon's configured
container or service environment.

SwarmOtter's storage layout (`storage.download_dir`, `storage.incomplete_dir`,
and named policy profiles) is operator configuration and must remain the
authoritative source for where active and completed payloads live by default.
Some operators run Transmission clients that intentionally manage per-torrent
paths, so an explicit opt-in is needed instead of permanently removing that
compatibility behavior.

## Decision

- Add `compatibility.transmission.allow_download_dir_override`, defaulting to
  `false`.
- When `false`, Transmission compatibility never overrides server-configured
  storage directories: `torrent-add` ignores client `download_dir` /
  `download-dir` fields, `session-set` ignores `download_dir`, `torrent-set`
  ignores `location`, and `torrent-set-location` performs no move.
- When `true`, Transmission compatibility honors `download-dir` on
  `torrent-add`, `location` on `torrent-set` / `torrent-set-location`, and
  `download_dir` on `session-set`. The session-level update follows normal
  native configuration validation and persistence.
- Transmission read fields that report a directory (`download_dir` /
  `downloadDir`) report the torrent's server-resolved completed-data directory.
- Explicit storage relocation remains available through the native `/api/v1`
  operations and configured policy profiles regardless of this setting.

## Consequences

- Third-party Transmission clients can continue to add torrents even when they
  send a default `download-dir`; by default that field is ignored and cannot
  break the daemon's mounted storage layout.
- Operators who rely on Transmission-managed paths can opt in explicitly and
  accept responsibility for providing paths that exist and are writable inside
  the SwarmOtter runtime.
- Storage overrides remain an intentional native API and configuration
  capability, keeping compatibility adapters bounded translation surfaces.

## Related Documents

- [ADR-0026: Transmission RPC Compatibility Adapter](0026-transmission-rpc-compatibility-adapter.md)
- [ADR-0061: Compatible Automation Profile and Lifecycle Parity](0061-compatible-automation-profile-and-lifecycle-parity.md)
- [API design](../api.md)
- [Configuration design](../configuration.md)
- [Operator API reference](../../docs/api.md)
- [Operator configuration reference](../../docs/configuration.md)
- [CHANGELOG.md](../../CHANGELOG.md)
