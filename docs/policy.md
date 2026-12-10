# W0 policy baseline

This document closes the W0 gate in `main_plan.md`: it records the security,
permission, send, retention and coverage decisions that the later work units
must implement. It is a policy baseline, **not** an implementation claim. No data
migration is performed by this document, and no code changes behavior on its
own.

Status: **approved** (owner decision, 2026-12-07). Revision 1.

Every default here is deny-by-default. A later unit may only widen access by
implementing the exact grant described below; it must never widen access by
falling back to a broader rule.

## Actors

| Actor | Runs as | Default authority |
| --- | --- | --- |
| Owner (GUI) | the linked user's own desktop session | full read/media/send over the owner's own account and chats |
| CLI client | a local process on the same machine | none until it holds explicit per-account/chat grants |
| MCP client | a local model/tool process on the same machine | none until it holds explicit per-account/chat grants |

The GUI is the owner acting directly and is not subject to per-chat allowlists.
CLI and MCP are separate clients and are always subject to the grant model, even
when they run as the same Unix user as the owner.

## Permission model

Grants are scoped to `(account, chat, capability)`. The capabilities are
**read**, **media** and **send**, and they are independent: holding `read` never
implies `media` or `send`.

- **Private chats (1:1):** deny-by-default. A client sees a chat only if it
  holds `read` for that exact JID; it receives media only with `media`; it may
  stage a send only with `send`.
- **Groups:** deny-by-default and require an explicit group allowance on top of
  the capability grant. Membership in a group does not grant access.
- **Newsletters/channels:** read-only, explicit grant only, never a send target.
- **Status broadcast (`status@broadcast`):** not a chat. It is excluded from the
  sidebar and is not an addressable grant target.
- **Unsupported JIDs:** rejected, never silently coerced or partially matched.
- **Revocation:** scopes are re-checked on every request, including while a
  paginated read or a staged send is in flight. A revoked grant fails the next
  request closed.

The owner (GUI) is implicitly authorized for the whole account and all of its
chats; the grant model exists to bound non-GUI clients.

Enforcement primitive: `src/application/policy.rs` implements this model with
deny-by-default grants and tests. The authenticated local IPC that calls it lands
in W5; no CLI/MCP surface exists yet.

## Send policy: bounded autonomous sending

GUI sends remain deliberate owner actions: pressing send is the authorization.
CLI/MCP sends may be autonomous, but only inside all of the following bounds, and
the global default is **no autonomous sends at all**.

A CLI/MCP send is submitted only when every guard passes:

1. The client holds a `send` grant for that exact `(account, chat)`.
2. The recipient is on that client's explicit **send allowlist**. An empty
   allowlist means zero sends.
3. The kill switch is not engaged.
4. The request is inside the quotas below.
5. A staged send with an idempotency key, account/recipient identity, body hash,
   policy decision and audit record exists.

Default quotas (per client, tunable in config, never unbounded):

| Limit | Default |
| --- | --- |
| Messages per minute | 5 |
| Messages per hour | 30 |
| Messages per day | 100 |
| Max body length | 4096 characters |
| Concurrent in-flight sends | 1 |

Rules:

- **Groups and newsletters** are never autonomous send targets. Autonomous sends
  are 1:1 only, to allowlisted recipients.
- **Kill switch / pause** blocks *new* submissions only. It does not claim to
  revoke already-submitted messages.
- **Statuses** are explicit and ordered: `staged`, `awaiting_approval`
  (reserved; used if a future policy requires confirmation), `submitted`,
  `api_accepted`, `failed`, `unknown`, and separately observed `delivered` /
  `read`. `api_accepted` is never reported as delivery.
- **Ambiguous outcomes** are recorded as `unknown`; retries reconcile against
  the idempotency key instead of promising exactly-once network sends.
- **Audit** is append-only and minimal: timestamp, client id, chat JID hash,
  body hash, policy decision, status transitions and reason code. Bodies,
  credentials and media URLs are never written to the audit log.
- **Autonomy is opt-in.** Until a `send` grant and an allowlist entry exist for a
  client, that client can read nothing and send nothing.

## Restricted content (view-once and disappearing)

View-once and disappearing messages are **excluded by default** from indexing,
previews, media download, export and any CLI/MCP exposure.

- No bypass, no silent archival, no export.
- When the stored record is shown, it carries an `unavailable`/`restricted`
  marker rather than guessed content.
- If the pinned SDK does not expose reliable restricted-content metadata, the
  content is marked unavailable instead of being inferred.
- Enabling any restricted-content handling later requires a separate explicit
  policy decision plus an SDK metadata audit; this baseline does not authorize
  it.

