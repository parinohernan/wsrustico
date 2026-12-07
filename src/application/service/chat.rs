use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use whatsapp_rust::prelude::{Jid, Server};

use crate::application::chat_store;
use crate::application::index::{
    ChatEntry, HISTORY_PAGE, MessageIndex, MessageRecord, Source, bounded_text,
};
use crate::application::labels::{ChatItem, Labels};
use crate::application::service::{MAX_TEXT_CHARS, SendCommand, now_secs};

#[derive(Clone)]
pub struct ChatService {
    index: Arc<Mutex<MessageIndex>>,
    labels: Arc<Mutex<Labels>>,
    names_path: Option<Arc<PathBuf>>,
    label_generation: Arc<AtomicU64>,
    chat_list: Option<Arc<PathBuf>>,
}

impl Default for ChatService {
    fn default() -> Self {
        Self {
            index: Arc::new(Mutex::new(
                MessageIndex::in_memory().expect("create in-memory application index"),
            )),
            labels: Arc::default(),
            names_path: None,
            label_generation: Arc::default(),
            chat_list: None,
        }
    }
}

impl ChatService {
    /// Open the durable index at `index_path`. `chat_list` is only the legacy
    /// human-readable backup written by `seed`; the index is authoritative.
    pub fn open(
        index_path: impl Into<PathBuf>,
        names_path: impl Into<PathBuf>,
        chat_list: impl Into<PathBuf>,
        labels: Labels,
    ) -> Result<Self> {
        Ok(Self {
            index: Arc::new(Mutex::new(MessageIndex::open(&index_path.into())?)),
            labels: Arc::new(Mutex::new(labels)),
            names_path: Some(Arc::new(names_path.into())),
            label_generation: Arc::default(),
            chat_list: Some(Arc::new(chat_list.into())),
        })
    }

