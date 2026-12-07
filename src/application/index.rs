//! Durable application message index (W2 of the workspace plan).
//!
//! The GUI and the service read chats and messages from this SQLite index
//! instead of the old in-memory projection, so a restart no longer loses
//! message bodies. It lives next to the credential database in the protected
//! session directory (`whatsapp-desktop-session/index.db`) but is a **separate
//! file**: deleting it loses indexed history only, never the linked-device
//! credentials.
//!
//! # Identity
//!
//! Messages are keyed by `(chat, sender, id)`, not by id alone, because a
//! message id is only meaningful within its chat and author. Outgoing messages
//! are normalized to an empty sender so the optimistic local insert and the
//! server echo of the same message collapse into one row regardless of arrival
//! order.
//!
//! # Coverage and known gaps (W2)
//!
//! - Indexed sources: live traffic (`on_message`), history sync, and the local
//!   optimistic insert after a successful `send_text`. Each row carries a
//!   `source` marker (`live`, `history`, `local_send`, `recovered`) so coverage
//!   is observable instead of implied.
//! - Text and media markers are indexed, plus bounded media metadata (kind,
//!   caption, mimetype, byte length, dimensions). Media bytes and key material
//!   are never stored here.
//! - **No automatic expiry.** Default retention is indefinite until manual
//!   deletion (`docs/policy.md`). Revokes and delete/clear events are applied
//!   through `apply_batch`, `delete_message`, `clear_messages` and `delete_chat`.
//! - **No private-chat filtering here.** The GUI is owner full-access; the
//!   tested grant primitives live in `application/policy.rs` and must be
//!   enforced before CLI/MCP reads, media or sends.
//! - Restricted content (view-once/disappearing) never reaches this module: the
//!   inbound classifier drops the body before insert.
//! - Live 1:1 and group batches are ACK-gated by the W3 inbound durability hook
//!   (`service/inbound.rs`) before they reach this write. History chunks,
//!   newsletter/channel traffic, PDO recovery and group notifications are not
//!   covered by that hook.
//!
//! # Migration, backup and rollback
//!
//! Schema changes are versioned with `PRAGMA user_version` and applied in
//! order. The previous `chats.txt` is imported once per startup as a legacy
//! chat-list source; it is still rewritten as a human-readable backup but is no
//! longer authoritative. To roll back W2: stop the app and delete `index.db`,
//! `index.db-wal` and `index.db-shm`. `session.db`, `chats.txt` and
//! `chat_names.txt` are untouched, so the app falls back to the legacy chat
//! list (message bodies were never durable before W2).

use std::path::Path;

use anyhow::{Context, Result};
use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Integer, Nullable, Text};

/// Bump together with a new `migrate` step.
pub const SCHEMA_VERSION: i32 = 3;

/// Longest message body kept in the index and shown by the GUI.
pub const MAX_TEXT_CHARS: usize = 2_048;

/// How many messages a single chat view loads. Older rows stay in the index;
/// the GUI has no "load older" control yet.
pub const HISTORY_PAGE: usize = 200;

/// Where a row came from. Stored as text so coverage survives a schema change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Live,
    History,
    LocalSend,
    Recovered,
}

impl Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::History => "history",
            Self::LocalSend => "local_send",
            Self::Recovered => "recovered",
        }
    }
}

/// Coarse message category stored in the index. Only this kind and bounded
/// metadata are kept; media keys, direct paths, URLs and hashes never reach
/// the index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MessageKind {
    #[default]
    Text,
    Image,
    Video,
    Audio,
    Document,
    Sticker,
    Location,
    Contact,
    Reaction,
    Other,
}

impl MessageKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Document => "document",
            Self::Sticker => "sticker",
            Self::Location => "location",
            Self::Contact => "contact",
            Self::Reaction => "reaction",
            Self::Other => "other",
        }
    }

    /// Parse a stored value. Unknown or future values degrade to `Other`.
    pub fn from_stored(value: &str) -> Self {
        match value {
            "text" => Self::Text,
            "image" => Self::Image,
            "video" => Self::Video,
            "audio" => Self::Audio,
            "document" => Self::Document,
            "sticker" => Self::Sticker,
            "location" => Self::Location,
            "contact" => Self::Contact,
            "reaction" => Self::Reaction,
            _ => Self::Other,
        }
    }
}

/// One message ready to be committed. Callers build this from the SDK model;
/// the index owns identity normalization and storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageRecord {
    pub chat: String,
    /// Empty for outgoing messages; the index normalizes it anyway.
    pub sender: String,
    pub id: String,
    /// Unix seconds.
    pub timestamp: i64,
    pub body: String,
    pub outgoing: bool,
    pub source: Source,
    pub kind: MessageKind,
    pub caption: Option<String>,
    pub mimetype: Option<String>,
    /// Wire/file length in bytes, when the message advertises one.
    pub media_length: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

