# CLI plan: safe local control of the existing session

The CLI is a client of the single owner, not a new `Bot`. Follow [main architecture, policies and W1–W6 gates](main_plan.md); the [GUI](gui_plan.md) and [MCP](mcp_plan.md) plans consume the same indexed service. Command shapes below are **proposals**, not implemented syntax.

## Baseline and command model

Today only `cargo run --locked` launches the Slint UI and SDK session. There is no CLI interface or IPC endpoint. The credential DB is cwd-relative and cannot safely be reused by starting a second process with another Bot.

Proposed shape (final executable name/flags and stable JSON schema require review):

```text
wsrustico owner                 # one explicitly started session owner; no automatic second Bot
wsrustico chats list --limit 20
wsrustico messages list --chat <jid> --limit 50 [--cursor <opaque>]
wsrustico media info --chat <jid> --message <id>
wsrustico send prepare --chat <jid> --text-file <path> --key <caller-key>
wsrustico send status --request <request-id>
wsrustico send confirm --request <request-id>    # only if approval policy is selected
```

CLI invocations connect to the owner's authenticated local IPC endpoint; if absent, fail clearly instead of opening the session DB or starting an implicit Bot. Distinguish foreground owner lifecycle from the desktop launch: GUI may attach to an existing owner or own its lifecycle during migration, but only one owner wins the account lock. Expose `--output json` for automation with a versioned, minimal schema and human-readable output for terminal users; keep errors/status machine-distinguishable. Avoid secrets in shell history and terminal output.

Example read flow (illustrative, not a promised output format):

```text
$ wsrustico chats list --limit 20
<authorized chat identifiers + coverage; no messages downloaded>
$ wsrustico messages list --chat <authorized-jid> --limit 50
<indexed page + next cursor + source coverage>
$ wsrustico send prepare --chat <authorized-jid> --text-file ./draft.txt --key local-123
<staged request ID; no network send>
```

Do not include a send-body command-line argument in initial examples: shell history, process listings and logs may retain it. Example placeholders are not valid chat IDs or a demonstration of a real send.

## Contract and permission checks

| Operation | Default behavior | Required guard |
| --- | --- | --- |
| `chats list` | Return authorized chat IDs/display metadata and coverage markers, paginated. | Read grant per account/chat; omit unauthorized private chats and group data. |
| `messages list` | Stable, bounded pages of authorized indexed metadata/text only; unknown history stays unknown. | Read grant, body redaction policy, cursor scope tied to identity; no raw SDK or DB handle. |
| `media info` | Metadata, kind, caption, thumbnail availability; not media bytes or CDN URL. | Separate media grant and restricted-content policy; actual download requires explicit bounded request design. |
| `send prepare` | Validate recipient/text/size, record idempotent intent and return policy/approval state; **no network send by default**. | Send grant plus recipient allowlist, rate/size quota and audit; reject empty/unsupported JIDs. |
| `send confirm` | Submit only after chosen approval policy and authorized human confirmation; autonomous mode is not a default. | Short-lived request identity, scope, binding to original body hash/recipient, expiry and one-time use. |
| `send status` | Report staged/awaiting approval/submitted/API accepted/failed/unknown; delivery only when separately observed. | Same principal/scope as original request, minimal audit information. |

CLI output must not expose view-once/disappearing content, credentials, QR, media encryption keys, unredacted unauthorized contact data, or unrestricted exports. If an export workflow is later approved, implement a separate explicit-consent command with scope, retention, destination permission checks and audit; ordinary `list` is not bulk export. A supplied `--text-file` path must be read with size limits and no echo; protect local files and diagnostics.

## Owner/IPC and failure semantics

- Linux Unix socket endpoint at a user-private stable path, version negotiation and per-request scope validation. Peer identity plus approved capability/token model; file-mode/ownership checks and no unauthenticated TCP listener. Timeouts and request/payload/rate limits bound local abuse.
- Require an exclusive owner lock; parallel `owner` invocations fail without damaging the credential DB. Client disconnect, stale socket, owner restart and index migration produce explicit errors, not fallback direct DB access.
- Submit requests use caller-provided idempotency keys bound to principal/account/chat/body hash and persisted audit. Repeating a key with different parameters is an error; an ambiguous network outcome remains `unknown` until reconciled. No automatic duplicate sends on timeout; an API result is not remote delivery.
- Dry-run/fixture mode for tests exercises validation and policy only against isolated synthetic data; it must not initialize a production owner, connect to network, or send to a real recipient. Production sends require explicit user-approved policy, never a test flag accidentally inheriting production credentials.

Document distinct exit classes for misuse, owner offline, permission denied, retryable transport failure, and ambiguous submission. JSON errors should carry a stable code and request ID but not message bodies or SDK diagnostics. `--help` should describe whether a command reads local persisted state, contacts the owner, or may ultimately submit a message.

## Milestones, acceptance and rollback

| Slice / dependency | Verification to perform (not results) | Rollback boundary |
| --- | --- | --- |
| C1 read-only commands (W1/W2/W5) | Fixture-backed list/pagination, unauthorized private chat denial, stable JSON/version errors and owner-unavailable handling. Test CLI parsing plus mock IPC; no account needed. | Disable/remove CLI command entrypoints, leave IPC owner/index and GUI intact. |
| C2 media metadata (C1 + GUI/media policy) | Kind/caption/thumbnail availability, expiry and restricted-content redaction; list never downloads full media. | Remove metadata subcommand without changing stored records. |
| C3 staged sends/status (C1 + W0 send decision) | No real send on `prepare`; idempotency collision, concurrent requests, quotas, unknown vs API-accepted, audit and authorization tested using fake transport. | Disable send commands, keep audit/index for reconciliation. |
| C4 explicit confirmation (C3, only when approved) | One-time bound confirmation, expiry, refusal, restart, kill switch and safe retry semantics; opt-in manual smoke only with designated test recipient/account. | Disable submission path; leave status read-only and do not erase pending records. |

Bundle documentation and focused tests with each slice. Record exact focused test command/result and runtime harness evidence or N/A during implementation; none is asserted here. Windows CLI/IPC is unqualified and needs a separate platform security design.

## Open decisions

- Decide human approval versus explicitly authorized bounded autonomy before C3/C4; the latter needs a distinct review and kill-switch proof.
- Choose principal/capability provisioning and credential-directory migration before C1; same-UID socket permissions are not the whole threat model.
- Determine whether a CLI may request bounded media bytes and approved exports at all; neither is included in read-only C1.
