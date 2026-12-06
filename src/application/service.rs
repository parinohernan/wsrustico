use anyhow::{Context, Result};
use qrcode::{QrCode, types::Color};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use whatsapp_rust::prelude::*;
use whatsapp_rust::{HookResult, InboundDurabilityHook, async_trait};

use super::chat_store;
use super::index::{ChatEntry, HISTORY_PAGE, MessageIndex, MessageRecord, Source, bounded_text};
use super::labels::{ChatItem, Labels};
use super::session_owner::SessionOwner;

pub use super::index::MAX_TEXT_CHARS;

pub const QUEUE_CAPACITY: usize = 256;

pub enum UiEvent {
    Status(String),
    Qr {
        pixels: Vec<u8>,
        size: u32,
    },
    Chat(String),
    /// The chat changed; the GUI rereads it from the index. It deliberately
    /// carries no message body so the index stays the only projection.
    Message {
        chat: String,
    },
    /// A phone number resolved to a registered WhatsApp chat; the GUI selects it
    /// and enables the composer.
    OpenChat {
        chat: String,
    },
    /// A new inbound live message. Carries a bounded preview for the desktop
    /// alert; the GUI still reads the bubble from the index.
    Incoming {
        chat: String,
        preview: String,
    },
    Connected,
}

pub struct SendCommand {
    to: Jid,
    body: String,
}