    fn index(&self) -> std::sync::MutexGuard<'_, MessageIndex> {
        self.index.lock().expect("application index poisoned")
    }

    /// Rewrite the human-readable chat backup. The index is authoritative, so a
    /// failure here never blocks ingestion.
    fn persist(&self, chats: &[String]) {
        let Some(path) = &self.chat_list else {
            return;
        };
        if let Err(err) = chat_store::save(path, chats) {
            eprintln!("chat list backup could not be saved: {err}");
        }
    }

    /// Record display names learned from history sync, live push names or
    /// metadata, persist them once and wake the UI label refresh.
    pub(crate) fn learn_names(&self, names: impl IntoIterator<Item = (String, String)>) -> usize {
        let mut labels = self.labels.lock().expect("chat labels poisoned");
        let changed = labels.insert(names);
        if changed == 0 {
            return 0;
        }
        let save_error = self
            .names_path
            .as_ref()
            .and_then(|path| labels.save(path).err());
        if let Some(err) = save_error {
            eprintln!("chat names could not be saved: {err}");
        }
        drop(labels);
        self.label_generation.fetch_add(1, Ordering::Relaxed);
        changed
    }

    pub fn label_for(&self, jid: &str) -> String {
        self.labels.lock().expect("chat labels poisoned").label(jid)
    }

    /// Changes whenever a label may have improved, so the UI can refresh only
    /// the rows it already shows instead of polling every chat each tick.
    pub fn label_generation(&self) -> u64 {
        self.label_generation.load(Ordering::Relaxed)
    }

    pub fn known_jids(&self) -> Result<Vec<String>> {
        self.index().all_chats()
    }

    pub fn needs_name(&self, jid: &str) -> bool {
        self.labels
            .lock()
            .expect("chat labels poisoned")
            .name(jid)
            .is_none()
    }

    /// Import the legacy chat list and the SDK backfill into the index, then
    /// rewrite the backup once.
    pub fn seed(&self, chats: impl IntoIterator<Item = String>) -> Result<()> {
        let chats: Vec<String> = chats.into_iter().filter(|chat| !chat.is_empty()).collect();
        self.index().record_chats(chats)?;
        // Write the canonical order, not the raw input (which may contain
        // duplicates from the two legacy sources).
        let known = self.index().all_chats()?;
        self.persist(&known);
        Ok(())
    }

    pub fn record_chat(&self, chat: &str, activity: i64) -> Result<bool> {
        self.index().record_chat(chat, activity)
    }

    pub fn record_message(&self, message: MessageRecord) -> Result<bool> {
        self.index().record_message(&message)
    }

    /// Commit a history-sync conversation in one transaction.
    pub fn record_messages(&self, messages: &[MessageRecord]) -> Result<usize> {
        self.index().record_messages(messages)
    }

    /// Commit a whole inbound batch atomically and report per-row novelty. Used
    /// by the durability hook before the SDK acknowledges the messages.
    pub fn record_batch(&self, messages: &[MessageRecord]) -> Result<Vec<bool>> {
        self.index().record_batch(messages)
    }

    /// Commit inserts and deletes in one transaction. Used by the durability
    /// hook so a revoke in the same batch is applied atomically with its peers.
    pub fn apply_batch(
        &self,
        messages: &[MessageRecord],
        deletes: &[(String, String)],
    ) -> Result<Vec<bool>> {
        self.index().apply_batch(messages, deletes)
    }

    /// Delete one message by `(chat, id)` (revoke or delete-for-me).
    pub fn delete_message(&self, chat: &str, id: &str) -> Result<bool> {
        self.index().delete_message(chat, id)
    }

    /// Drop a chat's messages but keep the chat row (clear-chat).
    pub fn clear_messages(&self, chat: &str) -> Result<usize> {
        self.index().clear_messages(chat)
    }

    /// Drop a chat and all its messages (delete-chat).
    pub fn delete_chat(&self, chat: &str) -> Result<()> {
        self.index().delete_chat(chat)
    }

    /// Optimistic insert after `send_text` succeeds. The server echo of the same
    /// message collapses onto this row because outgoing sender is normalized.
    pub fn record_local_send(&self, chat: &str, body: &str, id: &str) -> Result<bool> {
        self.index().record_message(&MessageRecord::outgoing(
            chat,
            id,
            now_secs(),
            bounded_text(body),
            Source::LocalSend,
        ))
    }

    pub fn select(&self, chat: &str) -> Result<Option<Vec<ChatEntry>>> {
        let mut index = self.index();
        if !index.contains(chat)? {
            return Ok(None);
        }
        Ok(Some(index.history(chat, HISTORY_PAGE)?))
    }

    pub fn list_chats(&self, offset: usize, limit: usize) -> Result<Vec<ChatItem>> {
        let page = self.index().chat_page(offset, limit.min(100))?;
        let labels = self.labels.lock().expect("chat labels poisoned");
        Ok(page
            .into_iter()
            .map(|(jid, unread)| ChatItem {
                label: labels.label(&jid),
                jid,
                unread,
            })
            .collect())
    }

    /// Clear the unread badge when the user opens a chat.
    pub fn mark_read(&self, chat: &str) -> Result<()> {
        self.index().mark_read(chat)
    }

    pub fn coverage(&self) -> Result<Vec<(String, i64)>> {
        self.index().coverage()
    }

    pub fn prepare_send(&self, chat: &str, body: &str) -> Result<SendCommand> {
        let observed = self.index().contains(chat)?;
        prepare_send(chat, body, observed)
    }
}

