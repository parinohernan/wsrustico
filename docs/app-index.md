# Application message index (W2)

The desktop app keeps a durable SQLite index of chats and messages so a
restart no longer loses message bodies. The index is the application's
projection; the GUI is a view over it and the SDK's credential database stays
untouched.

## Location and separation

```
whatsapp-desktop-session/
  session.db       SDK credential store (linked device, keys, message secrets)
  index.db         application index (this document)
  index.db-wal     SQLite WAL, created on demand
  index.db-shm     SQLite shared-memory file, created on demand
  chats.txt        legacy chat list, still written as a human-readable backup
  chat_names.txt   learned display names
```

`index.db` is a separate file from `session.db` on purpose: deleting the index
loses indexed history only, never the linked-device credentials. The whole
directory is owner-only (`0700`); the index file is created `0600`.

## Schema

Schema changes are versioned with `PRAGMA user_version`. The current version is
`3`; a database newer than the running build is rejected instead of being
opened or downgraded. v3 adds the media metadata columns with
`ALTER TABLE ADD COLUMN`, so existing v2 rows survive and default to
`kind = 'text'`.

```sql
CREATE TABLE chats (
    jid           TEXT    NOT NULL PRIMARY KEY,
    first_seen    INTEGER NOT NULL,
    last_activity INTEGER NOT NULL,
    unread        INTEGER NOT NULL DEFAULT 0   -- live inbound not yet opened
) WITHOUT ROWID;

CREATE TABLE messages (
    chat         TEXT    NOT NULL,
    sender       TEXT    NOT NULL,
    id           TEXT    NOT NULL,
    timestamp    INTEGER NOT NULL,   -- Unix seconds
    body         TEXT    NOT NULL,   -- text or a media marker
    outgoing     INTEGER NOT NULL,
    source       TEXT    NOT NULL,   -- live | history | local_send | recovered
    kind         TEXT    NOT NULL DEFAULT 'text',  -- text | image | video | audio | document | sticker | location | contact | reaction | other
    caption      TEXT,               -- media caption, when present
    mimetype     TEXT,               -- e.g. image/jpeg
    media_length INTEGER,            -- wire/file length in bytes
    width        INTEGER,            -- pixels, when advertised
    height       INTEGER,            -- pixels, when advertised
    PRIMARY KEY (chat, sender, id)
) WITHOUT ROWID;

CREATE INDEX messages_chat_order ON messages (chat, timestamp, id);
```

Media metadata is bounded to the fields above. Media bytes, media keys, direct
paths, URLs and hashes are **never** written to this database: policy forbids
key material at rest, so only the coarse kind, caption, mimetype and sizes are
kept. The GUI renders these as media cards; the card itself is not a download.
Image bytes are fetched only on an explicit click through the bounded,
in-memory pipeline described in [media.md](media.md).

## Identity and idempotency

Messages are keyed by `(chat, sender, id)`, not by id alone. Outgoing messages
are normalized to an empty sender, so the optimistic local insert after
`send_text` and the server echo of the same message collapse into one row
regardless of which arrives first. History-sync rows use the same
normalization, so replayed history is idempotent.

A chat row is created by its first message or by the legacy chat-list import.
`first_seen` preserves insertion order for stable paging; `last_activity`
tracks the newest message timestamp for future recency ordering.

## Source markers and coverage

Every message row records where it came from:

| `source`     | Path |
| ---          | ---  |
| `live`       | `InboundDurabilityHook` (ACK-gated) and `on_message` for decrypted live traffic |
| `history`    | `Event::HistorySync` conversations, committed one transaction per conversation |
| `local_send` | optimistic insert after `send_text` succeeds |
| `recovered`  | `on_message` carrying a PDO `unavailable_request_id` |

`MessageIndex::coverage()` returns the row count per source. The app logs it at
startup so the claim "the index is not necessarily complete" is observable
instead of implied.

## Inbound durability (W3)

