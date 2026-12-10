use anyhow::{Context, Result};
use qrcode::{QrCode, types::Color};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use whatsapp_rust::prelude::*;

use crate::application::chat_store;
use crate::application::index::{MessageKind, Source};
use crate::application::service::inbound::{
    DurabilityHook, Inbound, build_record, classify, message_event,
};
use crate::application::service::media::{MediaCache, load_image, save_image};
use crate::application::service::{
    ChatService, MediaRequest, SendOutcome, SessionRequests, UiEvent, now_secs,
};
use crate::application::session_owner::SessionOwner;

/// Reduce a user-typed phone number to the digits WhatsApp expects (country
/// code + number, no `+`, spaces or punctuation). A leading `00` international
/// prefix is dropped. Returns `None` when nothing usable remains.
fn normalize_phone(input: &str) -> Option<String> {
    let digits: String = input.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.strip_prefix("00").unwrap_or(digits.as_str());
    (!digits.is_empty()).then(|| digits.to_owned())
}

/// Resolve a typed phone number to a registered WhatsApp JID. The server is the
/// authority: an unregistered number is reported instead of being written to
/// blindly.
async fn resolve_phone(client: &Client, input: &str) -> Result<Jid, String> {
    let digits = normalize_phone(input).ok_or_else(|| "Enter a phone number".to_owned())?;
    let results = client
        .contacts()
        .is_on_whatsapp(&[Jid::pn(digits)])
        .await
        .map_err(|err| format!("Could not check that number: {err}"))?;
    let result = results
        .into_iter()
        .next()
        .ok_or_else(|| "WhatsApp returned no result for that number".to_owned())?;
    if !result.is_registered {
        return Err("That number is not on WhatsApp".to_owned());
    }
    Ok(result.jid)
}

fn qr_pixels(code: &str) -> Result<(Vec<u8>, u32)> {
    let qr = QrCode::new(code.as_bytes()).context("invalid pairing QR payload")?;
    let modules = qr.width();
    let size = (modules + 8) * 5;
    let mut pixels = vec![255; size * size * 3];
    for y in 0..modules {
        for x in 0..modules {
            if qr[(x, y)] == Color::Dark {
                for row in (y + 4) * 5..(y + 5) * 5 {
                    for col in (x + 4) * 5..(x + 5) * 5 {
                        let offset = (row * size + col) * 3;
                        pixels[offset..offset + 3].fill(0);
                    }
                }
            }
        }
    }
    Ok((pixels, size as u32))
}

/// Fill in names only the server knows: group subjects and channel names.
///
/// History sync and live traffic already cover whatever the phone had, so this
/// asks only for what is still missing and caches it in the names file, which
/// makes a reconnect cheap. Groups are fetched in small concurrent batches so a
/// large chat list does not become one burst of requests.
async fn enrich_names(client: Arc<Client>, chats: ChatService, tx: SyncSender<UiEvent>) {
    let known = match chats.known_jids() {
        Ok(known) => known,
        Err(err) => {
            let _ = tx.try_send(UiEvent::Status(format!("Chat list unavailable: {err}")));
            return;
        }
    };
    let mut found: Vec<(String, String)> = Vec::new();

    let channel_jids: Vec<String> = known
        .iter()
        .filter(|jid| jid.ends_with("@newsletter") && chats.needs_name(jid))
        .cloned()
        .collect();
    if !channel_jids.is_empty() {
        match client.newsletter().list_subscribed().await {
            Ok(list) => found.extend(
                list.into_iter()
                    .filter(|meta| channel_jids.contains(&meta.jid.to_string()))
                    .map(|meta| (meta.jid.to_string(), meta.name)),
            ),
            Err(err) => {
                let _ = tx.try_send(UiEvent::Status(format!("Channel names unavailable: {err}")));
            }
        }
    }

    let group_jids: Vec<String> = known
        .iter()
        .filter(|jid| jid.ends_with("@g.us") && chats.needs_name(jid))
        .cloned()
        .collect();
    let mut failures = 0usize;
    for chunk in group_jids.chunks(5) {
        let mut tasks = tokio::task::JoinSet::new();
        for jid in chunk {
            let client = client.clone();
            let jid = jid.clone();
            tasks.spawn(async move {
                let parsed: Jid = jid.parse().ok()?;
                client.groups().fetch_metadata(&parsed).await.ok()
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Some(meta)) => {
                    if let Some(subject) = meta.subject {
                        found.push((meta.id.to_string(), subject));
                    }
                }
                _ => failures += 1,
            }
        }
    }

    let resolved = chats.learn_names(found);
    if resolved > 0 {
        let _ = tx.try_send(UiEvent::Status(format!(
            "Loaded names for {resolved} chats."
        )));
    } else if failures > 0 {
        let _ = tx.try_send(UiEvent::Status(
            "Some group names could not be loaded; phone numbers are shown.".into(),
        ));
    }
}

