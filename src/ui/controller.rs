use std::collections::HashSet;
use std::sync::mpsc::Receiver;

use slint::{Image, Model, Rgb8Pixel, SharedPixelBuffer, VecModel};

use wsrustico::application::service::{ChatService, MediaRequest, UiEvent};

use super::alerts::{AlertState, notify_desktop};
use super::media::{PreviewCache, PreviewState};
use super::model::{message_row, set_chat_unread};
use super::{ChatMessage, ChatRow, DesktopWindow};

pub(crate) fn select_chat(
    ui: &DesktopWindow,
    service: &ChatService,
    chats: &VecModel<ChatRow>,
    rows: &VecModel<ChatMessage>,
    previews: &PreviewCache,
    chat: &str,
) {
    ui.set_selected_label(service.label_for(chat).into());
    match service.select(chat) {
        Ok(Some(history)) => {
            ui.set_selected_chat(chat.into());
            rows.set_vec(
                history
                    .iter()
                    .map(|entry| message_row(entry, chat, previews))
                    .collect::<Vec<_>>(),
            );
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
    previews: &PreviewCache,
    chat: String,
) {
    if ui.get_selected_chat() == chat {
        select_chat(ui, service, chats, rows, previews, &chat);
    }
}

/// What the caller should do after an image click.
pub(crate) enum MediaRequestOutcome {
    /// State changed to `Loading`; the visible rows must be rebuilt.
    Queued,
    /// The request was refused; show this message.
    Rejected(String),
    /// Already loading/ready, or a non-retryable failure: nothing to do.
    Ignored,
}

/// Explicit click handler for one image card. Never fetches on list render.
pub(crate) fn request_media(
    ui: &DesktopWindow,
    media_tx: &tokio::sync::mpsc::Sender<MediaRequest>,
    previews: &PreviewCache,
    chat: &str,
    id: &str,
) -> MediaRequestOutcome {
    if !ui.get_connected() {
        return MediaRequestOutcome::Rejected("Connect before loading media".to_owned());
    }
    match previews.peek(chat, id) {
        Some(PreviewState::Loading) | Some(PreviewState::Ready(_)) => {
            return MediaRequestOutcome::Ignored;
        }
        // Repeating a request that cannot succeed would only churn the pipeline.
        Some(PreviewState::Failed {
            retryable: false, ..
        }) => return MediaRequestOutcome::Ignored,
        _ => {}
    }
    previews.set_loading(chat, id);
    match media_tx.try_send(MediaRequest::Load {
        chat: chat.to_owned(),
        id: id.to_owned(),
    }) {
        Ok(()) => MediaRequestOutcome::Queued,
        Err(err) => {
            previews.remove(chat, id);
            MediaRequestOutcome::Rejected(format!("Media queue unavailable: {err}"))
        }
    }
}

pub(crate) fn drain(
    ui: &DesktopWindow,
    rx: &Receiver<UiEvent>,
    service: &ChatService,
    chats: &VecModel<ChatRow>,
    rows: &VecModel<ChatMessage>,
    previews: &PreviewCache,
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
                show_message(ui, service, chats, rows, previews, chat);
                if ui.get_connected() && ui.get_status().starts_with("Connected. Waiting") {
                    ui.set_status("Connected.".into());
                }
            }
            UiEvent::MediaReady {
                chat,
                id,
                width,
                height,
                rgba,
            } => {
                previews.set_ready(&chat, &id, width, height, &rgba);
                dirty = true;
                if ui.get_selected_chat() == chat {
                    show_message(ui, service, chats, rows, previews, chat);
                }
            }
            UiEvent::MediaFailed {
                chat,
                id,
                reason,
                retryable,
            } => {
                if reason == "cancelled" {
                    previews.remove(&chat, &id);
                } else {
                    if ui.get_selected_chat() == chat {
                        ui.set_status(format!("Image could not be loaded: {reason}").into());
                    }
                    previews.set_failed(&chat, &id, reason, retryable);
                }
                dirty = true;
                if ui.get_selected_chat() == chat {
                    show_message(ui, service, chats, rows, previews, chat);
                }
            }
            UiEvent::MediaSaved { path, bytes, .. } => {
                ui.set_save_pending(false);
                ui.set_save_open(false);
                ui.set_save_status("".into());
                ui.set_status(format!("Saved image to {path} ({bytes} bytes)").into());
            }
            UiEvent::MediaSaveFailed { reason, .. } => {
                ui.set_save_pending(false);
                ui.set_save_status(
                    if reason == "cancelled" {
                        "Save cancelled".to_owned()
                    } else {
                        reason
                    }
                    .into(),
                );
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
                select_chat(ui, service, chats, rows, previews, &chat);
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
