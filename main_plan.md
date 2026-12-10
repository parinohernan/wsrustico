# Plan: one reliable local WhatsApp workspace

Build a local-first desktop workspace where a person can inspect chats and media, use a terminal for controlled operations, and optionally grant an MCP client narrowly scoped access. This is a plan, not a claim of implemented behavior. **One session owner** holds the only SDK `Bot` and exposes the same application service to Slint, CLI, and MCP; the GUI is a view, not the message database.

## Reading path

1. Review this document for architecture, sequencing, safety gates, and open decisions.
2. Follow [GUI plan](gui_plan.md), [CLI plan](cli_plan.md), and [MCP plan](mcp_plan.md) for interface-specific contracts.
3. Implement one independently testable work unit at a time; keep tests and user-facing docs with each change. No unit requires a new crate by default.

## Scope and non-goals

**In scope:** one account/session owner, a local application index with honest source coverage, Slint chat/media presentation, a read-first CLI, and an opt-in local MCP adapter. Text send policy, audit and bounded media retrieval are first-class design concerns, not shortcuts deferred to the interface layer.

**Not in scope for the initial release:** reconstructing all historical conversations from an SDK event, guaranteed delivery, exactly-once remote sends, unrestricted bot autonomy, arbitrary remote MCP clients, media upload, bulk export, or audio/video playback. This is not a new WhatsApp protocol implementation. No plan step authorizes use of real account data in tests or changes the session credentials without an approved migration.

## User outcomes and current baseline

| Outcome to earn | Current implementation (`src/lib.rs`, `src/application/`, `src/ui/`, `README.md`) | Target, subject to gates below |
| --- | --- | --- |
| Resume a chat | Durable SQLite application index (`src/application/index.rs`) survives restarts; the GUI re-reads it ordered by recent activity (`HISTORY_PAGE` 200, `CHAT_PAGE` 100, cap 2000). Coverage is partial and reported per source. Drafts are not persisted. | App-owned, permission-filtered, durable message index with explicit coverage and retention; reconnect/restart does not erase committed rows. |
| See and handle media | Non-text is indexed as a bounded metadata card; images fetch on explicit click through an in-memory, capped pipeline. Previews stay in memory; an explicit, audited export writes original bytes to an owner-chosen path ([docs/media.md](docs/media.md)). | Kind, caption, thumbnail metadata; bounded, on-demand image retrieval/decode. Audio/video playback is later work. |
| Use multiple interfaces | One owner/service (`application::service::Service`) owns the sole Bot; only the GUI is wired today. `application` is now a reusable library for CLI/MCP. | Slint, CLI, MCP address one owner/service and consistent policy. A separate CLI/MCP process connects through authenticated local IPC. |
| Understand a send | UI records a bubble after `send_text` succeeds and says remote delivery is unconfirmed. | Persist request, idempotency key, audit/status transitions; never equate API acceptance with remote delivery. |

Baseline: Linux X11/Wayland, Rust 1.95+, Slint `=1.15.1`, `whatsapp-rust` and `wacore` pinned to Git revision `c03cb783aba8938f64e0246e63c5c6873d0ed9ed` in `Cargo.toml`/`Cargo.lock`. Windows is **not qualified**. The crate is a library (`src/lib.rs` exposing `application`) plus a binary: `src/main.rs` wires `ui/`, the Slint markup lives in `src/ui/window.slint` compiled by `build.rs`, and the service is split under `src/application/service/`. The SDK session store is `whatsapp-desktop-session/session.db` relative to the working directory; it holds credentials. The session directory is chmod `0700`, `owner.lock` is `0600`, and `index.db` is created `0600` with symlink rejection; the SDK-created `session.db` itself is not chmod'd by this app. Live message callbacks still use a bounded 256-event UI queue, but the index is authoritative: the GUI re-reads it, so the queue is a notification channel, not the durability mechanism.

## Architecture and trust boundaries

```text
WhatsApp network ↔ pinned SDK Bot ↔ session owner / application service
                              │             ├─ application message index + policy + audit
                    credential session DB    ├─ in-process Slint adapter
                                              └─ authenticated local IPC ↔ CLI / MCP adapter
```

- Exactly one owner opens the credential store and runs one Bot per account/session DB. **Never launch a second Bot against the same DB** to serve another interface. Define owner startup, exclusive lock, reconnect, readiness, shutdown, and client-disconnect behavior; IPC clients must not own credentials or the SDK Client.
- Keep credential DB separate from the application index and downloaded-media cache. Choose a stable user-private data path, explicit owner-only file/directory permissions, symlink/ownership checks, backup policy, and migration from the cwd-relative DB **before** changing paths. Never log QR codes, credentials, message bodies, or media URLs. App storage also contains private data; protect it, including exports and temporary files.
- Model chats/messages with `(chat, sender, message id)` identity, direction, kind, caption, timestamp/source, and explicit unavailable/deleted/expired markers. Use transactions and schema migrations; idempotent ingestion handles duplicates, restarts, and partial batches. The small bounded UI projection is not the authoritative index.
- Service operations: list authorized chats, page authorized messages, request bounded media, stage/confirm/send a message, query send status, and read minimal audit records. Enforce policy in the service, not only in views or MCP tool descriptions. Use account/chat-specific private-chat allowlists, distinct read/media/send grants, and deny-by-default for unlisted chats and all groups unless explicitly allowed; reject unsupported JIDs.
- Local IPC (Unix socket on Linux) authenticates the peer, uses owner-only permissions and a versioned request protocol, validates scopes **per request**, limits payload/concurrency/rate, and fails closed on owner mismatch. Same-UID access alone may be insufficient on shared desktops; design a local capability/token lifecycle and threat model before exposing sensitive operations. No TCP listener by default. Avoid passing raw session DB handles, media keys, or unrestricted SDK objects.

