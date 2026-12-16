# API Design Notes

This document records the design contract for SwarmOtter's API. User-facing
endpoint documentation belongs in the published mdBook page:
`../docs/api.md`.

The API is a first-class product surface (ADR-0004). It is implemented in the
`swarmotter-api` crate on top of `axum`; foundational decisions are recorded in
ADR-0009 and ADR-0010.

## Design principles

- JSON request/response by default.
- Consistent `{ success, data, error }` response envelope.
- Stable snake_case machine-readable error codes.
- Stable object identifiers based on canonical full torrent locators.
- Native API versioning through the `/api/v1` prefix.
- Complete coverage of user-facing daemon features.
- Suitable for scripts, browser integrations, and the built-in Web UI.
- The Web UI uses the same API as external automation; it does not have a
  privileged internal channel.
- Browser requests to `/api/v1`, `/transmission/rpc`, and `/api/v2` are guarded
  by one outer origin policy. Same-origin Web UI behavior is identical in both
  authentication modes. Configured unauthenticated LAN listeners still trust
  their network boundary, and non-browser clients remain compatible when both
  Origin and `Sec-Fetch-Site` are absent. A valid Chrome extension Origin is a
  narrow cross-origin exception only in authenticated mode with a valid API
  token. See ADR-0044 and ADR-0049.

## Compatibility contract

- Breaking native API changes require a new version prefix, such as `/api/v2`,
  rather than changing `/api/v1` in place.
- Error codes are part of the automation contract. Rename or removal requires
  the same compatibility treatment as a breaking API field change.
- SSE and WebSocket events share the same event object shape. The daemon
  publishes lifecycle and status changes through the shared broker so clients
  can subscribe instead of polling list endpoints for every update.
- SSE streams use keep-alives, WebSocket streams use pings, and subscribers that
  fall behind the broker buffer receive an `events_dropped` notice.
- Native list and detail summaries expose an optional `pause_reason` while
  paused. The daemon records the operation that caused the transition. An
  absent reason on a legacy record means its origin is unknown (ADR-0081).
- Native torrent add requests support add-time options such as paused start
  behavior without requiring add-then-pause sequencing; see ADR-0029.
- Native add requests may also register metadata-first previews and a
  deterministic unwanted-file selection. Preview magnets use only the
  contained metadata path and remain paused before payload transfer; an
  explicit Resume or Start Now is required to clear the persisted preview
  gate (ADR-0066).
- Add requests return after registration, queue insertion, and durable state
  persistence; persistence failure restores exact hash-specific snapshots and
  emits/schedules nothing. Expensive queue reconciliation and engine startup
  remain asynchronous and coalesced for rapid add bursts; see ADR-0030 and
  ADR-0054.
- Batch add and remove endpoints are part of the native `/api/v1` compatibility
  contract for clients that submit or operate on many torrents at once; see
  ADR-0031. Bulk lifecycle actions (pause, resume, recheck, restart) extend the
  same per-item result contract to the Web UI selection workflow; see ADR-0069.
- `GET /api/v1/torrents` remains the legacy full-array list endpoint. Large
  libraries should use `GET /api/v1/torrents/query` for explicit filtering,
  sorting, pagination, counts, and grouping without changing the legacy
  response shape; see ADR-0036.
- `GET /api/v1/session` and `PUT /api/v1/session` expose a durable master
  traffic switch (`{ "paused": boolean }`). While active, no downloader,
  metadata fetch, seeder, DHT lookup, or shared inbound peer listener may run,
  and start-now bypass cannot override it. The switch is persisted with the
  queue generation and never changes per-torrent `pause_reason` attribution;
  `GET /api/v1/stats` reports it as `session_paused` (ADR-0090).
- `GET /api/v1/stats` includes scheduler diagnostics for large libraries:
  configured active caps, requested and granted download/metadata slots,
  running engine counts, retry-backoff counts, peer-worker budget, and
  saturation booleans. These fields are additive to the `/api/v1` stats shape;
  see ADR-0042.
