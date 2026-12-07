use anyhow::Result;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use whatsapp_rust::prelude::*;
use whatsapp_rust::{HookResult, InboundDurabilityHook, async_trait};

use crate::application::index::{MessageKind, MessageRecord, Source, bounded_text};
use crate::application::service::{ChatService, UiEvent};

/// Durability hook (W3): commit every decrypted inbound batch to the index
/// before the SDK acknowledges it. The SDK guarantees at-least-once delivery,
/// so this must be idempotent. `MessageIndex::record_batch` inserts with
/// `INSERT OR IGNORE` keyed by `(chat, sender, id)`, so a redelivered batch
/// inserts nothing, raises no unread count and fires no duplicate alert.
pub(crate) struct DurabilityHook {
    pub(crate) chats: ChatService,
    pub(crate) events: SyncSender<UiEvent>,
}

#[async_trait]
impl InboundDurabilityHook for DurabilityHook {
    async fn on_messages(&self, _client: Arc<Client>, batch: &[InboundMessage]) -> HookResult {
        let mut records = Vec::with_capacity(batch.len());
        // Aligned with `records`: the alert payload for a row that turns out to
        // be new, or `None` when it must not alert (outgoing self-echo).
        let mut alerts: Vec<Option<(String, String)>> = Vec::with_capacity(batch.len());
        let mut chats_only = Vec::new();
        let mut deletes: Vec<(String, String)> = Vec::new();
        for inbound in batch {
            let chat = inbound.info.source.chat.to_string();
            let outgoing = inbound.info.source.is_from_me;
            let id = inbound.info.id.to_string();
            let timestamp = inbound.info.timestamp.as_secs();
            let sender = inbound.info.source.sender.to_string();
            match classify(&inbound.message, inbound.ephemeral_expiration) {
                Inbound::Content(content) => {
                    let (record, preview) = build_record(
                        &chat,
                        outgoing,
                        &sender,
                        &id,
                        timestamp,
                        &content,
                        Source::Live,
                    );
                    alerts.push((!outgoing).then_some((chat, preview)));
                    records.push(record);
                }
                Inbound::Revoke { target_id } => {
                    if !target_id.is_empty() {
                        deletes.push((chat.clone(), target_id));
                    }
                    chats_only.push((chat, timestamp));
                }
                // Restricted content is never stored: the chat survives, the
                // body does not. We do not archive, preview or export it.
                Inbound::Restricted | Inbound::NoContent => {
                    chats_only.push((chat, timestamp));
                }
            }
        }
        // Diesel is blocking: keep the commit off the async receive pipeline so
        // it cannot stall the SDK's inbound processing beyond the batch itself.
        let chats = self.chats.clone();
        let committed = tokio::task::spawn_blocking(move || -> Result<Vec<bool>> {
            let flags = chats.apply_batch(&records, &deletes)?;
            // Non-text messages have no row to commit, but their chat still has
            // to exist. Failure here is logged, not fatal: it must not suppress
            // the ACK for messages that were durably stored.
            for (chat, timestamp) in chats_only {
                if let Err(err) = chats.record_chat(&chat, timestamp) {
                    eprintln!("inbound chat could not be indexed: {err}");
                }
            }
            Ok(flags)
        })
        .await;
        let flags = match committed {
            Ok(Ok(flags)) => flags,
            Ok(Err(err)) => {
                eprintln!("inbound batch commit failed; withholding ACK: {err}");
                return Err(format!("durably indexing inbound batch failed: {err}").into());
            }
            Err(err) => {
                eprintln!("inbound batch task failed; withholding ACK: {err}");
                return Err(format!("inbound indexing task failed: {err}").into());
            }
        };
        for (inserted, alert) in flags.into_iter().zip(alerts) {
            if inserted && let Some((chat, preview)) = alert {
                let _ = self.events.try_send(UiEvent::Incoming { chat, preview });
            }
        }
        Ok(())
    }
}

pub(crate) fn message_event(chat: String, has_text: bool) -> UiEvent {
    if has_text {
        UiEvent::Message { chat }
    } else {
        UiEvent::Chat(chat)
    }
}

