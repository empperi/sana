# Review Follow-ups & Reliability — Specification

## Overview

The 2026-12-26 static review (and follow-up verification) identified correctness and reliability gaps in
attachment handling, archiver consumption, WebSocket/STOMP error propagation, subscribe error handling,
authentication/session errors, and frontend logout state. This track covers the gaps not already owned by
the four active conductor tracks.

Existing active tracks remain authoritative for:

- `correctness_quick_wins_20260713`: body limits, receipt semantics, failed-send presentation, channel-name/409
  validation (including trimming and rejecting control characters), pagination bounds, and dead code.
- `durability_delivery_20260713`: retention, lagged-subscriber recovery, consumer restart gap, and history index.
- `scaling_throughput_prep_20260713`: streaming attachment upload/download, file/DB ordering, archiver batching,
  read markers, pool sizing, and bcrypt.
- `protocol_history_simplification_20260713`: seq-ordered history, replacement of timestamp pagination, MessageStore
  removal, and wire-protocol documentation.

This specification intentionally does not duplicate those implementations. The timestamp-based history pagination
at `frontend/src/hooks/use_chat_scroll.rs:84-93` is owned by the protocol/history track.

The earlier suggestion to add explicit ack/redelivery to the fan-out consumer at `src/logic/nats.rs:60` is
**excluded**: that consumer uses `pull::OrderedConfig` (hard-coded to `AckPolicy::None` and `max_deliver = 1`) and
performs only in-memory DashMap/broadcast fan-out. Consumer restart gaps are owned by `durability_delivery_20260713`.

## Requirements

### 1. Attachment filename, download headers, and linking safety

- Replace byte-index slicing at `src/logic/attachments.rs:66-70` with UTF-8-safe truncation for the existing
  255-byte filename limit (intentional: matches `.len()` and common filesystem limits). A multi-byte character
  must never cause a panic, and truncation must preserve valid UTF-8 and a usable file extension.
- Format `Content-Disposition` safely at `src/attachments.rs:84-90`: emit an ASCII fallback `filename` plus an
  RFC 5987 `filename*=UTF-8''...` parameter (stripping/escaping `"`, `\r`, and `\n`) so non-ASCII filenames do not
  fail `HeaderValue::try_from` with HTTP 500 on download and cannot inject header parameters.
- `src/logic/ws_logic.rs:292-303` must distinguish attachment lookup database errors from missing or foreign IDs.
  Database errors must abort the send; missing/foreign IDs must follow the existing attachment authorization policy.
- Prevent stealing already-linked attachments both on send and on link while keeping retries idempotent and
  following the existing filter/skip authorization policy (`tests/ws_authz_tests.rs:127-160`,
  `tests/db/attachments_tests.rs:105-115`):
  - `src/db/attachments.rs:160-174` (`link_attachments_to_message`) must require
    `message_id IS NULL OR message_id = $1` so redeliveries for the same message remain idempotent while rows
    already linked to another message are skipped (never reassigned under sequential or concurrent link attempts).
    In `archive_chat_message`, log any unlinked IDs and still commit the message so read-your-own-writes messages
    are never dropped or wedged in an infinite redelivery loop.
  - `src/db/attachments.rs:58-70` (`get_attachment_by_id_and_uploader`, used at `src/logic/ws_logic.rs:299`) must
    also enforce `message_id IS NULL OR message_id = <message_id>` so client retries of the same `message_id`
    succeed while attachments linked to any other message return `Ok(None)` and are omitted from
    `chat_msg.attachments` (preventing broadcast leaks for already-linked attachments). DB errors still abort send.
  - Test same-message retry, different-message reuse, and concurrent cases.

### 2. Archiver error semantics

- `src/logic/archiver.rs:78` must handle stream `Err` items explicitly instead of exiting on
  `while let Some(Ok(message)) = messages.next().await`. Stream errors must not silently terminate the archiver
  task; reconnect/retry cleanly with logging.
- `src/logic/archiver.rs:122-126` must distinguish permanent parse/malformed message errors (log and acknowledge)
  from transient database failures (`begin`, query, `commit`). Transient database failures must **not** be
  acknowledged as permanent poison messages and must remain eligible for redelivery. Preserve existing idempotency
  and poison-message handling.
- Coordinate with `durability_delivery_20260713` and `scaling_throughput_prep_20260713`; do not reimplement their
  retention, lag recovery, restart, or batching designs here.

### 3. WebSocket/STOMP reliability and frontend state

- `frontend/src/stomp.rs` must parse `ERROR` frames into `StompFrame::Error`, including the error payload, so the
  handler at `frontend/src/services/websocket.rs:363` is reachable and can report the failure. Coordinate with
  `correctness_quick_wins_20260713` Phase 3, which extends `StompFrame::Error` with `message_id` while assuming
  `ERROR` parsing already exists.
