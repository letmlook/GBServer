# Playback Recovery Durability Implementation Plan

> Execute incrementally with `superpowers:executing-plans`; tests must fail before implementation and each database change requires real PostgreSQL and MySQL verification.

**Goal:** Preserve enough information across process failure to safely expose and retry cleanup of interrupted GB28181 playback sessions.

**Architecture:** Write a durable recovery journal before side effects that may survive the process, advance it as the SIP dialog becomes known, and restore unresolved entries before accepting new playback allocations. Reserve every playback INFO/BYE CSeq durably before sending; never infer remote termination from a local UDP send. Keep records with incomplete or unsafe dialog information visible to administrators without sending an invalid request.

**Tech stack:** Rust, Axum, SQLx native SQLite/PostgreSQL/MySQL pools, Tokio, ZLM, SIP.

**Spec:** [2.0 roadmap](../../ROADMAP_2.0.md), [B46](../../OPEN_ISSUES.md).

## Constraints and review focus

- Startup schema upgrade must work for existing databases; initialization errors must not silently enable unsafe playback.
- A crash can occur before or after every database write, SIP send, ZLM request, and HTTP response.
- The dialog identity must include Call-ID, local/remote tags, the original addressing and transport; never generate replacement tags when retrying a restored dialog.
- Concurrent INFO/BYE and concurrent retry operations must never reuse CSeq or claim an unconfirmed device outcome as success.
- Restore or quarantine the original SSRC before allocating new playback sessions; prevent stale leases from releasing replacement allocations.
- TCP connections cannot be persisted as sockets; require a verified current route or retain an actionable pending record.
- No ZLM secret, credentials, or full SDP in the administrator response or logs.

## Task 1: Restore SSRC ownership

**Files:** `src/sip/gb28181/ssrc.rs`.

- [x] Add tests for restoring an exact, valid playback SSRC, collision under eight concurrent callers, invalid/domain/type mismatches and stale lease release.
- [x] Implement `SsrcManager::try_restore_lease(self: &Arc<Self>, ssrc: &str, device_id: &str, channel_id: &str, stream_type: &str) -> Option<SsrcLease>` using the same atomic map entry and allocation ownership token as normal leases.
- [x] Run `cargo test --locked --lib restore_lease_` and `cargo test --locked --lib sip::gb28181::ssrc::tests`.

Startup now reserves every retained journal SSRC before the SIP server starts. Invalid or conflicting entries fail startup and identify the affected stream; restored leases currently remain until process exit. Full dialog restoration and operator-driven lease release remain unimplemented.

**2026-11-24:** a conflict no longer fails startup; it is logged and the number stays quarantined. A retained lease is released when its journal row is settled (`SipServer::settle_playback_journal`), and dialogs are restored from the journal (Task 3).

## Task 2: Durable journal and schema

**Files:** new `src/db/playback_recovery.rs`; `src/db/mod.rs`, `src/lib.rs`, all three `database/init-*-2.7.4.sql`; new database integration tests.

- [x] Define the journal transitions and unique stream/Call-ID constraints; store IDs, original network/transport and dialog fields, allocated SSRC, last reserved CSeq, ZLM node/app/stream, state and timestamps. Distinguish unknown dialog, active dialog, cleanup needed and locally cleaned but device outcome unconfirmed. Never store secrets or SDP.
- [x] Test fresh schema and existing-schema upgrade, save/reload, atomic CSeq reservation, conflict, transaction rollback and invalid state transitions using each actual database. Run SQLite tests and the project's PostgreSQL/MySQL smoke commands.
- [x] Add startup migration that propagates failure; implement runtime-pool dialect dispatch and parameterized SQL. Reservation must commit before the corresponding network send and never wrap.

**2026-11-08 partial implementation:** startup now creates the journal table and propagates failures; insert/read/delete and compare-and-set CSeq reservation are present. SQLite connection reopen and concurrent reservations against SQLite, PostgreSQL 16 and MySQL 8 passed. CSeq reservation now rejects incomplete and terminal dialogs and rechecks eligibility in the atomic update; the same tests passed on all three databases. Atomic inviting-to-active and active-to-cleanup transitions now reject empty or late replacement remote tags; SQLite, PostgreSQL and MySQL tests pass. The SIP server now reserves retained SSRCs during startup, with conflict and invalid-number failures preventing unsafe reuse. Remaining transitions, timestamps, schema scripts, SIP write-ahead integration and dialog restoration remain unfinished. The isolated three-dialect application smoke executed but reported CSV and unavailable RTSP source failures on all three dialects, plus PostgreSQL seed sequence collisions for role/user creation; its zero exit status does not mean all checks passed. The PostgreSQL seed-sequence conflict was subsequently traced to missing startup wiring and fixed; isolated real PostgreSQL tests covered the initial insert and synchronization concurrent with an INSERT. After the fix, all three dialect smoke runs still reported the CSV and RTSP source failures but no seed primary-key conflicts. Synchronization protects ordinary table writers; direct external nextval calls during synchronization remain unverified.

**2026-11-24 (done):** journal states are `inviting → active → cleanup_pending`. `media_port`, `created_at` and `updated_at` were added with an in-place upgrade, tested on SQLite, PostgreSQL 16 and MySQL 8; the isolated three-dialect smoke passed 105 / 0 on each. The table is still created only by `ensure_table`, not by the init SQL scripts. CSeq reservation commits before the send (`reserve_durable_playback_cseq`).

## Task 3: Write ahead and restore

**Files:** `src/handlers/playback.rs`, `src/sip/server.rs`, `src/sip/gb28181/invite_session.rs`, `src/lib.rs`, journal module and integration tests.