/// Turn one SDK message into the durable row plus the bounded preview used by
/// the desktop alert. Outgoing messages are normalized to an empty sender so
/// the local optimistic insert and the server self-echo collapse into one row.
pub(crate) fn build_record(
    chat: &str,
    outgoing: bool,
    sender: &str,
    id: &str,
    timestamp: i64,
    content: &Content,
    source: Source,
) -> (MessageRecord, String) {
    let body = bounded_text(&content.body);
    let preview = body.clone();
    let mut record = if outgoing {
        MessageRecord::outgoing(chat.to_owned(), id.to_owned(), timestamp, body, source)
    } else {
        MessageRecord::incoming(
            chat.to_owned(),
            if sender.is_empty() {
                chat.to_owned()
            } else {
                sender.to_owned()
            },
            id.to_owned(),
            timestamp,
            body,
            source,
        )
    };
    record.kind = content.kind;
    record.caption = content.meta.caption.clone();
    record.mimetype = content.meta.mimetype.clone();
    record.media_length = content.meta.length;
    record.width = content.meta.width;
    record.height = content.meta.height;
    (record, preview)
}

/// Bounded media metadata safe to keep at rest: no keys, paths, URLs or hashes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MediaMeta {
    pub caption: Option<String>,
    pub mimetype: Option<String>,
    /// Wire/file length in bytes.
    pub length: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// Ordinary content that may be indexed: display body plus coarse kind and
/// optional media metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Content {
    pub body: String,
    pub kind: MessageKind,
    pub meta: MediaMeta,
}

/// What one inbound SDK message means for the index.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Inbound {
    /// Ordinary content that may be indexed, with its display text and metadata.
    Content(Content),
    /// View-once or disappearing content: never store the body.
    Restricted,
    /// A revoke for another message; delete it by its original id.
    Revoke { target_id: String },
    /// No indexable content (protocol setting, empty message, unsupported).
    NoContent,
}

