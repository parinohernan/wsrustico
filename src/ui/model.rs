use slint::{Model, VecModel};

use wsrustico::application::index::ChatEntry;
use wsrustico::application::service::ChatService;

use super::{ChatMessage, ChatRow};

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

pub(crate) fn message_row(entry: &ChatEntry) -> ChatMessage {
    ChatMessage {
        body: entry.body.clone().into(),
        outgoing: entry.outgoing,
        sent_at: format_sent_at(entry.timestamp).into(),
    }
}

/// Update the unread badge of an already-displayed chat, if it changed.
pub(crate) fn set_chat_unread(chats: &VecModel<ChatRow>, jid: &str, unread: bool) {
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
pub(crate) fn reload_chats(service: &ChatService, chats: &VecModel<ChatRow>) {
    let next = load_chats(service);
    if !same_chats(chats, &next) {
        chats.set_vec(next);
    }
}
