use std::collections::HashSet;
use std::sync::mpsc::Receiver;

use slint::{Image, Model, Rgb8Pixel, SharedPixelBuffer, VecModel};

use wsrustico::application::service::{ChatService, UiEvent};

use super::alerts::{AlertState, notify_desktop};
use super::model::{message_row, set_chat_unread};
use super::{ChatMessage, ChatRow, DesktopWindow};

pub(crate) fn select_chat(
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

pub(crate) fn request_history(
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

pub(crate) fn show_message(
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

pub(crate) fn drain(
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
