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

HTTP create/join retry behavior is outside Phase 3 scope; the existing log-and-return behavior remains unchanged.
Any retry for those paths requires separate approval.

- [x] **TDD: correlate STOMP errors and subscription outcomes.** Add tests first in
  `frontend/tests/stomp_tests.rs` and `frontend/tests/websocket_service_tests.rs` for structured `ERROR` frames
  (message, destination, optional receipt ID), `ERROR` followed by `RECEIPT`, `Metadata` success, missing responses,
  and duplicate/system-channel cases. For subscribes sent with a receipt, the server sends `ERROR` or `Metadata`
  before `RECEIPT`; if neither arrives, that `RECEIPT` means the channel was already subscribed and is success, not
  a missing response. Update `frontend/src/stomp.rs` and `frontend/src/services/websocket.rs` so errors are not
  dropped and both initial synchronization and the main loop handle `ERROR`, `RECEIPT`, and `Metadata`. For a new
  ordinary subscription, `RECEIPT` alone is not success; `Metadata` is required, except for the already-subscribed
  case above. Define separate behavior for `system.channels` and duplicate active subscriptions. Coordinate with
  the active correctness track's `message_id` extension without duplicating it.
- [x] **TDD: make connection setup and reconnect failures explicit.** Add tests first in
  `frontend/tests/websocket_service_tests.rs` for partial setup, missing `CONNECTED`/receipt responses, read/write
  failures, and persistent-failure backoff. Extract or inject delays/timeouts so these paths can be tested without
  browser-only FFI. Update `frontend/src/services/websocket.rs` (`connection_loop`) so partial setup failures return
  `false`; reset reconnect `attempts` only after the connection has stayed up for a set stability interval (for
  example 10 s), and always wait before reconnecting. Preserve `Disconnected` status and exponential backoff. Cover
  main-loop termination as well as setup failures, including a server that accepts and immediately closes.
- [x] **TDD: preserve outgoing frames.** Add tests first in `frontend/tests/websocket_service_tests.rs` with a
  failing sink after one or more frames, including newer frames enqueued during failure. Update
  `flush_outgoing_buffer` in `frontend/src/services/websocket.rs` so the failed frame and every remaining unsent
  frame are restored to the **front** of `outgoing_buffer` in their original order. Also preserve and order the
  current frame when `main_message_loop` encounters a write error.
- [x] **TDD: preserve failed local send handoffs.** Add tests first in
  `frontend/tests/websocket_service_tests.rs` and `frontend/tests/logic_tests.rs` for a missing service, closed/full
  channel, and persistent send failure. Extract `handle_send_message` from `frontend/src/main.rs` into a public
  `frontend/src/logic.rs` helper generic over `StompClient`. Change `StompClient::send` in
  `frontend/src/services/websocket.rs` from `spawn_local` fire-and-forget to synchronous `try_send` returning
  `Result<(), ...>`; update `TestStompClient` and all call sites (`frontend/src/logic.rs:21`,
  `frontend/src/main.rs:107,257`, `frontend/src/hooks/use_chat_websocket.rs:65,107`). Gate `AddPendingMessage` and
  `ClearPendingAttachments` on a successful local handoff, preserve the failed frame, and do not retry automatically.
  Keep the typed text and attachments and show an error; because `ChatWindow::on_submit` clears the input
  unconditionally, `on_send_message` must report success or failure. Define terminal failure behavior. Migrate
  read-marker and subscription callers with the API change; Phase 4 owns read-marker retry.
- [x] **TDD: retry failed channel subscriptions.** Add tests first in
  `frontend/tests/websocket_service_tests.rs` and `frontend/tests/state_tests.rs` for a failed `SUBSCRIBE` followed
  by a retry on the same socket, persistent failure, and no duplicate in-flight subscribes. Update
  `frontend/src/logic.rs` (`finalize_channel_join`) and `frontend/src/hooks/use_chat_websocket.rs` so
  `AddSubscribedChannel` is emitted only after the ordinary channel's `Metadata` entry is received; a `RECEIPT` is
  not a success signal for a new subscription. Retry with bounded backoff while connected, prevent duplicate
  in-flight subscribes, and schedule retries explicitly. `use_chat_websocket` depends only on `(channels, status)`,
  so use explicit retry state/scheduling rather than tightly looping on dependency changes. Coordinate with the error
  and connection tasks. Implement this before logout so logout can cancel pending retries.
  Missing-response timeouts and logout cancellation are covered by the follow-up items above.
- [x] **TDD: reset state and cancel work on logout.** Add tests first in
  `frontend/tests/state_tests.rs` and `frontend/tests/logic_tests.rs` for logout followed by another user's login,
  including component dispatch and cancellation/generation behavior. Add the appropriate `ChatAction` in
  `frontend/src/logic.rs` and `frontend/src/state.rs`, and invoke it from `frontend/src/components/profile_menu.rs`.
  Reset messages, channels, unread/read state, pending attachments, subscriptions, and retry work; define failed
  logout behavior explicitly. Cancel pending subscription retries as part of this reset.
