# Architecture

This document describes SwarmOtter's architecture.

## Overview

SwarmOtter is a Rust async daemon with these layers:

- **Core engine** (`swarmotter-core`): bencode, v1/v2/hybrid torrent and
  magnet identity parsing, domain models, network containment logic, queue/bandwidth/ratio
  logic, storage layout and fast-resume, watch-folder import logic, named
  policy resolution, peer-admission filter compilation, and the torrent
  registry. Pure, testable logic with no direct socket creation. The
  bencode decoder in `swarmotter-core::bencode` and the metainfo builder in
  `swarmotter-core::meta` form the shared bencoded-input trust boundary
  (ADR-0050). `.torrent` uploads, bulk base64 metainfo, magnet `info` dicts
  fetched via BEP 9, and watch-folder files are bounded by
  `MAX_TORRENT_METADATA_BYTES`, `MAX_BENCODE_DEPTH`, `MAX_BENCODE_NODES`,
  `MAX_TORRENT_FILES`, `MAX_TORRENT_PIECES`, and `MAX_PIECE_LENGTH` before any
  piece-sized allocation. BEP 52 identities are computed from exact bencoded
  `info` bytes; pure-v2 transfer uses a separate SHA-256 file-tree/piece-layer
  engine, while hybrid records retain a v1 primary locator and a full-v2 alias
  for compatibility (ADR-0065). A full `TorrentKey` is used for library,
  queue, API, resume, and persistence ownership; the distinct 20-byte
  `PeerInfoHash` exists only at peer/tracker/DHT wire boundaries. Restored
  daemon state is a separate SQLite boundary: durable records must deserialize
  safely, raw metainfo must retain its exact identity bytes, and restored
  `TorrentMeta` values must pass `TorrentMeta::validate()` before runtime use.
  No malformed input may panic the daemon.
- **Network layer** (`swarmotter-core::net`): centralized interface/source
  binding, route validation, VPN/NIC health, and fail-closed enforcement via
  the `InterfaceProbe` trait and the live `NetworkBinder` abstraction. No
  engine component creates sockets directly; all torrent traffic goes through
  the binder (peer TCP, inbound TCP listener, tracker HTTP, UDP trackers,
  DHT, and uTP traffic) — see `vpn-network-containment.md` and ADR-0012. UDP
  trackers are implemented in `swarmotter-core::udp_tracker` (BEP 15) and uTP
  (BEP 29, with LEDBAT congestion control, SACK, and the full connection
  lifecycle) is implemented in `swarmotter-core::utp`, both over the binder's
  contained UDP socket. The engine selects TCP/uTP peer transports per config
  and wraps either already-contained peer byte stream in MSE/PE when its
  effective encryption policy requires it; the wrapper creates no socket or
  resolver (see `configuration.md`, ADR-0020, and ADR-0063). An opt-in
  `Socks5Binder` can wrap the contained TCP path for peer TCP and HTTP(S)
  tracker/webseed traffic; it uses contained proxy DNS/connection, remote
  target DNS, and blocks UDP rather than providing a direct fallback
  (ADR-0062). Opt-in NAT-PMP/UPnP router mapping,
  UPnP SOAP control, and operator-configured listener reachability tests use
  the same binder boundary; none can create a default-route diagnostic or
  router-control socket (ADR-0059, ADR-0060).
- **Storage layer** (`swarmotter-core::storage`): v1 contiguous and BEP 52
  file-tree-aware file layout, partial/sparse files, SHA-1/SHA-256 piece
  read/write and verification, full-key fast resume, forced recheck,
  move/rename, active-only suffix finalization, and missing/changed file
  detection logic. Runtime storage I/O reuses
  per-torrent file handles and flushes cached writes at read/verification and
  move/remove boundaries rather than after every block write. The daemon owns
  root-scoped atomic active-work admission, shared verified-write limiters,
  RAII recheck permits, and observational actual-I/O metrics. Best-effort mount
  diagnostics and explicit resume/state/fallback placement remain local;
  same-directory atomic replacement is retained for durable files. Optional
  NOCOW only touches newly created supported Btrfs payload files before data
  is written. These local controls never create or alter torrent network paths
  (ADR-0043, ADR-0056, ADR-0064).