- The scheduler's authoritative peer-session fields are `peer_limit`,
  `peer_permits_in_use`, `peer_permits_available`, and
  `peer_sessions_denied` (ADR-0053). Unlimited global mode reports limit `0`
  and available `null` while in-use still counts observed sessions. Retained
  `peer_worker_global_limit`, `peer_worker_per_torrent_limit`,
  `effective_peer_worker_limit`, `peer_worker_budget`, and worker-saturation
  fields are additive compatibility telemetry for engine worker pressure; they
  do not enforce or measure the process-wide connection cap.
- A peer-limit PATCH or full PUT returns success only after transactional
  data-plane reconstruction succeeds. Full PUT persists only after eligible
  ownership is verified; failures restore prior runtime/config/state files.
- Storage add-time preflight is part of `/api/v1` compatibility: when
  configured reserves are not met on the target storage root, add requests reject
  before data write.
- Optional compatibility endpoints, currently `/transmission/rpc` and `/api/v2`,
  are isolated from the native API and delegate to native daemon operations
  rather than a separate engine. qBittorrent category catalogs derive from
  native labels/profiles and category/profile changes use the native durable
  label and profile-assignment transactions. qBittorrent lifecycle, location, file, tracker, and
  property endpoints plus Transmission's optional `profile` add/set field are
  translations over the same `DaemonOps` behavior; neither surface maintains
  a second torrent store or routing path (ADR-0061). Transmission storage
  directories are server-configured by default: `torrent-add` and
  `session-set` ignore directory fields and `torrent-set` /
  `torrent-set-location` ignore location fields unless
  `compatibility.transmission.allow_download_dir_override` is enabled
  (ADR-0095).
- Native and compatibility selectors accept only canonical 40-character v1 or
  hybrid-primary locators and 64-character pure-v2 locators. A hybrid's full
  v2 locator resolves to its canonical v1 record. The 20-byte peer/tracker/DHT
  wire identity is deliberately not an API key or compatibility hash.
- `/api/v1/network/health` preserves the flattened containment health shape
  and additively returns non-sensitive `port_mapping` and `port_test` status.
  Dedicated mapping-status/refresh and port-test routes delegate only to the
  daemon's contained runtime operations. Mapping and test results are
  informational and cannot change the containment gate or torrent lifecycle
  (ADR-0059, ADR-0060).
- Origin protection is not compatibility-specific authentication. The shared
  guard runs before native auth, Transmission session negotiation, qBittorrent
  SID handling, compatibility-enabled checks, request extraction, and daemon
  operations. It rejects with HTTP 403 using the native JSON envelope,
  Transmission JSON error object, or qBittorrent plain-text error as appropriate.
- An Origin-bearing request must contain exactly one UTF-8 Origin and Host. The
  Origin must be a serialized `scheme://authority` without user information,
  path, query, or fragment and must match the normalized Host authority. Scheme
  is intentionally ignored for TLS termination. `Sec-Fetch-Site` accepts only
  one `same-origin` or `none` value, or no value; every other or duplicate value
  fails closed.
- A `chrome-extension://` Origin is classified separately instead of compared
  to Host. Its authority must be exactly one Chromium extension ID (32 lowercase
  `a`-`p` characters) without port or suffix, and Host must still be one valid
  authority. The outer guard permits it only when `api.require_auth = true` and
  one unambiguous Bearer or `X-SwarmOtter-Auth` value matches `api.auth_token`.
  Auth-disabled mode and missing/invalid/duplicate credentials return 403 before
  extraction or mutation. A token never exempts an HTTP(S) Origin from the
  same-origin rule.
- When authentication is disabled, Origin/Host equality is not sufficient:
  loopback Host names, IP literals, and `api.trusted_hosts` entries are the only
  accepted Hosts. This blocks DNS-rebinding pages while preserving trusted-LAN
  and reverse-proxy deployments. The rule is evaluated before extraction or any
  daemon call.
- Native JSON/query extractor failures are translated into the standard
  envelope with code `invalid_request` and status 400/413/415/422; compatibility
  surfaces retain their documented error bodies.
- Authentication policy is shared: when API auth is enabled, compatibility
  adapters must map their auth mechanism back to `api.auth_token`, including
  `/api/v2` Bearer and SID-cookie flows.
