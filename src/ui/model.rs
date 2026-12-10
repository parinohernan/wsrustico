use slint::{Image, Model, VecModel};

use wsrustico::application::index::{ChatEntry, MessageKind};
use wsrustico::application::service::ChatService;

use super::media::{PreviewCache, PreviewState};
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

/// Compact wire/file size: bytes below 1 KiB, one decimal for KiB and MiB.
fn format_bytes(bytes: i64) -> Option<String> {
    if bytes <= 0 {
        return None;
    }
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    let value = bytes as f64;
    Some(if value < KIB {
        format!("{bytes} B")
    } else if value < MIB {
        format!("{:.1} KB", value / KIB)
    } else {
        format!("{:.1} MB", value / MIB)
    })
}

/// Dimensions as `W×H`, falling back to a single known edge.
fn format_dimensions(width: Option<i64>, height: Option<i64>) -> Option<String> {
    match (width, height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Some(format!("{width}×{height}")),
        (Some(width), _) if width > 0 => Some(format!("{width} px")),
        (_, Some(height)) if height > 0 => Some(format!("{height} px")),
        _ => None,
    }
}

/// Compact human metadata, omitting unknown parts: dimensions, size, mimetype.
fn format_meta(entry: &ChatEntry) -> String {
    let mut parts = Vec::new();
    if let Some(dimensions) = format_dimensions(entry.width, entry.height) {
        parts.push(dimensions);
    }
    if let Some(size) = entry.media_length.and_then(format_bytes) {
        parts.push(size);
    }
    if let Some(mimetype) = entry
        .mimetype
        .as_deref()
        .filter(|mimetype| !mimetype.trim().is_empty())
    {
        parts.push(mimetype.to_owned());
    }
    parts.join(" · ")
}

/// Preview projection for one row. Only images are previewable; every other
/// kind keeps the W4a metadata card and a neutral, non-clickable state.
fn preview_fields(
    kind: MessageKind,
    chat: &str,
    id: &str,
    previews: &PreviewCache,
) -> (Image, &'static str, String, bool) {
    if kind != MessageKind::Image {
        return (Image::default(), "", String::new(), false);
    }
    match previews.state(chat, id) {
        None => (
            Image::default(),
            "idle",
            "Tap to view image".to_owned(),
            true,
        ),
        Some(PreviewState::Loading) => (
            Image::default(),
            "loading",
            "Loading image…".to_owned(),
            false,
        ),
        Some(PreviewState::Ready(image)) => (image, "ready", String::new(), false),
        Some(PreviewState::Failed { reason, retryable }) => (
            Image::default(),
            "failed",
            if retryable {
                "Could not load image · tap to retry".to_owned()
            } else {
                reason
            },
            retryable,
        ),
    }
}

pub(crate) fn message_row(entry: &ChatEntry, chat: &str, previews: &PreviewCache) -> ChatMessage {
    let (preview, preview_state, preview_hint, preview_clickable) =
        preview_fields(entry.kind, chat, &entry.id, previews);
    ChatMessage {
        body: entry.body.clone().into(),
        outgoing: entry.outgoing,
        sent_at: format_sent_at(entry.timestamp).into(),
        kind: entry.kind.as_str().into(),
        caption: entry.caption.clone().unwrap_or_default().into(),
        meta: format_meta(entry).into(),
        chat: chat.into(),
        id: entry.id.clone().into(),
        mimetype: entry.mimetype.clone().unwrap_or_default().into(),
        preview,
        preview_state: preview_state.into(),
        preview_hint: preview_hint.into(),
        preview_clickable,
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

#[cfg(test)]
mod tests {
    use super::*;
    use wsrustico::application::index::MessageKind;

    #[test]
    fn byte_formatter_uses_compact_units() {
        assert_eq!(format_bytes(0), None);
        assert_eq!(format_bytes(512).as_deref(), Some("512 B"));
        assert_eq!(format_bytes(1_024).as_deref(), Some("1.0 KB"));
        assert_eq!(format_bytes(251_000).as_deref(), Some("245.1 KB"));
        assert_eq!(format_bytes(2 * 1_024 * 1_024).as_deref(), Some("2.0 MB"));
    }

    #[test]
    fn media_meta_joins_dimensions_size_and_mimetype() {
        let entry = ChatEntry {
            body: "[Image] sunset".to_owned(),
            outgoing: false,
            id: "m1".to_owned(),
            sender: "chat".to_owned(),
            timestamp: 0,
            kind: MessageKind::Image,
            caption: Some("sunset".to_owned()),
            mimetype: Some("image/jpeg".to_owned()),
            media_length: Some(251_000),
            width: Some(1920),
            height: Some(1080),
        };
        assert_eq!(format_meta(&entry), "1920×1080 · 245.1 KB · image/jpeg");

        let partial = ChatEntry {
            mimetype: None,
            width: None,
            height: None,
            media_length: None,
            ..entry
        };
        assert_eq!(format_meta(&partial), "");
    }

    fn entry(kind: MessageKind) -> ChatEntry {
        ChatEntry {
            body: "[Image] x".to_owned(),
            outgoing: false,
            id: "m1".to_owned(),
            sender: "chat".to_owned(),
            timestamp: 0,
            kind,
            caption: None,
            mimetype: None,
            media_length: None,
            width: None,
            height: None,
        }
    }

    #[test]
    fn preview_projection_only_offers_images() {
        let previews = PreviewCache::new();
        let text = message_row(&entry(MessageKind::Text), "chat", &previews);
        assert!(!text.preview_clickable);
        assert_eq!(text.preview_state.as_str(), "");

        let idle = message_row(&entry(MessageKind::Image), "chat", &previews);
        assert!(idle.preview_clickable);
        assert_eq!(idle.preview_state.as_str(), "idle");

        previews.set_failed("chat", "m1", "Too large".to_owned(), false);
        let failed = message_row(&entry(MessageKind::Image), "chat", &previews);
        assert!(!failed.preview_clickable);
        assert_eq!(failed.preview_hint.as_str(), "Too large");
    }
}