## Durable capture: precise promise, not a slogan

The pinned SDK exposes `BotBuilder::with_inbound_durability_hook`. Without it, encrypted messages can be ACKed after decryption before application persistence. The opt-in `InboundDurabilityHook` runs before ACK for encrypted live/offline person and group messages; it must commit a **whole batch atomically** and idempotently before returning success. Deduplicate by `(chat, sender, id)` (not ID alone). A crash between commit and ACK may replay; an error suppresses ACK and backpressures receipt. Hook code must not synchronously reply or call blocking client operations for a sender in the batch (Signal lock deadlock risk). Prototype the storage transaction and failure injection before enabling it.

This hook does **not** cover newsletter/channel events, PDO placeholder recovery, group notifications, or history chunks; separate SDK hooks exist for some other paths, each with different caveats. Its pending-inbound admission is bounded; storage failures and crash timing matter. Withholding an ACK does not guarantee indefinite server retention/redelivery, complete history, exactly-once processing, or delivery of every event. History capture, if wanted, needs a separately designed `HistorySyncCaptureHook` and replay/import policy; history receipts and notifications have distinct semantics. Until those are validated, report coverage per source, gaps, and dropped observations explicitly. Never route the durable index through the UI `try_send` queue.

Evidence for this contract is the pinned checkout's `src/types/durability_hook.rs`, `src/bot.rs` and `src/download/budget.rs` plus `src/download.rs`, not an assumption based on newer upstream examples. Upstream documentation may describe a different revision; check actual signatures and backend support on every SDK upgrade. App-owned persistence must define how the SDK callback projection, protected source metadata and transactional schema interact before promising any capture category.

## Safety and product policy

- **Bot send policy is open:** choose explicit per-send human approval **or** bounded autonomous sending with explicit user authorization, recipient restrictions, quotas, and kill switch. Do not silently default to autonomous sends. GUI user-initiated sends remain deliberate actions. CLI/MCP tests must never send to real recipients.
- Stage a send with a caller idempotency key, account/recipient/body hash, policy decision and audit record. Serialize/reconcile retries and ambiguous outcomes rather than promising exactly-once network sends. Statuses distinguish staged, awaiting approval, submitted/API accepted, failed, unknown, and any separately observed delivery/read receipts; no inferred delivery from `send_text` success. Provide a pause switch preventing new submissions, not a promise to revoke submitted messages.
- Define view-once and disappearing-message behavior **before indexing, previewing, downloading, or exposing via CLI/MCP**: conservative exclusion by default pending legal/product choice; no bypass, silent archival, or export of restricted content. Define ordinary-content retention period, delete/expiry propagation, media-cache eviction, secure export scope/consent, and backup deletion limits. If SDK metadata is insufficient, mark content unavailable instead of guessing.
- Download media only on user/requested demand with explicit `DownloadLimits::new(wire, plaintext)` on `Client::download`; `Default::default()` imposes **no media-layer byte cap**. Bound HTTP streaming support, per-kind sizes, decoded pixel count, dimensions, concurrent jobs, CPU/time, cache and disk budgets, and cancellation; clean partial files. No automatic full-resolution fetch while listing messages.
- Keep SDK revisions pinned in manifest and lockfile. Upgrade only as a separate work unit after checking hook/ACK semantics, media limits, migrations, offline tests, and manual opt-in smoke checks. Do not imply upstream availability or behavior beyond the pinned revision. Windows remains a future port requiring IPC, filesystem security, media, and GUI validation.

## Ordered dependency graph and delivery gates

```text
W0 baseline + threat/policy decisions
  └→ W1 extract service, owner lifecycle, single-Bot enforcement
       └→ W2 transactional app index + coverage/migration + retention policy
            ├→ W3 opt-in SDK inbound hook + fault/replay validation
            ├→ W4 GUI projections and bounded image pipeline → later playback
            └→ W5 authenticated local IPC + permission model
                 ├→ W6 CLI read/inspect → gated send
                 └→ W7 MCP read/inspect → gated send
```