- **API layer** (`swarmotter-api`): REST endpoints plus SSE/WebSocket events
  built on `axum`. The API is a first-class product surface (see ADR-0004 and
  `api.md`). It talks to the daemon through the `DaemonOps` trait, so the
  daemon owns all torrent state and enforces containment.
- **Web layer** (`swarmotter-web`): a practical, function-over-form Web UI
  that consumes the same API exposed to external automation (see ADR-0006).
  Assets are embedded at compile time.
- **Daemon** (`swarmotterd`): owns torrent state, networking, disk I/O,
  queueing, settings, durable registry state, and lifecycle. Implements
  `DaemonOps`, wires the API + Web UI into a single `axum::serve`, runs the
  network health monitor, opt-in router-mapping lease lifecycle, listener
  reachability diagnostics, and watch-folder scanner, compiles immutable
  peer-admission policy generations, resolves live profile values, and spawns the live
  `TorrentEngine` task per active torrent (`swarmotterd::engine`). A single
  process-wide `SeederHub` (`swarmotterd::seeder`) owns the contained inbound
  peer listener, routes plaintext and encrypted handshakes to registered
  torrents, and owns every accepted peer session. Engine state is reconciled
  into torrent summaries and a versioned local SQLite state store preserves
  torrent and queue state across restarts. Each retained torrent owns one
  `Arc<RateLimiter>` shared by its downloader and seeder, and seeder registry
  transitions are serialized with `TorrentState`/`SeedingStatus` updates. The
  durable state store uses versioned SQLite migrations, full WAL checkpoints,
  and the existing serialized write/rollback boundary (see ADR-0016,
  ADR-0046, ADR-0052, ADR-0065, ADR-0066, and ADR-0067).
- **Discovery recovery:** the last successful announce's swarm population
  signal survives thin/unusable peer lists and transient tracker failures.
  Empty-peer recovery forces a completed DHT lookup for the unusable-peer
  episode before starting a bounded empty-swarm grace period; skipped refreshes
  supply no evidence. Exhausted transient attempts use the existing retry queue.
  `tracker_error` requires every attempted tracker to explicitly reject the
  announce with no successful announce or usable alternative source, and manual
  Reannounce/Resume/Start Now clears it (ADR-0070).
- **Per-torrent health** (`swarmotter-core::models::health`): a deterministic
  calculator that turns live engine state (piece availability, peer
  usefulness, throughput, recent stability, discovery) into a `TorrentHealth`
  with a 0..100 score, 0..5 bar mapping, human-readable label, per-component
  sub-scores, and human-readable reasons. The same calculator is exercised
  by unit tests and by the daemon during state reconciliation so the API
  and the Web UI agree on the score. The Web UI renders a signal-bars
  indicator from the API field (no image asset).

## Crate layout

```text
crates/
├── swarmotterd/      # daemon binary + lib (runtime, DaemonOps impl, live engine, seeder, metadata, dht, netbinder, rss_store)
├── swarmotter-core/  # core types and engine logic
│   └── src/ bencode, dht, endgame, error, extensions, hash, magnet, meta, models/, net/ (binder, config, probe),
│            peer, peer_filter, policy, tracker, udp_tracker, utp/ (mod, header, sack, congestion, stream), queue, ratio, bandwidth, storage/ (io, layout, resume),
│            torrent, watch, rss, config
├── swarmotter-api/   # API layer (routes, handlers, envelope, events)
└── swarmotter-web/   # embedded static Web UI
```

The daemon and engine use explicit ownership modules while preserving the
`swarmotterd::daemon::*` and `swarmotterd::engine::*` library facades:

```text
swarmotterd/src/
├── daemon/
│   ├── mod.rs                         # runtime types and public facade
│   ├── construction.rs                # shared-resource wiring
│   ├── lifecycle.rs                   # DaemonOps lifecycle implementation
│   ├── scheduler.rs, seeding.rs       # queue and seeder ownership
│   ├── settings.rs, watch.rs          # reconfiguration and watch ingestion
│   ├── rss.rs                         # RSS polling, preview, intake, outbox consumer
│   ├── policy_runtime.rs              # effective profile resolution + durable assignment
│   ├── storage_controls.rs            # root admission, write pressure, recheck permits
│   ├── containment.rs, diagnostics.rs # gate/recovery and observations
│   ├── persistence.rs                 # restore, checkpoints, rollback
│   └── tests.rs
└── engine/
    ├── mod.rs                         # engine types, builders, public facade
    ├── discovery.rs, peer_session.rs  # candidate sources and wire sessions
    ├── download.rs, parallel.rs       # serial and parallel scheduling
    ├── endgame.rs, webseed.rs         # bounded specialized download paths
    ├── progress.rs                    # accounting updates
    └── tests.rs
```

The binary imports `swarmotterd::{daemon, logging}` and does not redeclare
library modules. Consequently daemon unit tests compile once under the library
target. Native torrent handlers follow the same ownership rule under
`swarmotter-api/src/handlers/torrents/`: `add`, `bulk`, `query`, `lifecycle`,
and `settings` are re-exported by `mod.rs`, preserving the existing router and
handler paths.

## Web UI asset and module boundary

The Web UI remains build-step-free vanilla JavaScript. `/app.js` is an ES-module
entry that alone composes the feature modules served under `/js/`: `api.js`,
`state.js`, `torrents.js`, `details.js`, `settings.js`, `events.js`, and
`ui.js`. Feature modules depend only on the shared API/state/UI layers and use
entry-injected callbacks for cross-feature actions, so the import graph is
acyclic. `swarmotter-web/src/lib.rs` embeds and routes every module with
`application/javascript; charset=utf-8`.

Every HTML and module response passes through the same security middleware.
The Content Security Policy remains `script-src 'self'` with no inline-script
exception, and the module routes retain the entry script's absence of an
explicit cache header. Route tests assert status, content type, CSP, and cache
policy for every module. Contributor checks run
`scripts/check-web-js-modules.sh` so every JavaScript asset is parsed with ES
module semantics. `scripts/check-web-ui-startup.sh` then loads the production
index markup and complete `app.js` import graph, supplies successful initial
torrent, statistics, and doctor responses, and requires the table and health
badge initialization to finish without an uncaught exception. The executable
watch-history and seeding-policy DOM harnesses remain part of the test surface.

## Control plane vs data plane

The control plane (API/Web UI) is separate from the torrent data plane. The
API/Web UI may bind to localhost, a LAN address, or a reverse proxy listener.
Torrent data traffic binds separately to the configured VPN/NIC path. Exposing
the API on LAN must not let torrent traffic use the LAN/default route. The
daemon evaluates network containment at startup and periodically; in strict
fail-closed mode, torrents enter `network_blocked` state when the path is
unavailable while the control plane stays available.

## Contained HTTP and tracker scrape

`swarmotter-core::net::ContainedHttpClient` is the shared tracker announce,
supported HTTP/HTTPS scrape, and webseed range transport (ADR-0055). Each hop
uses `NetworkBinder::connect_host`; the ordinary contained binder resolves and
connects through its path, while `Socks5Binder` keeps the target hostname for
a remote-DNS SOCKS `CONNECT`. TLS is layered over that stream, and Hyper is only
an HTTP/1 codec through its Tokio I/O adapter. There is no Hyper connector,
resolver, pool, or general client capable of creating a socket. Requests use
origin-form targets and exact Host authorities. One logical timeout spans
redirects and the decoded body, while decoded tracker bodies and exact webseed
ranges have independent hard caps.

