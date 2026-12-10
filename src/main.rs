mod ui;

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};
use wsrustico::application::service::media::extension_for;
use wsrustico::application::service::{MediaRequest, Service};

use ui::alerts::AlertState;
use ui::controller::{
    MediaRequestOutcome, drain, request_history, request_media, select_chat, show_message,
};
use ui::media::{PreviewCache, PreviewState};
use ui::model::reload_chats;
use ui::{ChatMessage, ChatRow, DesktopWindow};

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
    let media_tx = service.media_requests.clone();
    let chat_service = service.chats.clone();
    let weak = ui.as_weak();
    let chats = std::rc::Rc::new(VecModel::<ChatRow>::default());
    let rows = std::rc::Rc::new(VecModel::<ChatMessage>::default());
    let previews = std::rc::Rc::new(PreviewCache::new());
    ui.set_chats(ModelRc::from(chats.clone()));
    ui.set_messages(ModelRc::from(rows.clone()));
    let selected_service = chat_service.clone();
    let selected_chats = chats.clone();
    let selected_rows = rows.clone();
    let selected_ui = ui.as_weak();
    let selected_history = history_tx.clone();
    let selected_media = media_tx.clone();
    let selected_previews = previews.clone();
    let previous_chat = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let requested = std::rc::Rc::new(std::cell::RefCell::new(HashSet::new()));
    let selected_requested = requested.clone();
    ui.on_select_chat(move |chat| {
        if let Some(ui) = selected_ui.upgrade() {
            let previous = previous_chat.borrow().clone();
            if previous != chat.as_str() && !previous.is_empty() {
                // Leaving a chat cancels its pending preview and clears the
                // spinner state so returning later starts from a clean card.
                let _ = selected_media.try_send(MediaRequest::Cancel {
                    chat: previous.clone(),
                });
                selected_previews.clear_loading_for_chat(&previous);
            }
            *previous_chat.borrow_mut() = chat.to_string();
            select_chat(
                &ui,
                &selected_service,
                &selected_chats,
                &selected_rows,
                &selected_previews,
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
    let media_ui = ui.as_weak();
    let media_service = chat_service.clone();
    let media_chats = chats.clone();
    let media_rows = rows.clone();
    let media_previews = previews.clone();
    let media_requests = media_tx.clone();
    ui.on_media_clicked(move |chat, id| {
        if let Some(ui) = media_ui.upgrade() {
            // A loaded preview opens the full-window viewer instead of
            // re-requesting bytes.
            if let Some(PreviewState::Ready(image)) = media_previews.peek(&chat, &id) {
                let mimetype = media_rows
                    .iter()
                    .find(|row| row.chat == chat && row.id == id)
                    .map(|row| row.mimetype.to_string())
                    .unwrap_or_default();
                ui.set_preview_title(media_service.label_for(&chat).into());
                ui.set_preview_chat(chat.clone());
                ui.set_preview_id(id.clone());
                ui.set_preview_mimetype(mimetype.into());
                ui.set_preview_image(image);
                ui.set_preview_open(true);
                return;
            }
            match request_media(&ui, &media_requests, &media_previews, &chat, &id) {
                MediaRequestOutcome::Queued => show_message(
                    &ui,
                    &media_service,
                    &media_chats,
                    &media_rows,
                    &media_previews,
                    chat.to_string(),
                ),
                MediaRequestOutcome::Rejected(message) => ui.set_status(message.into()),
                MediaRequestOutcome::Ignored => {}
            }
        }
    });
    let close_ui = ui.as_weak();
    ui.on_preview_close(move || {
        if let Some(ui) = close_ui.upgrade() {
            ui.set_preview_open(false);
            ui.set_save_open(false);
            ui.set_save_status("".into());
            ui.set_preview_image(Image::default());
            ui.set_preview_title("".into());
        }
    });
    let save_ui = ui.as_weak();
    ui.on_save_open_requested(move || {
        if let Some(ui) = save_ui.upgrade() {
            let path = default_save_path(
                &ui.get_preview_chat(),
                &ui.get_preview_id(),
                &ui.get_preview_mimetype(),
            );
            ui.set_save_path(path.into());
            ui.set_save_status("".into());
            ui.set_save_pending(false);
            ui.set_save_open(true);
        }
    });
    let confirm_ui = ui.as_weak();
    let confirm_media = media_tx.clone();
    ui.on_save_confirm(move || {
        if let Some(ui) = confirm_ui.upgrade() {
            if ui.get_save_pending() {
                return;
            }
            let path = ui.get_save_path().to_string();
            if path.trim().is_empty() {
                ui.set_save_status("Choose a destination first".into());
                return;
            }
            let request = MediaRequest::Save {
                chat: ui.get_preview_chat().to_string(),
                id: ui.get_preview_id().to_string(),
                path: path.clone(),
            };
            match confirm_media.try_send(request) {
                Ok(()) => {
                    ui.set_save_pending(true);
                    ui.set_save_status("Saving…".into());
                }
                Err(err) => {
                    ui.set_save_pending(false);
                    ui.set_save_status(format!("Save queue unavailable: {err}").into());
                }
            }
        }
    });
    let cancel_ui = ui.as_weak();
    ui.on_save_cancel(move || {
        if let Some(ui) = cancel_ui.upgrade() {
            ui.set_save_open(false);
            ui.set_save_status("".into());
        }
    });
    let (rx, results_rx, stop_tx, worker) = service.into_parts();
    let mut label_generation = u64::MAX;
    let mut alerts = AlertState::default();
    let mut reconcile_ticks = 0u32;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(30), move || {
        if let Some(ui) = weak.upgrade() {
            let mut dirty = drain(
                &ui,
                &rx,
                &chat_service,
                &chats,
                &rows,
                &previews,
                &mut alerts,
            );
            if let Ok(outcome) = results_rx.try_recv() {
                ui.set_send_pending(false);
                match outcome.result {
                    Ok(_) => {
                        dirty = true;
                        show_message(&ui, &chat_service, &chats, &rows, &previews, outcome.chat);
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

/// Default export destination: a per-user folder under `~/Pictures`, with a
/// filename derived only from the chat local part and message id.
fn default_save_path(chat: &str, id: &str, mimetype: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    let mut chat_part = sanitize_file_part(chat.split('@').next().unwrap_or(chat));
    chat_part.truncate(40);
    let mut id_part = sanitize_file_part(id);
    id_part.truncate(24);
    format!(
        "{home}/Pictures/wsrustico/{chat_part}-{id_part}.{}",
        extension_for(mimetype)
    )
}

fn sanitize_file_part(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "image".to_owned()
    } else {
        cleaned
    }
}
