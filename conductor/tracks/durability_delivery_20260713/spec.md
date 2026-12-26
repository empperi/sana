# Durability & Delivery Fixes — Specification

## Overview

The 2026-07-13 architecture review (`docs/architecture-review-2026-07-13.md`, findings B3/B5/B6/B7) identified
three defects that cause data loss or unbounded growth:

1. **B3 — Unbounded JetStream retention.** The `SANA` stream is created with no `max_age`/`max_bytes` limits, so
   every message and read marker is retained forever → guaranteed disk exhaustion.
2. **B5 — A message burst silently kills live delivery.** The per-subscription forwarding task exits on
   `broadcast::error::RecvError::Lagged` (buffer is 100), so the client stops receiving that channel while still
   believing it is subscribed.
3. **B7 — Server-side NATS consumer restarts lose live messages.** The fan-out consumer uses
   `DeliverPolicy::New`; when its message loop errors and the outer loop recreates it, everything published in
   between is never broadcast to that replica's connected clients.
4. **B6 — Missing index.** History queries filter on `channel_id` and sort by `created_at`, but no matching index
   exists → sequential scans that grow with total message volume.

## Requirements

### Stream retention limits

- The `SANA` stream gets configurable limits: `stream_max_age_hours` (default **720** = 30 days) and
  `stream_max_bytes` (default **8 GiB**), resolved through the existing `Config` precedence (env → config
  file → default). Env names: `STREAM_MAX_AGE_HOURS`, `STREAM_MAX_BYTES`.
- Invalid, zero, or negative values must return a clear configuration error and stop startup; they must
  not silently fall back to defaults. Hour values that overflow the JetStream duration are also rejected.
- Stream configuration is built and applied in `src/logic/stream.rs` for creation and updates on every
  path: startup, archiver recovery, and fan-out subscriber recovery.
- For an existing stream, run the behind-database check first, read its current config, change only
  `max_age` and `max_bytes`, and update it. Preserve `first_sequence` and all other settings; never delete
  a stream.
- Startup update errors are fatal. NATS error 10047 (`insufficient storage resources available`) must
  produce an error naming `STREAM_MAX_BYTES` and instructing the operator to lower it or give NATS more
  storage.

### Lagged-subscriber recovery

- Do not use the old `MessageStore` back-fill. After `Lagged`, missed messages are the oldest ones,
  while `MessageStore` holds only the newest 100, which remain in the broadcast buffer; back-fill
  recovers nothing with either buffer size.
- On `Lagged`, capture the stream's last sequence and replay the channel's subject from
  `last_forwarded_seq + 1` through that captured sequence, then continue live. Skip live messages already
  sent by the replay using their sequence numbers.
- Track the sequence of every entry, including read markers; currently only chat messages carry one.
  Initialize the cursor from the greatest sequence sent during initial history, or from
  `last_seen_seq.unwrap_or(0)` if no history was sent. A lag before the first live message therefore
  starts at that initial cursor + 1.
- If the replay start is trimmed, replay from the first available sequence and log a warning. Sequence
  gaps can be read markers, so do not claim certain message loss. If replay fails, log and surface an
  STOMP `ERROR` when possible, then retry or recover; never stop silently while the socket is open.
- `system.channels` needs separate recovery, such as resending the current channel list.


### Fan-out consumer gap-free restart

- Before creating the first consumer, record the stream's last sequence and initialize the resume cursor
  from it. Do not rely on `0 => New`, which loses messages if the consumer fails before processing its
  first message. Resume with `ByStartSequence(last + 1)` using checked arithmetic; for an empty stream,
  use its first sequence (or 1 when empty).
- Advance the cursor for every received message with a valid stream sequence, including messages skipped
  as invalid. Capture the sequence before early returns for invalid subjects, payloads, or processing
  failures; do not advance only after successful processing.
- Redelivered duplicates are acceptable: `MessageStore::add_entry` is idempotent by id and clients dedupe
  by id.

### Index

- New migration: index on `messages (channel_id, created_at DESC)`.

## Acceptance criteria

1. Invalid, zero, negative, and duration-overflowing retention settings stop startup with clear errors.
2. Startup against a NATS server whose `SANA` stream pre-exists with unlimited retention applies the
   configured `max_age`/`max_bytes` without losing `first_sequence`; recreated streams also have limits.
3. NATS error 10047 produces the required `STREAM_MAX_BYTES` error text.
4. A slow subscriber missing more than 100 messages receives every message id exactly once through
   JetStream replay and continues receiving afterwards, including the defined edge cases.
5. Simulated consumer restart, including failure before the first message and invalid messages, delivers
   messages published during the gap without skipping the resume cursor.
6. `EXPLAIN` on the history query uses the new index (manual check is fine; the migration itself must
   apply cleanly on an existing database).
7. Existing archiver, WS, and E2E test suites stay green (E2E runs 2 replicas — cross-instance delivery
   must be unaffected).

## Out of scope

- Moving read markers out of the SANA stream (scaling track).
- Replacing the in-memory `MessageStore` with JetStream replay for initial history (simplification track);
  lagged-subscriber recovery in this track uses JetStream replay directly.
- Switching history ordering/pagination from `created_at` to `seq` (simplification track).