`run_session` registers `DurabilityHook` with
`BotBuilder::with_inbound_durability_hook`. For every decrypted inbound batch
the SDK calls the hook **before** it acknowledges the messages. The hook turns
each message into one `MessageRecord` with `Source::Live` and commits the whole
batch in a single `MessageIndex::record_batch` transaction via
`spawn_blocking`. It returns `Ok` only after that commit, which is what lets the
SDK ACK; on error the ACK is suppressed and the server redelivers.

Delivery is at-least-once, so the hook is idempotent: `(chat, sender, id)` is
the dedupe key, a redelivered batch inserts nothing, raises no unread count and
fires no duplicate alert. The three outcomes are:

- `record_batch` returns per-row novelty (`Vec<bool>`), so the hook emits
  `UiEvent::Incoming` only for newly inserted, non-outgoing rows.
- The `on_message` callback inserts the same rows afterwards; because the hook
  already stored them, `record_message` returns `false` and the callback does
  not re-alert. The callback remains the fallback if the hook is absent.
- Messages without indexable content (protocol/unsupported) create only the
  chat row. Media messages are indexed as a marker plus bounded metadata and
  render as a card; the card is not a download.

### What is proven locally vs. owned by the SDK

| Concern | Owner | Evidence |
| --- | --- | --- |
| Atomic batch commit | this repo | `record_batch` runs in one diesel transaction; `record_batch_*` tests |
| Replay/idempotency | this repo | duplicate/partial-overlap batch tests; `(chat, sender, id)` dedupe |
| Unusable row isolation | this repo | a bad row reports `false` and does not drop valid siblings |
| ACK only after commit | SDK | hook returns `Ok` only after `record_batch`; `Err` withholds the ACK |
| Backend compatibility probe | SDK | `Bot::builder().build()` rejects unsupported stores; startup logs `session built; inbound durability hook active` only after it passes |
| Admission limits (4 MiB / 400 reservations) | SDK | not observable here; documented by the SDK hook contract |
| Reconnect/redelivery | SDK | at-least-once; absorbed by idempotent insert |

**Disabling W3:** remove the `.with_inbound_durability_hook(...)` call in
`run_session`. The event-only `on_message` path still indexes messages, but the
reliability guarantee drops back to "committed after decrypt, not before ACK".
`record_batch` failure never drops committed rows: it returns `Err`, the ACK is
withheld, and the server redelivers, which the idempotent insert absorbs.

## Unread tracking

`chats.unread` counts inbound `live` rows that the user has not opened yet.
`insert_message` increments it only for a newly inserted `live`, non-outgoing
row, so duplicates, history replay, `recovered` rows and local sends never
raise the badge. `MessageIndex::mark_read` clears it when the GUI selects the
chat. The GUI renders a dot and a bold label for chats with `unread > 0`. The
sidebar is rebuilt from the index whenever a chat, message or label changes,
and once a second as a fallback, so a dropped UI event cannot leave a stale
flag or strand a chat. New inbound live messages also trigger a best-effort
`notify-send` desktop notification (debounced to one per chat per 3 seconds)
unless that chat is already selected.

## Ordering and paging

The sidebar is ordered by `last_activity` descending (most recent message
first), with `first_seen` and `jid` as stable tiebreakers. A new message bumps
its chat's `last_activity`, so it moves to the top on the next rebuild. The
`status@broadcast` feed is excluded: it is a status stream, not a conversation,
and would otherwise dominate the top. The GUI rebuilds the whole bounded list
(pages of 100, capped at 2000 chats) when the projection changes and once a
second as a fallback. A chat view loads the newest `HISTORY_PAGE` (200) messages
and returns them oldest-first for display; older rows stay in the index. There
is no "load older" control yet.

## Deletion and restricted content

Deletion is applied from the SDK, not only from a manual primitive:

- `ProtocolMessage::Revoke` in an inbound batch deletes the original row by
  `(chat, id)` inside the same transaction as the rest of the batch, before the
  ACK. The live `on_message` path repeats it idempotently.