#[derive(Clone, Copy)]
enum InflightKind {
    Load,
    Save,
}

/// Abort the current network task and report it as cancelled to the UI, using
/// the event that matches what the task was doing.
fn abort_inflight(
    inflight: &mut Option<(InflightKind, (String, String), tokio::task::AbortHandle)>,
    tx: &SyncSender<UiEvent>,
) {
    if let Some((kind, (chat, id), handle)) = inflight.take() {
        handle.abort();
        match kind {
            InflightKind::Load => {
                let _ = tx.try_send(UiEvent::MediaFailed {
                    chat,
                    id,
                    reason: "cancelled".to_owned(),
                    retryable: true,
                });
            }
            InflightKind::Save => {
                let _ = tx.try_send(UiEvent::MediaSaveFailed {
                    chat,
                    id,
                    reason: "cancelled".to_owned(),
                });
            }
        }
    }
}

pub(crate) async fn run_session(
    tx: SyncSender<UiEvent>,
    stop: tokio::sync::oneshot::Receiver<()>,
    requests: SessionRequests,
    results: SyncSender<SendOutcome>,
    _owner: SessionOwner,
    chats: ChatService,
) -> Result<()> {
    let SessionRequests {
        mut commands,
        history: mut history_requests,
        open: mut open_requests,
        media: mut media_requests,
    } = requests;
    let store = SqliteStore::open(SessionOwner::SESSION_DB)
        .await
        .context("open desktop session store")?;
    let qr_tx = tx.clone();
    let history_tx = tx.clone();
    let message_tx = tx.clone();
    let connected_tx = tx.clone();
    let names_tx = tx.clone();
    let delete_tx = tx.clone();
    let history_chats = chats.clone();
    let message_chats = chats.clone();
    let names_chats = chats.clone();
    let delete_chats = chats.clone();
    // Descriptors live for this session only. Nothing here is persisted.
    let media = std::sync::Arc::new(MediaCache::new());
    let history_media = media.clone();
    let message_media = media.clone();
    let delete_media = media.clone();
    let (client_tx, client_rx) = tokio::sync::watch::channel(None::<std::sync::Arc<Client>>);
    let bot = Bot::builder()
        .with_backend(store)
        // W3: commit each decrypted inbound batch to the index before the SDK
        // acks it, so a crash between decrypt and callback cannot lose it.
        .with_inbound_durability_hook(DurabilityHook {
            chats: chats.clone(),
            events: tx.clone(),
        })
        .on_qr_code(move |code, _timeout| {
            let tx = qr_tx.clone();
            async move {
                let _ = tokio::task::spawn_blocking(move || match qr_pixels(&code) {
                    Ok((pixels, size)) => {
                        let _ = tx.send(UiEvent::Qr { pixels, size });
                    }
                    Err(err) => {
                        let _ = tx.send(UiEvent::Status(format!("QR rendering failed: {err}")));
                    }
                })
                .await;
            }
        })
        .on_connected(move |client| {
            let tx = connected_tx.clone();
            let client_tx = client_tx.clone();
            let names_tx = names_tx.clone();
            let names_chats = names_chats.clone();
            async move {
                client_tx.send_replace(Some(client.clone()));
                let _ = tx.try_send(UiEvent::Connected);
                tokio::task::spawn(enrich_names(client, names_chats, names_tx));
            }
        })
        .on_event_for(&[EventKind::HistorySync], move |event, _client| {
            let tx = history_tx.clone();
            let chats = history_chats.clone();
            let media = history_media.clone();
            async move {
                let Event::HistorySync(sync) = &*event else {
                    return;
                };
                let sync = sync.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let mut stream = sync.stream();
                    loop {
                        match stream.next_conversation() {
                            Ok(Some(conversation)) => {
                                let chat = conversation.id.clone();
                                if chat.is_empty() {
                                    continue;
                                }
                                // History sync carries the display name the phone
                                // had (saved contact name, group subject or channel
                                // name), so it is the cheapest name source.
                                if let Some(name) = &conversation.name {
                                    chats
                                        .learn_names(std::iter::once((chat.clone(), name.clone())));
                                }
                                let activity = conversation.last_msg_timestamp.unwrap_or(0) as i64;
                                if let Err(err) = chats.record_chat(&chat, activity) {
                                    eprintln!("history chat could not be indexed: {err}");
                                }
                                // One transaction per conversation: a partially
                                // indexed chunk never becomes visible.
                                let mut records = Vec::with_capacity(conversation.messages.len());
                                let mut deletes = Vec::new();
                                for entry in &conversation.messages {
                                    let Some(info) = entry.message.as_option() else {
                                        continue;
                                    };
                                    let Some(message) = info.message.as_option() else {
                                        continue;
                                    };
                                    match classify(message, message.get_ephemeral_expiration()) {
                                        Inbound::Content(content) => {
                                            let Some(key) = info.key.as_option() else {
                                                continue;
                                            };
                                            let Some(id) =
                                                key.id.clone().filter(|id| !id.is_empty())
                                            else {
                                                continue;
                                            };
                                            let outgoing = key.from_me.unwrap_or(false);
                                            let sender = if outgoing {
                                                String::new()
                                            } else {
                                                key.participant
                                                    .clone()
                                                    .filter(|participant| !participant.is_empty())
                                                    .or_else(|| {
                                                        info.participant.clone().filter(
                                                            |participant| !participant.is_empty(),
                                                        )
                                                    })
                                                    .unwrap_or_else(|| chat.clone())
                                            };
                                            let timestamp =
                                                info.message_timestamp.unwrap_or(0) as i64;
                                            if content.kind == MessageKind::Image
                                                && let Some(image) = message
                                                    .get_base_message()
                                                    .image_message
                                                    .as_option()
                                                    .cloned()
                                            {
                                                media.insert(&chat, &id, image);
                                            }
                                            let (record, _) = build_record(
                                                &chat,
                                                outgoing,
                                                &sender,
                                                &id,
                                                timestamp,
                                                &content,
                                                Source::History,
                                            );
                                            records.push(record);
                                        }
                                        Inbound::Revoke { target_id } if !target_id.is_empty() => {
                                            deletes.push((chat.clone(), target_id));
                                        }
                                        // Restricted and opaque entries are not
                                        // stored; the chat row above still exists.
                                        Inbound::Restricted
                                        | Inbound::Revoke { .. }
                                        | Inbound::NoContent => {}
                                    }
                                }
                                if let Err(err) = chats.apply_batch(&records, &deletes) {
                                    eprintln!("history sync could not be indexed: {err}");
                                    let _ = tx.try_send(UiEvent::Status(format!(
                                        "History sync could not be indexed: {err}"
                                    )));
                                }
                                // One notification per conversation: the GUI
                                // rereads the whole chat from the index instead
                                // of refreshing once per message.
                                let _ = tx.try_send(UiEvent::Chat(chat.clone()));
                                if !records.is_empty() {
                                    let _ = tx.try_send(UiEvent::Message { chat });
                                }
                            }
                            Ok(None) => break,
                            Err(err) => {
                                let _ = tx.try_send(UiEvent::Status(format!(
                                    "History sync failed: {err}"
                                )));
                                break;
                            }
                        }
                    }
                })
                .await;
            }
        })
        .on_event_for(
            &[
                EventKind::DeleteChatUpdate,
                EventKind::ClearChatUpdate,
                EventKind::DeleteMessageForMeUpdate,
            ],
            move |event, _client| {
                let tx = delete_tx.clone();
                let chats = delete_chats.clone();
                let media = delete_media.clone();
                async move {
                    enum Change {
                        Chat(String),
                        Messages(String),
                        Message(String, String),
                    }
                    let change = match &*event {
                        Event::DeleteChatUpdate(update) => Change::Chat(update.jid.to_string()),
                        Event::ClearChatUpdate(update) => Change::Messages(update.jid.to_string()),
                        Event::DeleteMessageForMeUpdate(update) => {
                            Change::Message(update.chat_jid.to_string(), update.message_id.clone())
                        }
                        // `on_event_for` only dispatches the kinds above.
                        _ => return,
                    };
                    let chat = match &change {
                        Change::Chat(chat) | Change::Messages(chat) => chat.clone(),
                        Change::Message(chat, _) => chat.clone(),
                    };
                    // Drop the in-memory descriptors together with the rows.
                    let chat_wide = matches!(&change, Change::Chat(_) | Change::Messages(_));
                    let removed_id = match &change {
                        Change::Message(_, id) => Some(id.clone()),
                        _ => None,
                    };
                    let chats = chats.clone();
                    let applied = tokio::task::spawn_blocking(move || -> Result<()> {
                        match change {
                            Change::Chat(chat) => chats.delete_chat(&chat),
                            Change::Messages(chat) => chats.clear_messages(&chat).map(|_| ()),
                            Change::Message(chat, id) => {
                                chats.delete_message(&chat, &id).map(|_| ())
                            }
                        }
                    })
                    .await;
                    match applied {
                        Ok(Ok(())) => {
                            if chat_wide {
                                media.remove_chat(&chat);
                            } else if let Some(id) = &removed_id {
                                media.remove_message(&chat, id);
                            }
                        }
                        Ok(Err(err)) => {
                            let _ = tx.try_send(UiEvent::Status(format!(
                                "Delete could not be applied: {err}"
                            )));
                        }
                        Err(err) => {
                            let _ =
                                tx.try_send(UiEvent::Status(format!("Delete task failed: {err}")));
                        }
                    }
                    let _ = tx.try_send(UiEvent::Message { chat });
                }
            },
        )
        .on_message(move |ctx| {
            let tx = message_tx.clone();
            let chats = message_chats.clone();
            let media = message_media.clone();
            async move {
                let chat_jid = ctx.info.source.chat.clone();
                let chat = chat_jid.to_string();
                // In a direct chat the sender's self-set push name is the
                // contact's name; in a group it is only one member. Outgoing
                // messages carry our own name, so they are skipped.
                if !ctx.info.source.is_from_me
                    && matches!(chat_jid.server, Server::Pn | Server::Lid)
                    && !ctx.info.push_name.is_empty()
                {
                    chats.learn_names(std::iter::once((
                        chat.clone(),
                        ctx.info.push_name.to_string(),
                    )));
                }
                let outgoing = ctx.info.source.is_from_me;
                let id = ctx.info.id.to_string();
                let timestamp = ctx.info.timestamp.as_secs();
                let source = if ctx.info.unavailable_request_id.is_some() {
                    Source::Recovered
                } else {
                    Source::Live
                };
                match classify(&ctx.message, ctx.ephemeral_expiration) {
                    Inbound::Content(content) => {
                        if content.kind == MessageKind::Image
                            && let Some(image) = ctx
                                .message
                                .get_base_message()
                                .image_message
                                .as_option()
                                .cloned()
                        {
                            media.insert(&chat, &id, image);
                        }
                        let (record, preview) = build_record(
                            &chat,
                            outgoing,
                            &ctx.info.source.sender.to_string(),
                            &id,
                            timestamp,
                            &content,
                            source,
                        );
                        let inserted = match chats.record_message(record) {
                            Ok(inserted) => inserted,
                            Err(err) => {
                                eprintln!("live message could not be indexed: {err}");
                                let _ = tx.try_send(UiEvent::Status(format!(
                                    "Message could not be indexed: {err}"
                                )));
                                false
                            }
                        };
                        if inserted && !outgoing && source == Source::Live {
                            let _ = tx.try_send(UiEvent::Incoming {
                                chat: chat.clone(),
                                preview,
                            });
                        }
                        let _ = tx.try_send(message_event(chat, true));
                    }
                    Inbound::Revoke { target_id } => {
                        // The durability hook already applied this in the same
                        // transaction as the batch; repeating it is idempotent
                        // and covers the event-only path.
                        if !target_id.is_empty() {
                            media.remove_message(&chat, &target_id);
                            if let Err(err) = chats.delete_message(&chat, &target_id) {
                                eprintln!("revoke could not be applied: {err}");
                            }
                        }
                        let _ = tx.try_send(message_event(chat, true));
                    }
                    Inbound::Restricted | Inbound::NoContent => {
                        if let Err(err) = chats.record_chat(&chat, timestamp) {
                            eprintln!("live chat could not be indexed: {err}");
                        }
                        let _ = tx.try_send(message_event(chat, false));
                    }
                }
            }
        })
        .build()
        .await
        .context("build WhatsApp session")?;

    // Reaching this point proves the SDK accepted the backend as supporting the
    // pending-inbound journal required by durability hooks.
    eprintln!("session built; inbound durability hook active");
    let mut handle = bot.spawn();
    tokio::pin!(stop);
    // One network operation at a time. A newer request or a chat cancel aborts
    // it, so switching chats never leaves an unbounded background job behind.
    let mut inflight: Option<(InflightKind, (String, String), tokio::task::AbortHandle)> = None;
    loop {
        tokio::select! {
            _ = &mut stop => { let _ = handle.shutdown().await; break; }
            outcome = &mut handle => {
                let _ = tx.try_send(UiEvent::Status(format!("Session ended: {outcome:?}")));
                break;
            }
            Some(chat) = history_requests.recv() => {
                let anchor = chat_store::latest_history_anchor(
                    Path::new(SessionOwner::SESSION_DB),
                    &chat,
                )
                .ok()
                .flatten();
                let Some(anchor) = anchor else {
                    let _ = tx.try_send(UiEvent::Status(
                        "No local message to anchor history for this chat".into(),
                    ));
                    continue;
                };
                let client = client_rx.borrow().clone();
                match (client, chat.parse::<Jid>()) {
                    (Some(client), Ok(jid)) => {
                        match client
                            .fetch_message_history(
                                &jid,
                                &anchor.id,
                                anchor.from_me,
                                anchor.timestamp_s,
                                50,
                            )
                            .await
                        {
                            Ok(_) => {
                                let _ = tx.try_send(UiEvent::Status(format!(
                                    "History requested for {chat}; waiting for the phone…"
                                )));
                            }
                            Err(err) => {
                                let _ = tx.try_send(UiEvent::Status(format!(
                                    "History request failed: {err}"
                                )));
                            }
                        }
                    }
                    (None, _) => {
                        let _ = tx.try_send(UiEvent::Status(
                            "History request skipped: session is not connected".into(),
                        ));
                    }
                    (_, Err(err)) => {
                        let _ = tx.try_send(UiEvent::Status(format!(
                            "History request skipped: {err}"
                        )));
                    }
                }
            }
            Some(phone) = open_requests.recv() => {
                let client = client_rx.borrow().clone();
                let Some(client) = client else {
                    let _ = tx.try_send(UiEvent::Status(
                        "Open chat skipped: session is not connected".into(),
                    ));
                    continue;
                };
                match resolve_phone(&client, &phone).await {
                    Ok(jid) => {
                        let chat = jid.to_string();
                        if let Err(err) = chats.record_chat(&chat, now_secs()) {
                            eprintln!("opened chat could not be indexed: {err}");
                            let _ = tx.try_send(UiEvent::Status(format!(
                                "Opened chat could not be indexed: {err}"
                            )));
                            continue;
                        }
                        let _ = tx.try_send(UiEvent::OpenChat { chat });
                    }
                    Err(err) => {
                        let _ = tx.try_send(UiEvent::Status(format!("Open chat failed: {err}")));
                    }
                }
            }
            Some(command) = commands.recv() => {
                let chat = command.to.to_string();
                let client = client_rx.borrow().clone();
                let result = tokio::select! {
                    _ = &mut stop => { let _ = handle.shutdown().await; break; }
                    outcome = &mut handle => {
                        let _ = tx.try_send(UiEvent::Status(format!("Session ended: {outcome:?}")));
                        break;
                    }
                    result = async {
                        match chats.prepare_send(&chat, &command.body) {
                            Err(err) => Err(err.to_string()),
                            Ok(_) => match client {
                                Some(client) => client.send_text(command.to, command.body.clone()).await
                                    .map(|sent| sent.message_id.to_string())
                                    .map_err(|err| err.to_string()),
                                None => Err("Session is not connected".into()),
                            },
                        }
                    } => result,
                };
                if let Ok(id) = &result
                    && let Err(err) = chats.record_local_send(&chat, &command.body, id)
                {
                    eprintln!("sent message could not be indexed: {err}");
                    let _ = tx.try_send(UiEvent::Status(format!(
                        "Sent message could not be indexed: {err}"
                    )));
                }
                // Only one send is pending; the separate one-slot result queue cannot
                // be saturated by low-priority chat or history events.
                results.try_send(SendOutcome { chat, result })
                    .map_err(|err| anyhow::anyhow!("send result could not reach UI: {err}"))?;
            }
            Some(request) = media_requests.recv() => {
                match request {
                    MediaRequest::Cancel { chat } => {
                        let matches = inflight
                            .as_ref()
                            .is_some_and(|(_, (inflight_chat, _), _)| *inflight_chat == chat);
                        if matches && let Some((_, _, handle)) = inflight.take() {
                            handle.abort();
                        }
                    }
                    MediaRequest::Load { chat, id } => {
                        // Newest preview wins: never run two downloads at once.
                        abort_inflight(&mut inflight, &tx);
                        let client = client_rx.borrow().clone();
                        let Some(client) = client else {
                            let _ = tx.try_send(UiEvent::MediaFailed {
                                chat,
                                id,
                                reason: "Not connected".to_owned(),
                                retryable: true,
                            });
                            continue;
                        };
                        let Some(image) = media.get(&chat, &id) else {
                            let _ = tx.try_send(UiEvent::MediaFailed {
                                chat,
                                id,
                                reason: "Image not available in this session (received before restart or not synced)".to_owned(),
                                retryable: false,
                            });
                            continue;
                        };
                        let result_tx = tx.clone();
                        let task_chat = chat.clone();
                        let task_id = id.clone();
                        let task = tokio::spawn(async move {
                            match load_image(client, image).await {
                                Ok(image) => {
                                    let _ = result_tx.try_send(UiEvent::MediaReady {
                                        chat,
                                        id,
                                        width: image.width,
                                        height: image.height,
                                        rgba: image.rgba,
                                    });
                                }
                                Err((reason, retryable)) => {
                                    let _ = result_tx.try_send(UiEvent::MediaFailed {
                                        chat,
                                        id,
                                        reason,
                                        retryable,
                                    });
                                }
                            }
                        });
                        inflight = Some((
                            InflightKind::Load,
                            (task_chat, task_id),
                            task.abort_handle(),
                        ));
                    }
                    MediaRequest::Save { chat, id, path } => {
                        // The explicit export is also one network operation; it
                        // supersedes any preview download in flight.
                        abort_inflight(&mut inflight, &tx);
                        let client = client_rx.borrow().clone();
                        let Some(client) = client else {
                            let _ = tx.try_send(UiEvent::MediaSaveFailed {
                                chat,
                                id,
                                reason: "Not connected".to_owned(),
                            });
                            continue;
                        };
                        let Some(image) = media.get(&chat, &id) else {
                            let _ = tx.try_send(UiEvent::MediaSaveFailed {
                                chat,
                                id,
                                reason: "Image not available in this session (received before restart or not synced)".to_owned(),
                            });
                            continue;
                        };
                        let result_tx = tx.clone();
                        let task_chat = chat.clone();
                        let task_id = id.clone();
                        let task = tokio::spawn(async move {
                            let destination = std::path::PathBuf::from(&path);
                            match save_image(client, image, destination, &chat, &id).await {
                                Ok(bytes) => {
                                    let _ = result_tx.try_send(UiEvent::MediaSaved {
                                        chat,
                                        id,
                                        path,
                                        bytes,
                                    });
                                }
                                Err((reason, _retryable)) => {
                                    let _ = result_tx.try_send(UiEvent::MediaSaveFailed {
                                        chat,
                                        id,
                                        reason,
                                    });
                                }
                            }
                        });
                        inflight = Some((
                            InflightKind::Save,
                            (task_chat, task_id),
                            task.abort_handle(),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_renders_synthetic_payload() {
        let (pixels, size) = qr_pixels("synthetic-pairing-payload").unwrap();
        assert_eq!(pixels.len(), size as usize * size as usize * 3);
        assert!(pixels[..size as usize * 3 * 20].iter().all(|&p| p == 255));
        assert!(pixels.contains(&0));
    }

    #[test]
    fn phone_normalization_keeps_digits_and_drops_prefixes() {
        assert_eq!(
            normalize_phone("+54 9 11 1234-5678"),
            Some("5491112345678".to_owned())
        );
        assert_eq!(
            normalize_phone("0054 9 11 1234 5678"),
            Some("5491112345678".to_owned())
        );
        assert_eq!(normalize_phone("   "), None);
        assert_eq!(normalize_phone("00"), None);
        assert_eq!(
            normalize_phone("(011) 15-1234-5678"),
            Some("0111512345678".to_owned())
        );
    }
}
