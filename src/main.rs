#![allow(clippy::print_stderr)]

use std::collections::HashSet;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer, Timer,
    TimerMode, VecModel,
};
mod application {
    pub mod chat_store;
    pub mod index;
    pub mod labels;
    pub mod service;
    pub mod session_owner;
}
use application::index::ChatEntry;
use application::service::{ChatService, Service, UiEvent};

slint::slint! {
    import { VerticalBox, HorizontalBox, ListView, Button, LineEdit } from "std-widgets.slint";

    export struct ChatMessage { body: string, outgoing: bool, sent-at: string }
    export struct ChatRow { jid: string, label: string, unread: bool }

    export component DesktopWindow inherits Window {
        title: "wsrustico";
        width: 740px;
        height: 640px;
        background: #111b21;
        default-font-size: 14px;
        in property <image> app-icon;
        icon: app-icon;
        in-out property <string> status: "Opening session…";
        in-out property <image> pairing-qr;
        in-out property <[ChatRow]> chats;
        in-out property <[ChatMessage]> messages;
        in-out property <string> selected-chat;
        in-out property <string> selected-label;
        in-out property <string> draft;
        in-out property <bool> send-pending;
        in-out property <bool> connected;
        in-out property <string> new-chat-phone;
        callback select-chat(string);
        callback send-clicked();
        callback open-chat-clicked();

        VerticalBox {
            padding: 16px;
            spacing: 12px;
            Text {
                text: status;
                color: #c9d6dc;
                wrap: word-wrap;
            }
            if pairing-qr.width > 0 : Image {
                source: pairing-qr;
                width: 280px;
                height: 280px;
                image-fit: contain;
            }
            HorizontalBox {
                spacing: 12px;
                vertical-stretch: 1;
                VerticalBox {
                    width: 200px;
                    vertical-stretch: 1;
                    Text { text: "Chats"; color: #c9d6dc; }
                    HorizontalBox {
                        spacing: 4px;
                        LineEdit {
                            text <=> new-chat-phone;
                            placeholder-text: "Phone";
                            horizontal-stretch: 1;
                        }
                        Button {
                            text: "Open";
                            enabled: connected && new-chat-phone != "";
                            clicked => { open-chat-clicked(); }
                        }
                    }
                    ListView {
                        preferred-height: 0px;
                        vertical-scrollbar-policy: always-on;
                        mouse-drag-pan-enabled: true;
                        for chat in chats : Rectangle {
                            width: parent.width;
                            height: 44px;
                            background: selected-chat == chat.jid ? #245b50 : #202c33;
                            Text {
                                text: chat.label;
                                color: #f1f5f7;
                                x: 8px;
                                width: parent.width - (chat.unread ? 30px : 16px);
                                height: parent.height;
                                vertical-alignment: center;
                                overflow: elide;
                                font-weight: chat.unread ? 700 : 400;
                            }
                            if chat.unread : Rectangle {
                                x: parent.width - 18px;
                                y: (parent.height - 10px) / 2;
                                width: 10px;
                                height: 10px;
                                border-radius: 5px;
                                background: #25d366;
                            }
                            TouchArea {
                                width: parent.width;
                                height: parent.height;
                                enabled: !send-pending;
                                clicked => { select-chat(chat.jid); }
                            }
                        }
                    }
                }
                VerticalBox {
                    vertical-stretch: 1;
                    Text {
                        text: selected-chat == "" ? "Select a chat" : selected-label;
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
                        preferred-height: 0px;
                        for message in messages : Rectangle {
                            height: bubble.height + 8px;
                            background: #111b21;
                            bubble := Rectangle {
                                x: message.outgoing ? parent.width - self.width - 8px : 8px;
                                y: 4px;
                                width: min(parent.width - 16px, 380px);
                                height: bubble-layout.preferred-height + 8px;
                                border-radius: 8px;
                                background: message.outgoing ? #245b50 : #202c33;
                                bubble-layout := VerticalLayout {
                                    x: 8px;
                                    y: 4px;
                                    width: parent.width - 16px;
                                    spacing: 2px;
                                    Text {
                                        text: message.body;
                                        color: #f1f5f7;
                                        wrap: word-wrap;
                                    }
                                    if message.sent-at != "" : Text {
                                        text: message.sent-at;
                                        color: #8696a0;
                                        font-size: 11px;
                                        horizontal-alignment: right;
                                    }
                                }
                            }
                        }
                    }
                    HorizontalBox {
                        spacing: 8px;
                        LineEdit {
                            text <=> draft;
                            enabled: selected-chat != "" && connected && !send-pending;
                            horizontal-stretch: 1;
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

/// Window/taskbar icon embedded from the logo. Decoding is best-effort: a
/// broken asset must not stop the app from starting.
fn app_icon() -> Option<Image> {
    let decoded = image::load_from_memory(include_bytes!("../assets/icon.png")).ok()?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(Image::from_rgba8(
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), width, height),
    ))
}

/// Local send time for a bubble. Index timestamps are Unix seconds; a zero or
/// out-of-range value (unknown) yields an empty string so the bubble omits it.
fn format_sent_at(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%d/%m/%Y %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// Per-chat debounce so a burst of messages does not spawn one notification
/// each. Kept on the UI thread; the index remains the durable source of truth.
#[derive(Default)]
struct AlertState {
    last: std::collections::HashMap<String, Instant>,
}

impl AlertState {
    /// True when an alert for this chat is allowed (at most one per 3s).
    fn allow(&mut self, chat: &str) -> bool {
        let now = Instant::now();
        if self
            .last
            .get(chat)
            .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(3))
        {
            return false;
        }
        self.last.insert(chat.to_owned(), now);
        true
    }
}

/// Best-effort desktop notification. `notify-send` keeps the app free of a DBus
/// dependency; a missing binary or daemon just means no alert, never an error.
fn notify_desktop(summary: &str, body: &str) {
    let summary = summary.to_owned();
    let body = body.to_owned();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("notify-send")
            .arg("--app-name=wsrustico")
            .arg(summary)
            .arg(body)
            .status();
    });
}

fn message_row(entry: &ChatEntry) -> ChatMessage {
    ChatMessage {
        body: entry.body.clone().into(),
        outgoing: entry.outgoing,
        sent_at: format_sent_at(entry.timestamp).into(),
    }
}

fn select_chat(
    ui: &DesktopWindow,
    service: &ChatService,
    chats: &VecModel<ChatRow>,
    rows: &VecModel<ChatMessage>,
    chat: &str,
) {
    ui.set_selected_label(service.label_for(chat).into());
    match service.select(chat) {
        Ok(Some(history)) => {
            ui.set_selected_chat(chat.into());
            rows.set_vec(history.iter().map(message_row).collect::<Vec<_>>());
            if let Err(err) = service.mark_read(chat) {
                ui.set_status(format!("Could not clear unread: {err}").into());
            }
            set_chat_unread(chats, chat, false);
        }
        Ok(None) => {}
        Err(err) => ui.set_status(err.to_string().into()),
    }
}

fn request_history(
    ui: &DesktopWindow,
    service: &ChatService,
    history_tx: &tokio::sync::mpsc::Sender<String>,
    requested: &std::cell::RefCell<HashSet<String>>,
    chat: &str,
) {
    if !ui.get_connected() {
        return;
    }
    let empty = service
        .select(chat)
        .ok()
        .flatten()
        .is_some_and(|history| history.is_empty());
    if !empty || !requested.borrow_mut().insert(chat.to_owned()) {
        return;
    }
    if history_tx.try_send(chat.to_owned()).is_ok() {
        ui.set_status(format!("Requesting history for {chat}…").into());
    } else {
        requested.borrow_mut().remove(chat);
        ui.set_status("History queue is busy; try again.".into());
    }
}

/// Update the unread badge of an already-displayed chat, if it changed.
fn set_chat_unread(chats: &VecModel<ChatRow>, jid: &str, unread: bool) {
    for row in 0..chats.row_count() {
        if let Some(current) = chats.row_data(row)
            && current.jid == jid
            && current.unread != unread
        {
            chats.set_row_data(
                row,
                ChatRow {
                    jid: current.jid,
                    label: current.label,
                    unread,
                },
            );
        }
    }
}

/// Rows read per index query while rebuilding the sidebar.
const CHAT_PAGE: usize = 100;
/// Upper bound on chats materialized at once, so the rebuild stays bounded even
/// if the index grows well beyond the current account.
const MAX_CHAT_ROWS: usize = 2000;

/// Rebuild the sidebar from the index, which orders chats by recent activity.
/// Reading the whole (bounded) list instead of appending means a new message
/// moves its chat to the top and a chat can never be stranded by a lost UI
/// event.
fn load_chats(service: &ChatService) -> Vec<ChatRow> {
    let mut rows = Vec::new();
    let mut offset = 0;
    while rows.len() < MAX_CHAT_ROWS {
        let page = match service.list_chats(offset, CHAT_PAGE) {
            Ok(page) => page,
            Err(_) => break,
        };
        let len = page.len();
        rows.extend(page.into_iter().map(|item| ChatRow {
            jid: item.jid.into(),
            label: item.label.into(),
            unread: item.unread,
        }));
        if len < CHAT_PAGE {
            break;
        }
        offset += len;
    }
    rows
}

fn same_chats(current: &VecModel<ChatRow>, next: &[ChatRow]) -> bool {
    current.row_count() == next.len()
        && (0..next.len()).all(|row| {
            current.row_data(row).is_some_and(|shown| {
                shown.jid == next[row].jid
                    && shown.label == next[row].label
                    && shown.unread == next[row].unread
            })
        })
}

/// Replace the sidebar only when the projection actually changed, so the
/// periodic reconcile does not reset the list scroll on every tick.
fn reload_chats(service: &ChatService, chats: &VecModel<ChatRow>) {
    let next = load_chats(service);
    if !same_chats(chats, &next) {
        chats.set_vec(next);
    }
}

fn show_message(
    ui: &DesktopWindow,
    service: &ChatService,
    chats: &VecModel<ChatRow>,
    rows: &VecModel<ChatMessage>,
    chat: String,
) {
    if ui.get_selected_chat() == chat {
        select_chat(ui, service, chats, rows, &chat);
    }
}

fn drain(
    ui: &DesktopWindow,
    rx: &Receiver<UiEvent>,
    service: &ChatService,
    chats: &VecModel<ChatRow>,
    rows: &VecModel<ChatMessage>,
    alerts: &mut AlertState,
) -> bool {
    let mut dirty = false;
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
                let known = (0..chats.row_count())
                    .any(|row| chats.row_data(row).is_some_and(|chat| chat.jid == jid));
                dirty = true;
                if !known && ui.get_connected() && ui.get_status().starts_with("Connected. Waiting")
                {
                    ui.set_status("Connected.".into());
                }
            }
            UiEvent::Message { chat } => {
                dirty = true;
                show_message(ui, service, chats, rows, chat);
                if ui.get_connected() && ui.get_status().starts_with("Connected. Waiting") {
                    ui.set_status("Connected.".into());
                }
            }
            UiEvent::Incoming { chat, preview } => {
                dirty = true;
                let selected = ui.get_selected_chat() == chat;
                if selected {
                    if let Err(err) = service.mark_read(&chat) {
                        ui.set_status(format!("Could not clear unread: {err}").into());
                    }
                    set_chat_unread(chats, &chat, false);
                } else {
                    // Immediate badge; the reload below restores the true value
                    // and ordering from the index.
                    set_chat_unread(chats, &chat, true);
                    let label = service.label_for(&chat);
                    if alerts.allow(&chat) {
                        notify_desktop(&label, &preview);
                    }
                }
            }
            UiEvent::OpenChat { chat } => {
                dirty = true;
                let label = service.label_for(&chat);
                select_chat(ui, service, chats, rows, &chat);
                ui.set_new_chat_phone("".into());
                ui.set_status(format!("Chat opened with {label}").into());
            }
            UiEvent::Connected => {
                dirty = true;
                ui.set_connected(true);
                ui.set_pairing_qr(Image::default());
                ui.set_status(
                    if chats.row_count() > 0 {
                        "Connected."
                    } else {
                        "Connected. Waiting for chats…"
                    }
                    .into(),
                );
            }
        }
    }
    dirty
}

fn main() -> Result<()> {
    let ui = DesktopWindow::new().context("create Slint window")?;
    // Match the desktop entry so Wayland compositors (GNOME) can associate the
    // window with its icon in the dock and app switcher. The native window is
    // created lazily on show, so this still lands before it exists.
    let _ = slint::set_xdg_app_id("wsrustico");
    if let Some(icon) = app_icon() {
        ui.set_app_icon(icon);
    }
    let service = Service::start()?;
    let commands_tx = service.commands.clone();
    let history_tx = service.history_requests.clone();
    let open_tx = service.open_requests.clone();
    let chat_service = service.chats.clone();
    let weak = ui.as_weak();
    let chats = std::rc::Rc::new(VecModel::default());
    let rows = std::rc::Rc::new(VecModel::default());
    ui.set_chats(ModelRc::from(chats.clone()));
    ui.set_messages(ModelRc::from(rows.clone()));
    let selected_service = chat_service.clone();
    let selected_chats = chats.clone();
    let selected_rows = rows.clone();
    let selected_ui = ui.as_weak();
    let selected_history = history_tx.clone();
    let requested = std::rc::Rc::new(std::cell::RefCell::new(HashSet::new()));
    let selected_requested = requested.clone();
    ui.on_select_chat(move |chat| {
        if let Some(ui) = selected_ui.upgrade() {
            select_chat(
                &ui,
                &selected_service,
                &selected_chats,
                &selected_rows,
                &chat,
            );
            request_history(
                &ui,
                &selected_service,
                &selected_history,
                &selected_requested,
                &chat,
            );
        }
    });
    let send_service = chat_service.clone();
    let send_ui = ui.as_weak();
    ui.on_send_clicked(move || {
        if let Some(ui) = send_ui.upgrade() {
            if ui.get_send_pending() || !ui.get_connected() {
                return;
            }
            let chat = ui.get_selected_chat();
            let draft = ui.get_draft();
            match send_service.prepare_send(&chat, &draft) {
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
    let open_ui = ui.as_weak();
    ui.on_open_chat_clicked(move || {
        if let Some(ui) = open_ui.upgrade() {
            if !ui.get_connected() {
                ui.set_status("Connect before opening a chat".into());
                return;
            }
            match open_tx.try_send(ui.get_new_chat_phone().to_string()) {
                Ok(()) => ui.set_status("Looking up that number…".into()),
                Err(err) => ui.set_status(format!("Open-chat queue unavailable: {err}").into()),
            }
        }
    });
    let (rx, results_rx, stop_tx, worker) = service.into_parts();
    let mut label_generation = u64::MAX;
    let mut alerts = AlertState::default();
    let mut reconcile_ticks = 0u32;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(30), move || {
        if let Some(ui) = weak.upgrade() {
            let mut dirty = drain(&ui, &rx, &chat_service, &chats, &rows, &mut alerts);
            if let Ok(outcome) = results_rx.try_recv() {
                ui.set_send_pending(false);
                match outcome.result {
                    Ok(_) => {
                        dirty = true;
                        show_message(&ui, &chat_service, &chats, &rows, outcome.chat);
                        ui.set_draft("".into());
                        ui.set_status("Send API succeeded; remote delivery not confirmed.".into());
                    }
                    Err(err) => {
                        ui.set_status(format!("Send failed: {err}. Draft preserved.").into())
                    }
                }
            }
            let generation = chat_service.label_generation();
            if generation != label_generation {
                label_generation = generation;
                dirty = true;
            }
            // Rebuild the sidebar from the index when something changed, and
            // once a second as a fallback for a dropped UI event. The index is
            // authoritative for recency order, labels and unread, so a lost
            // notification cannot strand a chat or leave a stale badge.
            reconcile_ticks = reconcile_ticks.wrapping_add(1);
            if dirty || reconcile_ticks.is_multiple_of(30) {
                reload_chats(&chat_service, &chats);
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
