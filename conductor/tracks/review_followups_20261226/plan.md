# Implementation Plan — Review Follow-ups & Reliability

## Key Architecture Reference

- Backend changes follow controller → service → repository layering; service code owns transactions.
- Frontend business logic and `ChatState` updates remain in the logic/state layer; components dispatch events and
  effects.
- The four active tracks remain authoritative for their listed body-limit, durability, scaling, and history work.
- The fan-out consumer remains excluded: its ordered-consumer configuration uses `AckPolicy::None` and
  `max_deliver = 1`.
- Every implementation task below starts with tests in a separate test file, followed by the smallest
  implementation change.

## Phase 1 — Attachment safety and idempotent linking [checkpoint: 48e750c]

- [x] **TDD: UTF-8-safe filename truncation.** Add tests first in
  `tests/attachment_filename_tests.rs` for ASCII names, the 255-byte boundary, a multi-byte character crossing
  the boundary, and extension preservation. Replace byte-index slicing in `src/logic/attachments.rs`
  (`upload_attachment`) with a pure UTF-8-safe truncation helper. The limit is 255 bytes; truncation must never
  panic or produce invalid UTF-8.
- [x] **TDD: safe download headers.** Add tests first in `tests/attachment_headers_tests.rs` for non-ASCII names,
  quotes, carriage returns, and newlines. Update `src/attachments.rs` (`download_attachment`) to emit an ASCII
  fallback `filename` plus an RFC 5987 `filename*=UTF-8''...` parameter. Reject or safely escape header-delimiter
  characters so `HeaderValue::try_from` cannot produce HTTP 500 or header injection.
- [x] **TDD: attachment lookup error propagation.** Add tests first in `tests/attachment_api_tests.rs` and
  `tests/message_persistence_tests.rs` for database errors versus missing/foreign IDs. Update
  `src/logic/ws_logic.rs` (`process_and_publish_message`) so database errors abort the send and no message is
  persisted with missing attachments; preserve the existing authorization policy for missing/foreign IDs.
- [x] **TDD: idempotent attachment selection and linking.** Add tests first in `tests/db/attachments_tests.rs`
  and `tests/attachment_api_tests.rs` for same-message retries, different-message reuse, and concurrent attempts,
  matching the existing filter/skip authorization policy (`tests/ws_authz_tests.rs:127-160`,
  `tests/db/attachments_tests.rs:105-115`). Update `src/db/attachments.rs` (`get_attachment_by_id_and_uploader`,
  lines 55-76) to take `message_id: Uuid` and filter
  `WHERE id = $1 AND uploaded_by = $2 AND (message_id IS NULL OR message_id = $3)`, migrating all callers
  (`src/logic/ws_logic.rs:299`, plus tests) so attachments linked to another message return `Ok(None)` and are
  omitted from `chat_msg.attachments` (DB errors still abort the send). Update `link_attachments_to_message`
  (lines 160-177) to execute
  `WHERE id = ANY($2) AND uploaded_by = $3 AND (message_id IS NULL OR message_id = $1)` and return the linked or
  rejected attachment IDs (or affected count) rather than failing the transaction on partial/already-claimed rows;
  update its callers (`src/logic/archiver.rs:219`, `tests/attachment_api_tests.rs:349`,
  `tests/db/attachments_tests.rs:64,107,143`). In `archive_chat_message` (`src/logic/archiver.rs`), when a
  concurrent race leaves an attachment claimed by another message, log a warning for the rejected attachment ID(s)
  and still commit the message so it neither loops forever (if retried as transient) nor drops an already-broadcast
  message (if acked as permanent).
- [x] Conductor — User Manual Verification 'Phase 1' (Protocol in workflow.md): upload and download non-ASCII and
  delimiter-containing filenames; retry a send with the same `message_id`; attempt to reuse the attachment for
  another message; simulate a lookup database failure and confirm the send aborts without persistence. Run the
  focused attachment tests.

## Phase 2 — Archiver and subscribe reliability [checkpoint: 45df558]

- [x] **TDD: archiver stream errors.** Extract a generic/injectable stream-processing helper in
  `src/logic/archiver.rs` so stream `Err` items can be unit-tested deterministically without NATS fault injection.
  Add tests first in `tests/archiver_tests.rs` for a stream item containing `Err`. Restructure
  `src/logic/archiver.rs` so stream errors are logged and trigger reconnect/retry rather than silently terminating
  the spawned task. Preserve the durable consumer and existing deliver-policy behavior.
