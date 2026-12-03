use anyhow::{Context, Result};
use qrcode::{QrCode, types::Color};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use whatsapp_rust::prelude::*;

use super::chat_state::{ChatEntry, ChatState, bounded_text};
use super::chat_store;
use super::labels::{ChatItem, Labels};
use super::session_owner::SessionOwner;

pub const QUEUE_CAPACITY: usize = 256;
pub const MAX_TEXT_CHARS: usize = 2_048;

pub enum UiEvent {
    Status(String),
    Qr {
        pixels: Vec<u8>,
        size: u32,
    },
    Chat(String),
    Message {
        chat: String,
        body: String,
        outgoing: bool,
        id: String,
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

#[derive(Clone, Default)]
pub struct ChatService {
    state: Arc<Mutex<ChatState>>,
    labels: Arc<Mutex<Labels>>,
    names_path: Option<Arc<PathBuf>>,
    label_generation: Arc<AtomicU64>,
    chat_list: Option<Arc<PathBuf>>,
}

impl ChatService {
    pub fn with_paths(
        chat_list: impl Into<PathBuf>,
        names_path: impl Into<PathBuf>,
        labels: Labels,
    ) -> Self {
        Self {
            state: Arc::default(),
            labels: Arc::new(Mutex::new(labels)),
            names_path: Some(Arc::new(names_path.into())),
            label_generation: Arc::default(),
            chat_list: Some(Arc::new(chat_list.into())),
        }
    }

    fn persist(&self, chats: &[String]) {
        let Some(path) = &self.chat_list else {
            return;
        };
        if let Err(err) = chat_store::save(path, chats) {
            eprintln!("chat list could not be saved: {err}");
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

    pub fn known_jids(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("chat state poisoned")
            .chats()
            .to_vec()
    }

    pub fn needs_name(&self, jid: &str) -> bool {
        self.labels
            .lock()
            .expect("chat labels poisoned")
            .name(jid)
            .is_none()
    }

    /// Merge known chats into the projection, then write the combined list.
    pub fn seed(&self, chats: impl IntoIterator<Item = String>) {
        let mut state = self.state.lock().expect("chat state poisoned");
        for chat in chats {
            state.record_chat(chat);
        }
        let known = state.chats().to_vec();
        drop(state);
        self.persist(&known);
    }

    // SDK callbacks ingest before attempting the lossy GUI notification queue.
    fn ingest(&self, event: &UiEvent) {
        let mut state = self.state.lock().expect("chat state poisoned");
        let new_chat = match event {
            UiEvent::Chat(chat) => state.record_chat(chat.clone()),
            UiEvent::Message {
                chat,
                body,
                outgoing,
                id,
            } => {
                let new_chat = state.record_chat(chat.clone());
                state.record_message(
                    chat.clone(),
                    ChatEntry {
                        body: body.clone(),
                        outgoing: *outgoing,
                        id: id.clone(),
                    },
                );
                new_chat
            }
            _ => return,
        };
        if !new_chat {
            return;
        }
        let known = state.chats().to_vec();
        drop(state);
        self.persist(&known);
    }

    pub fn select(&self, chat: &str) -> Result<Option<Vec<ChatEntry>>> {
        let state = self.state.lock().expect("chat state poisoned");
        Ok(state
            .history(chat)
            .map(|history| history.iter().cloned().collect()))
    }

    pub fn list_chats(&self, offset: usize, limit: usize) -> Result<Vec<ChatItem>> {
        let state = self.state.lock().expect("chat state poisoned");
        let labels = self.labels.lock().expect("chat labels poisoned");
        Ok(state
            .chats()
            .iter()
            .skip(offset)
            .take(limit.min(100))
            .map(|jid| ChatItem {
                jid: jid.clone(),
                label: labels.label(jid),
            })
            .collect())
    }

    pub fn prepare_send(&self, chat: &str, body: &str) -> Result<SendCommand> {
        let state = self.state.lock().expect("chat state poisoned");
        prepare_send(chat, body, state.contains(chat))
    }
}

fn message_event(chat: String, text: Option<&str>, outgoing: bool, id: String) -> UiEvent {
    match text {
        Some(text) => UiEvent::Message {
            chat,
            body: bounded_text(text),
            outgoing,
            id,
        },
        None => UiEvent::Chat(chat),
    }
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
    let known = chats.known_jids();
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

async fn run_session(
    tx: SyncSender<UiEvent>,
    stop: tokio::sync::oneshot::Receiver<()>,
    mut commands: tokio::sync::mpsc::Receiver<SendCommand>,
    mut history_requests: tokio::sync::mpsc::Receiver<String>,
    results: SyncSender<SendOutcome>,
    _owner: SessionOwner,
    chats: ChatService,
) -> Result<()> {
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
                                chats.ingest(&UiEvent::Chat(chat.clone()));
                                let _ = tx.try_send(UiEvent::Chat(chat.clone()));
                                // History sync delivers newest-first; reverse into
                                // chronological order before projecting.
                                let mut messages: Vec<(u64, UiEvent)> = conversation
                                    .messages
                                    .iter()
                                    .filter_map(|entry| {
                                        let info = entry.message.as_option()?;
                                        let text = describe_message(info.message.as_option()?)?;
                                        let key = info.key.as_option()?;
                                        let id = key.id.clone()?;
                                        Some((
                                            info.message_timestamp.unwrap_or(0),
                                            UiEvent::Message {
                                                chat: chat.clone(),
                                                body: bounded_text(&text),
                                                outgoing: key.from_me.unwrap_or(false),
                                                id,
                                            },
                                        ))
                                    })
                                    .collect();
                                messages.sort_by_key(|(timestamp, _)| *timestamp);
                                for (_, event) in messages {
                                    chats.ingest(&event);
                                    let _ = tx.try_send(event);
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
                let event = message_event(
                    chat,
                    text.as_deref(),
                    ctx.info.source.is_from_me,
                    ctx.info.id.to_string(),
                );
                chats.ingest(&event);
                let _ = tx.try_send(event);
            }
        })
        .build()
        .await
        .context("build WhatsApp session")?;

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
                if let Ok(id) = &result {
                    chats.ingest(&UiEvent::Message { chat: chat.clone(), body: bounded_text(&command.body), outgoing: true, id: id.clone() });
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
        let chats =
            ChatService::with_paths(SessionOwner::CHAT_LIST, SessionOwner::CHAT_NAMES, labels);
        let persisted = chat_store::load(Path::new(SessionOwner::CHAT_LIST));
        // History sync runs once per linked device, so older sessions only have
        // the SDK's message-secret table as a local chat-list source.
        let backfilled = chat_store::seed_from_session_db(Path::new(SessionOwner::SESSION_DB))
            .unwrap_or_default();
        chats.seed(persisted.into_iter().chain(backfilled));
        let worker_chats = chats.clone();
        let (tx, events) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (commands, commands_rx) = tokio::sync::mpsc::channel(1);
        let (history_requests, history_rx) = tokio::sync::mpsc::channel(8);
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
                    commands_rx,
                    history_rx,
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
        match message_event("synthetic-chat".into(), Some("hello"), true, "id".into()) {
            UiEvent::Message {
                chat,
                body,
                outgoing,
                id,
            } => {
                assert_eq!(
                    (chat.as_str(), body.as_str(), outgoing, id.as_str()),
                    ("synthetic-chat", "hello", true, "id")
                );
            }
            _ => panic!("text should route to message"),
        }
        assert!(
            matches!(message_event("synthetic-chat".into(), None, false, "id".into()), UiEvent::Chat(chat) if chat == "synthetic-chat")
        );
    }
    #[test]
    fn service_owns_routing_selection_and_send_authorization() {
        let service = ChatService::default();
        let chat = "123@s.whatsapp.net";
        assert!(service.select(chat).unwrap().is_none());
        assert!(service.prepare_send(chat, "reply").is_err());
        let observed = message_event(chat.into(), Some("incoming"), false, "in-1".into());
        service.ingest(&observed);
        service.ingest(&observed);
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
        service.ingest(&UiEvent::Message {
            chat: chat.into(),
            body: "reply".into(),
            outgoing: true,
            id: "out-1".into(),
        });
        assert!(service.select(chat).unwrap().unwrap()[1].outgoing);
        service.ingest(&message_event(
            "456@s.whatsapp.net".into(),
            None,
            false,
            "non-text".into(),
        ));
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
    fn dropping_gui_notification_does_not_drop_service_projection() {
        let service = ChatService::default();
        let (tx, _rx) = mpsc::sync_channel(0);
        let event = message_event(
            "123@s.whatsapp.net".into(),
            Some("synthetic"),
            false,
            "id".into(),
        );
        service.ingest(&event);
        assert!(tx.try_send(event).is_err());
        assert_eq!(
            service.select("123@s.whatsapp.net").unwrap().unwrap()[0].body,
            "synthetic"
        );
    }
    #[test]
    fn qr_renders_synthetic_payload() {
        let (pixels, size) = qr_pixels("synthetic-pairing-payload").unwrap();
        assert_eq!(pixels.len(), size as usize * size as usize * 3);
        assert!(pixels[..size as usize * 3 * 20].iter().all(|&p| p == 255));
        assert!(pixels.contains(&0));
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
