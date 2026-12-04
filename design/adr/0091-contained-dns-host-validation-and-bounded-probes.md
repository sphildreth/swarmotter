# ADR-0091: Contained DNS, host validation, and bounded containment probes

## Status

Accepted

## Context

Network containment requires torrent hostname resolution to use the configured
path. The binder previously decided whether to call the OS resolver, but the
resolver created its own sockets. A link-DNS presence check could not prove
that systemd-resolved would use the configured interface, and NSS modules could
open sockets outside the binder. The unauthenticated control plane also relied
only on Origin/Host equality, which a DNS-rebinding page can satisfy. Finally,
the binder re-ran interface/route/DNS checks on every connection and peer
message, spawning `ip`/`resolvectl` subprocesses on hot paths.

## Decision

- Torrent hostname queries are sent by `swarmotter-core::net::dns` over
  binder-provided UDP/TCP sockets. `network.dns_servers` may name explicit
  endpoints; otherwise link DNS is discovered from non-loopback
  `/etc/resolv.conf` servers, or from `resolvectl dns <iface>` when the system
  resolver is the local stub. No server means a fail-closed resolution error.
- A current network namespace and explicit `mode = "disabled"` continue to use
  the system resolver, because the namespace or disabled mode is the declared
  containment boundary. Hostname resolution never falls back to an
  unconstrained resolver in strict/preferred mode.
- The unauthenticated control plane accepts a Host only when it is a loopback
  name, an IP literal, or listed in `api.trusted_hosts`. Authenticated mode is
  unchanged. This closes the DNS-rebinding path left open by Origin/Host
  equality.
- Source-only containment resolves the source address's owning interface and
  applies `SO_BINDTODEVICE`; an undiscoverable source device blocks instead of
  trusting the destination route.
- Control-plane compatibility session identifiers and DNS transaction IDs use
  the existing `getrandom` crate, promoted from a transitive dependency to a
  direct one; no network traffic is created by that dependency.
- The binder caches a full policy evaluation for at most 500 ms. The live
  containment gate is still checked before every operation and the periodic
  health monitor remains authoritative for transitions. The cache bounds
  repeated probe work without creating an unbounded fail-open window.

## Consequences

- Tracker, DHT bootstrap, webseed, RSS, and SOCKS5 proxy hostname lookups no
  longer create OS-resolver sockets in contained modes.
- Operators using interface-based DNS with a non-standard resolver must set
  `network.dns_servers`; the daemon reports a clear blocked error otherwise.
- Unauthenticated LAN Web UI access through a DNS name requires adding that
  name to `api.trusted_hosts`; loopback and IP access continue to work.
- Containment health may be up to 500 ms stale for policy-only checks, while
  bind failures and gate blocks remain immediate. This is shorter than the
  existing five-second health-monitor interval.
- Tests can inject explicit DNS endpoints and a counting probe instead of
  depending on host resolver configuration.

## Related Documents

- `design/vpn-network-containment.md`
- `design/configuration.md` and `docs/configuration.md`
- ADR-0022, ADR-0024, ADR-0044, ADR-0049, ADR-0051