`swarmotter-core::net::dns` sends hostname queries over the same contained UDP
sockets, with a contained TCP fallback for truncated responses. The binder
selects explicit `network.dns_servers`, non-loopback `resolv.conf` servers, or
systemd-resolved link DNS and fails closed when none can be used. The OS
resolver is limited to a current network namespace or explicit `mode =
"disabled"`. Source-only configurations pin the source address's owning device.
A bounded policy cache avoids per-connection/message probe subprocesses while
the live gate remains authoritative (ADR-0091). Inbound seeding enforces a
128 KiB block cap and a listener session ceiling independent of `max_peers`;
the uTP stream adapter applies bounded, lossless backpressure (ADR-0092).
Trash apply is serialized with writers and keeps a failed entry rather than
deleting the only payload copy (ADR-0093).

Only the bounded redirect set is followed, every hop reconnects through the
binder, HTTPS downgrade is rejected, and webseed Range survives redirects.
Tracker announce/scrape require a final 2xx; webseed requires an exact 206 and
matching Content-Range/body length. HTTP(S) scrape is derived only from a final
`announce*` path component and parses BEP 48 through the bounded bencode
decoder. UDP and non-derivable paths are recorded as unsupported without a
network call.

Engine announce activity schedules scrape for initial downloads, magnet
metadata discovery using the real hash, explicit/periodic reannounce, and
completion. The owned seeder announce loop does the same for active seeds.
Each tracker has a separate scrape snapshot: the newest attempt updates
status/time/error, while only a successful exact-key response replaces retained
counts. Join failures are attributed to the tracker and included in recent
tracker-failure accounting. API compatibility counts prefer a successful
announce and fall back to retained scrape counts when announce has not
succeeded; downloaded count uses scrape when available.

## Request flow

1. A client (Web UI or external script) calls `/api/v1/...`.
2. The handler parses the request and calls the `DaemonOps` implementation.
3. The daemon mutates its torrent registry and enforces network containment.
4. Durable mutations atomically checkpoint the torrent registry and queue.
5. The daemon publishes events via the `EventBroker` to SSE/WebSocket
   subscribers.
6. The handler returns the standard `{ success, data, error }` envelope.

Operations holding both the torrent registry and queue locks acquire the
registry first (ADR-0077). Queue planning and persistence use this shared order
to avoid blocking each other indefinitely. Separate accesses release their
guards before acquiring the other lock; persistence releases both before
serialization and database writes.

The queue generation also carries the durable master traffic switch. Activating
it stops every live downloader, metadata fetch, seeder, DHT lookup, and shared
inbound listener under the data-plane transition lock, marks affected records
queued/completed, and persists before the lock is released. Downloader and
seeder admission check the same flag, so queue reconciliation, start-now
bypass, and containment recovery cannot reintroduce traffic until an explicit
unpause persists first and then reconciles the queue. See
[ADR-0090](adr/0090-durable-master-traffic-switch.md).

Paginated library queries share an immutable snapshot. Record mutations
invalidate the changed rows. Changes to queue order or inherited seeding policy
invalidate the associated projections. Filtering and sorting run after releasing
the lifecycle and registry locks. A repeated query can reuse its page and
facet counts until the snapshot changes.

Removal checkpoints the projected registry, queue and RSS removal evidence
before publishing the new generation. For explicit payload deletion, the daemon
first checkpoints a stopped, retryable record. If unlinking or the final
checkpoint fails, that record remains available to finish the operation. A
disconnected API caller does not cancel a removal between these steps.

Resolving magnet metadata establishes its piece space. The engine marks the
first correctly sized empty map as provisional until storage supplies verified
progress. Persistence recovers a malformed in-memory update from a compatible
durable map for the affected torrent, while other changes commit together.
See [ADR-0081](adr/0081-magnet-progress-and-pause-attribution.md).

## Durable torrent add and watch ingestion

API file, magnet, and watch-folder additions converge on one daemon transaction
(ADR-0054). The existing storage-ownership lock spans duplicate determination,
storage/containment/path preflight, exact registry/queue membership snapshots,
in-memory insertion, and durable state persistence. Persistence failure restores
only the affected hash's exact snapshots before the lock is released. Per-
torrent runtime resources, `torrent_added`/stats events, and queue reconciliation
are created or scheduled only after the durable checkpoint succeeds. Watch
duplicates use this primitive's non-mutating duplicate result; the API maps it
to its existing conflict contract while watch processing treats it as success.

