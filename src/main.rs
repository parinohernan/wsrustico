#![allow(clippy::print_stderr)]

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use anyhow::{Context, Result};
use qrcode::{QrCode, types::Color};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};
use whatsapp_rust::prelude::*;

const QUEUE_CAPACITY: usize = 256;
const MAX_CHATS: usize = 5_000;
const MAX_MESSAGES_PER_CHAT: usize = 100;
const MAX_TEXT_CHARS: usize = 2_048;

slint::slint! {
    import { VerticalBox, HorizontalBox, ListView, Button } from "std-widgets.slint";

    export struct ChatMessage { body: string, outgoing: bool }

    export component DesktopWindow inherits Window {
        title: "wsrustico";
        width: 740px;
        height: 640px;
        background: #111b21;
        default-font-size: 14px;
        in-out property <string> status: "Opening session…";
        in-out property <image> pairing-qr;
        in-out property <[string]> chats;
        in-out property <[ChatMessage]> messages;
        in-out property <string> selected-chat;
        in-out property <string> draft;
        in-out property <bool> send-pending;
        in-out property <bool> connected;
        callback select-chat(string);
        callback send-clicked();

        VerticalBox {
            padding: 16px;
            spacing: 12px;
            Text { text: status; color: #c9d6dc; wrap: word-wrap; }
            if pairing-qr.width > 0 : Image {
                source: pairing-qr;
                width: 280px;
                height: 280px;
                image-fit: contain;
            }
            HorizontalBox {
                spacing: 12px;
                VerticalBox {
                    width: 200px;
                    Text { text: "Chats observed this session"; color: #c9d6dc; }
                    ListView {
                        for chat in chats : Rectangle {
                            width: parent.width;
                            height: 44px;
                            background: selected-chat == chat ? #245b50 : #202c33;
                            Text {
                                text: chat;
                                color: #f1f5f7;
                                x: 8px;
                                width: parent.width - 16px;
                                height: parent.height;
                                vertical-alignment: center;
                                overflow: elide;
                            }
                            TouchArea {
                                width: parent.width;
                                height: parent.height;
                                enabled: !send-pending;
                                clicked => { select-chat(chat); }
                            }
                        }
                    }
                }
                VerticalBox {
                    Text {
                        text: selected-chat == "" ? "Select a chat" : selected-chat;
                        color: #f1f5f7;
                        overflow: elide;
                    }
                    if selected-chat == "" : Text {
                        text: "Choose a chat to see messages from this session.";
                        color: #c9d6dc;
                        wrap: word-wrap;
                    }
                    if selected-chat != "" && messages.length == 0 : Text {
                        text: "No text in this session for this chat.";
                        color: #c9d6dc;
                        wrap: word-wrap;
                    }
                    ListView {
                        for message in messages : Rectangle {
                            height: bubble.preferred-height + 16px;
                            background: #111b21;
                            Rectangle {
                                x: message.outgoing ? parent.width - self.width - 8px : 8px;
                                y: 4px;
                                width: min(parent.width - 16px, 380px);
                                height: parent.height - 8px;
                                border-radius: 8px;
                                background: message.outgoing ? #245b50 : #202c33;
                                bubble := Text {
                                    x: 8px;
                                    y: 4px;
                                    width: parent.width - 16px;
                                    text: message.body;
                                    color: #f1f5f7;
                                    wrap: word-wrap;
                                }
                            }
                        }
                    }
                    HorizontalBox {
                        spacing: 8px;
                        TextInput {
                            text <=> draft;
                            enabled: selected-chat != "" && connected && !send-pending;
                            color: #f1f5f7;
                        }
                        Button {
                            text: send-pending ? "Sending…" : "Send";
                            enabled: selected-chat != "" && connected && !send-pending;
                            clicked => { send-clicked(); }
                        }
                    }
                }
            }
        }
    }
}

enum UiEvent {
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

#[derive(Default)]
struct ChatState {
    messages: HashMap<String, VecDeque<ChatEntry>>,
    selected: String,
}

struct ChatEntry {
    body: String,
    outgoing: bool,
    id: String,
}

struct SendCommand {
    to: Jid,
    body: String,
}

struct SendOutcome {
    chat: String,
    body: String,
    result: Result<String, String>,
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

fn bounded_text(text: &str) -> String {
    let mut chars = text.chars();
    let body: String = chars.by_ref().take(MAX_TEXT_CHARS).collect();
    if chars.next().is_some() {
        format!("{body}…")
    } else {
        body
    }
}

fn message_row(entry: &ChatEntry) -> ChatMessage {
    ChatMessage {
        body: entry.body.clone().into(),
        outgoing: entry.outgoing,
    }
}

fn select_chat(
    ui: &DesktopWindow,
    state: &mut ChatState,
    rows: &VecModel<ChatMessage>,
    chat: &str,
) {
    if !state.messages.contains_key(chat) {
        return;
    }
    state.selected = chat.to_owned();
    ui.set_selected_chat(chat.into());
    rows.set_vec(
        state.messages[chat]
            .iter()
            .map(message_row)
            .collect::<Vec<_>>(),
    );
}

fn record_chat(state: &mut ChatState, chats: &VecModel<slint::SharedString>, chat: String) -> bool {
    if chat.is_empty() || state.messages.contains_key(&chat) || state.messages.len() >= MAX_CHATS {
        return false;
    }
    chats.push(chat.clone().into());
    state.messages.insert(chat, VecDeque::new());
    true
}

fn record_message(
    state: &mut ChatState,
    chats: &VecModel<slint::SharedString>,
    rows: &VecModel<ChatMessage>,
    chat: String,
    entry: ChatEntry,
) {
    record_chat(state, chats, chat.clone());
    let Some(history) = state.messages.get_mut(&chat) else {
        return;
    };
    if !entry.id.is_empty() && history.iter().any(|old| old.id == entry.id) {
        return;
    }
    if history.len() == MAX_MESSAGES_PER_CHAT {
        history.pop_front();
    }
    if state.selected == chat {
        if rows.row_count() == MAX_MESSAGES_PER_CHAT {
            rows.remove(0);
        }
        rows.push(message_row(&entry));
    }
    history.push_back(entry);
}

fn session_path() -> Result<&'static str> {
    let directory = std::path::Path::new("whatsapp-desktop-session");
    std::fs::create_dir_all(directory).context("create session directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .context("protect session directory")?;
    }
    Ok("whatsapp-desktop-session/session.db")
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

async fn run_session(
    tx: SyncSender<UiEvent>,
    stop: tokio::sync::oneshot::Receiver<()>,
    mut commands: tokio::sync::mpsc::Receiver<SendCommand>,
    results: SyncSender<SendOutcome>,
) -> Result<()> {
    let store = SqliteStore::open(session_path()?)
        .await
        .context("open desktop session store")?;
    let qr_tx = tx.clone();
    let history_tx = tx.clone();
    let message_tx = tx.clone();
    let connected_tx = tx.clone();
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
            async move {
                client_tx.send_replace(Some(client));
                let _ = tx.try_send(UiEvent::Connected);
            }
        })
        .on_event_for(&[EventKind::HistorySync], move |event, _client| {
            let tx = history_tx.clone();
            async move {
                if let Event::HistorySync(sync) = &*event {
                    let sync = sync.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let mut stream = sync.stream();
                        loop {
                            match stream.next_conversation() {
                                Ok(Some(chat)) => {
                                    if !chat.id.is_empty()
                                        && tx.send(UiEvent::Chat(chat.id)).is_err()
                                    {
                                        break;
                                    }
                                }
                                Ok(None) => break,
                                Err(err) => {
                                    let _ = tx.send(UiEvent::Status(format!(
                                        "History sync failed: {err}"
                                    )));
                                    break;
                                }
                            }
                        }
                    })
                    .await;
                }
            }
        })
        .on_message(move |ctx| {
            let tx = message_tx.clone();
            async move {
                let chat = ctx.info.source.chat.to_string();
                if let Some(text) = ctx.message.text_content() {
                    let _ = tx.try_send(UiEvent::Message {
                        chat,
                        body: bounded_text(text),
                        outgoing: ctx.info.source.is_from_me,
                        id: ctx.info.id.to_string(),
                    });
                } else {
                    let _ = tx.try_send(UiEvent::Chat(chat));
                }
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
                        match client {
                            Some(client) => client.send_text(command.to, command.body.clone()).await
                                .map(|sent| sent.message_id.to_string())
                                .map_err(|err| err.to_string()),
                            None => Err("Session is not connected".into()),
                        }
                    } => result,
                };
                // Only one send is pending; the separate one-slot result queue cannot
                // be saturated by low-priority chat or history events.
                results.try_send(SendOutcome { chat, body: command.body, result })
                    .map_err(|err| anyhow::anyhow!("send result could not reach UI: {err}"))?;
            }
        }
    }
    Ok(())
}