- Optional qBittorrent compatibility is intentionally limited to bounded
  automation endpoints and does not include indexer/search/discovery APIs.

## Metadata trust boundary

- Bencoded torrent metadata ingress — `.torrent` uploads to
  `/api/v1/torrents`, bulk base64 `metainfo`, magnet `info` dicts fetched via
  BEP 9, and watch-folder files — shares one bounded parser in
  `swarmotter-core` (see ADR-0050).
- The shared bencoded metadata limit `MAX_TORRENT_METADATA_BYTES` (16 MiB) is
  enforced by the core parser before any piece-sized allocation, independent
  of `api.max_request_body_bytes` (which may be higher for other request
  payloads).
- Raw torrent uploads are streamed into a bounded accumulator capped at the
  lower of `api.max_request_body_bytes` and 16 MiB. If the configured API limit
  is lower, crossing it returns HTTP 413 `payload_too_large`; otherwise crossing
  16 MiB returns `malformed_torrent`. Bulk and Transmission base64 metainfo use
  a decoder that stops before its decoded output can exceed 16 MiB.
- Restored daemon state uses a versioned local SQLite store rather than
  bencode. A validated legacy JSON document migrates in place on its first
  successful save. Each durable torrent record, including its canonical raw
  `info` bytes when available, is checked with `TorrentMeta::validate()`
  before runtime use. Native `:hash` locators are unambiguous by length:
  40 hexadecimal characters address v1/hybrid-primary records and 64 address
  pure-v2 records. Hybrid full-v2 aliases resolve to their canonical v1
  record; a peer-wire/tracker/DHT 20-byte value is never accepted as a durable
  or API key.
- `GET /api/v1/torrents/:hash/metainfo` is an authenticated read-only export
  of the retained, byte-exact original full `.torrent` document. It returns
  `application/x-bittorrent` only when that local-file or watch-folder input
  was retained. It never reconstructs bytes from canonical `info` data,
  performs metadata retrieval, or substitutes another representation; missing
  original bytes return the normal not-found/unavailable error.
- Oversized or malformed bencoded metadata is rejected with
  `malformed_torrent` (or `bencode_error` for raw decoder overruns). No
  malformed input may panic the daemon or cause an unbounded or piece-sized
  allocation outside the documented limits.

## Tracker API contract

- `GET /api/v1/torrents/:hash/trackers` retains the existing announce fields
  and adds `scrape_status`, `last_scrape`, nullable `scrape_seeders`,
  `scrape_leechers`, `scrape_downloads`, and `last_scrape_error` (ADR-0055).
  Status values are `not_contacted`, `updating`, `ok`, `error`, or
  `unsupported`.
- Scrape attempt state and last-success counts are separate. A failed or
  task-aborted attempt updates status/time/error without erasing prior counts.
  Unsupported UDP/non-derivable trackers report `unsupported` without a
  network call.
- Existing numeric `seeders` and `leechers` prefer a successful announce and
  fall back to retained scrape counts when announce has not succeeded.
  `downloads` uses the retained scrape value when available. This is additive;
  Transmission/qBittorrent mappings keep their existing fields and consume the
  same compatibility counts without new native scrape objects.

## Storage API contract

- `GET /api/v1/storage/roots` exposes storage-root diagnostics used for
  operator visibility, add-time preflight checks, and root-control admission
  diagnostics. Each row additively reports declared active bytes, active
  rechecks, the matching lexical control path, configured limits, saturation
  warnings, best-effort mount point/options/source, actual sustained payload
  write and verification-read rates, and CoW strategy support. Mount values
  are nullable platform/container diagnostics, never a failed API response.

- `[torrent].encryption_mode` is the global transport-compatibility fallback.
  `/api/v1/settings` GET includes it in configuration snapshots and PUT accepts
  `disabled` | `preferred` | `required`, with `preferred` as the default.
  MSE/PE wraps only an already-contained TCP or uTP peer stream. `preferred`
  can retry plaintext on that same selected transport; `required` never does.
  Changing this global field live-rebuilds existing data-plane tasks and does
  not require a process restart.