Before registration, explicit add/watch profiles and labels resolve against the
current profile configuration. The resolved storage paths and start-or-paused
admission decision are captured in the durable torrent record so later
profile, label, or global-auto-start edits cannot relocate payload data or
change a snapshot-bearing torrent's admission intent. Queue priority, seeding,
and bandwidth continue to resolve from the current profile for torrents that
inherit them; legacy records are migrated transactionally when profile
configuration is replaced (ADR-0057).

The watch runtime owns one whole-scan mutex and a non-durable observation map
keyed by normalized absolute root plus normalized relative path. Complete
directory walks and bounded file reads run in blocking tasks. Walks use
`symlink_metadata`, reject symlink roots, skip every child symlink, and return
sorted paths. Each folder also excludes its own strict-descendant lexical
archive/failure paths from its scan; exclusions use component boundaries and do
not affect a separately configured overlapping root. Two identical
length/modified-time scans are required before an attempt. Changed-during-read
metadata resets stability without a terminal event. Only successful complete
scans prune missing observations; removed configured roots are pruned
explicitly. Processed fingerprints and the insertion-ordered 10,000-result
history intentionally reset on restart.

Permanent watch input errors and transient operational errors have different
retry/action behavior. Archive/failure actions create missing destinations and
use create-new copy/remove semantics so an existing file is never replaced.
Post-action failure remains attached to the primary result for UI/event
reporting and requires operator intervention rather than repeated import.

## Local torrent creation and immediate seeding

Local creation is a daemon-owned blocking operation over a snapshot restricted
to configured storage roots. Source entries must be regular files or
directories; symlinks and special files are rejected, and file identity is
checked before and after reading. The streaming hasher produces v1 SHA-1
pieces across file order and BEP 52 block/piece roots per file without loading
the source into memory. It runs under the most-specific root's recheck permit,
so creation participates in existing storage budgets.

The canonical builder emits v1, pure-v2, or hybrid bencode with optional tracker
tiers, webseeds, and private flag. The exact document is re-parsed by the normal
bounded parser before the API returns `metainfo_hex` or the Web UI offers a
download. Immediate seeding registers the generated metainfo through the normal
durable add mutation with the source parent as the data root and the creation
hash as the completed verified piece map; queue/seeder reconciliation then
starts the contained seeder. A duplicate or registration error still returns the
export and reports the seed error (ADR-0083).

## Discovery performance diagnostics

Engine state retains bounded per-tracker attempt/success/retry/latency/yield
evidence, per-peer discovery-source sets, and per-webseed verified-byte/error
state. Tracker policy is resolved from live profile host rules plus exact
per-torrent disables. The daemon exposes these facts through tracker/peer/webseed
rows and safe maintenance endpoints; copied diagnostics redact passkeys and
credentials. No diagnostic creates a socket outside the contained binder
(ADR-0088).

## Versioned OpenAPI and interactive documentation

The API crate owns a route catalog that generates an OpenAPI 3.1 document served
at `/api/openapi.json`. A test parses `routes.rs` and compares actual registered
path/method pairs to the catalog; a deliberate drift fixture must fail. The
document embeds representative JSON Schemas and examples for shared envelopes,
torrents, creation, provenance, RSS, trash, and compatibility responses. Live
local-daemon exchanges from native, qBittorrent, and Transmission surfaces are
validated against those schemas.

`/api/docs` serves a self-contained, dependency-free explorer. It fetches the
same-origin document, uses normal API token authentication, marks
state-changing operations, and loads no external scripts, CDNs, analytics, or
remote styles. Documentation routes are public; invoked operations retain all
normal auth/origin/compatibility controls (ADR-0087).

## API-backed CLI

`swarmotterctl` is a separate control-plane binary with no torrent data-plane or
private-state access. It uses HTTP/1 over the native API, validated TLS for
remote endpoints, file/environment credentials, server-side query pagination,
and a stable human/JSON output and exit-code contract. All lifecycle and
destructive semantics remain daemon-owned (ADR-0086).

