# ADR-0094: Indexed storage ownership validation and restoration progress

## Status

Accepted

## Context

A 3,257-torrent library with 22,404 files spent a full CPU core during startup
restoration and again while saving an RSS subscription. Storage ownership
validation built two snapshots per torrent and compared every snapshot pair.
That is quadratic in torrents and, inside each snapshot, compares every payload
path with every other path. The work ran synchronously on a Tokio worker, so
the API listener answered with the restoration 503 while the executor thread
was occupied, and configuration saves could starve health/liveness handling.

The RSS update path was especially wasteful: changing one feed rebuilt and
re-validated all storage ownership even though RSS cannot alter payload,
fast-resume, complete, or incomplete paths.

Restoration's browser index exposed the internal JSON 503 instead of a usable
page, and there was no way to distinguish loading, record validation, ownership
validation, and payload verification.

## Decision

- Cross-torrent ownership validation is indexed. All payload and resume paths
  are sorted once and visited through an ancestor map. A path conflicts when an
  ancestor (including itself) is claimed by a different torrent. Same-owner
  entries are ignored, so a same-owner claim between two different-owner
  claims cannot hide an ancestor collision. This is equivalent to the previous
  pairwise `conflicts_with` check but costs
  `O(paths log paths + paths × path depth)`.
- Per-torrent payload-path validation uses a sorted path set and the same
  ancestor lookup instead of comparing each file with every earlier file.
- Both startup ownership validation and configuration-transition validation run
  on the blocking pool. The configuration write lock remains held across the
  await, preserving transaction serialization and rollback ordering while
  freeing Tokio workers for API and liveness requests.
- An RSS-only replacement skips rebuilding the ownership ledger only when
  `storage` and `profiles` are unchanged. Those are the only configuration
  sections that affect a torrent's payload/partial/resume ownership snapshot.
  Startup still validates restored ownership, and any storage/profile change
  still runs the full check.
- The unauthenticated startup gate serves a small self-contained HTML page for
  `GET /` and `/index.html`, and exposes `GET /restore-progress` with a phase
  (`loading`, `restoring`, `ownership`, `verifying`, `starting`, `ready`) and
  available counts. Other paths retain the JSON 503 envelope and `Retry-After:
  2`; `/live` remains the lightweight liveness probe.

## Consequences

- Ownership semantics are preserved exactly: exact, ancestor/descendant, and
  payload/resume collisions across different torrents still fail; same-torrent
  claims remain compatible; normalized paths, partial suffixes, custom resume
  directories, complete/incomplete roots, and v1/v2 keys are unchanged.
- The 3,257-torrent/22,404-file generated regression fixture fell from roughly
  seven and a half minutes of pairwise snapshot comparisons to sub-second
  indexed validation; the full 3,257-torrent ownership build measures well
  below one second on the same host.
- RSS saves no longer pay for an unchanged storage ledger. A storage/profile
  edit still pays for the full validation, but off the executor thread.
- Operators see a branded progress page instead of raw JSON and can tell
  whether the daemon is loading, validating ownership, or verifying payloads.
- API clients keep the existing JSON error shape and `Retry-After` contract;
  the `phase` field is additive.

## Related Documents

- `design/architecture.md` (restoration and storage ownership)
- `design/api.md` and `docs/api.md` (restoration gate)
- `design/testing.md`
- ADR-0080, ADR-0084, ADR-0085