fn drain(
    ui: &DesktopWindow,
    rx: &Receiver<UiEvent>,
    state: &mut ChatState,
    chats: &VecModel<slint::SharedString>,
    rows: &VecModel<ChatMessage>,
) {
    for event in rx.try_iter().take(64) {
        match event {
            UiEvent::Status(status) => {
                if status.starts_with("Connected.") {
                    ui.set_pairing_qr(Image::default());
                }
                if status.starts_with("Session ended:") {
                    ui.set_connected(false);
                    if ui.get_send_pending() {
                        ui.set_send_pending(false);
                        ui.set_status(
                            "Session ended during send; outcome unknown. Draft preserved.".into(),
                        );
                        continue;
                    }
                }
                ui.set_status(status.into());
            }
            UiEvent::Qr { pixels, size } => {
                let image = Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
                    &pixels, size, size,
                ));
                ui.set_pairing_qr(image);
                ui.set_status("Scan with WhatsApp > Linked devices".into());
            }
            UiEvent::Chat(jid) => {
                if record_chat(state, chats, jid)
                    && ui.get_connected()
                    && ui.get_status().starts_with("Connected. Waiting")
                {
                    ui.set_status("Connected. Chats observed this session.".into());
                }
            }
            UiEvent::Message {
                chat,
                body,
                outgoing,
                id,
            } => {
                record_message(state, chats, rows, chat, ChatEntry { body, outgoing, id });
                if ui.get_connected() && ui.get_status().starts_with("Connected. Waiting") {
                    ui.set_status("Connected. Messages observed this session.".into());
                }
            }
            UiEvent::Connected => {
                ui.set_connected(true);
                ui.set_pairing_qr(Image::default());
                ui.set_status(
                    if chats.row_count() > 0 {
                        "Connected. Chats observed this session."
                    } else {
                        "Connected. Waiting for chats from this session…"
                    }
                    .into(),
                );
            }
        }
    }
}

