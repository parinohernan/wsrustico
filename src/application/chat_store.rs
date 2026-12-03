use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

/// Chat identifiers known to the local client, one JID per line.
///
/// The SDK has no persisted chat list: history sync is delivered once per
/// linked device, and a reconnect only carries live traffic. Keeping our own
/// file keeps the sidebar populated across restarts.
pub fn load(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|body| {
            body.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn save(path: &Path, chats: &[String]) -> Result<()> {
    let mut body = String::new();
    for chat in chats {
        if !chat.is_empty() {
            body.push_str(chat);
            body.push('\n');
        }
    }
    write_private(path, &body)
}

/// Atomically replace `path` with `body`, readable only by the current user.
///
/// The session directory holds account data, so the temporary file is created
/// with owner-only permissions before any content is written and then renamed
/// over the destination.
pub(crate) fn write_private(path: &Path, body: &str) -> Result<()> {
    let parent = path.parent().context("session file path has no parent")?;
    fs::create_dir_all(parent).context("create session file directory")?;
    let temp = path.with_extension("tmp");
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp)
            .context("open session file temporary file")?;
        use std::io::Write;
        file.write_all(body.as_bytes())
            .context("write session file")?;
        file.sync_all().ok();
    }
    fs::rename(&temp, path).context("replace session file")?;
    Ok(())
}

/// One-time bootstrap for sessions where history sync already ran and the GUI
/// never persisted what it saw.
///
/// The SDK exposes no chat enumeration, so the only local source is the
/// message-secret table it keeps for history replay. This is deliberately a
/// single read guarded by `Option`/errors: a missing table or a busy database
/// leaves the caller with an empty seed instead of failing startup.
pub fn seed_from_session_db(db_path: &Path) -> Result<Vec<String>> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    use diesel::prelude::*;

    #[derive(diesel::QueryableByName)]
    struct ChatJidRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        chat: String,
    }

    let url = db_path
        .to_str()
        .context("session database path is not valid UTF-8")?;
    let mut connection = diesel::sqlite::SqliteConnection::establish(url)
        .context("open session database for chat backfill")?;
    diesel::sql_query("PRAGMA busy_timeout = 5000")
        .execute(&mut connection)
        .context("set session database busy timeout")?;
    let rows: Vec<ChatJidRow> = diesel::sql_query(
        // `0@s.whatsapp.net` is the SDK's placeholder JID, not a real contact.
        "SELECT DISTINCT chat FROM msg_secrets \
         WHERE chat <> '' AND chat <> 'status@broadcast' AND chat <> '0@s.whatsapp.net' \
         ORDER BY chat",
    )
    .load(&mut connection)
    .context("read chat identifiers from session database")?;
    Ok(rows.into_iter().map(|row| row.chat).collect())
}

/// A message the local store already knows, used as the anchor for an
/// on-demand history request. The phone answers with the messages immediately
/// before this one, so it must be a real message id rather than a placeholder.
#[derive(Debug, PartialEq)]
pub struct HistoryAnchor {
    pub id: String,
    pub from_me: bool,
    /// Seconds, despite the protocol field being named `..._timestamp_ms`.
    pub timestamp_s: i64,
}

pub fn latest_history_anchor(db_path: &Path, chat: &str) -> Result<Option<HistoryAnchor>> {
    if !db_path.exists() {
        return Ok(None);
    }
    use diesel::prelude::*;

    #[derive(QueryableByName)]
    struct SecretRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        id: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        sender: String,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        message_ts: i64,
    }

    #[derive(QueryableByName)]
    struct IdentityRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        lid: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        pn: String,
    }

    let url = db_path
        .to_str()
        .context("session database path is not valid UTF-8")?;
    let mut connection = diesel::sqlite::SqliteConnection::establish(url)
        .context("open session database for history anchor")?;
    diesel::sql_query("PRAGMA busy_timeout = 5000")
        .execute(&mut connection)
        .context("set session database busy timeout")?;

    let identities: Vec<IdentityRow> = diesel::sql_query("SELECT lid, pn FROM device LIMIT 1")
        .load(&mut connection)
        .context("read own identities")?;
    let own_users: Vec<String> = identities
        .first()
        .map(|row| vec![jid_user(&row.lid), jid_user(&row.pn)])
        .unwrap_or_default();

    let rows: Vec<SecretRow> = diesel::sql_query(
        "SELECT msg_id AS id, sender, message_ts FROM msg_secrets \
         WHERE chat = ? ORDER BY message_ts DESC LIMIT 1",
    )
    .bind::<diesel::sql_types::Text, _>(chat)
    .load(&mut connection)
    .context("read history anchor")?;

    Ok(rows.into_iter().next().map(|row| HistoryAnchor {
        from_me: own_users.iter().any(|own| *own == jid_user(&row.sender)),
        id: row.id,
        timestamp_s: row.message_ts,
    }))
}

pub(crate) fn jid_user(jid: &str) -> String {
    jid.split('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_file() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "wsrustico-chat-store-{}-{}.txt",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn round_trips_chats_and_skips_blank_lines() {
        let path = temp_file();
        let chats = vec!["a@s.whatsapp.net".to_owned(), "b@g.us".to_owned()];
        save(&path, &chats).unwrap();
        assert_eq!(load(&path), chats);
        save(&path, &[]).unwrap();
        assert!(load(&path).is_empty());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn missing_file_loads_empty_and_missing_database_seeds_empty() {
        let path = temp_file();
        assert!(load(&path).is_empty());
        assert!(seed_from_session_db(&path).unwrap().is_empty());
    }
}