The W3 inbound durability hook must therefore not commit restricted bodies. The
inbound classifier (`service/inbound.rs`) decides `Restricted` before any write,
and the hook, live and history paths all use it: a restricted message commits no
row at all; only its chat row is kept. The body is never stored, previewed,
downloaded, exported or exposed.

## Retention, deletion and backups

Default retention is **indefinite until the owner deletes it**. Nothing expires
automatically in this baseline.

- **Delete/revoke propagation:** an SDK revoke, delete-for-me, clear-chat or
  delete-chat event is applied to the index. Revokes and deletes run inside the
  inbound batch transaction before the ACK. `delete_message`,
  `clear_messages` and `delete_chat` are the primitives.
- **Media cache:** bounded by a configurable disk budget; least-recently-used
  eviction. Partial downloads are cleaned up. The cache never holds restricted
  content.
- **Backups:** `index.db` and the media cache are private data. Backups follow
  the owner-only permissions below and are not created automatically. There is no
  promise that a backup deletion reaches downstream copies.
- **Drafts:** drafts are UI state, not messages, and are not part of the index in
  this baseline.

## Export

Export of ordinary content is allowed only through a separate, explicit command:

- Requires explicit per-invocation consent.
- Requires an explicit scope (account/chat/time range) and an explicit
  destination.
- Checks destination ownership and permissions before writing.
- Writes an audit record.
- **Never** includes restricted content, credentials, media keys or raw SDK
  objects.

**Current implementation (desktop owner, image only):** the viewer's
**Save original…** panel shows an editable absolute destination; pressing Save is
the per-invocation consent. The folder must be owned by the current user and not
group/other writable, the file must not exist or be a symlink, and the bytes are
written `O_EXCL` `0600` and `fsync`ed. One append-only line in
`whatsapp-desktop-session/audit.log` records timestamp, action, hashed chat JID,
hashed message id, byte count, destination and result before success is
reported; a missing audit log refuses the export. Bulk, unattended and non-image
export remain unimplemented.

Bulk and unattended export are out of scope for the initial release.

## Threat model

Assets: linked-device credentials, message bodies, media, audit records and
grants. Adversaries considered:

- another local user on a shared desktop;
- a compromised or malicious CLI/MCP client running as the same Unix user;
- a client that was authorized yesterday and revoked today;
- injected or malformed IPC payloads;
- accidental credential/body leakage through logs, errors or exports.

Controls:

- **Transport:** a local Unix socket only. No TCP listener by default. Socket
  directory is owner-only (`0700`), files owner-only (`0600`).
- **Peer identity:** same-UID peer credentials are necessary but *not
  sufficient* on shared desktops. A local capability token with explicit scopes
  is required, validated per request, with a bounded lifetime and clean
  revocation.
- **Fail closed:** owner mismatch, unknown client, missing/expired token,
  revoked scope or malformed request is rejected; nothing is inferred.
- **Limits:** bounded payload size, concurrency and rate per client.
- **Isolation:** clients never receive the raw session DB handle, media keys,
  unrestricted SDK objects or the credential store.
- **Data at rest:** the session directory is `0700`; `index.db`, `owner.lock` and
  other app files are `0600`; symlink and ownership are checked before use.
- **Logging:** never log QR codes, credentials, message bodies, media URLs or
  tokens.

IPC peer/capability mechanics are implemented in W5; account-directory migration
is W1/W5. This document fixes the contract, not the code.

## Coverage wording

No interface may claim a complete inbox. Required wording and behavior:

- Label projections as **"Indexed messages"**, not "All messages".
- Report coverage per source (`live`, `history`, `local_send`, `recovered`) and
  name the known gaps: newsletter/channel events, PDO placeholder recovery, group
  notifications and history chunks are not covered by the W3 hook.
- An empty page is never proof that no earlier messages exist.
- A dropped observation or an unavailable record is reported explicitly, never
  hidden behind a normal-looking empty result.
- The same rules apply to GUI labels, CLI output and MCP tool results.

## Testing approach (recorded, not implemented here)

- **Fixture-only.** All policy, permission, send, retention and export tests use
  synthetic chats/messages and fake transports. No network send and no real
  recipient.
- **Deny-by-default fixtures:** a private chat with no grant is invisible; a group
  without allowance is invisible; a view-once/disappearing row is excluded; an
  autonomous send with no grant, empty allowlist, engaged kill switch or
  exceeded quota is rejected before any submission.
- **Boundary fixtures:** revoked grant mid-pagination fails closed; out-of-budget
  media is refused; ambiguous send outcome is recorded `unknown`.
- An external-account smoke test, if ever run, is separate from the automated
  suite and cannot establish delivery guarantees.

## What W0 does not do

- No schema or data migration.
- No filtering or retention code (W2 owns enforcement).
- No IPC, CLI or MCP implementation (W5–W7).
- No change to the pinned SDK revision.
