# Implementation Plan — Durability & Delivery Fixes

## Key Architecture Reference

- **Stream setup:** `src/main.rs` calls `src/logic/stream.rs::ensure_stream`; stream creation and updates
  live in `src/logic/stream.rs`. `Config` lives in `src/config.rs` (env → config file → default via
  `get_value`).
- **Fan-out consumer:** `src/logic/nats.rs::start_nats_subscriber` — outer retry loop, ordered pull consumer with
  `DeliverPolicy::New`, dispatches into `MessageStore` and per-channel `tokio::broadcast` senders held in
  `AppState.channels` (`src/state.rs`).
- **Forwarding tasks:** `src/logic/ws_logic.rs::spawn_forwarding_task` — one task per (socket, channel), reads the
  broadcast receiver, writes STOMP MESSAGE frames into the socket's mpsc sender.
- **Broadcast channels** currently use capacity 100 in three places: `state.rs::load_channels_from_db` (twice)
  and `ws_logic.rs::get_or_create_broadcast_channel`. Phase 2 will replace these with one shared constant
  set to 1024.
- **Archiver:** `src/logic/archiver.rs` — durable pull consumer, resumes from `MAX(seq)` in the DB, falls back to
  `DeliverPolicy::All` when the stream was trimmed past it.
- **Tests:** `tests/nats_consumer_tests.rs`, `tests/archiver_tests.rs`, `tests/ws_logic_tests.rs` show the
  existing patterns (they use the real NATS/Postgres from docker-compose). Pure decision logic should be
  extracted into functions testable without infrastructure.
- **Review finding F (documentation only):** NATS persistence is provided by `nats-data` with `-sd /data`.
  Remaining work: recovery when the app refuses a stream that is behind the database. This review follow-up does
  not change Docker configuration.

---

## Current-code review (2026-12-26)

- Stream creation is centralized in `src/logic/stream.rs`; every creation and recreation path must
  apply the same validated retention limits.
- Archiver deliver-policy selection is in `initialize_deliver_policy`.
- Phase 2 will use JetStream replay rather than `MessageStore` back-fill. Phase 3 initializes its resume
  cursor from the stream before creating the first consumer.

## Phase 1: Stream retention limits (B3)

### 1.1 Config values
- [x] Task: TDD in `tests/config_tests.rs`: add `stream_max_age_hours: u64` (default 720) and
  `stream_max_bytes: i64` (default 8 GiB) to `Config`, parsed via the existing `get_value` pattern.
  Invalid, zero, or negative values must produce a clear configuration error and stop startup instead of
  silently using the default. Reject hour values that overflow the JetStream duration.

### 1.2 Apply limits at startup and recreation
- [x] Task: Build the JetStream stream config in `src/logic/stream.rs` from the validated retention
  settings. Use it for both creation and updates in `ensure_stream_with_subjects`; do not add a separate
  setup function in `main.rs`.
- [x] Task: For an existing stream, run the behind-database check first, read its current config, change
  only `max_age` and `max_bytes`, and call `update_stream`. Preserve `first_sequence` and every other
  setting; never delete a stream.
- [x] Task: Pass the same limits through `main.rs`, archiver stream recovery, and fan-out subscriber
  stream recovery so every path uses them.
- [x] Task: Treat update errors as fatal at startup. For NATS error 10047 (`insufficient storage
  resources available`), the error must name `STREAM_MAX_BYTES` and say to lower it or give NATS more
  storage.
- [x] Task: Add integration tests with unique stream names for applying limits to an existing stream
  without losing `first_sequence`, a recreated stream receiving the limits, and the 10047 error text.

### 1.3 Archiver trim tolerance
- [x] Task: Add a test to `tests/archiver_tests.rs` asserting the deliver-policy decision when the DB max
  seq is *older* than the stream's first sequence (the trimmed case) resolves to `DeliverPolicy::All`.
  Extract the decision from `archiver::initialize_deliver_policy` into a pure `choose_deliver_policy`
  decision containing the `DeliverPolicy` and whether history may be trimmed; have that function call it.
- [x] Task: When the stream's first sequence is past database max + 1, log a warning that unarchived
  messages may have been removed by the retention limits. Sequence gaps can also be read markers, so do
  not claim that messages were certainly lost. Add a pure test for the warning condition and use checked
  arithmetic for `database max + 1`.

### 1.4 Conductor — User Manual Verification 'Phase 1'
- [ ] Task: Conductor — User Manual Verification 'Phase 1' (Protocol in workflow.md). Include a manual check:
  `curl http://localhost:8222/jsz?streams=true` (NATS monitoring) shows the limits on a locally running stack.

---

## Phase 2: Lagged-subscriber recovery via JetStream replay (B5)

### 2.1 Replace MessageStore back-fill
- [ ] Task: Current code creates broadcast channels with capacity 100 in three places. Phase 2 will replace
  those creation sites with one shared constant set to 1024; do not describe 1024 as the current capacity.