pub struct SendOutcome {
    pub chat: String,
    pub result: Result<String, String>,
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

/// Reduce a user-typed phone number to the digits WhatsApp expects (country
/// code + number, no `+`, spaces or punctuation). A leading `00` international
/// prefix is dropped. Returns `None` when nothing usable remains.
fn normalize_phone(input: &str) -> Option<String> {
    let digits: String = input.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.strip_prefix("00").unwrap_or(digits.as_str());
    (!digits.is_empty()).then(|| digits.to_owned())
}

/// Resolve a typed phone number to a registered WhatsApp JID. The server is the
/// authority: an unregistered number is reported instead of being written to
/// blindly.
async fn resolve_phone(client: &Client, input: &str) -> Result<Jid, String> {
    let digits = normalize_phone(input).ok_or_else(|| "Enter a phone number".to_owned())?;
    let results = client
        .contacts()
        .is_on_whatsapp(&[Jid::pn(digits)])
        .await
        .map_err(|err| format!("Could not check that number: {err}"))?;
    let result = results
        .into_iter()
        .next()
        .ok_or_else(|| "WhatsApp returned no result for that number".to_owned())?;
    if !result.is_registered {
        return Err("That number is not on WhatsApp".to_owned());
    }
    Ok(result.jid)
}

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
    fn learn_names(&self, names: impl IntoIterator<Item = (String, String)>) -> usize {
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

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn message_event(chat: String, has_text: bool) -> UiEvent {
    if has_text {
        UiEvent::Message { chat }
    } else {
        UiEvent::Chat(chat)
    }
}

/// Turn one SDK message into the durable row plus the bounded preview used by
/// the desktop alert. Outgoing messages are normalized to an empty sender so
/// the local optimistic insert and the server self-echo collapse into one row.
fn build_record(
    chat: &str,
    outgoing: bool,
    sender: &str,
    id: &str,
    timestamp: i64,
    text: &str,
    source: Source,
) -> (MessageRecord, String) {
    let body = bounded_text(text);
    let preview = body.clone();
    let record = if outgoing {
        MessageRecord::outgoing(chat.to_owned(), id.to_owned(), timestamp, body, source)
    } else {
        MessageRecord::incoming(
            chat.to_owned(),
            if sender.is_empty() {
                chat.to_owned()
            } else {
                sender.to_owned()
            },
            id.to_owned(),
            timestamp,
            body,
            source,
        )
    };
    (record, preview)
}

/// Human-readable stand-in for history entries the prototype cannot render.
/// Text and captions keep their content; everything else becomes a bracketed
/// marker so a click on a media-only chat still shows something.
fn describe_message(message: &wa::Message) -> Option<String> {
    let base = message.get_base_message();
    if let Some(text) = message.text_content() {
        return Some(text.to_owned());
    }
    let with_caption = |marker: &str, caption: Option<&str>| match caption {
        Some(caption) if !caption.trim().is_empty() => format!("{marker} {caption}"),
        _ => marker.to_owned(),
    };
    if let Some(image) = base.image_message.as_option() {
        return Some(with_caption("[Image]", image.caption.as_deref()));
    }
    if let Some(video) = base.video_message.as_option() {
        return Some(with_caption("[Video]", video.caption.as_deref()));
    }
    if let Some(audio) = base.audio_message.as_option() {
        return Some(if audio.ptt == Some(true) {
            "[Voice message]".to_owned()
        } else {
            "[Audio]".to_owned()
        });
    }
    if base.sticker_message.as_option().is_some() {
        return Some("[Sticker]".to_owned());
    }
    if let Some(document) = base.document_message.as_option() {
        return Some(match document.file_name.as_deref() {
            Some(name) if !name.is_empty() => format!("[Document] {name}"),
            _ => "[Document]".to_owned(),
        });
    }
    if base.location_message.as_option().is_some() {
        return Some("[Location]".to_owned());
    }
    if let Some(contact) = base.contact_message.as_option() {
        return Some(match contact.display_name.as_deref() {
            Some(name) if !name.is_empty() => format!("[Contact] {name}"),
            _ => "[Contact]".to_owned(),
        });
    }
    if let Some(reaction) = base.reaction_message.as_option() {
        return Some(match reaction.text.as_deref() {
            Some(text) if !text.is_empty() => format!("[Reaction] {text}"),
            _ => "[Reaction]".to_owned(),
        });
    }
    if base.poll_creation_message.as_option().is_some() {
        return Some("[Poll]".to_owned());
    }
    None
}

fn qr_pixels(code: &str) -> Result<(Vec<u8>, u32)> {
    let qr = QrCode::new(code.as_bytes()).context("invalid pairing QR payload")?;
    let modules = qr.width();
    let size = (modules + 8) * 5;
    let mut pixels = vec![255; size * size * 3];
    for y in 0..modules {
        for x in 0..modules {
            if qr[(x, y)] == Color::Dark {
                for row in (y + 4) * 5..(y + 5) * 5 {
                    for col in (x + 4) * 5..(x + 5) * 5 {
                        let offset = (row * size + col) * 3;
                        pixels[offset..offset + 3].fill(0);
                    }
                }
            }
        }
    }
    Ok((pixels, size as u32))
}

/// Fill in names only the server knows: group subjects and channel names.
///
/// History sync and live traffic already cover whatever the phone had, so this
/// asks only for what is still missing and caches it in the names file, which
/// makes a reconnect cheap. Groups are fetched in small concurrent batches so a
/// large chat list does not become one burst of requests.
async fn enrich_names(client: Arc<Client>, chats: ChatService, tx: SyncSender<UiEvent>) {
    let known = match chats.known_jids() {
        Ok(known) => known,
        Err(err) => {
            let _ = tx.try_send(UiEvent::Status(format!("Chat list unavailable: {err}")));
            return;
        }
    };
    let mut found: Vec<(String, String)> = Vec::new();

    let channel_jids: Vec<String> = known
        .iter()
        .filter(|jid| jid.ends_with("@newsletter") && chats.needs_name(jid))
        .cloned()
        .collect();
    if !channel_jids.is_empty() {
        match client.newsletter().list_subscribed().await {
            Ok(list) => found.extend(
                list.into_iter()
                    .filter(|meta| channel_jids.contains(&meta.jid.to_string()))
                    .map(|meta| (meta.jid.to_string(), meta.name)),
            ),
            Err(err) => {
                let _ = tx.try_send(UiEvent::Status(format!("Channel names unavailable: {err}")));
            }
        }
    }

    let group_jids: Vec<String> = known
        .iter()
        .filter(|jid| jid.ends_with("@g.us") && chats.needs_name(jid))
        .cloned()
        .collect();
    let mut failures = 0usize;
    for chunk in group_jids.chunks(5) {
        let mut tasks = tokio::task::JoinSet::new();
        for jid in chunk {
            let client = client.clone();
            let jid = jid.clone();
            tasks.spawn(async move {
                let parsed: Jid = jid.parse().ok()?;
                client.groups().fetch_metadata(&parsed).await.ok()
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Some(meta)) => {
                    if let Some(subject) = meta.subject {
                        found.push((meta.id.to_string(), subject));
                    }
                }
                _ => failures += 1,
            }
        }
    }

    let resolved = chats.learn_names(found);
    if resolved > 0 {
        let _ = tx.try_send(UiEvent::Status(format!(
            "Loaded names for {resolved} chats."
        )));
    } else if failures > 0 {
        let _ = tx.try_send(UiEvent::Status(
            "Some group names could not be loaded; phone numbers are shown.".into(),
        ));
    }
}

/// Inbound UI requests handled by the session loop.
struct SessionRequests {
    commands: tokio::sync::mpsc::Receiver<SendCommand>,
    history: tokio::sync::mpsc::Receiver<String>,
    open: tokio::sync::mpsc::Receiver<String>,
}

/// Durability hook (W3): commit every decrypted inbound batch to the index
/// before the SDK acknowledges it. The SDK guarantees at-least-once delivery,
/// so this must be idempotent. `MessageIndex::record_batch` inserts with
/// `INSERT OR IGNORE` keyed by `(chat, sender, id)`, so a redelivered batch
/// inserts nothing, raises no unread count and fires no duplicate alert.
struct DurabilityHook {
    chats: ChatService,
    events: SyncSender<UiEvent>,
}

#[async_trait]
impl InboundDurabilityHook for DurabilityHook {
    async fn on_messages(&self, _client: Arc<Client>, batch: &[InboundMessage]) -> HookResult {
        let mut records = Vec::with_capacity(batch.len());
        // Aligned with `records`: the alert payload for a row that turns out to
        // be new, or `None` when it must not alert (outgoing self-echo).
        let mut alerts: Vec<Option<(String, String)>> = Vec::with_capacity(batch.len());
        let mut chats_only = Vec::new();
        for inbound in batch {
            let chat = inbound.info.source.chat.to_string();
            let outgoing = inbound.info.source.is_from_me;
            let id = inbound.info.id.to_string();
            let timestamp = inbound.info.timestamp.as_secs();
            let sender = inbound.info.source.sender.to_string();
            match describe_message(&inbound.message) {
                Some(text) => {
                    let (record, preview) = build_record(
                        &chat,
                        outgoing,
                        &sender,
                        &id,
                        timestamp,
                        &text,
                        Source::Live,
                    );
                    alerts.push((!outgoing).then_some((chat, preview)));
                    records.push(record);
                }
                None => chats_only.push((chat, timestamp)),
            }
        }
        // Diesel is blocking: keep the commit off the async receive pipeline so
        // it cannot stall the SDK's inbound processing beyond the batch itself.
        let chats = self.chats.clone();
        let committed = tokio::task::spawn_blocking(move || -> Result<Vec<bool>> {
            let flags = chats.record_batch(&records)?;
            // Non-text messages have no row to commit, but their chat still has
            // to exist. Failure here is logged, not fatal: it must not suppress
            // the ACK for messages that were durably stored.
            for (chat, timestamp) in chats_only {
                if let Err(err) = chats.record_chat(&chat, timestamp) {
                    eprintln!("inbound chat could not be indexed: {err}");
                }
            }
            Ok(flags)
        })
        .await;
        let flags = match committed {
            Ok(Ok(flags)) => flags,
            Ok(Err(err)) => {
                eprintln!("inbound batch commit failed; withholding ACK: {err}");
                return Err(format!("durably indexing inbound batch failed: {err}").into());
            }
            Err(err) => {
                eprintln!("inbound batch task failed; withholding ACK: {err}");
                return Err(format!("inbound indexing task failed: {err}").into());
            }
        };
        for (inserted, alert) in flags.into_iter().zip(alerts) {
            if inserted && let Some((chat, preview)) = alert {
                let _ = self.events.try_send(UiEvent::Incoming { chat, preview });
            }
        }
        Ok(())
    }
}

async fn run_session(
    tx: SyncSender<UiEvent>,
    stop: tokio::sync::oneshot::Receiver<()>,
    requests: SessionRequests,
    results: SyncSender<SendOutcome>,
    _owner: SessionOwner,
    chats: ChatService,
) -> Result<()> {
    let SessionRequests {
        mut commands,
        history: mut history_requests,
        open: mut open_requests,
    } = requests;
    let store = SqliteStore::open(SessionOwner::SESSION_DB)
        .await
        .context("open desktop session store")?;
    let qr_tx = tx.clone();
    let history_tx = tx.clone();
    let message_tx = tx.clone();
    let connected_tx = tx.clone();
    let names_tx = tx.clone();
    let history_chats = chats.clone();
    let message_chats = chats.clone();
    let names_chats = chats.clone();
    let (client_tx, client_rx) = tokio::sync::watch::channel(None::<std::sync::Arc<Client>>);
    let bot = Bot::builder()
        .with_backend(store)
        // W3: commit each decrypted inbound batch to the index before the SDK
        // acks it, so a crash between decrypt and callback cannot lose it.
        .with_inbound_durability_hook(DurabilityHook {
            chats: chats.clone(),
            events: tx.clone(),
        })
        .on_qr_code(move |code, _timeout| {
            let tx = qr_tx.clone();
            async move {
                let _ = tokio::task::spawn_blocking(move || match qr_pixels(&code) {
                    Ok((pixels, size)) => {
                        let _ = tx.send(UiEvent::Qr { pixels, size });
                    }
                    Err(err) => {
                        let _ = tx.send(UiEvent::Status(format!("QR rendering failed: {err}")));
                    }
                })
                .await;
            }
        })
        .on_connected(move |client| {
            let tx = connected_tx.clone();
            let client_tx = client_tx.clone();
            let names_tx = names_tx.clone();
            let names_chats = names_chats.clone();
            async move {
                client_tx.send_replace(Some(client.clone()));
                let _ = tx.try_send(UiEvent::Connected);
                tokio::task::spawn(enrich_names(client, names_chats, names_tx));
            }
        })
        .on_event_for(&[EventKind::HistorySync], move |event, _client| {
            let tx = history_tx.clone();
            let chats = history_chats.clone();
            async move {
                let Event::HistorySync(sync) = &*event else {
                    return;
                };
                let sync = sync.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let mut stream = sync.stream();
                    loop {
                        match stream.next_conversation() {
                            Ok(Some(conversation)) => {
                                let chat = conversation.id.clone();
                                if chat.is_empty() {
                                    continue;
                                }
                                // History sync carries the display name the phone
                                // had (saved contact name, group subject or channel
                                // name), so it is the cheapest name source.
                                if let Some(name) = &conversation.name {
                                    chats
                                        .learn_names(std::iter::once((chat.clone(), name.clone())));
                                }
                                let activity = conversation.last_msg_timestamp.unwrap_or(0) as i64;
                                if let Err(err) = chats.record_chat(&chat, activity) {
                                    eprintln!("history chat could not be indexed: {err}");
                                }
                                // One transaction per conversation: a partially
                                // indexed chunk never becomes visible.
                                let mut records = Vec::with_capacity(conversation.messages.len());
                                for entry in &conversation.messages {
                                    let Some(info) = entry.message.as_option() else {
                                        continue;
                                    };
                                    let Some(text) =
                                        info.message.as_option().and_then(describe_message)
                                    else {
                                        continue;
                                    };
                                    let Some(key) = info.key.as_option() else {
                                        continue;
                                    };
                                    let Some(id) = key.id.clone().filter(|id| !id.is_empty())
                                    else {
                                        continue;
                                    };
                                    let outgoing = key.from_me.unwrap_or(false);
                                    let sender = if outgoing {
                                        String::new()
                                    } else {
                                        key.participant
                                            .clone()
                                            .filter(|participant| !participant.is_empty())
                                            .or_else(|| {
                                                info.participant
                                                    .clone()
                                                    .filter(|participant| !participant.is_empty())
                                            })
                                            .unwrap_or_else(|| chat.clone())
                                    };
                                    let timestamp = info.message_timestamp.unwrap_or(0) as i64;
                                    let body = bounded_text(&text);
                                    records.push(if outgoing {
                                        MessageRecord::outgoing(
                                            chat.clone(),
                                            id,
                                            timestamp,
                                            body,
                                            Source::History,
                                        )
                                    } else {
                                        MessageRecord::incoming(
                                            chat.clone(),
                                            sender,
                                            id,
                                            timestamp,
                                            body,
                                            Source::History,
                                        )
                                    });
                                }
                                if let Err(err) = chats.record_messages(&records) {
                                    eprintln!("history sync could not be indexed: {err}");
                                    let _ = tx.try_send(UiEvent::Status(format!(
                                        "History sync could not be indexed: {err}"
                                    )));
                                }
                                // One notification per conversation: the GUI
                                // rereads the whole chat from the index instead
                                // of refreshing once per message.
                                let _ = tx.try_send(UiEvent::Chat(chat.clone()));
                                if !records.is_empty() {
                                    let _ = tx.try_send(UiEvent::Message { chat });
                                }
                            }
                            Ok(None) => break,
                            Err(err) => {
                                let _ = tx.try_send(UiEvent::Status(format!(
                                    "History sync failed: {err}"
                                )));
                                break;
                            }
                        }
                    }
                })
                .await;
            }
        })
        .on_message(move |ctx| {
            let tx = message_tx.clone();
            let chats = message_chats.clone();
            async move {
                let chat_jid = ctx.info.source.chat.clone();
                let chat = chat_jid.to_string();
                // In a direct chat the sender's self-set push name is the
                // contact's name; in a group it is only one member. Outgoing
                // messages carry our own name, so they are skipped.
                if !ctx.info.source.is_from_me
                    && matches!(chat_jid.server, Server::Pn | Server::Lid)
                    && !ctx.info.push_name.is_empty()
                {
                    chats.learn_names(std::iter::once((
                        chat.clone(),
                        ctx.info.push_name.to_string(),
                    )));
                }
                let text = describe_message(&ctx.message);
                let outgoing = ctx.info.source.is_from_me;
                let id = ctx.info.id.to_string();
                let timestamp = ctx.info.timestamp.as_secs();
                let source = if ctx.info.unavailable_request_id.is_some() {
                    Source::Recovered
                } else {
                    Source::Live
                };
                if let Some(text) = &text {
                    let (record, preview) = build_record(
                        &chat,
                        outgoing,
                        &ctx.info.source.sender.to_string(),
                        &id,
                        timestamp,
                        text,
                        source,
                    );
                    let inserted = match chats.record_message(record) {
                        Ok(inserted) => inserted,
                        Err(err) => {
                            eprintln!("live message could not be indexed: {err}");
                            let _ = tx.try_send(UiEvent::Status(format!(
                                "Message could not be indexed: {err}"
                            )));
                            false
                        }
                    };
                    if inserted && !outgoing && source == Source::Live {
                        let _ = tx.try_send(UiEvent::Incoming {
                            chat: chat.clone(),
                            preview,
                        });
                    }
                } else if let Err(err) = chats.record_chat(&chat, timestamp) {
                    eprintln!("live chat could not be indexed: {err}");
                }
                let event = message_event(chat, text.is_some());
                let _ = tx.try_send(event);
            }
        })
        .build()
        .await
        .context("build WhatsApp session")?;