- [x] Test cancellation and forced process termination at journal creation, INVITE send, dialog establishment, media ready and HTTP response; restart and inspect unresolved entries. Test write failure before each outgoing operation: no unsafe unjournaled operation proceeds.
  - 2026-12-01 补齐：写日志后、INVITE 前 → `a_row_left_before_the_invite_was_sent_is_listed_then_removed_and_frees_its_ssrc`；INVITE 后、应答前 → `an_unestablished_row_is_removed_once_its_listener_is_confirmed_closed`；对话建立、媒体就绪、HTTP 响应这三个时刻在日志里是同一行状态 → `restart_lists_closes_and_notifies_an_interrupted_playback`（均在 `src/playback_recovery.rs`）。写失败：开端口/发 INVITE 前 → `playback_start_opens_no_port_when_the_journal_cannot_be_written`，INFO/BYE 前 → `recovered_dialog_does_not_send_when_journal_is_unavailable`（`src/handlers/playback.rs`）。
  - *2026-11-24:* covered — journal write failure (no port opened, no INVITE sent, no row left), forced termination with an established and with an unestablished journal row followed by restart, cancellation while the RTP port is being opened. **Not covered:** forced termination separately at INVITE-sent-before-200, media ready and before the HTTP response.
- [x] Journal ownership before allocating externally visible resources or sending INVITE; update the dialog before allowing controls. On startup reserve all unresolved SSRCs before SIP accepts new allocations; conflicts remain visible and non-retryable, not silently overwritten.
  - *2026-11-24:* conflicts are logged and stay quarantined instead of failing startup (changed from the original wording; rows are retried automatically).
- [x] Restore only validated complete dialogs; persist every CSeq reservation before INFO/BYE send. Incomplete dialogs and unavailable TCP routes remain actionable with an explicit reason; no invented tags, endpoint or success.
  - *2026-11-24:* `src/playback_recovery.rs`; a restored dialog starts at `last_cseq + 64`.
- [x] Test simultaneous controls and retries, crash after reserving CSeq but before send, changed device address, SSRC collision, missing tags and database outage. Confirm the next sent CSeq exceeds every previously reserved value.
  - 2026-12-01 补齐：同时重试 → `simultaneous_retries_of_one_persisted_dialog_settle_it_once`（顺带修掉两次重试相互打架：收尾改为按流排队）；预留后未发 → `a_recovered_dialog_never_reuses_a_cseq_reserved_for_a_request_that_did_not_leave`；设备换地址 → `a_restored_dialog_is_byed_where_the_device_registered_after_the_restart`、`a_legacy_row_without_a_route_waits_for_the_device_at_its_recorded_address`（顺带修掉升级前写入的行永远收不了尾）。SSRC 冲突、缺 tag、库不可用沿用既有用例。
  - *2026-11-24:* covered — SSRC collision at startup, missing tags (no BYE is sent), database outage (a recovered dialog refuses to send), CSeq margin above the last reserved value. **Not covered:** simultaneous retries and a crash between reserving CSeq and sending.

## Task 4: Administrator recovery and end-to-end acceptance

**Files:** `src/handlers/playback.rs`, system information page, OpenAPI, relevant e2e tests, `docs/OPEN_ISSUES.md`, `docs/STATUS.md`.

- [x] Test admin/ordinary/anonymous access, pagination across a restart, pending and unconfirmed status, partial cleanup, retries, redaction, and error reporting without leaking credentials.
  - 2026-12-01 补齐：管理员/普通/匿名 → `recovery_endpoints_require_admin_and_list_pending_only`；跨重启分页 → `a_row_left_before_the_invite_was_sent_…`；待处理与未确认状态 → `recovery_listing_only_contains_unconfirmed_cleanup_sessions`；部分清理 → `recovery_list_also_reports_listeners_left_for_retry`；重试 → `an_administrator_retry_recovers_a_persisted_dialog`；脱敏 → `recovery_list_explains_what_blocks_a_persisted_dialog`（不含对话 tag）；错误不泄密 → `a_retry_that_cannot_reach_the_media_node_says_so_without_credentials`。
  - *2026-11-24:* covered — admin, ordinary and missing-token access at the handler, pagination of in-memory pending rows, pending and unconfirmed status, retry outcomes. **Not covered as dedicated tests:** anonymous access through the router's auth middleware, pagination across a restart, redaction of credentials.
- [x] Integrate durable entries into existing recovery list/retry; retain history when local send succeeds but remote acknowledgement is unknown, and make local RTP cleanup independent of the SIP outcome.
  - *2026-11-24:* the row is deleted once the BYE is sent and the response reports the device outcome as unconfirmed; no history table is kept (changed from the original wording).
- [x] Run `cargo fmt --check`, `cargo test --no-fail-fast --locked`, frontend build and targeted Playwright. Run real SQLite, PostgreSQL and MySQL migration and recovery tests; use a real ZLM and SIP simulator to kill/restart the backend and verify the exact dialog and increasing CSeq on the wire. Record the hardware and target-deployment gaps separately; do not claim real-device acceptance from a simulator.
  - *2026-11-24:* tests 1118 / 0 / 24; real-database targets 19 passed; three-dialect smoke 105 / 0 each; `mock/tools/sip-device/verify_playback_restart_runtime.py` passed on SQLite and PostgreSQL; Playwright 4/4 + 2/2. `cargo fmt --check` fails on HEAD for reasons predating this work (20 files, 127 hunks, `OPEN_ISSUES.md` C10); this change adds none.