## Cleanup preview, trash, and retention

Cleanup selection is recomputed at execution time: configured roots, current
path ownership, symlink status, shared payload paths, and existence are checked
again rather than trusting a preview snapshot. Whole-torrent moves use the
existing exclusive storage move path, retain a serialized record and optional
exact original metainfo, then remove the live record in the durable state
transaction. Stale-partial moves retain only selected files and leave the record
live.

Trash entries are filesystem-backed under `entries/<id>`; in-progress moves stay
under `.staging/<id>` and are visible as incomplete. Restore accepts only a
fail collision policy and preflights every destination before moving. Retention
rules select by effective profile, label, state, and age; they never delete
data in the background. No trash operation creates torrent network traffic
(ADR-0085).

## Provenance, deterministic magnets, and portable export

Source comment, creator, creation date, and encoding are parsed from metainfo and
stored with the torrent record. Operator annotations are separate fields with
durable update timestamp/actor; state-store history emits an annotation audit
event when the annotation changes, and the original metainfo BLOB is never
rewritten.

Magnet generation uses the full identity model and produces deterministic
ordering with percent-escaped query values. Tracker policy is all/primary-tier/
none; private tracker URLs require explicit consent. The existing authenticated
single-export endpoint remains the only source-document download. Batch export
builds a tar archive containing a JSON manifest and retained original bytes only;
each missing original is an explicit `unavailable` entry (ADR-0084).

## RSS intake and durable history

RSS subscriptions are configuration entries, but accepted magnets and torrent
attachments use the same durable add transaction as API, magnet, and watch
intake. The bounded core reader handles RSS and Atom. Feeds, attachments and
the two supported hash-checked detail-page formats use the shared contained
HTTP client (ADR-0082). Preview evaluates
rules and duplicate state without writing. The first successful poll establishes
the baseline, with explicit current-match import and retry/reconsider actions as
separate operations.

The daemon owns one shared RSS SQLite history database (`<state file>.rss.sqlite`
by default). It stores per-feed listings, decisions, poll/retry state, and
identity attribution. Full v1 and v2 locators are indexed as aliases of the
canonical record, so a renamed listing and a hybrid's v2 locator resolve to the
same torrent. Verified completion evidence is source-agnostic and survives
removal.

The main SQLite schema adds `rss_outbox`. Completion and removal paths enqueue
an event in the same transaction as the library update; a consumer applies it
idempotently to the history database and then acknowledges it. The daemon
serializes outbox reads/acknowledgements with the existing state-write lane.
Duplicate checks consult stored completions, unacknowledged events, identity
attribution, and the live registry. If history is unavailable, automatic RSS
adds are deferred and the error is exposed rather than risking a duplicate.

## Runtime ownership and reconfiguration

The daemon owns and awaits every torrent data-plane task: engines, tracker
announce sidecars, DHT work, the shared inbound listener, and accepted inbound
peer sessions. Network, listen-port, IP-family, uTP, global encryption, or DHT
changes stop the complete old task set before the new configuration is
installed and eligible torrents are reconciled with fresh binders. This
prevents a task from retaining an obsolete containment policy (ADR-0047).

MSE/PE is a `PeerDuplex` wrapper, not a transport or socket factory. Outbound
peer and magnet-metadata sessions apply the resolved torrent override, profile,
or global mode over the selected contained TCP/uTP stream. Required mode has no
plaintext retry; preferred mode retries plaintext only on that same selected
contained transport. Profile or label-map updates refresh the future inbound
TCP registration and restart only active download/metadata engines whose
effective mode changed after persistence. Existing negotiated sessions remain
on their established wire stream; a production inbound-uTP listener is not part
of this architecture (ADR-0063).

