use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Per-chat debounce so a burst of messages does not spawn one notification
/// each. Kept on the UI thread; the index remains the durable source of truth.
#[derive(Default)]
pub(crate) struct AlertState {
    last: HashMap<String, Instant>,
}

impl AlertState {
    /// True when an alert for this chat is allowed (at most one per 3s).
    pub(crate) fn allow(&mut self, chat: &str) -> bool {
        let now = Instant::now();
        if self
            .last
            .get(chat)
            .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(3))
        {
            return false;
        }
        self.last.insert(chat.to_owned(), now);
        true
    }
}

/// Best-effort desktop notification. `notify-send` keeps the app free of a DBus
/// dependency; a missing binary or daemon just means no alert, never an error.
pub(crate) fn notify_desktop(summary: &str, body: &str) {
    let summary = summary.to_owned();
    let body = body.to_owned();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("notify-send")
            .arg("--app-name=wsrustico")
            .arg(summary)
            .arg(body)
            .status();
    });
}
