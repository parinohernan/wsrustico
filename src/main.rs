#![allow(clippy::print_stderr)]

mod ui;

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result};
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel,
};
use wsrustico::application::service::Service;

use ui::alerts::AlertState;
use ui::controller::{drain, request_history, select_chat, show_message};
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
    let chat_service = service.chats.clone();
    let weak = ui.as_weak();
    let chats = std::rc::Rc::new(VecModel::<ChatRow>::default());
    let rows = std::rc::Rc::new(VecModel::<ChatMessage>::default());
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