fn prepare_send(chat: &str, body: &str, observed: bool) -> Result<SendCommand> {
    anyhow::ensure!(observed, "Select an observed chat before sending");
    let to: Jid = chat.parse().context("Invalid selected chat JID")?;
    anyhow::ensure!(
        !to.user.is_empty() && matches!(to.server, Server::Pn | Server::Lid | Server::Group),
        "Selected chat does not support text replies"
    );
    anyhow::ensure!(!body.trim().is_empty(), "Type a message before sending");
    anyhow::ensure!(
        body.chars().count() <= MAX_TEXT_CHARS,
        "Message exceeds {MAX_TEXT_CHARS} characters"
    );
    Ok(SendCommand {
        to,
        body: body.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_owns_routing_selection_and_send_authorization() {
        let service = ChatService::default();
        let chat = "123@s.whatsapp.net";
        assert!(service.select(chat).unwrap().is_none());
        assert!(service.prepare_send(chat, "reply").is_err());
        let observed = MessageRecord::incoming(chat, chat, "in-1", 1, "incoming", Source::Live);
        assert!(service.record_message(observed.clone()).unwrap());
        assert!(!service.record_message(observed).unwrap());
        assert_eq!(service.select(chat).unwrap().unwrap().len(), 1);
        assert_eq!(service.select(chat).unwrap().unwrap()[0].body, "incoming");
        assert_eq!(service.label_for(chat), "123");
        let listed: Vec<String> = service
            .list_chats(0, 100)
            .unwrap()
            .into_iter()
            .map(|item| item.jid)
            .collect();
        assert_eq!(listed, vec![chat.to_owned()]);
        assert_eq!(service.prepare_send(chat, "reply").unwrap().body, "reply");
        service.record_local_send(chat, "reply", "out-1").unwrap();
        assert!(service.select(chat).unwrap().unwrap()[1].outgoing);
        service.record_chat("456@s.whatsapp.net", 2).unwrap();
        assert!(
            service
                .select("456@s.whatsapp.net")
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert!(service.prepare_send("456@s.whatsapp.net", "reply").is_ok());
        let tail: Vec<String> = service
            .list_chats(1, 100)
            .unwrap()
            .into_iter()
            .map(|item| item.jid)
            .collect();
        assert_eq!(tail, vec!["456@s.whatsapp.net".to_owned()]);
    }

    #[test]
    fn service_index_survives_restart() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "wsrustico-service-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let index = base.with_extension("db");
        let names = base.with_extension("names");
        let chat_list = base.with_extension("chats");
        let chat = "123@s.whatsapp.net";
        {
            let service = ChatService::open(&index, &names, &chat_list, Labels::default()).unwrap();
            service
                .record_message(MessageRecord::incoming(
                    chat,
                    chat,
                    "m1",
                    1,
                    "durable",
                    Source::Live,
                ))
                .unwrap();
        }
        {
            let service = ChatService::open(&index, &names, &chat_list, Labels::default()).unwrap();
            let history = service.select(chat).unwrap().unwrap();
            assert_eq!(history[0].body, "durable");
        }
        let _ = std::fs::remove_file(&index);
        let _ = std::fs::remove_file(index.with_extension("db-wal"));
        let _ = std::fs::remove_file(index.with_extension("db-shm"));
        let _ = std::fs::remove_file(&names);
        let _ = std::fs::remove_file(&chat_list);
    }

    #[test]
    fn send_requires_observed_supported_jid_and_bounded_nonblank_draft() {
        assert!(prepare_send("123@s.whatsapp.net", "reply", true).is_ok());
        assert!(prepare_send("123@g.us", "reply", true).is_ok());
        assert!(prepare_send("123@s.whatsapp.net", "reply", false).is_err());
        assert!(prepare_send("invalid", "reply", true).is_err());
        assert!(prepare_send("status@broadcast", "reply", true).is_err());
        assert!(prepare_send("123@s.whatsapp.net", "  ", true).is_err());
        assert!(prepare_send("123@s.whatsapp.net", &"x".repeat(MAX_TEXT_CHARS + 1), true).is_err());
        assert_eq!(
            bounded_text(&"é".repeat(MAX_TEXT_CHARS + 1))
                .chars()
                .count(),
            MAX_TEXT_CHARS + 1
        );
    }
}