impl MessageRecord {
    pub fn incoming(
        chat: impl Into<String>,
        sender: impl Into<String>,
        id: impl Into<String>,
        timestamp: i64,
        body: impl Into<String>,
        source: Source,
    ) -> Self {
        Self {
            chat: chat.into(),
            sender: sender.into(),
            id: id.into(),
            timestamp,
            body: body.into(),
            outgoing: false,
            source,
            kind: MessageKind::Text,
            caption: None,
            mimetype: None,
            media_length: None,
            width: None,
            height: None,
        }
    }

    pub fn outgoing(
        chat: impl Into<String>,
        id: impl Into<String>,
        timestamp: i64,
        body: impl Into<String>,
        source: Source,
    ) -> Self {
        Self {
            chat: chat.into(),
            sender: String::new(),
            id: id.into(),
            timestamp,
            body: body.into(),
            outgoing: true,
            source,
            kind: MessageKind::Text,
            caption: None,
            mimetype: None,
            media_length: None,
            width: None,
            height: None,
        }
    }
}

/// A message as the GUI consumes it, in display order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatEntry {
    pub body: String,
    pub outgoing: bool,
    pub id: String,
    pub sender: String,
    pub timestamp: i64,
    pub kind: MessageKind,
    pub caption: Option<String>,
    pub mimetype: Option<String>,
    pub media_length: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// Bounded, single-line-safe display text. Control characters are preserved
/// except for the length cap; the GUI wraps the result.
pub fn bounded_text(text: &str) -> String {
    let mut chars = text.chars();
    let body: String = chars.by_ref().take(MAX_TEXT_CHARS).collect();
    if chars.next().is_some() {
        format!("{body}…")
    } else {
        body
    }
}

/// SQLite-backed application index.
pub struct MessageIndex {
    conn: SqliteConnection,
}