- `DeleteMessageForMeUpdate` deletes one row; `ClearChatUpdate` drops a chat's
  messages but keeps the chat row; `DeleteChatUpdate` drops the chat and its
  messages. Each refresh the GUI through a `UiEvent`.
- History-sync protocol revokes are applied the same way. Revoke *stubs* with no
  protocol message cannot be mapped to an original id and are not applied; this
  is a known gap.

Restricted content (view-once and disappearing) is excluded **before** the
index: the raw `wa::Message` is classified first, and `Inbound::Restricted`
stores no body. Only the chat row is kept. There is no bypass, silent archive,
preview, media or export path for it.

## Known gaps

- **Retention:** default retention is indefinite until manual deletion (W0,
  `docs/policy.md`). Automatic expiry is intentionally not implemented. Revokes
  and delete/clear events are applied (see above).
- **Private-chat filtering:** the W0 grant model is implemented as tested
  primitives in `src/application/policy.rs` (deny-by-default, separate
  read/media/send). The index is only read by the local GUI today (owner
  full-access); CLI/MCP reads, media and sends must call the policy before they
  are exposed (W5–W7), and before any export.
- **Restricted content:** excluded before the index (see above); no restricted
  body is stored, previewed, downloaded or exported.
- **Durability:** live 1:1 and group messages are ACK-gated by the W3 inbound
  durability hook and committed before acknowledgement. The hook does **not**
  see newsletter/channel traffic, PDO placeholder recoveries, or group
  notifications; those still rely on the event-only `on_message` path. A crash
  after the hook commits but before the ACK lands replays the batch, which the
  idempotent insert absorbs. History chunks are not ACK-gated by this hook.
- **Media:** text plus a bounded media marker and metadata (kind, caption,
  mimetype, byte length, image/video dimensions) are indexed. Media bytes,
  keys, direct paths, URLs and hashes are not stored. Image previews are
  metadata cards until an explicit click starts one bounded, in-memory download
  ([media.md](media.md)); there is no thumbnail auto-fetch and no preview disk
  cache. A loaded image can be exported explicitly from the viewer: the original
  bytes go to an owner-chosen absolute path (`0600`, no overwrite) and one
  hashed audit line is appended to `whatsapp-desktop-session/audit.log`. Media
  keys and URLs are never written. Images received before a restart cannot be
  re-fetched because their keys are not persisted; the card says so.
  Audio/video/document playback is not implemented.
- **Deletion/revoke:** wired to the SDK (see *Deletion and restricted content*).
  `delete_message`, `clear_messages` and `delete_chat` are the primitives;
  revokes and delete events are applied before the relevant ACK. History-sync
  revoke stubs that carry no protocol message remain unmappable.

## Migration and backup

On startup the app imports the legacy `chats.txt` and the SDK
`msg_secrets` chat list into the index (`INSERT OR IGNORE`, so it is
idempotent), then rewrites `chats.txt` from the index as a human-readable
backup. Message bodies that only ever lived in the old in-memory projection
were never durable and are not migrated.

## Rollback

Stop the app and delete `index.db`, `index.db-wal` and `index.db-shm`.
`session.db`, `chats.txt` and `chat_names.txt` are untouched, so the app falls
back to the legacy chat list. Do not delete or rewrite `session.db`; it holds
the linked-device credentials.

## Tests

`src/application/index.rs` and the `src/application/service/` modules cover
duplicate `(chat, sender, id)`, outgoing local/echo collapse, batch novelty and
replay idempotency, oldest-first and bounded history, stable chat paging,
per-source coverage, delete primitives, reopen after restart, schema-version
rejection, v2→v3 migration, media metadata round-trips, restricted-content
exclusion before metadata extraction, and bounded text. `service/media.rs` and
`ui/media.rs` cover image decode bounds, corrupt input, declared oversize,
descriptor eviction, preview projection and preview-cache eviction. The GUI
model covers the compact byte/dimension formatter and meta string.
