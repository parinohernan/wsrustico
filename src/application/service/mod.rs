pub mod chat;
pub mod inbound;
pub mod media;
pub mod session;

use anyhow::{Context, Result};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use whatsapp_rust::prelude::Jid;

use crate::application::chat_store;
use crate::application::labels::Labels;
use crate::application::session_owner::SessionOwner;

pub use crate::application::index::MAX_TEXT_CHARS;
pub use chat::ChatService;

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
    /// A bounded RGBA preview for one image. Produced off the UI thread only
    /// after an explicit click.
    MediaReady {
        chat: String,
        id: String,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// The requested image could not be produced. `retryable` is false when
    /// repeating the same request cannot succeed (oversize, unavailable after
    /// restart).
    MediaFailed {
        chat: String,
        id: String,
        reason: String,
        retryable: bool,
    },
    /// The explicit export finished. `path` is the owner-chosen destination and
    /// `bytes` the written size; no key or URL is included.
    MediaSaved {
        chat: String,
        id: String,
        path: String,
        bytes: u64,
    },
    /// An explicit export failed. The reason is safe to show: no URL or key.
    MediaSaveFailed {
        chat: String,
        id: String,
        reason: String,
    },
    Connected,
}

/// Image requests handled by the session loop. One network operation runs at a
/// time: a new `Load`, `Save` or matching `Cancel` aborts the previous one.
pub enum MediaRequest {
    Load {
        chat: String,
        id: String,
    },
    /// Write the original bytes to an owner-chosen absolute path. The UI has
    /// already obtained explicit consent and shown that destination.
    Save {
        chat: String,
        id: String,
        path: String,
    },
    Cancel {
        chat: String,
    },
}

pub struct SendCommand {
    pub(crate) to: Jid,
    pub(crate) body: String,
}

pub struct SendOutcome {
    pub chat: String,
    pub result: Result<String, String>,
}

pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Inbound UI requests handled by the session loop.
pub(crate) struct SessionRequests {
    pub(crate) commands: tokio::sync::mpsc::Receiver<SendCommand>,
    pub(crate) history: tokio::sync::mpsc::Receiver<String>,
    pub(crate) open: tokio::sync::mpsc::Receiver<String>,
    pub(crate) media: tokio::sync::mpsc::Receiver<MediaRequest>,
}

pub struct Service {
    pub events: Receiver<UiEvent>,
    pub results: Receiver<SendOutcome>,
    pub commands: tokio::sync::mpsc::Sender<SendCommand>,
    pub history_requests: tokio::sync::mpsc::Sender<String>,
    pub open_requests: tokio::sync::mpsc::Sender<String>,
    pub media_requests: tokio::sync::mpsc::Sender<MediaRequest>,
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
        let (media_requests, media_rx) = tokio::sync::mpsc::channel(4);
        let (results_tx, results) = mpsc::sync_channel(1);
        let (stop, stop_rx) = tokio::sync::oneshot::channel();
        let worker = std::thread::spawn(move || -> Result<()> {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .context("create Tokio runtime")?
                .block_on(session::run_session(
                    tx,
                    stop_rx,
                    SessionRequests {
                        commands: commands_rx,
                        history: history_rx,
                        open: open_rx,
                        media: media_rx,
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
            media_requests,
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
    use crate::application::index::{MessageRecord, Source};
    use crate::application::service::inbound::message_event;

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
}