impl MessageIndex {
    /// Open (or create) a file-backed index and apply pending migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("create application index directory")?;
        }
        ensure_private_file(path)?;
        let url = path
            .to_str()
            .context("application index path is not valid UTF-8")?;
        let mut conn = SqliteConnection::establish(url)
            .with_context(|| format!("open application index at {}", path.display()))?;
        Self::configure(&mut conn)?;
        Self::migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// In-memory index for tests and for `ChatService::default()`.
    pub fn in_memory() -> Result<Self> {
        let mut conn =
            SqliteConnection::establish(":memory:").context("open in-memory application index")?;
        Self::configure(&mut conn)?;
        Self::migrate(&mut conn)?;
        Ok(Self { conn })
    }

    fn configure(conn: &mut SqliteConnection) -> Result<()> {
        conn.batch_execute(
            "PRAGMA busy_timeout = 5000;\
             PRAGMA foreign_keys = ON;\
             PRAGMA journal_mode = WAL;\
             PRAGMA synchronous = NORMAL;",
        )
        .context("configure application index")?;
        Ok(())
    }

    fn migrate(conn: &mut SqliteConnection) -> Result<()> {
        #[derive(QueryableByName)]
        struct VersionRow {
            #[diesel(sql_type = Integer)]
            user_version: i32,
        }

        let version = diesel::sql_query("PRAGMA user_version")
            .get_result::<VersionRow>(conn)
            .context("read application index schema version")?
            .user_version;
        anyhow::ensure!(
            version <= SCHEMA_VERSION,
            "application index schema {version} is newer than this build (supports {SCHEMA_VERSION}); upgrade wsrustico instead of downgrading the index"
        );
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        conn.transaction::<_, diesel::result::Error, _>(|conn| {
            if version < 1 {
                conn.batch_execute(V1)?;
            }
            if version < 2 {
                conn.batch_execute(V2)?;
            }
            if version < 3 {
                conn.batch_execute(V3)?;
            }
            conn.batch_execute(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
            Ok(())
        })
        .context("migrate application index schema")?;
        Ok(())
    }

    /// Insert a chat if unknown, otherwise bump its last activity. Returns
    /// whether the chat was new.
    pub fn record_chat(&mut self, jid: &str, activity: i64) -> Result<bool> {
        if jid.is_empty() {
            return Ok(false);
        }
        self.conn
            .transaction(|conn| Self::upsert_chat(conn, jid, activity))
            .context("record chat in application index")
    }

    /// Insert a chat list, preserving the first-seen order. Returns how many
    /// chats were new.
    pub fn record_chats(&mut self, jids: impl IntoIterator<Item = String>) -> Result<usize> {
        self.conn
            .transaction::<_, diesel::result::Error, _>(|conn| {
                let mut inserted = 0;
                for jid in jids {
                    if !jid.is_empty() && Self::upsert_chat(conn, &jid, 0)? {
                        inserted += 1;
                    }
                }
                Ok(inserted)
            })
            .context("import chats into application index")
    }

    /// Commit one message atomically. Returns false for a duplicate or an
    /// unusable record.
    pub fn record_message(&mut self, message: &MessageRecord) -> Result<bool> {
        self.conn
            .transaction(|conn| Self::insert_message(conn, message))
            .context("record message in application index")
    }

    /// Commit a batch in one transaction and report, per row in input order,
    /// whether that row was new.
    pub fn record_batch(&mut self, messages: &[MessageRecord]) -> Result<Vec<bool>> {
        self.apply_batch(messages, &[])
    }

    /// Commit inserts and deletes in one transaction and report, per insert in
    /// input order, whether that row was new. Inserts run before deletes so a
    /// revoke that lands in the same batch as its target still wins.
    /// All-or-nothing: a failure rolls back the whole batch, which is what the
    /// inbound durability hook needs before it lets the SDK acknowledge the
    /// messages.
    pub fn apply_batch(
        &mut self,
        messages: &[MessageRecord],
        deletes: &[(String, String)],
    ) -> Result<Vec<bool>> {
        self.conn
            .transaction::<_, diesel::result::Error, _>(|conn| {
                let mut inserted = Vec::with_capacity(messages.len());
                for message in messages {
                    inserted.push(Self::insert_message(conn, message)?);
                }
                for (chat, id) in deletes {
                    diesel::sql_query("DELETE FROM messages WHERE chat = ? AND id = ?")
                        .bind::<Text, _>(chat)
                        .bind::<Text, _>(id)
                        .execute(conn)?;
                }
                Ok(inserted)
            })
            .context("apply message batch to application index")
    }

    /// Commit a batch in one transaction. Returns how many rows were new.
    pub fn record_messages(&mut self, messages: &[MessageRecord]) -> Result<usize> {
        Ok(self
            .record_batch(messages)?
            .into_iter()
            .filter(|inserted| *inserted)
            .count())
    }

    /// Chats in stable first-seen order.
    #[cfg(test)]
    pub fn chats(&mut self, offset: usize, limit: usize) -> Result<Vec<String>> {
        Ok(self
            .chat_page(offset, limit)?
            .into_iter()
            .map(|(jid, _)| jid)
            .collect())
    }

    /// One page of chats with their unread flag, in stable first-seen order.
    pub fn chat_page(&mut self, offset: usize, limit: usize) -> Result<Vec<(String, bool)>> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            jid: String,
            #[diesel(sql_type = BigInt)]
            unread: i64,
        }

        let rows: Vec<Row> = diesel::sql_query(
            "SELECT jid, unread FROM chats \
             WHERE jid <> 'status@broadcast' \
             ORDER BY last_activity DESC, first_seen ASC, jid ASC LIMIT ? OFFSET ?",
        )
        .bind::<BigInt, _>(limit as i64)
        .bind::<BigInt, _>(offset as i64)
        .load(&mut self.conn)
        .context("read chat page from application index")?;
        Ok(rows
            .into_iter()
            .map(|row| (row.jid, row.unread > 0))
            .collect())
    }

    /// JIDs with at least one unread live message, in stable order.
    #[cfg(test)]
    pub fn unread_jids(&mut self) -> Result<Vec<String>> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            jid: String,
        }

        let rows: Vec<Row> = diesel::sql_query(
            "SELECT jid FROM chats WHERE unread > 0 ORDER BY first_seen ASC, jid ASC",
        )
        .load(&mut self.conn)
        .context("read unread chats from application index")?;
        Ok(rows.into_iter().map(|row| row.jid).collect())
    }

    /// Clear the unread counter for one chat (the user opened it).
    pub fn mark_read(&mut self, jid: &str) -> Result<()> {
        diesel::sql_query("UPDATE chats SET unread = 0 WHERE jid = ?")
            .bind::<Text, _>(jid)
            .execute(&mut self.conn)
            .context("mark chat read in application index")?;
        Ok(())
    }

    /// Unread count for one chat, or 0 when the chat is unknown.
    #[cfg(test)]
    pub fn unread_count(&mut self, jid: &str) -> Result<i64> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = BigInt)]
            unread: i64,
        }

        let row: Option<Row> = diesel::sql_query("SELECT unread FROM chats WHERE jid = ?")
            .bind::<Text, _>(jid)
            .get_result(&mut self.conn)
            .optional()
            .context("read unread count from application index")?;
        Ok(row.map(|row| row.unread).unwrap_or(0))
    }

    /// Every known chat in first-seen order. Used by name enrichment.
    pub fn all_chats(&mut self) -> Result<Vec<String>> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            jid: String,
        }

        let rows: Vec<Row> =
            diesel::sql_query("SELECT jid FROM chats ORDER BY first_seen ASC, jid ASC")
                .load(&mut self.conn)
                .context("read chats from application index")?;
        Ok(rows.into_iter().map(|row| row.jid).collect())
    }

    pub fn contains(&mut self, chat: &str) -> Result<bool> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = BigInt)]
            count: i64,
        }

        let row = diesel::sql_query("SELECT COUNT(*) AS count FROM chats WHERE jid = ?")
            .bind::<Text, _>(chat)
            .get_result::<Row>(&mut self.conn)
            .context("check chat in application index")?;
        Ok(row.count > 0)
    }

    /// The most recent `limit` messages, returned oldest-first for display.
    pub fn history(&mut self, chat: &str, limit: usize) -> Result<Vec<ChatEntry>> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            body: String,
            #[diesel(sql_type = Integer)]
            outgoing: i32,
            #[diesel(sql_type = Text)]
            id: String,
            #[diesel(sql_type = Text)]
            sender: String,
            #[diesel(sql_type = BigInt)]
            timestamp: i64,
            #[diesel(sql_type = Text)]
            kind: String,
            #[diesel(sql_type = Nullable<Text>)]
            caption: Option<String>,
            #[diesel(sql_type = Nullable<Text>)]
            mimetype: Option<String>,
            #[diesel(sql_type = Nullable<BigInt>)]
            media_length: Option<i64>,
            #[diesel(sql_type = Nullable<BigInt>)]
            width: Option<i64>,
            #[diesel(sql_type = Nullable<BigInt>)]
            height: Option<i64>,
        }

        let rows: Vec<Row> = diesel::sql_query(
            "SELECT body, outgoing, id, sender, timestamp, kind, caption, mimetype, \
                 media_length, width, height FROM (\
                 SELECT body, outgoing, id, sender, timestamp, kind, caption, mimetype, \
                     media_length, width, height FROM messages \
                 WHERE chat = ? ORDER BY timestamp DESC, id DESC LIMIT ?\
             ) ORDER BY timestamp ASC, id ASC",
        )
        .bind::<Text, _>(chat)
        .bind::<BigInt, _>(limit as i64)
        .load(&mut self.conn)
        .context("read message history from application index")?;
        Ok(rows
            .into_iter()
            .map(|row| ChatEntry {
                body: row.body,
                outgoing: row.outgoing != 0,
                id: row.id,
                sender: row.sender,
                timestamp: row.timestamp,
                kind: MessageKind::from_stored(&row.kind),
                caption: row.caption,
                mimetype: row.mimetype,
                media_length: row.media_length,
                width: row.width,
                height: row.height,
            })
            .collect())
    }

    /// Rows per source marker, for coverage reporting.
    pub fn coverage(&mut self) -> Result<Vec<(String, i64)>> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            source: String,
            #[diesel(sql_type = BigInt)]
            count: i64,
        }

        let rows: Vec<Row> = diesel::sql_query(
            "SELECT source, COUNT(*) AS count FROM messages GROUP BY source ORDER BY source",
        )
        .load(&mut self.conn)
        .context("read message coverage from application index")?;
        Ok(rows
            .into_iter()
            .map(|row| (row.source, row.count))
            .collect())
    }

    #[cfg(test)]
    pub fn message_count(&mut self) -> Result<i64> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = BigInt)]
            count: i64,
        }

        let row = diesel::sql_query("SELECT COUNT(*) AS count FROM messages")
            .get_result::<Row>(&mut self.conn)
            .context("count messages in application index")?;
        Ok(row.count)
    }

    /// Delete one message by its chat and id. Ids are unique within a chat, so
    /// a revoke that carries only the original id still matches regardless of
    /// sender normalization, device suffix or LID/PN form.
    pub fn delete_message(&mut self, chat: &str, id: &str) -> Result<bool> {
        let changed = diesel::sql_query("DELETE FROM messages WHERE chat = ? AND id = ?")
            .bind::<Text, _>(chat)
            .bind::<Text, _>(id)
            .execute(&mut self.conn)
            .context("delete message from application index")?;
        Ok(changed > 0)
    }

    /// Drop every message in a chat but keep the chat row (clear-chat).
    pub fn clear_messages(&mut self, chat: &str) -> Result<usize> {
        let changed = diesel::sql_query("DELETE FROM messages WHERE chat = ?")
            .bind::<Text, _>(chat)
            .execute(&mut self.conn)
            .context("clear messages from application index")?;
        Ok(changed)
    }

    /// Drop a chat and all its messages (delete-chat).
    pub fn delete_chat(&mut self, chat: &str) -> Result<()> {
        self.conn
            .transaction::<_, diesel::result::Error, _>(|conn| {
                diesel::sql_query("DELETE FROM messages WHERE chat = ?")
                    .bind::<Text, _>(chat)
                    .execute(conn)?;
                diesel::sql_query("DELETE FROM chats WHERE jid = ?")
                    .bind::<Text, _>(chat)
                    .execute(conn)?;
                Ok(())
            })
            .context("delete chat from application index")
    }

    fn upsert_chat(conn: &mut SqliteConnection, jid: &str, activity: i64) -> QueryResult<bool> {
        let inserted = diesel::sql_query(
            "INSERT OR IGNORE INTO chats (jid, first_seen, last_activity) \
             VALUES (?, COALESCE((SELECT MAX(first_seen) + 1 FROM chats), 1), ?)",
        )
        .bind::<Text, _>(jid)
        .bind::<BigInt, _>(activity)
        .execute(conn)?;
        if inserted == 1 {
            return Ok(true);
        }
        diesel::sql_query("UPDATE chats SET last_activity = MAX(last_activity, ?) WHERE jid = ?")
            .bind::<BigInt, _>(activity)
            .bind::<Text, _>(jid)
            .execute(conn)?;
        Ok(false)
    }

    fn insert_message(conn: &mut SqliteConnection, message: &MessageRecord) -> QueryResult<bool> {
        if message.chat.is_empty() || message.id.is_empty() {
            return Ok(false);
        }
        let sender = if message.outgoing {
            ""
        } else if message.sender.is_empty() {
            message.chat.as_str()
        } else {
            message.sender.as_str()
        };
        Self::upsert_chat(conn, &message.chat, message.timestamp)?;
        let inserted = diesel::sql_query(
            "INSERT OR IGNORE INTO messages \
             (chat, sender, id, timestamp, body, outgoing, source, kind, caption, \
              mimetype, media_length, width, height) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind::<Text, _>(&message.chat)
        .bind::<Text, _>(sender)
        .bind::<Text, _>(&message.id)
        .bind::<BigInt, _>(message.timestamp)
        .bind::<Text, _>(&message.body)
        .bind::<Integer, _>(i32::from(message.outgoing))
        .bind::<Text, _>(message.source.as_str())
        .bind::<Text, _>(message.kind.as_str())
        .bind::<Nullable<Text>, _>(message.caption.as_deref())
        .bind::<Nullable<Text>, _>(message.mimetype.as_deref())
        .bind::<Nullable<BigInt>, _>(message.media_length)
        .bind::<Nullable<BigInt>, _>(message.width)
        .bind::<Nullable<BigInt>, _>(message.height)
        .execute(conn)?
            == 1;
        if inserted {
            diesel::sql_query(
                "UPDATE chats SET last_activity = MAX(last_activity, ?) WHERE jid = ?",
            )
            .bind::<BigInt, _>(message.timestamp)
            .bind::<Text, _>(&message.chat)
            .execute(conn)?;
            // Only a fresh inbound live message is unread. History replay and
            // local sends must never raise the badge.
            if !message.outgoing && message.source == Source::Live {
                diesel::sql_query("UPDATE chats SET unread = unread + 1 WHERE jid = ?")
                    .bind::<Text, _>(&message.chat)
                    .execute(conn)?;
            }
        }
        Ok(inserted)
    }
}