- [x] **TDD: archiver database failures.** Extract pure error-classification (`ArchiverError::{Permanent,
  Transient}`) and ack-decision helpers in `src/logic/archiver.rs`, plus an injectable handler/runner boundary so
  `begin`, query, and `commit` failures can be unit-tested without real Postgres fault injection (complementing
  integration tests in `tests/archiver_tests.rs`). Add tests first in `tests/archiver_tests.rs` for transient DB
  failures versus permanent malformed messages. Update `handle_message` and its caller in `src/logic/archiver.rs`
  to acknowledge permanent poison messages only, leave transient failures unacknowledged for redelivery, and
  preserve idempotent persistence.
- [x] **TDD: subscribe database errors.** Add tests first in `tests/ws_logic_tests.rs` for failures loading
  `last_read_message_id` and message history. Reorder `handle_subscribe` (`src/logic/ws_logic.rs:103-147`) so DB
  reads run and return `Result<(), WsError>` before sending `ChannelEntry::Metadata` or spawning the forwarding
  task, instead of swallowing errors with `if let Ok(...)` and silently sending empty history. Keep
  `ws_logic::decide` for `Subscribe` unchanged so `SUBSCRIBE` `RECEIPT` behavior stays intact (required by
  `correctness_quick_wins_20260713` §2 and `frontend/src/services/websocket.rs:212-224` `sync_subscriptions`, which
  would otherwise deadlock). Update `src/ws.rs:116-120` (`handle_socket`) so `active_subscriptions` is recorded
  only on `Ok(())` (allowing retries on the same socket), and failures emit STOMP `ERROR` via
  `format_stomp_error(&e.to_string(), None)` (mirroring `ensure_channel_verified` at `src/ws.rs:73-74`).
- [~] Conductor — User Manual Verification 'Phase 2' (Protocol in workflow.md): exercise malformed and transient
  database failure scenarios; confirm transient archiver failures are not acknowledged, permanent malformed
  messages are handled, and subscribe failures emit `ERROR` and remain retryable while preserving `SUBSCRIBE`
  `RECEIPT` (so reconnect sync does not deadlock) rather than returning empty history. Run the focused archiver
  and subscribe tests.

## Phase 3 — Frontend STOMP, connection, and logout reliability

- [ ] **TDD: parse STOMP `ERROR` frames.** Add tests first in `frontend/tests/stomp_tests.rs` for an error frame
  and its payload. Update `frontend/src/stomp.rs` to produce `StompFrame::Error`, making the handler in
  `frontend/src/services/websocket.rs` reachable and able to report the failure. Coordinate with the active
  correctness track's `message_id` extension without duplicating it.
- [ ] **TDD: preserve failed local send handoffs.** Extract the send-handoff orchestration from
  `frontend/src/main.rs` (`handle_send_message`) into `frontend/src/logic.rs` so `frontend/tests/logic_tests.rs`
  can import and test it directly (`main.rs` is a binary crate and cannot be imported from `frontend/tests/`). Add
  tests first in `frontend/tests/websocket_service_tests.rs` and `frontend/tests/logic_tests.rs` for a missing or
  failed local send handoff. Change `StompClient::send` (`frontend/src/services/websocket.rs:20-36`) from
  `spawn_local` fire-and-forget to synchronous `try_send` returning `Result<(), ...>`, and update
  `TestStompClient` (`websocket.rs:370`) plus all call sites (`frontend/src/logic.rs:21`,
  `frontend/src/main.rs:107,257`, `frontend/src/hooks/use_chat_websocket.rs:65,107`). Gate `AddPendingMessage` and
  `ClearPendingAttachments` on a successful local handoff. Keep the decision in business logic; do not let
  components mutate global state directly.
- [ ] **TDD: retry failed channel subscriptions.** Add tests first in
  `frontend/tests/websocket_service_tests.rs` and `frontend/tests/state_tests.rs` for a failed `SUBSCRIBE`
  followed by a retry on the same socket. Update `frontend/src/logic.rs` (`finalize_channel_join`) and
  `frontend/src/hooks/use_chat_websocket.rs` so `AddSubscribedChannel` is emitted only after the channel's
  `Metadata` entry is received; a `RECEIPT` is also emitted on failure and is not a success signal. Retry with
  bounded backoff while connected, prevent duplicate in-flight subscribes, and schedule retries explicitly.
  `use_chat_websocket` depends only on `(channels, status)`, so clearing `subscribed_channels` alone will not
  retrigger the effect; do not add it to dependencies without a delay, which could tightly loop while the database
  is down. Coordinate with the `StompFrame::Error` task and preserve `RECEIPT` synchronization. Documentation only
  in this follow-up.