## Storage configuration contract

- `[storage].minimum_free_space_bytes` and `[storage].minimum_free_space_percent`
  define the reserve rule used by add/start-time checks. These values are
  validated and enforced before payload writes.
- Repeatable `[[storage.root_controls]]` entries define the local
  `max_active_downloads`, `max_active_bytes`,
  `max_write_bytes_per_second`, and `max_concurrent_rechecks` budgets. The
  most-specific matching lexical active-write root wins; zero means unlimited.
  Root-budget saturation keeps work queued rather than converting it into a
  permanent payload error. See ADR-0056.
- `storage.resume_dir` stores fast-resume files under info-hash names without
  moving payloads. New resume files use full canonical torrent locators, while
  legacy v1 filenames remain readable for migration. `storage.state_dir` supplies the local SQLite state-store
  default only after restart and never overrides an explicit CLI/environment
  state path. The compatible default name can still be `state.json` even when
  the file has migrated to SQLite.
  `storage.temp_dir` supplies only the fallback payload root. Durable atomic
  replacement files remain siblings of their targets. `cow_strategy` defaults
  to conservative; explicit NOCOW is limited to newly created Linux Btrfs
  payload files and fails rather than silently falling back. See ADR-0064.

## Policy-profile API contract

- `GET`/`PUT /api/v1/profiles` expose and replace only the persisted
  `{ profiles, labels }` configuration section. Full replacement validates
  profile names, references, paths, and finite/non-negative ratio values before
  it affects runtime state.
- A profile's ordered tracker-host rules remain live discovery policy: the
  first case-insensitive `*`/`?` host match determines enablement and priority.
  Intake exclusions, organization/incomplete subdirectories, forced top-level
  folder, partial suffix, and explicit unwanted file indices are instead
  captured on each registered torrent before payload work.
- Native add requests and bulk add may supply a profile and labels. Labels are
  assigned before resolution so their mapping can select a profile before
  storage is chosen. Watch and compatibility intake paths follow the same
  ordering.
- `GET /api/v1/torrents/:hash/policy` returns the effective profile plus every
  resolved storage, queue, seeding, bandwidth, tracker, encryption, and intake
  value with its source layer. It includes the persisted metadata-preview gate
  and selection snapshot so clients can explain why no payload may start.
  Serialized source kinds are `global`, `profile`, `label`, `torrent`,
  `legacy_torrent`, `profile_storage_snapshot`,
  `registration_storage_snapshot`, `existing_storage_snapshot`, and
  `initial_admission_snapshot`. The registration storage source means the
  resolved storage choice was fixed at registration; the initial admission
  source means the torrent's one-time start-or-paused decision was captured
  and cannot be retroactively changed by later inherited-policy edits. `PUT`
  sets or clears an explicit profile assignment transactionally.
- `PUT /api/v1/torrents/:hash/encryption-mode` sets the durable explicit
  encryption override. Its JSON body must contain `encryption_mode`; a mode
  wins over profile and global resolution, and explicit `null` clears it. A
  successful operation persists before affected active download/metadata work
  is restarted, so a failed state write retains the preceding effective mode.
- Resolved storage and initial admission are durable create-time snapshots.
  Profile reassignment and label changes preserve existing storage, never move
  payload data, and cannot revoke a queued torrent's admission. Queue priority,
  seeding, rate caps, and encryption remain live for inheriting torrents.
  Profile or label-map replacement restarts only records whose resolved encryption
  value changes; global encryption replacement keeps the complete data-plane
  transaction. Legacy records are migrated transactionally during profile
  replacement (ADR-0063).
- `POST /api/v1/torrents/:hash/storage-preview` accepts an optional completed
  root, incomplete root, and profile assignment and returns bounded resolved
  complete/incomplete file paths without opening, creating, moving, or
  otherwise changing a payload. It is the confirmation surface for an
  organization or move decision.
- Native add and bulk-add requests can select `preview`, explicit unwanted
  indices, structured suffix/path-glob/path-segment/size exclusion rules,
  incomplete root, and active-only partial suffix. Magnet `so=` selection can
  only reduce this resulting file selection; literal `x.pe` hints enter the
  normal peer filter and contained binder without hostname resolution.