const V1: &str = "\
CREATE TABLE chats (\
    jid           TEXT    NOT NULL PRIMARY KEY,\
    first_seen    INTEGER NOT NULL,\
    last_activity INTEGER NOT NULL\
) WITHOUT ROWID;\
CREATE TABLE messages (\
    chat      TEXT    NOT NULL,\
    sender    TEXT    NOT NULL,\
    id        TEXT    NOT NULL,\
    timestamp INTEGER NOT NULL,\
    body      TEXT    NOT NULL,\
    outgoing  INTEGER NOT NULL,\
    source    TEXT    NOT NULL,\
    PRIMARY KEY (chat, sender, id)\
) WITHOUT ROWID;\
CREATE INDEX messages_chat_order ON messages (chat, timestamp, id);";

/// v2 adds the per-chat unread counter. `V1` stays unchanged so a fresh
/// database and an existing v1 database migrate through the same steps.
const V2: &str = "\
ALTER TABLE chats ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;";

/// v3 adds bounded media metadata. Only kind, caption, mimetype and sizes are
/// stored; media keys, direct paths, URLs and hashes are deliberately absent.
/// Existing rows keep their data and default to `kind = 'text'`.
const V3: &str = "\
ALTER TABLE messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'text';\
ALTER TABLE messages ADD COLUMN caption TEXT;\
ALTER TABLE messages ADD COLUMN mimetype TEXT;\
ALTER TABLE messages ADD COLUMN media_length INTEGER;\
ALTER TABLE messages ADD COLUMN width INTEGER;\
ALTER TABLE messages ADD COLUMN height INTEGER;";