fn main() -> Result<()> {
    let ui = DesktopWindow::new().context("create Slint window")?;
    let (tx, rx) = mpsc::sync_channel(QUEUE_CAPACITY);
    let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(1);
    let (results_tx, results_rx) = mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let worker = std::thread::spawn(move || -> Result<()> {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .context("create Tokio runtime")?
            .block_on(run_session(tx, stop_rx, commands_rx, results_tx))
    });
    let weak = ui.as_weak();
    let state = std::rc::Rc::new(std::cell::RefCell::new(ChatState::default()));
    let chats = std::rc::Rc::new(VecModel::default());
    let rows = std::rc::Rc::new(VecModel::default());
    ui.set_chats(ModelRc::from(chats.clone()));
    ui.set_messages(ModelRc::from(rows.clone()));
    let selected_state = state.clone();
    let selected_rows = rows.clone();
    let selected_ui = ui.as_weak();
    ui.on_select_chat(move |chat| {
        if let Some(ui) = selected_ui.upgrade() {
            select_chat(&ui, &mut selected_state.borrow_mut(), &selected_rows, &chat);
        }
    });
    let send_state = state.clone();
    let send_ui = ui.as_weak();
    ui.on_send_clicked(move || {
        if let Some(ui) = send_ui.upgrade() {
            if ui.get_send_pending() || !ui.get_connected() {
                return;
            }
            let chat = ui.get_selected_chat();
            let draft = ui.get_draft();
            match prepare_send(
                &chat,
                &draft,
                send_state.borrow().messages.contains_key(chat.as_str()),
            ) {
                Ok(command) => match commands_tx.try_send(command) {
                    Ok(()) => {
                        ui.set_send_pending(true);
                        ui.set_status("Sending text…".into());
                    }
                    Err(err) => ui.set_status(format!("Send queue unavailable: {err}").into()),
                },
                Err(err) => ui.set_status(format!("Cannot send: {err}").into()),
            }
        }
    });
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(30), move || {
        if let Some(ui) = weak.upgrade() {
            drain(&ui, &rx, &mut state.borrow_mut(), &chats, &rows);
            if let Ok(outcome) = results_rx.try_recv() {
                ui.set_send_pending(false);
                match outcome.result {
                    Ok(id) => {
                        record_message(
                            &mut state.borrow_mut(),
                            &chats,
                            &rows,
                            outcome.chat,
                            ChatEntry {
                                body: bounded_text(&outcome.body),
                                outgoing: true,
                                id,
                            },
                        );
                        ui.set_draft("".into());
                        ui.set_status("Send API succeeded; remote delivery not confirmed.".into());
                    }
                    Err(err) => {
                        ui.set_status(format!("Send failed: {err}. Draft preserved.").into())
                    }
                }
            }
        }
    });
    let ui_result = ui.run();
    drop(timer);
    let _ = stop_tx.send(());
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("desktop worker panicked"))??;
    ui_result.context("run Slint window")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_has_white_quiet_zone_and_dark_modules() {
        let (pixels, size) = qr_pixels("synthetic-pairing-payload").unwrap();
        assert_eq!(pixels.len(), size as usize * size as usize * 3);
        assert!(pixels[..size as usize * 3 * 20].iter().all(|&p| p == 255));
        assert!(pixels.contains(&0));
    }

    #[test]
    fn chats_and_messages_are_bounded_and_routed() {
        let mut state = ChatState::default();
        let chats = VecModel::default();
        let rows = VecModel::default();
        assert!(record_chat(&mut state, &chats, "chat-a".into()));
        assert!(!record_chat(&mut state, &chats, "chat-a".into()));
        state.selected = "chat-a".into();
        for i in 0..MAX_MESSAGES_PER_CHAT + 1 {
            record_message(
                &mut state,
                &chats,
                &rows,
                "chat-a".into(),
                ChatEntry {
                    body: i.to_string(),
                    outgoing: false,
                    id: i.to_string(),
                },
            );
        }
        record_message(
            &mut state,
            &chats,
            &rows,
            "chat-b".into(),
            ChatEntry {
                body: "other".into(),
                outgoing: true,
                id: "other-id".into(),
            },
        );
        assert_eq!(chats.row_count(), 2);
        assert_eq!(rows.row_count(), MAX_MESSAGES_PER_CHAT);
        assert_eq!(rows.row_data(0).unwrap().body.as_str(), "1");
        assert_eq!(state.messages["chat-b"].len(), 1);
        assert_eq!(state.messages["chat-a"].len(), MAX_MESSAGES_PER_CHAT);
    }

    #[test]
    fn text_truncates_on_character_boundaries() {
        assert_eq!(
            bounded_text(&"é".repeat(MAX_TEXT_CHARS + 1))
                .chars()
                .count(),
            MAX_TEXT_CHARS + 1
        );
        assert_eq!(bounded_text("hello"), "hello");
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
    }

    #[test]
    fn outgoing_echo_and_send_result_share_one_bubble() {
        let mut state = ChatState::default();
        let chats = VecModel::default();
        let rows = VecModel::default();
        record_chat(&mut state, &chats, "123@s.whatsapp.net".into());
        state.selected = "123@s.whatsapp.net".into();
        for _ in 0..2 {
            record_message(
                &mut state,
                &chats,
                &rows,
                "123@s.whatsapp.net".into(),
                ChatEntry {
                    body: "reply".into(),
                    outgoing: true,
                    id: "message-1".into(),
                },
            );
        }
        assert_eq!(rows.row_count(), 1);
    }
}
