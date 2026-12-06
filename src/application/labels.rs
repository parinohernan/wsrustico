use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};

use super::chat_store::jid_user;

/// A chat identifier paired with the text the sidebar shows for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatItem {
    pub jid: String,
    pub label: String,
    /// True when the chat has unread live messages.
    pub unread: bool,
}

/// Longest display name kept. Long subjects are elided by the UI anyway.
const MAX_NAME_CHARS: usize = 100;
/// Digits kept from a group/channel id when there is nothing better to show.
const PLACEHOLDER_TAIL: usize = 6;

/// Display names and phone numbers used to label chats.
///
/// Names are learned for free from history sync, incoming push names, group
/// subjects and channel metadata, then cached in a private file so a restart
/// does not refetch them. Phone numbers come from the SDK's persisted
/// LID -> phone mapping, so `@lid` chats resolve without the network.
#[derive(Default)]
pub struct Labels {
    names: HashMap<String, String>,
    phones: HashMap<String, String>,
}

impl Labels {
    pub fn load(db_path: &Path, names_path: &Path) -> Self {
        Self {
            names: load_names(names_path),
            phones: load_phones(db_path).unwrap_or_default(),
        }
    }

    pub fn name(&self, jid: &str) -> Option<&str> {
        self.names
            .get(jid)
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }

    /// Record names for the given chats. Returns how many changed.
    pub fn insert(&mut self, names: impl IntoIterator<Item = (String, String)>) -> usize {
        let mut changed = 0;
        for (jid, name) in names {
            let name = sanitize(&name);
            if jid.is_empty() || name.is_empty() {
                continue;
            }
            if self.name(&jid) != Some(name.as_str()) {
                self.names.insert(jid, name);
                changed += 1;
            }
        }
        changed
    }

    /// Priority: learned name, then phone number, then a readable placeholder.
    /// A named chat keeps its number visible in parentheses when one is known.
    pub fn label(&self, jid: &str) -> String {
        let phone = self.phone(jid);
        if let Some(name) = self.name(jid) {
            return match phone {
                Some(phone) => format!("{name} ({phone})"),
                None => name.to_owned(),
            };
        }
        if let Some(phone) = phone {
            return phone.to_owned();
        }
        placeholder(jid)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut pairs: Vec<(&String, &String)> = self.names.iter().collect();
        pairs.sort();
        let mut body = String::new();
        for (jid, name) in pairs {
            body.push_str(jid);
            body.push('\t');
            body.push_str(name);
            body.push('\n');
        }
        super::chat_store::write_private(path, &body)
    }

    fn phone<'a>(&'a self, jid: &'a str) -> Option<&'a str> {
        let (user, server) = split_jid(jid);
        match server {
            Some("s.whatsapp.net") => Some(user),
            Some("lid") => self.phones.get(user).map(String::as_str),
            _ => None,
        }
    }
}

fn load_names(path: &Path) -> HashMap<String, String> {
    let Ok(body) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    body.lines()
        .filter_map(|line| {
            let (jid, name) = line.split_once('\t')?;
            let (jid, name) = (jid.trim(), name.trim());
            (!jid.is_empty() && !name.is_empty()).then(|| (jid.to_owned(), name.to_owned()))
        })
        .collect()
}

fn load_phones(db_path: &Path) -> Result<HashMap<String, String>> {
    if !db_path.exists() {
        return Ok(HashMap::new());
    }
    use diesel::prelude::*;

    #[derive(diesel::QueryableByName)]
    struct MappingRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        lid: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        phone_number: String,
    }

    let url = db_path
        .to_str()
        .context("session database path is not valid UTF-8")?;
    let mut connection = diesel::sqlite::SqliteConnection::establish(url)
        .context("open session database for phone mapping")?;
    diesel::sql_query("PRAGMA busy_timeout = 5000")
        .execute(&mut connection)
        .context("set session database busy timeout")?;
    let rows: Vec<MappingRow> = diesel::sql_query("SELECT lid, phone_number FROM lid_pn_mapping")
        .load(&mut connection)
        .context("read lid/phone mapping")?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let lid = jid_user(&row.lid);
            let phone = jid_user(&row.phone_number);
            (!lid.is_empty() && !phone.is_empty()).then_some((lid, phone))
        })
        .collect())
}

/// Split a JID into its user part and server, dropping any device suffix.
fn split_jid(jid: &str) -> (&str, Option<&str>) {
    match jid.split_once('@') {
        Some((user, server)) => {
            let user = user.split(':').next().unwrap_or(user);
            (user, Some(server))
        }
        None => (jid, None),
    }
}

fn placeholder(jid: &str) -> String {
    let (user, server) = split_jid(jid);
    match server {
        Some("g.us") => format!("Grupo {}", tail(user)),
        Some("newsletter") => format!("Canal {}", tail(user)),
        // A LID without a phone mapping still gets its stable digits instead of
        // the raw `@lid` address.
        _ => user.to_owned(),
    }
}

fn tail(user: &str) -> String {
    let count = user.chars().count();
    user.chars()
        .skip(count.saturating_sub(PLACEHOLDER_TAIL))
        .collect()
}

/// Push names and subjects may carry control characters or tabs; keep the
/// contents but make the value safe for both the UI and the names file.
fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_NAME_CHARS)
        .collect();
    cleaned.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_file() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "wsrustico-labels-{}-{}.txt",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn label_priority_is_name_then_phone_then_placeholder() {
        let mut labels = Labels::default();
        labels
            .phones
            .insert("111".to_owned(), "5491100000000".to_owned());
        assert_eq!(labels.label("222@s.whatsapp.net"), "222");
        assert_eq!(labels.label("111@lid"), "5491100000000");
        assert_eq!(labels.label("999@lid"), "999");
        assert_eq!(labels.label("120363000000000001@g.us"), "Grupo 000001");
        assert_eq!(
            labels.label("120363000000000001@newsletter"),
            "Canal 000001"
        );
        assert_eq!(
            labels.insert([("111@lid".to_owned(), "  Ana\t".to_owned())]),
            1
        );
        assert_eq!(labels.label("111@lid"), "Ana (5491100000000)");
        assert_eq!(labels.insert([("111@lid".to_owned(), "Ana".to_owned())]), 0);
        assert_eq!(labels.label("111@lid"), "Ana (5491100000000)");
        // A name on a chat without a phone number stays bare.
        labels.insert([("a@g.us".to_owned(), "Familia".to_owned())]);
        assert_eq!(labels.label("a@g.us"), "Familia");
    }

    #[test]
    fn names_round_trip_through_a_private_file() {
        let path = temp_file();
        let mut labels = Labels::default();
        labels.insert([("a@g.us".to_owned(), "Familia".to_owned())]);
        labels.save(&path).unwrap();
        let loaded = Labels {
            names: load_names(&path),
            phones: HashMap::new(),
        };
        assert_eq!(loaded.label("a@g.us"), "Familia");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_database_and_names_file_resolve_offline() {
        let labels = Labels::load(&temp_file(), &temp_file());
        assert_eq!(labels.label("123@s.whatsapp.net"), "123");
    }
}