fn ensure_private_file(path: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        // Linux O_NOFOLLOW: refuse a replaced symlink at open time.
        #[cfg(target_os = "linux")]
        options.custom_flags(0o400000);
    }
    let file = options
        .open(path)
        .with_context(|| format!("create application index file {}", path.display()))?;
    anyhow::ensure!(
        file.metadata()
            .context("inspect application index file")?
            .is_file(),
        "application index must be a regular file"
    );
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .context("protect application index file")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "wsrustico-index-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn incoming(chat: &str, sender: &str, id: &str, ts: i64, body: &str) -> MessageRecord {
        MessageRecord::incoming(chat, sender, id, ts, body, Source::Live)
    }

    #[test]
    fn duplicate_chat_sender_id_is_idempotent() {
        let mut index = MessageIndex::in_memory().unwrap();
        let chat = "123@s.whatsapp.net";
        let first = incoming(chat, chat, "m1", 10, "hello");
        assert!(index.record_message(&first).unwrap());
        assert!(!index.record_message(&first).unwrap());
        // The same id from another sender is a different message.
        assert!(
            index
                .record_message(&incoming(chat, "999@s.whatsapp.net", "m1", 11, "other"))
                .unwrap()
        );
        assert_eq!(index.message_count().unwrap(), 2);
        assert_eq!(index.history(chat, 10).unwrap().len(), 2);
    }

    #[test]
    fn outgoing_local_insert_and_echo_collapse() {
        let mut index = MessageIndex::in_memory().unwrap();
        let chat = "123@s.whatsapp.net";
        let local = MessageRecord::outgoing(chat, "out-1", 20, "hi", Source::LocalSend);
        let echo = MessageRecord::outgoing(chat, "out-1", 21, "hi", Source::Live);
        assert!(index.record_message(&local).unwrap());
        assert!(!index.record_message(&echo).unwrap());
        assert_eq!(index.message_count().unwrap(), 1);
        assert!(index.history(chat, 10).unwrap()[0].outgoing);
    }

    #[test]
    fn history_is_oldest_first_and_bounded() {
        let mut index = MessageIndex::in_memory().unwrap();
        let chat = "g@g.us";
        for (i, ts) in [(1, 30), (2, 10), (3, 20)] {
            index
                .record_message(&incoming(
                    chat,
                    "a@g.us",
                    &i.to_string(),
                    ts,
                    &format!("m{i}"),
                ))
                .unwrap();
        }
        let history = index.history(chat, 10).unwrap();
        let bodies: Vec<&str> = history.iter().map(|e| e.body.as_str()).collect();
        assert_eq!(bodies, vec!["m2", "m3", "m1"]);
        let tail = index.history(chat, 2).unwrap();
        assert_eq!(
            tail.iter().map(|e| e.body.as_str()).collect::<Vec<_>>(),
            vec!["m3", "m1"]
        );
    }

    #[test]
    fn chats_order_by_recent_activity_and_page_stably() {
        let mut index = MessageIndex::in_memory().unwrap();
        index
            .record_chats(["a@s.whatsapp.net".to_owned(), "b@g.us".to_owned()])
            .unwrap();
        index
            .record_message(&incoming("c@lid", "c@lid", "m1", 5, "x"))
            .unwrap();
        let first = index.chats(0, 2).unwrap();
        assert_eq!(first, vec!["c@lid", "a@s.whatsapp.net"]);
        let second = index.chats(2, 2).unwrap();
        assert_eq!(second, vec!["b@g.us"]);
        // A newer message moves its chat to the front.
        index
            .record_message(&incoming("b@g.us", "b@g.us", "m2", 9, "y"))
            .unwrap();
        assert_eq!(index.chats(0, 1).unwrap(), vec!["b@g.us"]);
        // The status feed is not a chat and must never be listed.
        index
            .record_message(&incoming(
                "status@broadcast",
                "x@s.whatsapp.net",
                "s1",
                12,
                "st",
            ))
            .unwrap();
        assert_eq!(index.chats(0, 1).unwrap(), vec!["b@g.us"]);
        assert!(index.contains("b@g.us").unwrap());
        assert!(!index.contains("missing").unwrap());
    }

    #[test]
    fn coverage_reports_each_source() {
        let mut index = MessageIndex::in_memory().unwrap();
        index
            .record_message(&incoming("a", "a", "1", 1, "live"))
            .unwrap();
        index
            .record_message(&MessageRecord::incoming(
                "a",
                "a",
                "2",
                2,
                "hist",
                Source::History,
            ))
            .unwrap();
        index
            .record_message(&MessageRecord::outgoing(
                "a",
                "3",
                3,
                "out",
                Source::LocalSend,
            ))
            .unwrap();
        let coverage = index.coverage().unwrap();
        assert_eq!(
            coverage,
            vec![
                ("history".to_owned(), 1),
                ("live".to_owned(), 1),
                ("local_send".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn delete_primitives_remove_rows() {
        let mut index = MessageIndex::in_memory().unwrap();
        index
            .record_message(&incoming("a", "a", "1", 1, "one"))
            .unwrap();
        index
            .record_message(&incoming("a", "a", "2", 2, "two"))
            .unwrap();
        assert!(index.delete_message("a", "1").unwrap());
        assert!(!index.delete_message("a", "1").unwrap());
        assert_eq!(index.message_count().unwrap(), 1);
        index.delete_chat("a").unwrap();
        assert_eq!(index.message_count().unwrap(), 0);
        assert!(!index.contains("a").unwrap());
    }

    #[test]
    fn revoke_in_same_batch_wins_over_its_target_insert() {
        let mut index = MessageIndex::in_memory().unwrap();
        let insert = incoming("a", "a", "1", 1, "hello");
        // The revoke deletes id "1" after the insert in the same transaction.
        let flags = index
            .apply_batch(&[insert], &[("a".to_owned(), "1".to_owned())])
            .unwrap();
        assert_eq!(flags, vec![true]);
        assert_eq!(index.message_count().unwrap(), 0);
    }

    #[test]
    fn clear_messages_keeps_the_chat_row() {
        let mut index = MessageIndex::in_memory().unwrap();
        index
            .record_message(&incoming("a", "a", "1", 1, "one"))
            .unwrap();
        assert_eq!(index.clear_messages("a").unwrap(), 1);
        assert_eq!(index.message_count().unwrap(), 0);
        assert!(index.contains("a").unwrap());
    }

    #[test]
    fn file_index_survives_reopen() {
        let path = temp_path();
        {
            let mut index = MessageIndex::open(&path).unwrap();
            index
                .record_message(&incoming("a", "a", "1", 1, "durable"))
                .unwrap();
        }
        {
            let mut index = MessageIndex::open(&path).unwrap();
            let history = index.history("a", 10).unwrap();
            assert_eq!(history[0].body, "durable");
            assert_eq!(index.message_count().unwrap(), 1);
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn reopen_is_idempotent_and_rejects_a_newer_schema() {
        let path = temp_path();
        {
            let mut index = MessageIndex::open(&path).unwrap();
            index.record_chats(["a".to_owned()]).unwrap();
        }
        {
            let mut index = MessageIndex::open(&path).unwrap();
            assert_eq!(index.chats(0, 10).unwrap(), vec!["a"]);
        }
        {
            let mut conn = SqliteConnection::establish(path.to_str().unwrap()).unwrap();
            conn.batch_execute(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
                .unwrap();
        }
        let err = MessageIndex::open(&path).err().unwrap().to_string();
        assert!(err.contains("newer than this build"), "{err}");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn live_incoming_marks_unread_until_read() {
        let mut index = MessageIndex::in_memory().unwrap();
        index.record_chat("c", 0).unwrap();
        let live = MessageRecord::incoming("c", "them", "m1", 10, "hi", Source::Live);
        assert!(index.record_message(&live).unwrap());
        assert_eq!(index.unread_count("c").unwrap(), 1);
        // A duplicate delivery must not double count.
        assert!(!index.record_message(&live).unwrap());
        assert_eq!(index.unread_count("c").unwrap(), 1);
        // History replay is old, not unread.
        index
            .record_message(&MessageRecord::incoming(
                "c",
                "them",
                "m2",
                11,
                "old",
                Source::History,
            ))
            .unwrap();
        assert_eq!(index.unread_count("c").unwrap(), 1);
        // Our own outgoing message is not unread.
        index
            .record_message(&MessageRecord::outgoing(
                "c",
                "m3",
                12,
                "mine",
                Source::LocalSend,
            ))
            .unwrap();
        assert_eq!(index.unread_count("c").unwrap(), 1);
        assert_eq!(index.unread_jids().unwrap(), vec!["c".to_owned()]);
        index.mark_read("c").unwrap();
        assert_eq!(index.unread_count("c").unwrap(), 0);
        assert!(index.unread_jids().unwrap().is_empty());
    }

    #[test]
    fn record_batch_reports_novelty_and_is_idempotent() {
        let mut index = MessageIndex::in_memory().unwrap();
        let batch = vec![
            MessageRecord::incoming("c", "them", "m1", 10, "one", Source::Live),
            MessageRecord::incoming("c", "them", "m2", 11, "two", Source::Live),
        ];
        assert_eq!(index.record_batch(&batch).unwrap(), vec![true, true]);
        assert_eq!(index.message_count().unwrap(), 2);
        // A redelivered batch inserts nothing and must not double count unread.
        assert_eq!(index.record_batch(&batch).unwrap(), vec![false, false]);
        assert_eq!(index.message_count().unwrap(), 2);
        assert_eq!(index.unread_count("c").unwrap(), 2);
        // A partially overlapping batch reports per row.
        let mixed = vec![
            batch[1].clone(),
            MessageRecord::incoming("c", "them", "m3", 12, "three", Source::History),
        ];
        assert_eq!(index.record_batch(&mixed).unwrap(), vec![false, true]);
        assert_eq!(index.message_count().unwrap(), 3);
    }

    #[test]
    fn record_batch_skips_unusable_rows_without_dropping_valid_ones() {
        let mut index = MessageIndex::in_memory().unwrap();
        let batch = vec![
            MessageRecord::incoming("c", "them", "m1", 10, "one", Source::Live),
            // Empty id is unusable: it must report false, not abort the batch.
            MessageRecord::incoming("c", "them", "", 11, "bad", Source::Live),
            MessageRecord::incoming("c", "them", "m3", 12, "three", Source::Live),
        ];
        assert_eq!(index.record_batch(&batch).unwrap(), vec![true, false, true]);
        assert_eq!(index.message_count().unwrap(), 2);
        // The unusable row never raises the unread counter.
        assert_eq!(index.unread_count("c").unwrap(), 2);
    }

    #[test]
    fn bounded_text_caps_chars_and_marks_elision() {
        assert_eq!(bounded_text("short"), "short");
        let long = "é".repeat(MAX_TEXT_CHARS + 1);
        let bounded = bounded_text(&long);
        assert_eq!(bounded.chars().count(), MAX_TEXT_CHARS + 1);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn message_kind_round_trips_and_unknown_becomes_other() {
        for kind in [
            MessageKind::Text,
            MessageKind::Image,
            MessageKind::Video,
            MessageKind::Audio,
            MessageKind::Document,
            MessageKind::Sticker,
            MessageKind::Location,
            MessageKind::Contact,
            MessageKind::Reaction,
            MessageKind::Other,
        ] {
            assert_eq!(MessageKind::from_stored(kind.as_str()), kind);
        }
        assert_eq!(MessageKind::from_stored("future-kind"), MessageKind::Other);
        assert_eq!(MessageKind::default(), MessageKind::Text);
    }

    #[test]
    fn v2_database_migrates_to_v3_and_defaults_kind_to_text() {
        let path = temp_path();
        {
            let mut conn = SqliteConnection::establish(path.to_str().unwrap()).unwrap();
            conn.batch_execute(V1).unwrap();
            conn.batch_execute(V2).unwrap();
            conn.batch_execute("PRAGMA user_version = 2").unwrap();
            diesel::sql_query(
                "INSERT INTO chats (jid, first_seen, last_activity, unread) \
                 VALUES ('legacy', 1, 10, 0)",
            )
            .execute(&mut conn)
            .unwrap();
            diesel::sql_query(
                "INSERT INTO messages (chat, sender, id, timestamp, body, outgoing, source) \
                 VALUES ('legacy', 'legacy', 'm1', 10, 'old body', 0, 'live')",
            )
            .execute(&mut conn)
            .unwrap();
        }
        {
            let mut index = MessageIndex::open(&path).unwrap();
            let history = index.history("legacy", 10).unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].body, "old body");
            assert_eq!(history[0].kind, MessageKind::Text);
            assert_eq!(history[0].caption, None);
            assert_eq!(history[0].mimetype, None);
            assert_eq!(history[0].media_length, None);
            assert_eq!(history[0].width, None);
            assert_eq!(history[0].height, None);
        }
        {
            #[derive(QueryableByName)]
            struct VersionRow {
                #[diesel(sql_type = Integer)]
                user_version: i32,
            }
            let mut conn = SqliteConnection::establish(path.to_str().unwrap()).unwrap();
            let version = diesel::sql_query("PRAGMA user_version")
                .get_result::<VersionRow>(&mut conn)
                .unwrap();
            assert_eq!(version.user_version, SCHEMA_VERSION);
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn history_returns_media_metadata() {
        let mut index = MessageIndex::in_memory().unwrap();
        let mut record = incoming("chat", "chat", "img-1", 5, "[Image] sunset");
        record.kind = MessageKind::Image;
        record.caption = Some("sunset".to_owned());
        record.mimetype = Some("image/jpeg".to_owned());
        record.media_length = Some(251_000);
        record.width = Some(1920);
        record.height = Some(1080);
        assert!(index.record_message(&record).unwrap());
        let entry = &index.history("chat", 10).unwrap()[0];
        assert_eq!(entry.kind, MessageKind::Image);
        assert_eq!(entry.caption.as_deref(), Some("sunset"));
        assert_eq!(entry.mimetype.as_deref(), Some("image/jpeg"));
        assert_eq!(entry.media_length, Some(251_000));
        assert_eq!(entry.width, Some(1920));
        assert_eq!(entry.height, Some(1080));
    }
}