/// Classify a raw SDK message before anything is stored. This must run on the
/// raw `wa::Message`, not on `get_base_message()`: the base unwraps view-once
/// and ephemeral wrappers and would expose exactly the content we exclude.
pub(crate) fn classify(message: &wa::Message, ephemeral_expiration: Option<u32>) -> Inbound {
    if message.is_view_once() || ephemeral_expiration.is_some_and(|expiration| expiration > 0) {
        return Inbound::Restricted;
    }
    if let Some(protocol) = message.protocol_message.as_option()
        && protocol.r#type == Some(wa::message::protocol_message::Type::REVOKE)
    {
        let target_id = protocol
            .key
            .as_option()
            .and_then(|key| key.id.clone())
            .unwrap_or_default();
        return Inbound::Revoke { target_id };
    }
    match describe_content(message) {
        Some(content) => Inbound::Content(content),
        None => Inbound::NoContent,
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

fn wire_length(value: Option<u64>) -> Option<i64> {
    value.and_then(|value| i64::try_from(value).ok())
}

fn dimension(value: Option<u32>) -> Option<i64> {
    value.map(i64::from)
}

/// Human-readable body plus bounded metadata for indexable content. Text and
/// captions keep their content; everything else becomes the same bracketed
/// marker as before so a click on a media-only chat still shows something.
pub(crate) fn describe_content(message: &wa::Message) -> Option<Content> {
    let base = message.get_base_message();
    if let Some(text) = message.text_content() {
        return Some(Content {
            body: text.to_owned(),
            kind: MessageKind::Text,
            meta: MediaMeta::default(),
        });
    }
    let with_caption = |marker: &str, caption: Option<&str>| match caption {
        Some(caption) if !caption.trim().is_empty() => format!("{marker} {caption}"),
        _ => marker.to_owned(),
    };
    if let Some(image) = base.image_message.as_option() {
        return Some(Content {
            body: with_caption("[Image]", image.caption.as_deref()),
            kind: MessageKind::Image,
            meta: MediaMeta {
                caption: non_empty(image.caption.as_deref()),
                mimetype: non_empty(image.mimetype.as_deref()),
                length: wire_length(image.file_length),
                width: dimension(image.width),
                height: dimension(image.height),
            },
        });
    }
    if let Some(video) = base.video_message.as_option() {
        return Some(Content {
            body: with_caption("[Video]", video.caption.as_deref()),
            kind: MessageKind::Video,
            meta: MediaMeta {
                caption: non_empty(video.caption.as_deref()),
                mimetype: non_empty(video.mimetype.as_deref()),
                length: wire_length(video.file_length),
                width: dimension(video.width),
                height: dimension(video.height),
            },
        });
    }
    if let Some(audio) = base.audio_message.as_option() {
        return Some(Content {
            body: if audio.ptt == Some(true) {
                "[Voice message]".to_owned()
            } else {
                "[Audio]".to_owned()
            },
            kind: MessageKind::Audio,
            meta: MediaMeta {
                mimetype: non_empty(audio.mimetype.as_deref()),
                length: wire_length(audio.file_length),
                ..MediaMeta::default()
            },
        });
    }
    if let Some(sticker) = base.sticker_message.as_option() {
        return Some(Content {
            body: "[Sticker]".to_owned(),
            kind: MessageKind::Sticker,
            meta: MediaMeta {
                mimetype: non_empty(sticker.mimetype.as_deref()),
                length: wire_length(sticker.file_length),
                ..MediaMeta::default()
            },
        });
    }
    if let Some(document) = base.document_message.as_option() {
        return Some(Content {
            body: match document.file_name.as_deref() {
                Some(name) if !name.is_empty() => format!("[Document] {name}"),
                _ => "[Document]".to_owned(),
            },
            kind: MessageKind::Document,
            meta: MediaMeta {
                caption: non_empty(document.caption.as_deref()),
                mimetype: non_empty(document.mimetype.as_deref()),
                length: wire_length(document.file_length),
                ..MediaMeta::default()
            },
        });
    }
    if base.location_message.as_option().is_some() {
        return Some(Content {
            body: "[Location]".to_owned(),
            kind: MessageKind::Location,
            meta: MediaMeta::default(),
        });
    }
    if let Some(contact) = base.contact_message.as_option() {
        return Some(Content {
            body: match contact.display_name.as_deref() {
                Some(name) if !name.is_empty() => format!("[Contact] {name}"),
                _ => "[Contact]".to_owned(),
            },
            kind: MessageKind::Contact,
            meta: MediaMeta::default(),
        });
    }
    if let Some(reaction) = base.reaction_message.as_option() {
        return Some(Content {
            body: match reaction.text.as_deref() {
                Some(text) if !text.is_empty() => format!("[Reaction] {text}"),
                _ => "[Reaction]".to_owned(),
            },
            kind: MessageKind::Reaction,
            meta: MediaMeta::default(),
        });
    }
    if base.poll_creation_message.as_option().is_some() {
        return Some(Content {
            body: "[Poll]".to_owned(),
            kind: MessageKind::Other,
            meta: MediaMeta::default(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_content(body: &str) -> Content {
        Content {
            body: body.to_owned(),
            kind: MessageKind::Text,
            meta: MediaMeta::default(),
        }
    }

    fn text_inbound(body: &str) -> Inbound {
        Inbound::Content(text_content(body))
    }

    #[test]
    fn classify_excludes_restricted_content() {
        let mut text = wa::Message::default();
        text.conversation = Some("hi".to_owned());
        assert_eq!(classify(&text, None), text_inbound("hi"));
        // Disappearing content is identified by its per-message expiration.
        assert_eq!(classify(&text, Some(86_400)), Inbound::Restricted);
        assert_eq!(classify(&text, Some(0)), text_inbound("hi"));

        // View-once is recognized even inline on an image message, and no
        // metadata is produced for it.
        let mut image = wa::message::ImageMessage::default();
        image.view_once = Some(true);
        image.caption = Some("secret".to_owned());
        image.mimetype = Some("image/jpeg".to_owned());
        image.width = Some(800);
        image.height = Some(600);
        let mut view_once = wa::Message::default();
        view_once.image_message = whatsapp_rust::protobuf::MessageField::some(image);
        assert_eq!(classify(&view_once, None), Inbound::Restricted);
    }

    #[test]
    fn image_yields_kind_caption_and_dimensions() {
        let mut image = wa::message::ImageMessage::default();
        image.caption = Some("sunset".to_owned());
        image.mimetype = Some("image/jpeg".to_owned());
        image.file_length = Some(251_000);
        image.width = Some(1920);
        image.height = Some(1080);
        let mut message = wa::Message::default();
        message.image_message = whatsapp_rust::protobuf::MessageField::some(image);

        match classify(&message, None) {
            Inbound::Content(content) => {
                assert_eq!(content.kind, MessageKind::Image);
                assert_eq!(content.body, "[Image] sunset");
                assert_eq!(content.meta.caption.as_deref(), Some("sunset"));
                assert_eq!(content.meta.mimetype.as_deref(), Some("image/jpeg"));
                assert_eq!(content.meta.length, Some(251_000));
                assert_eq!(content.meta.width, Some(1920));
                assert_eq!(content.meta.height, Some(1080));
            }
            other => panic!("expected image content, got {other:?}"),
        }
    }

    #[test]
    fn document_yields_kind_name_length_and_mimetype() {
        let mut document = wa::message::DocumentMessage::default();
        document.file_name = Some("report.pdf".to_owned());
        document.caption = Some("quarterly".to_owned());
        document.mimetype = Some("application/pdf".to_owned());
        document.file_length = Some(4_096);
        let mut message = wa::Message::default();
        message.document_message = whatsapp_rust::protobuf::MessageField::some(document);

        match classify(&message, None) {
            Inbound::Content(content) => {
                assert_eq!(content.kind, MessageKind::Document);
                assert_eq!(content.body, "[Document] report.pdf");
                assert_eq!(content.meta.caption.as_deref(), Some("quarterly"));
                assert_eq!(content.meta.mimetype.as_deref(), Some("application/pdf"));
                assert_eq!(content.meta.length, Some(4_096));
                assert_eq!(content.meta.width, None);
                assert_eq!(content.meta.height, None);
            }
            other => panic!("expected document content, got {other:?}"),
        }
    }

    #[test]
    fn plain_text_yields_text_kind_without_metadata() {
        let mut text = wa::Message::default();
        text.conversation = Some("hello".to_owned());
        assert_eq!(classify(&text, None), text_inbound("hello"));
        match classify(&text, None) {
            Inbound::Content(content) => {
                assert_eq!(content.kind, MessageKind::Text);
                assert_eq!(content.meta, MediaMeta::default());
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[test]
    fn classify_routes_revoke_to_its_target_id() {
        let mut key = wa::MessageKey::default();
        key.id = Some("orig-1".to_owned());
        let mut protocol = wa::message::ProtocolMessage::default();
        protocol.r#type = Some(wa::message::protocol_message::Type::REVOKE);
        protocol.key = whatsapp_rust::protobuf::MessageField::some(key);
        let mut revoke = wa::Message::default();
        revoke.protocol_message = whatsapp_rust::protobuf::MessageField::some(protocol);
        assert_eq!(
            classify(&revoke, None),
            Inbound::Revoke {
                target_id: "orig-1".to_owned()
            }
        );

        // A non-revoke protocol message stays opaque instead of being indexed.
        let mut setting_protocol = wa::message::ProtocolMessage::default();
        setting_protocol.r#type = Some(wa::message::protocol_message::Type::EPHEMERAL_SETTING);
        let mut setting = wa::Message::default();
        setting.protocol_message = whatsapp_rust::protobuf::MessageField::some(setting_protocol);
        assert_eq!(classify(&setting, None), Inbound::NoContent);
    }

    #[test]
    fn callback_projection_routes_text_and_non_text_without_sdk_or_network() {
        match message_event("synthetic-chat".into(), true) {
            UiEvent::Message { chat } => assert_eq!(chat, "synthetic-chat"),
            _ => panic!("text should route to message"),
        }
        assert!(
            matches!(message_event("synthetic-chat".into(), false), UiEvent::Chat(chat) if chat == "synthetic-chat")
        );
    }

    #[test]
    fn build_record_normalizes_sender_and_keeps_preview() {
        let (outgoing, preview) = build_record(
            "chat",
            true,
            "me",
            "id-1",
            7,
            &text_content("hello"),
            Source::LocalSend,
        );
        assert!(outgoing.outgoing);
        assert_eq!(outgoing.sender, "");
        assert_eq!(outgoing.chat, "chat");
        assert_eq!(preview, "hello");

        let (incoming, preview) = build_record(
            "chat",
            false,
            "",
            "id-2",
            8,
            &text_content("hi"),
            Source::Live,
        );
        assert!(!incoming.outgoing);
        assert_eq!(incoming.sender, "chat");
        assert_eq!(preview, "hi");

        let (grouped, _) = build_record(
            "g@g.us",
            false,
            "them@s.whatsapp.net",
            "id-3",
            9,
            &text_content("yo"),
            Source::Live,
        );
        assert_eq!(grouped.sender, "them@s.whatsapp.net");
    }

    #[test]
    fn build_record_copies_media_metadata() {
        let content = Content {
            body: "[Image] sunset".to_owned(),
            kind: MessageKind::Image,
            meta: MediaMeta {
                caption: Some("sunset".to_owned()),
                mimetype: Some("image/jpeg".to_owned()),
                length: Some(251_000),
                width: Some(1920),
                height: Some(1080),
            },
        };
        let (record, preview) =
            build_record("chat", false, "them", "id-4", 10, &content, Source::Live);
        assert_eq!(record.kind, MessageKind::Image);
        assert_eq!(record.caption.as_deref(), Some("sunset"));
        assert_eq!(record.mimetype.as_deref(), Some("image/jpeg"));
        assert_eq!(record.media_length, Some(251_000));
        assert_eq!(record.width, Some(1920));
        assert_eq!(record.height, Some(1080));
        assert_eq!(preview, "[Image] sunset");
    }
}
