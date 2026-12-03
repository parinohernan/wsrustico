use std::collections::{HashMap, VecDeque};

pub const MAX_CHATS: usize = 5_000;
pub const MAX_MESSAGES_PER_CHAT: usize = 100;
pub const MAX_TEXT_CHARS: usize = 2_048;

#[derive(Default)]
pub struct ChatState {
    messages: HashMap<String, VecDeque<ChatEntry>>,
    order: Vec<String>,
}

#[derive(Clone)]
pub struct ChatEntry {
    pub body: String,
    pub outgoing: bool,
    pub id: String,
}

impl ChatState {
    pub fn contains(&self, chat: &str) -> bool {
        self.messages.contains_key(chat)
    }
    pub fn record_chat(&mut self, chat: String) -> bool {
        if chat.is_empty() || self.contains(&chat) || self.messages.len() >= MAX_CHATS {
            return false;
        }
        self.order.push(chat.clone());
        self.messages.insert(chat, VecDeque::new());
        true
    }
    pub fn chats(&self) -> &[String] {
        &self.order
    }
    pub fn record_message(&mut self, chat: String, entry: ChatEntry) -> bool {
        self.record_chat(chat.clone());
        let Some(history) = self.messages.get_mut(&chat) else {
            return false;
        };
        if !entry.id.is_empty() && history.iter().any(|old| old.id == entry.id) {
            return false;
        }
        if history.len() == MAX_MESSAGES_PER_CHAT {
            history.pop_front();
        }
        history.push_back(entry);
        true
    }
    pub fn history(&self, chat: &str) -> Option<&VecDeque<ChatEntry>> {
        self.messages.get(chat)
    }
}

pub fn bounded_text(text: &str) -> String {
    let mut chars = text.chars();
    let body: String = chars.by_ref().take(MAX_TEXT_CHARS).collect();
    if chars.next().is_some() {
        format!("{body}…")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_deduplicates_and_bounds_projection() {
        let mut state = ChatState::default();
        assert!(state.record_chat("a".into()));
        assert!(!state.record_chat("a".into()));
        assert!(state.history("a").is_some());
        assert!(state.history("missing").is_none());
        for i in 0..=MAX_MESSAGES_PER_CHAT {
            assert!(state.record_message(
                "a".into(),
                ChatEntry {
                    body: i.to_string(),
                    outgoing: false,
                    id: i.to_string()
                }
            ));
        }
        assert!(!state.record_message(
            "a".into(),
            ChatEntry {
                body: "duplicate".into(),
                outgoing: false,
                id: "1".into()
            }
        ));
        assert!(state.record_message(
            "b".into(),
            ChatEntry {
                body: "other".into(),
                outgoing: true,
                id: "b".into()
            }
        ));
        assert_eq!(state.history("a").unwrap().len(), MAX_MESSAGES_PER_CHAT);
        assert_eq!(state.history("a").unwrap().front().unwrap().body, "1");
        assert_eq!(state.history("b").unwrap().len(), 1);
        assert_eq!(state.chats(), &["a", "b"]);
    }
}