- Local send handoff failures must not be silently discarded at `frontend/src/services/websocket.rs:30-34`. At
  `frontend/src/main.rs:252-258`, `AddPendingMessage` and `ClearPendingAttachments` are emitted unconditionally
  even when `ws_service` is `None`. Gate optimistic pending-message insertion and clearing pending attachments on a
  successful local send handoff. Note that local mpsc enqueueing does not observe server publish failures; server
  publish failures belong to `correctness_quick_wins_20260713`'s failed-send UI flow.
- Connection setup failures at `frontend/src/services/websocket.rs:171-176` (`sync_subscriptions` and
  `flush_outgoing_buffer`) must return `false`, and reconnect `attempts` at
  `frontend/src/services/websocket.rs:106` must reset only after a fully successful connection so `Disconnected`
  status and exponential backoff still apply after partial setup failures.
- `frontend/src/services/websocket.rs:228-241` (`flush_outgoing_buffer`) drains all queued frames up front and
  drops remaining frames if `write.send` fails mid-flush. On send failure, restore the failed frame and all
  remaining unsent frames back into `outgoing_buffer` in original order.
- `src/logic/ws_logic.rs:103-125` (`handle_subscribe`) must distinguish database errors when loading
  `last_read_message_id` and message history instead of swallowing them with `if let Ok(...)` and silently serving
  empty channel history.
- Logout in `frontend/src/components/profile_menu.rs:64-67` must clear/reset `ChatState` (via a `ChatAction` in
  `frontend/src/logic.rs` and `frontend/src/state.rs`) so logging in as another user in the same tab does not
  retain the previous user's messages, channels, unread markers, or pending attachments.

### 4. Authentication/session errors and STOMP destination round-trip

- `src/auth.rs:110-117` (`register`) must distinguish `Ok(None)`, `Ok(Some(_))`, and database errors. A lookup
  failure must return `500 Internal Server Error` and must not be swallowed or reported as a conflict.
- `src/auth.rs:181` (`me()`) and `src/logic/sessions.rs:34-51` (`sessions::validate`) must distinguish transient
  database errors from missing/expired sessions. Database failures must return `500 Internal Server Error` instead
  of `401 Unauthorized` (kicking users to `/login`) and must not evict valid session-cache entries.
- `correctness_quick_wins_20260713` owns channel-name trimming and rejecting control characters (`\n`, `\r`, `\0`).
  Rather than duplicating those validation rules, verify STOMP destination formatting/parsing round-trip safety
  at `src/logic/ws_logic.rs:222` (and `:242`, `:256`) and in `frontend/src/stomp.rs` for accepted names including
  colons and other non-control edge cases.

## Acceptance criteria

1. Unit tests cover a non-ASCII filename at the 255-byte boundary (no panic, valid UTF-8, usable extension), and
   download tests prove non-ASCII filenames and filenames containing `"`, `\r`, or `\n` produce a valid
   `Content-Disposition` header without HTTP 500 or header injection.
2. Attachment lookup database errors abort message send with no message persisted with missing attachments.
3. Unit/integration tests prove retrying or redelivering the same `message_id` succeeds idempotently, while
   reusing an attachment ID linked to a different message follows the filter/skip policy: omitted from
   `chat_msg.attachments` during send (`get_attachment_by_id_and_uploader`, no broadcast leak for already-linked
   IDs) and skipped without reassignment during linking (`link_attachments_to_message`), including concurrent
   cases where `archive_chat_message` logs unlinked IDs and still commits the message.
4. Archiver tests prove transient database errors are not acknowledged and remain eligible for redelivery,
   permanent malformed messages are logged and acknowledged, and stream errors trigger retry rather than silently
   stopping the consumer.
5. Frontend tests prove `ERROR` frames parse, failed local send handoffs do not add pending messages or clear
   pending attachments, partial connection setup does not reset reconnect backoff, `flush_outgoing_buffer`
   preserves failed and unsent frames in order, and logout resets `ChatState`.
6. Subscribe tests prove database errors while loading `last_read_message_id` or message history are surfaced
   rather than silently returning empty history.
7. Auth/session tests prove database lookup failures in `register`, `me()`, and `sessions::validate` return an
   internal error (500) rather than creating a user, returning 401, or evicting valid cached sessions.
8. STOMP destination formatting/parsing tests cover accepted names including colons and non-control edge cases
   across both server and frontend parsers.
9. After implementation, run affected backend/frontend tests, `cargo clippy -- -D warnings` in both crates, and
   the required E2E suite; existing active-track acceptance criteria remain separately required.

## Out of scope

- Explicit ack/redelivery on the `OrderedConfig` fan-out consumer (`src/logic/nats.rs`).
- Reimplementing fixes already specified in the four active tracks listed above.
- Retry/resend UI, new transport protocols, object storage, and broad architectural refactors.
- Application code changes, `plan.md`, or track metadata/registry updates as part of this specification step.
