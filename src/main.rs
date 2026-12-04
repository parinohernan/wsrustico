#![allow(clippy::print_stderr)]

use std::collections::HashSet;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use anyhow::{Context, Result};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer, Timer,
    TimerMode, VecModel,
};
mod application {
    pub mod chat_state;
    pub mod chat_store;
    pub mod labels;
    pub mod service;
    pub mod session_owner;
}
use application::chat_state::ChatEntry;
use application::service::{ChatService, Service, UiEvent};

slint::slint! {
    import { VerticalBox, HorizontalBox, ListView, Button, LineEdit } from "std-widgets.slint";

    export struct ChatMessage { body: string, outgoing: bool }
    export struct ChatRow { jid: string, label: string }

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
        callback select-chat(string);
        callback send-clicked();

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
                                width: parent.width - 16px;
                                height: parent.height;
                                vertical-alignment: center;
                                overflow: elide;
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

fn message_row(entry: &ChatEntry) -> ChatMessage {
    ChatMessage {
        body: entry.body.clone().into(),
        outgoing: entry.outgoing,
    }
}

fn select_chat(
    ui: &DesktopWindow,
    service: &ChatService,
    rows: &VecModel<ChatMessage>,
    chat: &str,
) {
    ui.set_selected_label(service.label_for(chat).into());
    match service.select(chat) {
        Ok(Some(history)) => {
            ui.set_selected_chat(chat.into());
            rows.set_vec(history.iter().map(message_row).collect::<Vec<_>>());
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

fn record_chat(
    displayed: &mut HashSet<String>,
    chats: &VecModel<ChatRow>,
    jid: String,
    label: String,
) -> bool {
    if displayed.insert(jid.clone()) {
        chats.push(ChatRow {
            jid: jid.into(),
            label: label.into(),
        });
        true
    } else {
        false
    }
}

/// Rewrite the rows whose label improved since the last refresh (a push name,
/// subject or channel name arrived). Cheap because it only runs when the
/// service reports a new label generation.
fn refresh_labels(ui: &DesktopWindow, service: &ChatService, chats: &VecModel<ChatRow>) {
    for row in 0..chats.row_count() {
        let Some(current) = chats.row_data(row) else {
            continue;
        };
        let label = service.label_for(&current.jid);
        if current.label.as_str() == label {
            continue;
        }
        if ui.get_selected_chat() == current.jid {
            ui.set_selected_label(label.clone().into());
        }
        chats.set_row_data(
            row,
            ChatRow {
                jid: current.jid.clone(),
                label: label.into(),
            },
        );
    }
}

fn show_message(
    ui: &DesktopWindow,
    service: &ChatService,
    displayed: &mut HashSet<String>,
    chats: &VecModel<ChatRow>,
    rows: &VecModel<ChatMessage>,
    chat: String,
) {
    let label = service.label_for(&chat);
    record_chat(displayed, chats, chat.clone(), label);
    if ui.get_selected_chat() == chat {
        select_chat(ui, service, rows, &chat);
    }
}

fn drain(
    ui: &DesktopWindow,
    rx: &Receiver<UiEvent>,
    service: &ChatService,
    displayed: &mut HashSet<String>,
    chats: &VecModel<ChatRow>,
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
                let label = service.label_for(&jid);
                if record_chat(displayed, chats, jid, label)
                    && ui.get_connected()
                    && ui.get_status().starts_with("Connected. Waiting")
                {
                    ui.set_status("Connected.".into());
                }
            }
            UiEvent::Message { chat, .. } => {
                show_message(ui, service, displayed, chats, rows, chat);
                if ui.get_connected() && ui.get_status().starts_with("Connected. Waiting") {
                    ui.set_status("Connected.".into());
                }
            }
            UiEvent::Connected => {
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
    let chat_service = service.chats.clone();
    let weak = ui.as_weak();
    let chats = std::rc::Rc::new(VecModel::default());
    let rows = std::rc::Rc::new(VecModel::default());
    ui.set_chats(ModelRc::from(chats.clone()));
    ui.set_messages(ModelRc::from(rows.clone()));
    let selected_service = chat_service.clone();
    let selected_rows = rows.clone();
    let selected_ui = ui.as_weak();
    let selected_history = history_tx.clone();
    let requested = std::rc::Rc::new(std::cell::RefCell::new(HashSet::new()));
    let selected_requested = requested.clone();
    ui.on_select_chat(move |chat| {
        if let Some(ui) = selected_ui.upgrade() {
            select_chat(&ui, &selected_service, &selected_rows, &chat);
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
    let (rx, results_rx, stop_tx, worker) = service.into_parts();
    let mut displayed = HashSet::new();
    let mut next_chat_offset = 0;
    let mut label_generation = u64::MAX;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(30), move || {
        if let Some(ui) = weak.upgrade() {
            drain(&ui, &rx, &chat_service, &mut displayed, &chats, &rows);
            // Reconcile bounded pages if the lossy UI notification queue skipped a chat.
            if let Ok(page) = chat_service.list_chats(next_chat_offset, 16) {
                next_chat_offset += page.len();
                for item in page {
                    if record_chat(&mut displayed, &chats, item.jid, item.label)
                        && ui.get_connected()
                        && ui.get_status().starts_with("Connected. Waiting")
                    {
                        ui.set_status("Connected.".into());
                    }
                }
            }
            let generation = chat_service.label_generation();
            if generation != label_generation {
                label_generation = generation;
                refresh_labels(&ui, &chat_service, &chats);
            }
            if let Ok(outcome) = results_rx.try_recv() {
                ui.set_send_pending(false);
                match outcome.result {
                    Ok(_) => {
                        show_message(
                            &ui,
                            &chat_service,
                            &mut displayed,
                            &chats,
                            &rows,
                            outcome.chat,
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