    // Reaching this point proves the SDK accepted the backend as supporting the
    // pending-inbound journal required by durability hooks.
    eprintln!("session built; inbound durability hook active");
    let mut handle = bot.spawn();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut stop => { let _ = handle.shutdown().await; break; }
            outcome = &mut handle => {
                let _ = tx.try_send(UiEvent::Status(format!("Session ended: {outcome:?}")));
                break;
            }
            Some(chat) = history_requests.recv() => {
                let anchor = chat_store::latest_history_anchor(
                    Path::new(SessionOwner::SESSION_DB),
                    &chat,
                )
                .ok()
                .flatten();
                let Some(anchor) = anchor else {
                    let _ = tx.try_send(UiEvent::Status(
                        "No local message to anchor history for this chat".into(),
                    ));
                    continue;
                };
                let client = client_rx.borrow().clone();
                match (client, chat.parse::<Jid>()) {
                    (Some(client), Ok(jid)) => {
                        match client
                            .fetch_message_history(
                                &jid,
                                &anchor.id,
                                anchor.from_me,
                                anchor.timestamp_s,
                                50,
                            )
                            .await
                        {
                            Ok(_) => {
                                let _ = tx.try_send(UiEvent::Status(format!(
                                    "History requested for {chat}; waiting for the phone…"
                                )));
                            }
                            Err(err) => {
                                let _ = tx.try_send(UiEvent::Status(format!(
                                    "History request failed: {err}"
                                )));
                            }
                        }
                    }
                    (None, _) => {
                        let _ = tx.try_send(UiEvent::Status(
                            "History request skipped: session is not connected".into(),
                        ));
                    }
                    (_, Err(err)) => {
                        let _ = tx.try_send(UiEvent::Status(format!(
                            "History request skipped: {err}"
                        )));
                    }
                }
            }
            Some(phone) = open_requests.recv() => {
                let client = client_rx.borrow().clone();
                let Some(client) = client else {
                    let _ = tx.try_send(UiEvent::Status(
                        "Open chat skipped: session is not connected".into(),
                    ));
                    continue;
                };
                match resolve_phone(&client, &phone).await {
                    Ok(jid) => {
                        let chat = jid.to_string();
                        if let Err(err) = chats.record_chat(&chat, now_secs()) {
                            eprintln!("opened chat could not be indexed: {err}");
                            let _ = tx.try_send(UiEvent::Status(format!(
                                "Opened chat could not be indexed: {err}"
                            )));
                            continue;
                        }
                        let _ = tx.try_send(UiEvent::OpenChat { chat });
                    }
                    Err(err) => {
                        let _ = tx.try_send(UiEvent::Status(format!("Open chat failed: {err}")));
                    }
                }
            }
            Some(command) = commands.recv() => {
                let chat = command.to.to_string();
                let client = client_rx.borrow().clone();
                let result = tokio::select! {
                    _ = &mut stop => { let _ = handle.shutdown().await; break; }
                    outcome = &mut handle => {
                        let _ = tx.try_send(UiEvent::Status(format!("Session ended: {outcome:?}")));
                        break;
                    }
                    result = async {
                        match chats.prepare_send(&chat, &command.body) {
                            Err(err) => Err(err.to_string()),
                            Ok(_) => match client {
                                Some(client) => client.send_text(command.to, command.body.clone()).await
                                    .map(|sent| sent.message_id.to_string())
                                    .map_err(|err| err.to_string()),
                                None => Err("Session is not connected".into()),
                            },
                        }
                    } => result,
                };
                if let Ok(id) = &result
                    && let Err(err) = chats.record_local_send(&chat, &command.body, id)
                {
                    eprintln!("sent message could not be indexed: {err}");
                    let _ = tx.try_send(UiEvent::Status(format!(
                        "Sent message could not be indexed: {err}"
                    )));
                }
                // Only one send is pending; the separate one-slot result queue cannot
                // be saturated by low-priority chat or history events.
                results.try_send(SendOutcome { chat, result })
                    .map_err(|err| anyhow::anyhow!("send result could not reach UI: {err}"))?;
            }
        }
    }
    Ok(())
}