| Unit / gate | Reviewable deliverable and verification evidence to collect | Rollback boundary |
| --- | --- | --- |
| W0 policy baseline — **closed** | Decided and recorded in [docs/policy.md](docs/policy.md): bounded-autonomous CLI/MCP sends behind per-chat `send` grants, recipient allowlists, quotas and a kill switch; the owner GUI is full-access; deny-by-default read/media/send for CLI/MCP; view-once/disappearing excluded; indefinite retention until manual deletion; explicit-consent export; local capability-token threat model; "Indexed messages" coverage wording; fixture-only tests, no network send. | Documentation/policy only; no data migration. |
| W1 owner | Move SDK callbacks and chat state behind one service; single-process GUI behavior preserved; assert exclusive session lock and orderly shutdown/reconnect. Focused unit tests plus manual Linux launch/close with an explicitly disposable test account if approved. | Restore GUI adapter wiring without changing session DB format. |
| W2 index — **closed** | Schema v2, atomic ingest (`apply_batch` inserts + deletes in one transaction), paging, source markers, indefinite retention and documented migration/rollback. Live revokes and delete-for-me/delete-chat/clear-chat events are applied to the index. View-once/disappearing content is excluded before insert. The W0 grant model is implemented as deny-by-default, tested primitives in `application/policy.rs`. Tests cover duplicate `(chat,sender,id)`, restart, schema upgrades, deletion/clearing, batch revoke, restricted classification and private-chat filtering with synthetic fixtures. | Revert app index via documented migration/backup; do not delete credential DB. |
| W3 durability | Register opt-in hook only after atomic batch write and compatible backend checks. Fault tests for failed/partial commit, replay, ACK ordering where observable, admission limits, reconnect, and unavailable coverage. | Disable hook and report reduced guarantee; preserve committed index, never silently drop rows. |
| W4 GUI/media — **image slice verified in viewer; export + accessibility audit pending** | [GUI milestones](gui_plan.md): stable paged views, media metadata, an on-demand bounded image pipeline and an explicit, audited original-file export ([docs/media.md](docs/media.md)). Ceilings, restart limitation, destination checks and failure states are documented and fixture-tested (10 MiB, 30 s, 4096 px decode, 1600 px preview, one network op, 512 descriptors, 12 UI previews, memory-only previews, `O_EXCL` 0600 export, hashed audit line). A real download and the full-window viewer were confirmed on Linux on 2026-12-10; the original-file save has not been exercised yet (no audit log or destination file). **Still required for closure:** end-to-end export audit, G2/G4 accessibility verification (focus, zoom, screen-reader) and the wire-limit/timeout audit; audio/video playback stays later (G5). | Disable media UI/cache/export without touching indexed text/credentials. |
| W5 IPC | Versioned local endpoint, owner authentication/authorization, size/concurrency caps, peer rejection, permissions, restart and lock tests. | Disable IPC listener; GUI and owner remain usable. |
| W6 CLI | [CLI milestones](cli_plan.md): read-only first; staged sends only after policy approval. Offline fixtures, help/snapshot, IPC auth failure tests. | Remove CLI entrypoints without changing service/index. |
| W7 MCP | [MCP milestones](mcp_plan.md): local client/server boundary, scoped read tools first; send tools gated separately. Mock clients and adversarial permission tests. | Disable MCP adapter/tools; leave owner, GUI, CLI operational. |

Each unit includes code, tests, relevant docs, exact focused test results and runtime boundary evidence (or explicit N/A) in the implementation review; no test result is claimed here. Do not commit or deploy solely because this plan exists.

W3 is a reliability enhancement to an already transactional W2 index; W4 and read-only W5–W7 can be reviewed against explicit **partial coverage** before W3 ships. Do not market them as a complete inbox in that interim state. W0 decisions are cross-cutting gates: implementation slices may proceed with deny-by-default fixtures, but restricted content exposure or send submission waits for approved policy. Work units can be separate commits/review slices; never split a unit's behavior from its tests or documentation.

**Failure drills before release:** kill owner before and after app-index commit; simulate SDK replay, UI queue saturation, concurrent owner start, IPC client disconnect, permission revocation during pagination, out-of-budget media, and unknown send outcome. Inspect durable state and emitted statuses after each; use synthetic messages and fake transports. An external-account smoke test, if approved, is separate from the automated suite and cannot establish delivery guarantees.

## Release checks and unresolved decisions

- [ ] Single-owner lock and authenticated client identity proven; two Bots cannot use one session DB concurrently.
- [ ] Index and source coverage are observable across restart, replay, overflow, deletion, and migration; no false completeness claim.
- [ ] No real send in automated tests; idempotency/unknown statuses and delivery distinction documented in all interfaces.
- [ ] Private-chat permissions, restricted-content rules, retention/export and bot send mode approved before external reads/sends. (W0 approved the policy; enforcement lands in W2/W5–W7.)
- [ ] Bounded image pipeline and credential/file protection audited on Linux; Windows explicitly not qualified.

**Decision queue (blocks relevant units):** ~~approval versus explicitly scoped autonomy~~, ~~retention, backups/exports and view-once/disappearing defaults~~ are resolved in W0 ([docs/policy.md](docs/policy.md)). Still open: IPC peer/capability strategy and account directory migration (W1/W5); required history/group/channel coverage and whether separate upstream hooks justify the cost (W2/W3); image/download ceilings (resolved in [docs/media.md](docs/media.md); playback scope remains open, W4). Do not resolve these by silently broadening access or guarantees.