- [ ] Task: Do not implement the old `MessageStore` back-fill. After `Lagged`, the missed messages are the
  oldest ones, while `MessageStore` holds only the newest 100. JetStream replay handles the remaining gap.
- [ ] Task: Carry the stream sequence next to the payload in the broadcast channel so read markers and
  joins have a sequence too, without changing the client JSON.
- [ ] Task: On `Lagged`, capture the stream's last sequence at that moment and replay the channel's
  subject from `last_forwarded_seq + 1` through the captured last sequence. Then continue live forwarding.
- [ ] Task: Initialize the cursor from the greatest sequence sent as history. If no history was sent, use
  `last_seen_seq` when the client supplied one; otherwise capture the stream's last sequence before the
  live subscription and use that as the initial cursor. Do not replay all retained history.
- [ ] Task: Skip live entries whose sequence is at or below the cursor; send everything above it.
- [ ] Task: Advance the cursor only after the entry was sent to the socket queue. If the task lags again
  during or after a replay, replay again from the cursor.
- [ ] Task: End replay when an entry reaches the captured last sequence OR the filtered consumer reports
  nothing pending, whichever comes first. If the consumer has nothing pending when it is created, finish
  at once without waiting for a message.
- [ ] Task: If the replay start has already been trimmed, replay from the stream's first available
  sequence and log a warning; do not claim that messages were certainly lost because read markers can
  also create gaps.
- [ ] Task: If replay fails, log it and retry from the same cursor with capped backoff. Do not send a
  STOMP `ERROR`: the server ignores a repeated `SUBSCRIBE` for an active channel, so a client retry would
  not recover anything. Never stop silently while the socket is open; only `Closed` or a socket send
  failure may terminate it.
- [ ] Task: Give `system.channels` its own recovery, for example resending the current channel list on
  `Lagged` or replay failure, and then continue live forwarding.

### 2.2 Verification
- [ ] Task: Use a small test broadcast capacity and a slow socket queue to force real lag, not a simulated
  error.
- [ ] Task: The main lag test misses more than 100 entries: every message id arrives exactly once and in
  sequence order, and a message sent afterwards also arrives. Prove the main lag test fails when replay
  is disabled.
- [ ] Task: Verify read markers and joins missed during lag are replayed too.
- [ ] Task: Cover lag before the first live message for a new client and for a client that sent
  `last_seen_seq`.
- [ ] Task: Cover lag again while a replay is running.
- [ ] Task: Cover the newest stream message belonging to another channel, nothing to replay, and a trimmed
  replay start.
- [ ] Task: Make replay fail first and then succeed without losing or duplicating entries.
- [ ] Task: Verify the task ends when the socket closes, including during replay and during backoff.
- [ ] Task: Verify `system.channels` recovers after lag.

### 2.3 Conductor — User Manual Verification 'Phase 2'
- [ ] Task: Conductor — User Manual Verification 'Phase 2' (Protocol in workflow.md).

## Phase 3: Gap-free fan-out consumer restart (B7)

### 3.1 Initialize and advance the resume cursor
- [ ] Task: Before creating the first consumer, read the stream's last sequence and initialize the
  fan-out resume cursor from it. Use `ByStartSequence(last + 1)` when resuming, with checked arithmetic.
  If reading the stream's last sequence fails, retry; never fall back to `New`.
- [ ] Task: Remove the special case for an empty stream. NATS reports `first_sequence - 1` as the last
  sequence, so `last + 1` is correct even for an empty stream.
- [ ] Task: If the cursor is past the stream's last sequence, the stream was recreated: log a warning and
  restart from its first sequence.
- [ ] Task: Advance the cursor for every received message with a valid stream sequence, including
  messages skipped as invalid. Capture the sequence before returning early for an invalid subject,
  payload, or other processing failure; do not advance only after successful processing.

### 3.2 Consumer policy and verification
- [ ] Task: Extract a pure `fanout_deliver_policy` helper and use it whenever the ordered consumer is
  built. Add tests for failure before the first message, messages published during a consumer gap,
  invalid messages that must still advance the cursor, empty streams, last-sequence read retries, and a
  recreated stream. Duplicates are acceptable; assert on message IDs.

### 3.3 Conductor — User Manual Verification 'Phase 3'
- [ ] Task: Conductor — User Manual Verification 'Phase 3' (Protocol in workflow.md).

---

## Phase 4: Index migration and full verification

- [ ] Task: New migration: `CREATE INDEX IF NOT EXISTS idx_messages_channel_created ON messages
  (channel_id, created_at DESC);`. Verify `cargo test` applies it (the test DB runs migrations on startup).
- [ ] Task: Full gate: `cargo test`, `cargo clippy -- -D warnings`, frontend build, then the full E2E suite
  against the 2-replica stack (`docker compose -f docker-compose.e2e.yml --project-name sana-e2e up --build
  --wait`, then `cd e2e; npx playwright test --reporter=list`). Messaging across replicas must be unaffected.
- [ ] Task: Conductor — User Manual Verification 'Phase 4' (Protocol in workflow.md).
