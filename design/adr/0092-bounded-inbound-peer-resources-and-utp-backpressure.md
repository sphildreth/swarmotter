# ADR-0092: Bounded inbound peer resources and lossless uTP backpressure

## Status

Accepted

## Context

Inbound seeding accepted peer-supplied block lengths without the downloader
path's 128 KiB ceiling. A peer could request a piece-sized allocation, and the
shared listener had no session cap when `bandwidth.max_peers = 0` (unlimited).
Separately, the uTP stream adapter used an unbounded producer channel, reported
successful writes immediately, and discarded the unsent suffix when the
connection's send buffer was full. That could truncate a peer-wire frame and
permanently desynchronize the stream. Duplicate ACK numbers also grew the
congestion window.

## Decision

- `MAX_SERVED_BLOCK_BYTES` (128 KiB) applies to every inbound seeder block
  request; zero, oversized, and choked requests are rejected before storage
  access.
- The shared inbound listener has an independent hard ceiling of 1,024
  concurrent sessions. It is separate from the configurable peer-session budget
  and applies even when that budget is unlimited.
- `UtpStream` uses a byte-bounded producer queue with real `Pending`
  backpressure. The driver retains a partially written chunk when the uTP send
  buffer is full and retries it; it never drops queued bytes.
- The congestion controller receives an ACK only when the cumulative ACK
  advances, so duplicate ACK/STATE packets cannot inflate the window.

## Consequences

- A remote peer can no longer use inbound seeding as an unbounded allocation or
  task/fd exhaustion primitive.
- A slow uTP peer applies backpressure to the peer-wire writer instead of
  causing silent frame loss; memory is bounded by the producer queue plus the
  connection's send buffer.
- The hard session ceiling may reject connections above 1,024 concurrent
  inbound sessions regardless of `max_peers`; this is intentional listener
  protection.
- uTP duplicate ACKs no longer inflate throughput estimates or trigger bursts.

## Related Documents

- `design/architecture.md`
- `design/vpn-network-containment.md`
- ADR-0013, ADR-0020, ADR-0053