- [~] Conductor — User Manual Verification 'Phase 3' (Protocol in workflow.md): parse and display an `ERROR` frame;
  simulate failed send handoff and partial connection setup; fail an outgoing write mid-flush and inspect buffer
  order; fail a subscription and retry it; log out and log in as another user in the same tab. Run the focused
  frontend tests. Automated unit and E2E coverage exists; the full manual fault-injection checklist was not run.

  Final audit caveats:
  - The full manual fault-injection checklist was not run.
  - The connection, retry, buffer-restoration, and logout follow-up items are implemented and covered by focused tests.

  Skipped as out of scope: HTTP create/join retries, Phase 4 work, `src/logic/nats.rs`, and the active correctness
  track's server-publish failed-message/read-marker work.

### Phase 3 leftovers (approved follow-up)

- [x] **TDD: retry archiver initialization.** Update `start_with_durable_and_stream` in `src/logic/archiver.rs`
  so stream initialization and `deliver_policy` determination are retried instead of returning when initialization
  fails. Preserve the durable consumer and existing delivery policy behavior.
- [x] **TDD: isolate archiver test streams and improve setup errors.** Tests must never use the real `SANA` stream;
  use unique stream names and delete them afterwards. When the app refuses a stream because the stream is
  behind the database, the error must explain how to fix it.

## Phase 4 — Authentication, sessions, and destination round-trip checks

- [x] **TDD: auth check retry and visible failure.** Update `frontend/src/hooks/use_auth_check.rs` so only `401`
  navigates to login. All other failures replace `Loading...` with a visible error and manual retry button and
  keep retrying with capped backoff; never give up permanently. Cancel the retry timer on unmount. Add focused
  frontend tests for status handling, retry exhaustion/backoff, manual retry, and unmount cancellation.
- [x] **TDD: atomic registration and conflict handling.** Add tests first in `tests/api_tests.rs` for lookup
  `Ok(None)`, `Ok(Some(_))`, and database failure. A lookup failure returns `500 Internal Server Error` and does
  not create a user. Create the user, general-channel membership, and session in ONE transaction, using
  `db_sessions::create_session` before commit. Map SQLSTATE `23505` on username to `409 Conflict`. Test two truly
  simultaneous registrations with the same name. Note the ownership in
  `conductor/tracks/correctness_quick_wins_20260713/plan.md`; leave `create_channel` to that track.
- [x] **TDD: session and current-user errors.** Change `sessions::validate` (`src/logic/sessions.rs`) to return
  `Result<Option<Uuid>, ...>`. Store `expires_at` in the cache and never accept an expired session. Keep the 60 s
  cache limit; after that a database error is `500`, not `401`. A database error must not evict a cache entry.
  Update all callers and tests, including `me()`, `UserSession::from_request_parts`, and `ws_handler`; `/me` may
  return `500` during an outage. Document that logout on another replica can take up to 60 s to propagate. Check
  whether a `validate()` running during logout can put the session back in the cache, and fix that race if present.
- [x] **TDD: STOMP destination round trips (tests only unless a failure requires a fix).** Add tests first in
  `tests/stomp_tests.rs`, `tests/ws_logic_tests.rs`, and `frontend/tests/stomp_tests.rs` for accepted names
  containing colons and other non-control edge cases. Verify formatting and parsing across server and frontend.
  Do not duplicate the active correctness track's channel-name validation.
- [x] **TDD: retry unknown read markers across replicas.** Implement the retry behavior in this phase. Only when
  the message does not exist yet, use `AckKind::Nak(Some(delay))` and the already extracted `info.delivered`;
  use delays of 250 ms, 500 ms, 1 s and 2 s, then log and ack after 5 deliveries. Use no in-process counter and
  no sleep in the handler. Older markers, missing channels,
  and non-members are acked at once. Database outages stay unacknowledged as today. Add a regression test with
  two archivers on one durable consumer covering a marker arriving before its message commits.
- [ ] Conductor — User Manual Verification 'Phase 4' (Protocol in workflow.md): exercise the auth-check retry and
  manual retry UI, simultaneous registration and username conflict, session database outages and replica logout
  propagation, read-marker retry with two archivers, and destination names containing colons. Confirm the expected
  400/401/409/500 behavior and successful round trips. Run the focused auth, session, archiver, and STOMP tests.

## Phase 5 — Final verification

- [x] Run the affected backend and frontend test files for every changed behavior, including the new edge cases and
  concurrent attachment cases.
- [x] Run `cargo clippy -- -D warnings` in the backend crate and in `frontend/`; fix every warning introduced by
  these changes.
- [x] Run the required E2E suite with
  `docker compose -f docker-compose.e2e.yml --project-name sana-e2e up --wait --build`, then from `e2e/` run
  `npx playwright test --reporter=list`.
  Full result: 44 passed (22 Chromium and 22 Firefox), including the PDF fallback/manual-download test in both
  browsers. The stack was rebuilt with `--build`; host port 4222 was occupied, so a temporary 4224 override was used.
  The earlier Firefox 403 was caused by stale database/NATS stream sequences; recreating the dedicated stack resolved it.
  The `05bcba5` baseline passed with Playwright 1.58.2/Firefox 146; browser version alone did not explain the failure.
- [ ] Confirm the active tracks' acceptance criteria remain separately satisfied and no fan-out acknowledgement or
  history/scaling implementation was duplicated here. Phase 5 finding: the active-track plans remain unchecked and
  their acceptance criteria are not independently satisfied. No track implementation was performed; manual
  verification boxes remain for the user.