pub struct Service {
    pub events: Receiver<UiEvent>,
    pub results: Receiver<SendOutcome>,
    pub commands: tokio::sync::mpsc::Sender<SendCommand>,
    pub history_requests: tokio::sync::mpsc::Sender<String>,
    pub open_requests: tokio::sync::mpsc::Sender<String>,
    pub chats: ChatService,
    stop: tokio::sync::oneshot::Sender<()>,
    worker: std::thread::JoinHandle<Result<()>>,
}

impl Service {
    pub fn start() -> Result<Self> {
        let owner = SessionOwner::acquire()?;
        let labels = Labels::load(
            Path::new(SessionOwner::SESSION_DB),
            Path::new(SessionOwner::CHAT_NAMES),
        );
        let chats = ChatService::open(
            SessionOwner::INDEX,
            SessionOwner::CHAT_NAMES,
            SessionOwner::CHAT_LIST,
            labels,
        )?;
        let persisted = chat_store::load(Path::new(SessionOwner::CHAT_LIST));
        // History sync runs once per linked device, so older sessions only have
        // the SDK's message-secret table as a local chat-list source.
        let backfilled = chat_store::seed_from_session_db(Path::new(SessionOwner::SESSION_DB))
            .unwrap_or_default();
        chats.seed(persisted.into_iter().chain(backfilled))?;
        // Coverage is part of the W2 contract: make the per-source row counts
        // visible instead of implying the index is complete.
        if let Ok(coverage) = chats.coverage() {
            eprintln!("application index coverage: {coverage:?}");
        }
        let worker_chats = chats.clone();
        let (tx, events) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (commands, commands_rx) = tokio::sync::mpsc::channel(1);
        let (history_requests, history_rx) = tokio::sync::mpsc::channel(8);
        let (open_requests, open_rx) = tokio::sync::mpsc::channel(4);
        let (results_tx, results) = mpsc::sync_channel(1);
        let (stop, stop_rx) = tokio::sync::oneshot::channel();
        let worker = std::thread::spawn(move || -> Result<()> {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .context("create Tokio runtime")?
                .block_on(run_session(
                    tx,
                    stop_rx,
                    SessionRequests {
                        commands: commands_rx,
                        history: history_rx,
                        open: open_rx,
                    },
                    results_tx,
                    owner,
                    worker_chats,
                ))
        });
        Ok(Self {
            events,
            results,
            commands,
            history_requests,
            open_requests,
            chats,
            stop,
            worker,
        })
    }

