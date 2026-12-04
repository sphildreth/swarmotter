# ADR-0093: Atomic trash operations and serialized reset

## Status

Accepted

## Decision

- Trash apply takes the storage-ownership lock and stops engines, seeders, and
  rechecks before moving payload files.
- Every trash metadata file is created with `create_new`, written, fsynced, and
  its parent directory is synced before the live record is durably removed.
- A failed move or finalization rolls back moved locations. If rollback fails,
  the staging/entry directory is retained and reported; it is never deleted.
- A failed persistence rollback keeps the torrent removed in memory and the
  payload in trash so the entry remains restorable, rather than restoring a
  live record that points at missing data.
- Reset takes the same storage-ownership lock, deletes payloads before clearing
  runtime records, persists once, and preserves the durable master traffic
  switch.

## Context

The previous trash failure path deleted the entry even when rollback failed,
which could destroy the only copy of a payload. It also moved data before
stopping active writers and wrote manifest metadata without durability. Reset
could race a concurrent add and silently clear the master pause switch.

## Consequences

- Trash is a serialized, failure-atomic storage transition. A failed operation
  may leave a visible `.staging` or ready entry for manual recovery, but cannot
  silently discard payload bytes.
- Operators may need to purge a retained failed entry after investigating it.
- Reset is slower because payload deletion and persistence are serialized with
  add/move/remove, and it no longer clears a master pause implicitly.
- Crash windows leave either a restorable entry or the original record, never a
  record removed before its metadata is durable.

## Related Documents

- `design/architecture.md` (removal and trash)
- `docs/api.md` (trash/reset)
- ADR-0080, ADR-0085