## Peer-admission API contract

- `GET`/`PUT /api/v1/peer-filter` expose and replace the global
  `{ enabled, rules, blocklist_paths, manual_bans, blocked_client_ids }`
  policy. GET includes the active direct rules, local import paths/outcomes,
  manual bans, client-ID prefixes, and rejection counters for the active
  compiled policy instance.
- `POST /api/v1/torrents/:hash/peers/ban` and `unban` modify the same global
  manual-ban list; a ban initiated from one torrent is therefore effective for
  all torrents. `POST /api/v1/peer-filter/unban` removes a global manual ban
  without requiring a selected torrent.
- Replacement parses and compiles every local source before it affects active
  peer work. Engine/session reconstruction and persistence are transactional;
  a failed update retains the preceding policy and data-plane generation.
- Filtering is an admission decision only. It rejects candidates before socket
  creation or inbound service, with peer-ID-prefix checks after handshake, and
  does not change the required contained network path (ADR-0058).

## Autopilot API contract

- `GET /api/v1/autopilot/status` returns current global autopilot state, including
  `mode`.
- `GET /api/v1/torrents/:hash/autopilot` returns the current per-torrent diagnostic
  decision, reasons, and snapshot.
- `POST /api/v1/torrents/:hash/autopilot` sets or clears per-torrent override mode
  with `{ "mode": "disabled" | "observe" | "act" | null }`.
- `GET /api/v1/settings` returns `autopilot.mode` in the configuration snapshot with
  redacted `api.auth_token` and `network.socks5.password` values.
- `PATCH /api/v1/settings` can update `autopilot.mode` as a safe runtime
  setting.
- `PUT /api/v1/settings` replaces full configuration and accepts `[autopilot].mode`
  after validation. It preserves an omitted SOCKS5 password only when the
  SOCKS5 username is unchanged, validates complete RFC 1929 credentials, and
  rejects SOCKS5 with uTP or DHT enabled because the supported proxy path is
  TCP `CONNECT` only.

`PATCH /api/v1/settings` remains constrained to runtime-safe settings and does
not accept restart-required fields.

## Per-torrent seeding contract

- Native list/detail summaries expose nullable `error`. A bounded engine run
  transitions to `tracker_error` only when every attempted tracker explicitly
  rejects the announce, no announce succeeded during that run, and no usable
  DHT, PEX, direct-peer, or webseed signal exists. The last rejection is retained
  in `error`; Reannounce, Resume, or Start Now clears it and retries. Announce
  timeouts, connection, and I/O failures use the incomplete-engine retry queue.
  A thin successful announce reporting any seeders or leechers prevents
  empty-swarm give-up, regardless of peer filtering/failure/cooldown. Enabled
  DHT must finish a lookup after known peers become unusable before an empty
  engine can exit; skipped refreshes do not establish emptiness (ADR-0070).
- Native list and detail summaries expose the persisted `seeding` object,
  `seeding_status`, ratio/uploaded counters, and resolved
  `effective_ratio_limit` / `effective_idle_limit`.
- `PUT /api/v1/torrents/:hash/seeding` replaces all three policy fields. The
  body must contain exactly `ratio_limit`, `idle_limit`, and `seed_forever`.
  Limits are non-negative (`ratio_limit` must also be finite); `null` inherits
  the global setting and zero remains an explicit target.
- The daemon persists the replacement before reporting success. Persistence
  failure restores the previous policy while leaving the truthful live
  lifecycle unchanged. Successful replacement immediately stops a newly-met
  target or requeues a complete automatic stop, but never resumes
  `stopped_manual`.
- Transmission and qBittorrent retain their documented compatibility shapes.
  Existing ratio/uploaded fields use native truthful accounting; no new
  compatibility policy controls are implied by this endpoint.

## Torrent creation API

| Method | Path | Description |
| --- | --- | --- |
| POST | `/torrents/create` | Create v1, pure v2, or hybrid metainfo from a local file/directory; optional immediate seed. |
| GET | `/torrents/create/roots` | Configured storage roots permitted to contain creation sources. |

