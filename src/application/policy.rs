//! W0 permission model primitives.
//!
//! CLI and MCP clients are deny-by-default: they hold nothing until an explicit
//! `(client, account, chat, capability)` grant exists. The GUI owner bypasses
//! this module and talks to [`ChatService`](crate::application::service::ChatService)
//! directly, so grants only bound non-owner clients.
//!
//! This module is the enforcement primitive; the authenticated local IPC that
//! calls it lands in W5. It performs no I/O and holds no secrets.

use std::collections::HashSet;

/// One thing a non-owner client may be allowed to do with a chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capability {
    Read,
    Media,
    Send,
}

/// The kind of address a chat JID names. Derived from the JID suffix, not from
/// any server round-trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatKind {
    /// A 1:1 chat (`@s.whatsapp.net` or `@lid`).
    Private,
    /// A group (`@g.us`).
    Group,
    /// A newsletter/channel (`@newsletter`).
    Newsletter,
    /// The status feed (`status@broadcast`). Not a conversation.
    StatusBroadcast,
    /// A legacy broadcast list (`@broadcast`, excluding the status feed).
    Broadcast,
    /// Anything else: rejected rather than guessed.
    Unsupported,
}

impl ChatKind {
    pub fn classify(jid: &str) -> Self {
        if jid == "status@broadcast" {
            Self::StatusBroadcast
        } else if jid.ends_with("@g.us") {
            Self::Group
        } else if jid.ends_with("@newsletter") {
            Self::Newsletter
        } else if jid.ends_with("@broadcast") {
            Self::Broadcast
        } else if jid.ends_with("@s.whatsapp.net") || jid.ends_with("@lid") {
            Self::Private
        } else {
            Self::Unsupported
        }
    }

    /// Whether an address may ever be a grant target. The status feed is not a
    /// chat, and an unknown JID is rejected instead of being partially matched.
    pub fn is_addressable(self) -> bool {
        !matches!(self, Self::StatusBroadcast | Self::Unsupported)
    }
}

/// One explicit authorization. There is no wildcard: every field must match.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Grant {
    pub client: String,
    pub account: String,
    pub chat: String,
    pub capability: Capability,
}

/// Why a request was denied. The caller must fail closed on any of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyReason {
    /// The JID is not a supported chat kind.
    UnsupportedChat,
    /// The status feed is never addressable.
    StatusFeed,
    /// Newsletters are read-only and cannot be a send target.
    NotSendable,
    /// No matching grant exists.
    NotGranted,
}

/// The grant set for non-owner clients. Empty by default.
#[derive(Debug, Default)]
pub struct Policy {
    grants: HashSet<Grant>,
}

impl Policy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn grant(&mut self, grant: Grant) {
        self.grants.insert(grant);
    }

    /// Remove a grant. Returns whether it existed.
    pub fn revoke(&mut self, grant: &Grant) -> bool {
        self.grants.remove(grant)
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    /// Authorize one capability for one client/account/chat. Any failure is a
    /// denial; callers must not fall back to a broader rule.
    pub fn authorize(
        &self,
        client: &str,
        account: &str,
        chat: &str,
        capability: Capability,
    ) -> Result<(), DenyReason> {
        let kind = ChatKind::classify(chat);
        match kind {
            ChatKind::StatusBroadcast => return Err(DenyReason::StatusFeed),
            ChatKind::Unsupported => return Err(DenyReason::UnsupportedChat),
            _ => {}
        }
        if capability == Capability::Send && kind == ChatKind::Newsletter {
            return Err(DenyReason::NotSendable);
        }
        let requested = Grant {
            client: client.to_owned(),
            account: account.to_owned(),
            chat: chat.to_owned(),
            capability,
        };
        if self.grants.contains(&requested) {
            Ok(())
        } else {
            Err(DenyReason::NotGranted)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(client: &str, chat: &str, capability: Capability) -> Grant {
        Grant {
            client: client.to_owned(),
            account: "owner".to_owned(),
            chat: chat.to_owned(),
            capability,
        }
    }

    #[test]
    fn empty_policy_denies_everything() {
        let policy = Policy::new();
        assert!(policy.is_empty());
        assert_eq!(
            policy.authorize("mcp", "owner", "5511@s.whatsapp.net", Capability::Read),
            Err(DenyReason::NotGranted)
        );
    }

    #[test]
    fn read_grant_does_not_imply_media_or_send() {
        let chat = "5511@s.whatsapp.net";
        let mut policy = Policy::new();
        policy.grant(grant("cli", chat, Capability::Read));
        assert_eq!(
            policy.authorize("cli", "owner", chat, Capability::Read),
            Ok(())
        );
        assert_eq!(
            policy.authorize("cli", "owner", chat, Capability::Media),
            Err(DenyReason::NotGranted)
        );
        assert_eq!(
            policy.authorize("cli", "owner", chat, Capability::Send),
            Err(DenyReason::NotGranted)
        );
        // A different client or account never inherits the grant.
        assert_eq!(
            policy.authorize("mcp", "owner", chat, Capability::Read),
            Err(DenyReason::NotGranted)
        );
        assert_eq!(
            policy.authorize("cli", "other", chat, Capability::Read),
            Err(DenyReason::NotGranted)
        );
    }

    #[test]
    fn groups_and_newsletters_need_an_explicit_grant() {
        let group = "123@g.us";
        let channel = "456@newsletter";
        let mut policy = Policy::new();
        assert_eq!(
            policy.authorize("cli", "owner", group, Capability::Read),
            Err(DenyReason::NotGranted)
        );
        policy.grant(grant("cli", group, Capability::Read));
        policy.grant(grant("cli", channel, Capability::Read));
        assert_eq!(
            policy.authorize("cli", "owner", group, Capability::Read),
            Ok(())
        );
        assert_eq!(
            policy.authorize("cli", "owner", channel, Capability::Read),
            Ok(())
        );
    }

    #[test]
    fn newsletters_can_never_be_a_send_target() {
        let channel = "456@newsletter";
        let mut policy = Policy::new();
        policy.grant(grant("cli", channel, Capability::Send));
        assert_eq!(
            policy.authorize("cli", "owner", channel, Capability::Send),
            Err(DenyReason::NotSendable)
        );
    }

    #[test]
    fn status_feed_and_unknown_jids_are_rejected() {
        let mut policy = Policy::new();
        policy.grant(grant("cli", "status@broadcast", Capability::Read));
        policy.grant(grant("cli", "not-a-jid", Capability::Read));
        assert_eq!(
            policy.authorize("cli", "owner", "status@broadcast", Capability::Read),
            Err(DenyReason::StatusFeed)
        );
        assert_eq!(
            policy.authorize("cli", "owner", "not-a-jid", Capability::Read),
            Err(DenyReason::UnsupportedChat)
        );
    }

    #[test]
    fn revoke_removes_the_grant() {
        let chat = "5511@s.whatsapp.net";
        let mut policy = Policy::new();
        let g = grant("cli", chat, Capability::Send);
        policy.grant(g.clone());
        assert_eq!(
            policy.authorize("cli", "owner", chat, Capability::Send),
            Ok(())
        );
        assert!(policy.revoke(&g));
        assert!(!policy.revoke(&g));
        assert_eq!(
            policy.authorize("cli", "owner", chat, Capability::Send),
            Err(DenyReason::NotGranted)
        );
    }
}