    pub fn into_parts(
        self,
    ) -> (
        Receiver<UiEvent>,
        Receiver<SendOutcome>,
        tokio::sync::oneshot::Sender<()>,
        std::thread::JoinHandle<Result<()>>,
    ) {
        (self.events, self.results, self.stop, self.worker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn callback_projection_routes_text_and_non_text_without_sdk_or_network() {
        match message_event("synthetic-chat".into(), true) {
            UiEvent::Message { chat } => assert_eq!(chat, "synthetic-chat"),
            _ => panic!("text should route to message"),
        }
        assert!(
            matches!(message_event("synthetic-chat".into(), false), UiEvent::Chat(chat) if chat == "synthetic-chat")
        );
    }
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
    fn build_record_normalizes_sender_and_keeps_preview() {
        let (outgoing, preview) =
            build_record("chat", true, "me", "id-1", 7, "hello", Source::LocalSend);
        assert!(outgoing.outgoing);
        assert_eq!(outgoing.sender, "");
        assert_eq!(outgoing.chat, "chat");
        assert_eq!(preview, "hello");

        let (incoming, preview) = build_record("chat", false, "", "id-2", 8, "hi", Source::Live);
        assert!(!incoming.outgoing);
        assert_eq!(incoming.sender, "chat");
        assert_eq!(preview, "hi");

        let (grouped, _) = build_record(
            "g@g.us",
            false,
            "them@s.whatsapp.net",
            "id-3",
            9,
            "yo",
            Source::Live,
        );
        assert_eq!(grouped.sender, "them@s.whatsapp.net");
    }

    #[test]
    fn dropping_gui_notification_does_not_drop_service_projection() {
        let service = ChatService::default();
        let (tx, _rx) = mpsc::sync_channel(0);
        service
            .record_message(MessageRecord::incoming(
                "123@s.whatsapp.net",
                "123@s.whatsapp.net",
                "id",
                1,
                "synthetic",
                Source::Live,
            ))
            .unwrap();
        let event = message_event("123@s.whatsapp.net".into(), true);
        assert!(tx.try_send(event).is_err());
        assert_eq!(
            service.select("123@s.whatsapp.net").unwrap().unwrap()[0].body,
            "synthetic"
        );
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
    fn qr_renders_synthetic_payload() {
        let (pixels, size) = qr_pixels("synthetic-pairing-payload").unwrap();
        assert_eq!(pixels.len(), size as usize * size as usize * 3);
        assert!(pixels[..size as usize * 3 * 20].iter().all(|&p| p == 255));
        assert!(pixels.contains(&0));
    }
    #[test]
    fn phone_normalization_keeps_digits_and_drops_prefixes() {
        assert_eq!(
            normalize_phone("+54 9 11 1234-5678"),
            Some("5491112345678".to_owned())
        );
        assert_eq!(
            normalize_phone("0054 9 11 1234 5678"),
            Some("5491112345678".to_owned())
        );
        assert_eq!(normalize_phone("   "), None);
        assert_eq!(normalize_phone("00"), None);
        assert_eq!(
            normalize_phone("(011) 15-1234-5678"),
            Some("0111512345678".to_owned())
        );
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