The request carries `source`, optional `name`, `format`, `piece_length`,
ordered `tracker_tiers`, `webseeds`, `private`, and `seed`. The response carries
the exact document as `metainfo_hex`, canonical identities, size/piece/file
counts, and `seeded`/`seed_error`. Source traversal rejects out-of-root paths,
symlinks, and special files; streaming hashing runs under root-scoped recheck
limits, verifies v1 and BEP 52 hashes, revalidates the source snapshot, and
requires the generated document to round-trip through the normal parser
(ADR-0083).

## Tracker, peer-source, and webseed diagnostics

Tracker rows expose effective priority, allowed/disabled state, policy source,
last attempt, last success, retries, latency, measured peer yield (`null` vs
zero), sample freshness, and bounded recent errors. Peer rows expose observed
discovery sources (tracker/DHT/PEX/direct/resume) with multiple sources allowed
and empty meaning unknown. Webseed rows expose enabled status, verified bytes,
attempts, retries, latency, last success/attempt, and bounded recent errors.

Maintenance endpoints provide retry-now, exact tracker enable/disable,
failure-threshold cleanup preview and confirmed apply, and redacted diagnostic
text. Preview lists affected trackers; apply revalidates. All discovery traffic
remains on the contained binder (ADR-0088).

## OpenAPI and interactive documentation

`GET /api/openapi.json` serves the version-matched OpenAPI 3.1 document.
`GET /api/docs` serves a self-contained explorer that consumes the same document,
uses normal same-origin API authentication, and marks state-changing operations.
The document is generated from a route catalog checked against `routes.rs`; a
deliberate drift fixture fails CI. Native routes, request/response schemas,
envelopes/errors, binary metainfo, pagination, and events are documented.
qBittorrent and Transmission are documented as supported subsets with explicit
parity extensions (`x-swarmotter-compatibility`,
`x-swarmotter-supported-rpc-methods`). Representative examples and live
native/qBittorrent/Transmission exchanges are validated against emitted JSON
Schemas (ADR-0087).

## CLI consumer contract

`swarmotterctl` is a separate API-only client. It supports add (magnet/file),
list with server-side filters/sorting/pagination, details, health, lifecycle
actions, remove, recheck, reannounce, and limits. Human output goes to stdout and
diagnostics to stderr. `--json` emits one versioned document with
`format_version: 1`, `command`, `success`, `data`, and `error`. Exit codes
classify success, daemon/IO, usage/config, auth, missing item, connection, and
validation failures. Endpoint/token resolution is environment/file based; raw
tokens are never command-line arguments. Large lists use server pagination and
`--all` walks pages explicitly (ADR-0086).

## Cleanup, trash, and retention API

| Method | Path | Description |
| --- | --- | --- |
| GET | `/trash` | Trash path, retention rules, ready entries, and incomplete staging entries. |
| POST | `/trash/preview` | Dry-run selection by hashes or retention rule; returns exact paths, rule decision, qualification, and blockers. |
| POST | `/trash/apply` | Revalidate and move whole torrents or stale partials into trash. |
| POST | `/trash/{id}/restore` | Restore ready entry with fail-only collision policy. |
| DELETE | `/trash/{id}` | Explicit permanent purge. |

Selections distinguish whole-torrent cleanup from stale-partial cleanup. Trash
paths use exclusive/no-overwrite moves, ready manifests, and visible staging
entries. Restore preflights every destination and re-registers whole records
through the normal durable add transaction. Shared paths, symlinks, changed
layouts, missing paths, and restore conflicts are per-item outcomes (ADR-0085).

## Provenance, magnet, and export API

| Method | Path | Description |
| --- | --- | --- |
| GET | `/torrents/:hash/magnet` | Deterministic full-identity magnet with `all`, `primary_tier`, or `none` tracker policy and explicit private-tracker consent. |
| PUT | `/torrents/:hash/annotation` | Separate operator annotation with durable update timestamp/actor; source comment and original bytes are untouched. |
| POST | `/torrents/export` | Authenticated tar archive of retained originals plus `manifest.json`; unavailable items are listed individually. |