- [ ] **TDD: connection setup and reconnect state.** Extract/inject the `TimeoutFuture::new(500)` delay in
  `frontend/src/services/websocket.rs:173` (e.g. a `connection_loop_with_delay` helper accepting a delay closure or
  future) so native `#[tokio::test]` in `frontend/tests/websocket_service_tests.rs` can test
  `flush_outgoing_buffer` failures without panicking on `wasm-bindgen` FFI. Add tests first in
  `frontend/tests/websocket_service_tests.rs` for subscription synchronization and outgoing-buffer flush failures.
  Update `frontend/src/services/websocket.rs` (`connection_loop`) so partial setup failures return `false`; reset
  reconnect `attempts` only after a fully successful connection, preserving `Disconnected` status and exponential
  backoff.
- [ ] **TDD: outgoing-buffer preservation.** Add tests first in `frontend/tests/websocket_service_tests.rs` with
  a failing sink after one or more frames. Update `flush_outgoing_buffer` in `frontend/src/services/websocket.rs`
  so the failed frame and every remaining unsent frame (`msgs[i..]`) are restored to the **front** of
  `outgoing_buffer` in their original order (even if newer frames were enqueued).
- [ ] **TDD: logout state reset.** Add tests first in `frontend/tests/state_tests.rs` and
  `frontend/tests/logic_tests.rs` for logout followed by another user's login. Add the appropriate `ChatAction` in
  `frontend/src/logic.rs` and `frontend/src/state.rs`, and invoke it from `frontend/src/components/profile_menu.rs`
  so messages, channels, unread markers, and pending attachments are reset.
- [ ] Conductor — User Manual Verification 'Phase 3' (Protocol in workflow.md): parse and display an `ERROR` frame;
  simulate failed send handoff and partial connection setup; fail an outgoing write mid-flush and inspect buffer
  order; log out and log in as another user in the same tab. Run the focused frontend tests.

## Phase 4 — Authentication, sessions, and destination round-trip checks

- [ ] **TDD: registration lookup errors.** Add tests first in `tests/api_tests.rs` for `Ok(None)`, `Ok(Some(_))`,
  and database failure. Update `src/auth.rs` (`register`) so a lookup failure returns `500 Internal Server Error`,
  is not reported as a conflict, and does not create a user.
- [ ] **TDD: session and current-user errors.** Add tests first in `tests/session_logic_tests.rs` and
  `tests/db/sessions_tests.rs` for transient database failures versus missing/expired sessions. Change
  `sessions::validate` (`src/logic/sessions.rs:17-53`) to return `Result<Option<Uuid>, ...>` instead of
  `Option<Uuid>`, and remove `state.session_cache.remove(&session_id)` from the DB `Err` branch (`sessions.rs:47`)
  so concurrent valid cache entries are not evicted on transient errors. Update all callers and tests: `me()`
  (`src/auth.rs:182`, also propagating `get_user_by_id` DB errors as `500`), `UserSession::from_request_parts`
  (`src/auth.rs:37`, mapping DB `Err` to `500`), `ws_handler` (`src/ws.rs:38`, mapping DB `Err` to `500`), and
  existing `Option<Uuid>` assertions in `tests/session_logic_tests.rs:26,30,37,46,84`.
- [ ] **TDD: STOMP destination round trips.** Add tests first in `tests/stomp_tests.rs`, `tests/ws_logic_tests.rs`,
  and `frontend/tests/stomp_tests.rs` for accepted names containing colons and other non-control edge cases. Verify
  formatting and parsing across server and frontend. Do not duplicate the active correctness track's channel-name
  validation; change formatting only if a concrete failing round trip is demonstrated.
- [ ] **TDD: retry unknown read markers across replicas.** Add a regression test with two replicas sharing one
  durable consumer. Cover a read marker arriving before its message commits, then verify bounded retries with a
  short delay before acknowledgement. Documentation only in this follow-up; do not implement the retry behavior.
- [ ] Conductor — User Manual Verification 'Phase 4' (Protocol in workflow.md): exercise registration with a
  database lookup failure, expired/missing sessions, transient session-database failures, and destination names
  containing colons. Confirm the expected 500/401 behavior and successful round trips. Run the focused auth,
  session, and STOMP tests.

## Phase 5 — Final verification

- [ ] Run the affected backend and frontend test files for every changed behavior, including the new edge cases and
  concurrent attachment cases.
- [ ] Run `cargo clippy -- -D warnings` in the backend crate and in `frontend/`; fix every warning introduced by
  these changes.
- [ ] Run the required E2E suite with
  `docker compose -f docker-compose.e2e.yml --project-name sana-e2e up --wait`, then from `e2e/` run
  `npx playwright test --reporter=list`.
- [ ] Confirm the active tracks' acceptance criteria remain separately satisfied and no fan-out acknowledgement or
  history/scaling implementation was duplicated here.
