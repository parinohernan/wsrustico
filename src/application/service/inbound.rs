use anyhow::Result;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use whatsapp_rust::prelude::*;
use whatsapp_rust::{HookResult, InboundDurabilityHook, async_trait};

use crate::application::index::{MessageRecord, Source, bounded_text};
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
                Inbound::Content(text) => {
                    let (record, preview) = build_record(
                        &chat,
                        outgoing,
                        &sender,
                        &id,
                        timestamp,
                        &text,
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
    text: &str,
    source: Source,
) -> (MessageRecord, String) {
    let body = bounded_text(text);
    let preview = body.clone();
    let record = if outgoing {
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
    (record, preview)
}

/// What one inbound SDK message means for the index.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Inbound {
    /// Ordinary content that may be indexed, with its display text.
    Content(String),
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
    match describe_message(message) {
        Some(text) => Inbound::Content(text),
        None => Inbound::NoContent,
    }
}

/// Human-readable stand-in for history entries the prototype cannot render.
/// Text and captions keep their content; everything else becomes a bracketed
/// marker so a click on a media-only chat still shows something.
pub(crate) fn describe_message(message: &wa::Message) -> Option<String> {
    let base = message.get_base_message();
    if let Some(text) = message.text_content() {
        return Some(text.to_owned());
    }
    let with_caption = |marker: &str, caption: Option<&str>| match caption {
        Some(caption) if !caption.trim().is_empty() => format!("{marker} {caption}"),
        _ => marker.to_owned(),
    };
    if let Some(image) = base.image_message.as_option() {
        return Some(with_caption("[Image]", image.caption.as_deref()));
    }
    if let Some(video) = base.video_message.as_option() {
        return Some(with_caption("[Video]", video.caption.as_deref()));
    }
    if let Some(audio) = base.audio_message.as_option() {
        return Some(if audio.ptt == Some(true) {
            "[Voice message]".to_owned()
        } else {
            "[Audio]".to_owned()
        });
    }
    if base.sticker_message.as_option().is_some() {
        return Some("[Sticker]".to_owned());
    }
    if let Some(document) = base.document_message.as_option() {
        return Some(match document.file_name.as_deref() {
            Some(name) if !name.is_empty() => format!("[Document] {name}"),
            _ => "[Document]".to_owned(),
        });
    }
    if base.location_message.as_option().is_some() {
        return Some("[Location]".to_owned());
    }
    if let Some(contact) = base.contact_message.as_option() {
        return Some(match contact.display_name.as_deref() {
            Some(name) if !name.is_empty() => format!("[Contact] {name}"),
            _ => "[Contact]".to_owned(),
        });
    }
    if let Some(reaction) = base.reaction_message.as_option() {
        return Some(match reaction.text.as_deref() {
            Some(text) if !text.is_empty() => format!("[Reaction] {text}"),
            _ => "[Reaction]".to_owned(),
        });
    }
    if base.poll_creation_message.as_option().is_some() {
        return Some("[Poll]".to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_excludes_restricted_content() {
        let mut text = wa::Message::default();
        text.conversation = Some("hi".to_owned());
        assert_eq!(classify(&text, None), Inbound::Content("hi".to_owned()));
        // Disappearing content is identified by its per-message expiration.
        assert_eq!(classify(&text, Some(86_400)), Inbound::Restricted);
        assert_eq!(classify(&text, Some(0)), Inbound::Content("hi".to_owned()));

        // View-once is recognized even inline on an image message.
        let mut image = wa::message::ImageMessage::default();
        image.view_once = Some(true);
        image.caption = Some("secret".to_owned());
        let mut view_once = wa::Message::default();
        view_once.image_message = whatsapp_rust::protobuf::MessageField::some(image);
        assert_eq!(classify(&view_once, None), Inbound::Restricted);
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
        let (outgoing, preview) =
            build_record("chat", true, "me", "id-1", 7, "hello", Source::LocalSend);
        assert!(outgoing.outgoing);
        assert_eq!(outgoing.sender, "");
        assert_eq!(outgoing.chat, "chat");
        assert_eq!(preview, "hello");

        let (incoming, preview) = build_record("chat", false, "", "id-2", 8, "hi", Source::Live);
        assert!(!incoming.outgoing);
        assert_eq!(incoming.sender, "chat");
        assert_eq!(preview, "hi");

        let (grouped, _) = build_record(
            "g@g.us",
            false,
            "them@s.whatsapp.net",
            "id-3",
            9,
            "yo",
            Source::Live,
        );
        assert_eq!(grouped.sender, "them@s.whatsapp.net");
    }
}