Torrent details expose source `comment`, `creator`, `creation_date`, `encoding`,
and separate annotation fields. A magnet that supplied only an information
dictionary leaves outer source fields null. Magnet ordering is deterministic:
identity topics, display name, BEP 53 selection, tracker tiers, webseeds.
Private trackers require consent. Batch export never reconstructs metadata and
never substitutes canonical `info` bytes for an original document (ADR-0084).

## RSS subscription API

| Method | Path | Description |
| --- | --- | --- |
| GET/POST | `/rss` | List or create subscriptions. |
| POST | `/rss/preview` | Preview an unsaved subscription body without persisting or marking entries seen. |
| PUT/DELETE | `/rss/{id}` | Replace or delete a subscription. History and completions survive deletion. |
| GET | `/rss/{id}/preview` | Explain listing decisions without adding or marking entries seen. |
| POST | `/rss/{id}/poll` | Poll on demand; optional explicit current-match import or reconsider. |
| POST | `/rss/{id}/retry` | Explicit retry after dismissal or transient failure. |
| GET | `/rss/{id}/decisions` | Paginated per-feed decision history. |
| DELETE | `/rss/history/completions` | Explicitly clear verified completion identities. |
| GET | `/rss/diagnostics` | Indexed duplicate-lookup diagnostic. |

Status rows expose poll state, baseline state, last success/error, retry
schedule, bounded counts, and redacted feed URLs. Decision actions distinguish
import, already present, previously completed, filtered, dismissed, unsupported,
failed, deferred, and baseline (ADR-0082).

## Watch-folder API and event contract

- `ImportResult` retains `path`, `success`, `info_hash_hex`, `error`, and
  `duplicate`. Additive fields are `outcome` (`imported`, `duplicate`,
  `permanent_failure`, `transient_failure`) and nullable
  `post_action_error`. History is insertion ordered, capped at 10,000, and not
  persisted.
- Status calls are observational: they do not advance stability. Pending counts
  include unseen/changed/stabilizing/transient-retry files and exclude unchanged
  processed fingerprints.
- Watch duplicate is a successful import result with the existing hash and no
  torrent/queue/settings mutation. Native API duplicate behavior remains the
  established `duplicate_torrent` conflict.
- `watch_folder_imported` covers imported and duplicate outcomes;
  `watch_folder_failed` covers permanent and transient attempts. Payloads carry
  path, outcome, compatibility flags, hash, primary error, and post-action
  error. Unstable or changed-during-read files emit no result/event (ADR-0054).

## Implementation ownership

- Route assembly lives in `crates/swarmotter-api/src/routes.rs`.
- Handler modules live under `crates/swarmotter-api/src/handlers/`.
- Shared daemon-facing traits and response state live in
  `crates/swarmotter-api/src/state.rs`.
- API-visible model structs should come from stable core/domain models where
  practical, not ad hoc handler-local shapes.

## Maintenance

When API behavior changes:

1. Update handlers and tests.
2. Update `../docs/api.md` for user-facing endpoint or payload changes.
3. Update ADRs or this design note only when the compatibility contract or
   architecture changes.
4. Treat `/api/v1` compatibility as release-facing behavior; see
   `VERSIONING_GUIDE.md`.

### Application liveness

`GET /live` is public and returns HTTP 200 when essential workers and registry/
queue access are responsive, or 503 while stalled or stopping. Its empty body
contains no torrent data. VPN unavailability alone does not fail liveness.
`GET /health` retains its existing network containment response. SSE and
WebSocket subscriptions close when daemon shutdown begins. Authenticated doctor
checks include logging delivery counters and persistence performance counters.

During startup the listener serves liveness and aggregate restoration progress.
`GET /` and `/index.html` serve a self-contained progress page; every other
non-liveness path keeps the JSON 503 envelope with `Retry-After: 2`.
`GET /restore-progress` returns `status`, `phase` (`loading`, `restoring`,
`ownership`, `verifying`, `starting`, `ready`), and available counts. Normal
routes become available after durable state restoration (ADR-0080, ADR-0094).
