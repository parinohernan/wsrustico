//! UI-side preview state. Slint `Image` is not `Send`, so this cache lives on
//! the UI thread and is shared with the callbacks through `Rc<RefCell<_>>`.
//! Entries are bounded; decoded bytes are dropped on eviction.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Decoded previews kept at once. A 1600 px RGBA preview is at most ~10 MB, so
/// this bounds the UI-side cache instead of letting every viewed image stay.
pub(crate) const MAX_PREVIEWS: usize = 12;

#[derive(Clone)]
pub(crate) enum PreviewState {
    Loading,
    Ready(Image),
    Failed { reason: String, retryable: bool },
}

pub(crate) struct PreviewCache {
    inner: RefCell<PreviewCacheInner>,
}

struct PreviewCacheInner {
    entries: HashMap<(String, String), PreviewState>,
    order: VecDeque<(String, String)>,
}

impl PreviewCache {
    pub(crate) fn new() -> Self {
        Self {
            inner: RefCell::new(PreviewCacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Current state without changing recency, used by the click guard.
    pub(crate) fn peek(&self, chat: &str, id: &str) -> Option<PreviewState> {
        self.inner
            .borrow()
            .entries
            .get(&(chat.to_owned(), id.to_owned()))
            .cloned()
    }

    /// Read and mark as most recently used.
    pub(crate) fn state(&self, chat: &str, id: &str) -> Option<PreviewState> {
        let key = (chat.to_owned(), id.to_owned());
        let mut inner = self.inner.borrow_mut();
        let state = inner.entries.get(&key).cloned()?;
        touch(&mut inner.order, &key);
        Some(state)
    }

    pub(crate) fn set_loading(&self, chat: &str, id: &str) {
        self.insert((chat.to_owned(), id.to_owned()), PreviewState::Loading);
    }

    /// Build a Slint image from the bounded RGBA buffer. A malformed buffer is
    /// an error state instead of a panic.
    pub(crate) fn set_ready(&self, chat: &str, id: &str, width: u32, height: u32, rgba: &[u8]) {
        let expected =
            usize::try_from(u64::from(width) * u64::from(height) * 4).unwrap_or(usize::MAX);
        if width == 0 || height == 0 || rgba.len() != expected {
            self.set_failed(chat, id, "Image data was invalid".to_owned(), true);
            return;
        }
        let image = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            rgba, width, height,
        ));
        self.insert((chat.to_owned(), id.to_owned()), PreviewState::Ready(image));
    }

    pub(crate) fn set_failed(&self, chat: &str, id: &str, reason: String, retryable: bool) {
        self.insert(
            (chat.to_owned(), id.to_owned()),
            PreviewState::Failed { reason, retryable },
        );
    }

    pub(crate) fn remove(&self, chat: &str, id: &str) {
        let key = (chat.to_owned(), id.to_owned());
        let mut inner = self.inner.borrow_mut();
        if inner.entries.remove(&key).is_some() {
            inner.order.retain(|entry| entry != &key);
        }
    }

    /// Drop pending states for a chat the owner left. Ready previews stay until
    /// normal eviction, because they are cheap to reattach and expensive to
    /// fetch again.
    pub(crate) fn clear_loading_for_chat(&self, chat: &str) {
        let mut inner = self.inner.borrow_mut();
        inner.entries.retain(|(entry_chat, _), state| {
            entry_chat != chat || !matches!(state, PreviewState::Loading)
        });
        let order = std::mem::take(&mut inner.order);
        for key in order {
            if inner.entries.contains_key(&key) {
                inner.order.push_back(key);
            }
        }
    }

    fn insert(&self, key: (String, String), state: PreviewState) {
        let mut inner = self.inner.borrow_mut();
        if inner.entries.insert(key.clone(), state).is_none() {
            inner.order.push_back(key.clone());
        }
        touch(&mut inner.order, &key);
        while inner.order.len() > MAX_PREVIEWS {
            if let Some(oldest) = inner.order.pop_front() {
                inner.entries.remove(&oldest);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.borrow().entries.len()
    }
}

fn touch(order: &mut VecDeque<(String, String)>, key: &(String, String)) {
    if let Some(position) = order.iter().position(|entry| entry == key)
        && let Some(entry) = order.remove(position)
    {
        order.push_back(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_evicts_oldest_beyond_the_bound() {
        let cache = PreviewCache::new();
        for index in 0..=MAX_PREVIEWS {
            cache.set_failed("chat", &index.to_string(), "synthetic".to_owned(), true);
        }
        assert_eq!(cache.len(), MAX_PREVIEWS);
        assert!(cache.peek("chat", "0").is_none());
        assert!(cache.peek("chat", &MAX_PREVIEWS.to_string()).is_some());
    }

    #[test]
    fn leaving_a_chat_drops_only_its_pending_state() {
        let cache = PreviewCache::new();
        cache.set_loading("chat", "pending");
        cache.set_failed("chat", "failed", "synthetic".to_owned(), true);
        cache.set_loading("other", "pending");
        cache.clear_loading_for_chat("chat");
        assert!(cache.peek("chat", "pending").is_none());
        assert!(matches!(
            cache.peek("chat", "failed"),
            Some(PreviewState::Failed { .. })
        ));
        assert!(matches!(
            cache.peek("other", "pending"),
            Some(PreviewState::Loading)
        ));
    }
}