Peer-admission filtering is a separate, global admission layer (ADR-0058).
The daemon compiles a bounded immutable generation from local rules/imports
before installation. Tracker, DHT, PEX, direct, metadata, and inbound paths
ask it whether an IP may be admitted before an outbound connection or inbound
service; a peer-ID-prefix check follows the handshake. A rejected candidate
never weakens or replaces `NetworkBinder`: an accepted candidate still receives
only a contained socket. Replacing the policy reconstructs peer-bearing work
transactionally, restoring the previous generation on failure.

Peer-session ownership is a separate runtime resource boundary (ADR-0053).
Every outbound metadata, serial, parallel, or endgame TCP/uTP connection holds
one process-wide and one per-torrent RAII permit from before socket creation
through session teardown. The shared inbound listener acquires the global
permit immediately after accept and the routed torrent permit after identifying
the info hash. Trackers, webseeds, DHT nodes, DNS, discovery, and retry waits do
not consume this peer-specific budget. `max_peers = 0` is unlimited but still
counts observed live sessions; `max_peers_per_torrent = 0` selects 64.

Peer-cap PATCH/PUT reconstruction holds the data-plane transition lock through
old-task shutdown, provisional config/pool installation, and synchronous
policy-eligible restart. Exact prior pool identities, all torrent lifecycle and
recovery-intent fields, durable state, config bytes, and formerly owned tasks
are restored on reconstruction or persistence failure. Candidate selfish
completion remains inactive until persistent commit so provisional tasks cannot
perform irreversible removal.

File wanted flags and priorities are converted into a shared piece-selection
map used by peer, endgame, and webseed paths. Only a full verified piece set is
eligible for the completed-content seeder registry. Exact torrent and file
progress is recomputed from verified piece byte-range intersections, so a
boundary piece credits only the bytes it covers and the final piece is never
treated as full length (ADR-0048, ADR-0052).

Complete-content seeding uses two coordinated lifecycle layers. `TorrentState`
remains the coarse state while `SeedingStatus` distinguishes queued, active,
ratio-stopped, idle-stopped, and manually stopped records. A live
`SeedRegistry` entry is authoritative for `seeding` + `active` and for the
global active-seed count. Fail-closed containment temporarily sets
`network_blocked` while preserving the prior fine-grained status and durable
recovery intent.

## Constraints

- Rust edition 2021, async runtime (tokio), SPDX license headers on source
  files.
- No ad hoc socket creation outside the network containment layer.
- Avoid `unwrap`/`expect` in production paths where a meaningful error exists.
- Keep modules small and focused.
- Minimal, Apache-2.0-compatible dependencies (see ADR-0009).

## Supervision and shutdown

ADR-0078 defines essential worker supervision, completed-work heartbeats, an
independent process watchdog, and terminal containment during shutdown. `/live`
checks application progress independently of VPN state. Worker failures and
sustained stalls cause bounded cleanup and nonzero exit for service recovery.
Event clients close before HTTP drain; current worker transactions finish before
torrent shutdown and checkpointing. Logging uses bounded background delivery.
Persistence doctor counters report cumulative lock wait, snapshot/scan, SQLite
write, total/maximum operation latency, errors, and serialized record bytes.

Startup ownership validation is indexed by normalized payload/resume path and
runs on the blocking pool, so 3,000+ torrent libraries do not scan every
snapshot pair on a Tokio worker. The same indexed check runs for storage/profile
configuration transitions; an RSS-only replacement skips it because RSS cannot
change storage ownership. Restoration reports loading, record validation,
ownership validation, payload verification, and starting phases through
`/restore-progress`, and the unauthenticated index serves a small progress page
instead of raw 503 JSON (ADR-0094).

Startup readiness, verified peer completion notifications, incremental retention, and Compose recovery follow [ADR-0080](adr/0080-library-and-container-recovery.md).


### Embedded browser workspaces

The application shell, navigation, telemetry history and workspace primitives are shared by the six primary views. The router embeds the ES modules, vendored grid, font subsets and CSS in the daemon. The controls use the same authenticated v1 API as other clients. Browser-only fixture services live under Web UI tests. See [ADR-0089](adr/0089-shared-operational-workspaces.md).
