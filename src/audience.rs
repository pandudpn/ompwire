//! Who a gateway answers, and where: one rule for every platform.
//!
//! A transport reads the platform's message into the four facts this module needs (which chat, what
//! kind of chat, who sent it, and whether it was addressed to the bot) and asks [`Audience::admit`].
//! The rule is the same on Telegram and WhatsApp, so it lives here once:
//!
//! - a private chat: the sender must be on the allow list;
//! - a group: the group must be listed, the sender must be on the allow list, and the group's mode
//!   decides: `mention` (an @mention of the bot, a reply to it, or a command meant for it), `all`
//!   (every message), `read` (nothing is answered);
//! - a channel: the channel must be listed and its mode must not be `read`. A channel post has no
//!   person behind it, only the channel; listing a channel is what trusts whoever can post in it.
//!
//! Anyone else gets nothing back. A refusal would tell a stranger a bot answers here.

use crate::config::{Config, value_text};
use std::collections::{BTreeMap, BTreeSet};

pub const PRIVATE: &str = "private";
pub const GROUP: &str = "group";
pub const CHANNEL: &str = "channel";

/// The modes a group or channel can be in.
pub const GROUP_MODES: [&str; 3] = ["mention", "all", "read"];

/// One allow-list entry as text: digits only, so "+62 812-2227" and 628122227 match.
pub fn user_id(value: impl AsRef<str>) -> String {
    value
        .as_ref()
        .chars()
        .filter(char::is_ascii_digit)
        .collect()
}

/// A chat a gateway sends to or listens in: a person, a Telegram group or channel (a negative id,
/// -100...), or a WhatsApp group (...@g.us). The sign and the server are kept.
pub fn chat_id(value: impl AsRef<str>) -> String {
    let text = value.as_ref().trim();
    if text.contains('@') {
        return text.to_string();
    }
    let digits = user_id(text);
    if !digits.is_empty() && text.starts_with('-') {
        format!("-{digits}")
    } else {
        digits
    }
}

#[derive(Clone, Debug)]
pub struct Audience {
    pub allowed: BTreeSet<String>,
    pub chats: BTreeSet<String>,
    pub default_mode: String,
    pub modes: BTreeMap<String, String>,
}

impl Default for Audience {
    fn default() -> Audience {
        Audience {
            allowed: BTreeSet::new(),
            chats: BTreeSet::new(),
            default_mode: "mention".into(),
            modes: BTreeMap::new(),
        }
    }
}

impl Audience {
    pub fn from_config(config: &Config) -> Audience {
        let mode = config
            .str("gateway", "group_mode", "mention")
            .to_lowercase();
        let modes: BTreeMap<String, String> = match config.value("gateway", "group_modes") {
            Some(serde_json::Value::Object(entries)) => entries
                .iter()
                .filter_map(|(chat, value)| {
                    let mode = value_text(value).to_lowercase();
                    is_group_mode(&mode).then(|| (chat_id(chat), mode))
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        Audience {
            allowed: config
                .list("gateway", "allowed_users")
                .into_iter()
                .map(user_id)
                .filter(|user| !user.is_empty())
                .collect(),
            chats: config
                .list("gateway", "groups")
                .into_iter()
                .map(chat_id)
                .filter(|chat| !chat.is_empty())
                .collect(),
            default_mode: if is_group_mode(&mode) {
                mode
            } else {
                "mention".into()
            },
            modes,
        }
    }

    pub fn mode(&self, chat: &str) -> String {
        self.modes
            .get(&chat_id(chat))
            .cloned()
            .unwrap_or_else(|| self.default_mode.clone())
    }

    /// `""` to take the message, otherwise why it is dropped (for the log, never the chat).
    pub fn admit(&self, chat: &str, kind: &str, sender: &str, addressed: bool) -> String {
        if kind == PRIVATE {
            return if self.allowed.contains(sender) {
                String::new()
            } else {
                "sender not allowed".into()
            };
        }
        if !self.chats.contains(&chat_id(chat)) {
            return format!("{kind} not listed");
        }
        let mode = self.mode(chat);
        if mode == "read" {
            return format!("{kind} mode is read");
        }
        if kind == CHANNEL {
            return String::new();
        }
        if !self.allowed.contains(sender) {
            return "sender not allowed".into();
        }
        if mode == "mention" && !addressed {
            return "not addressed".into();
        }
        String::new()
    }
}

fn is_group_mode(mode: &str) -> bool {
    GROUP_MODES.contains(&mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OWNER: &str = "749994884";
    const GROUP_ID: &str = "-1001111";
    const CHANNEL_ID: &str = "-1002222";

    fn audience(mode: &str, chats: &[&str], modes: &[(&str, &str)]) -> Audience {
        Audience {
            allowed: [OWNER.to_string()].into_iter().collect(),
            chats: chats.iter().map(|chat| chat.to_string()).collect(),
            default_mode: mode.to_string(),
            modes: modes
                .iter()
                .map(|(chat, mode)| (chat.to_string(), mode.to_string()))
                .collect(),
        }
    }

    fn gate(mode: &str) -> Audience {
        audience(mode, &[GROUP_ID, CHANNEL_ID], &[])
    }

    #[test]
    fn a_private_chat_from_the_owner_is_taken() {
        assert_eq!(gate("mention").admit(OWNER, PRIVATE, OWNER, false), "");
    }

    #[test]
    fn a_stranger_in_a_private_chat_is_refused() {
        assert_eq!(
            gate("mention").admit("99", PRIVATE, "99", false),
            "sender not allowed"
        );
    }

    #[test]
    fn a_group_message_without_a_mention_is_ignored() {
        assert_eq!(
            gate("mention").admit(GROUP_ID, GROUP, OWNER, false),
            "not addressed"
        );
    }

    #[test]
    fn an_addressed_group_message_is_taken() {
        assert_eq!(gate("mention").admit(GROUP_ID, GROUP, OWNER, true), "");
    }

    #[test]
    fn a_group_that_is_not_listed_is_ignored_even_when_addressed() {
        assert_eq!(
            gate("mention").admit("-1009999", GROUP, OWNER, true),
            "group not listed"
        );
    }

    #[test]
    fn a_member_who_is_not_allowed_cannot_use_the_bot_in_a_listed_group() {
        assert_eq!(
            gate("mention").admit(GROUP_ID, GROUP, "42", true),
            "sender not allowed"
        );
    }

    #[test]
    fn all_answers_every_message_and_read_answers_none() {
        assert_eq!(gate("all").admit(GROUP_ID, GROUP, OWNER, false), "");
        assert_eq!(
            gate("read").admit(GROUP_ID, GROUP, OWNER, true),
            "group mode is read"
        );
    }

    #[test]
    fn a_group_can_have_its_own_mode() {
        let item = audience("mention", &[GROUP_ID], &[(GROUP_ID, "all")]);
        assert_eq!(item.admit(GROUP_ID, GROUP, OWNER, false), "");
        assert_eq!(item.mode(GROUP_ID), "all");
    }

    #[test]
    fn a_listed_channel_post_has_no_sender_and_is_taken_in_all_mode() {
        assert_eq!(gate("all").admit(CHANNEL_ID, CHANNEL, "", false), "");
        assert_eq!(
            gate("read").admit(CHANNEL_ID, CHANNEL, "", false),
            "channel mode is read"
        );
    }

    #[test]
    fn an_unlisted_channel_is_ignored() {
        assert_eq!(
            gate("all").admit("-1003333", CHANNEL, "", false),
            "channel not listed"
        );
    }

    #[test]
    fn a_number_is_its_digits_so_spacing_and_punctuation_do_not_matter() {
        assert_eq!(user_id("+62 812-2227"), "628122227");
        assert_eq!(user_id(""), "");
        assert_eq!(chat_id("-1001234"), "-1001234");
        assert_eq!(chat_id(" -100 1234 "), "-1001234");
        assert_eq!(chat_id("628122227"), "628122227");
        assert_eq!(chat_id("1203630@g.us"), "1203630@g.us");
        assert_eq!(chat_id(""), "");
    }

    #[test]
    fn a_config_block_becomes_the_same_audience() {
        let mut config = Config::default();
        config.set("gateway", "group_mode", json!("ALL"));
        config.set(
            "gateway",
            "allowed_users",
            json!(["+62 812-2227", 1234567, ""]),
        );
        config.set("gateway", "groups", json!(["-1001111", "-1002222@g.us"]));
        config.set(
            "gateway",
            "group_modes",
            json!({"-1001111": "Read", "-1009999": "nonsense", "x": "all"}),
        );

        let audience = Audience::from_config(&config);
        assert_eq!(audience.default_mode, "all");
        assert!(audience.allowed.contains("628122227"));
        assert!(audience.allowed.contains("1234567"));
        assert!(!audience.allowed.contains(""));
        assert!(audience.chats.contains("-1001111"));
        assert!(audience.chats.contains("-1002222@g.us"));
        assert_eq!(
            audience.modes.get("-1001111").map(String::as_str),
            Some("read")
        );
        assert!(!audience.modes.contains_key("-1009999"));
        // a key with no digits is the empty chat id, exactly as the Python mapping produced it
        assert_eq!(audience.modes.get("").map(String::as_str), Some("all"));
    }

    #[test]
    fn an_unknown_default_mode_falls_back_to_mention() {
        let mut config = Config::default();
        config.set("gateway", "group_mode", json!("shout"));
        config.set("gateway", "allowed_users", json!(["1"]));
        config.set("gateway", "groups", json!(["-100"]));
        let audience = Audience::from_config(&config);
        assert_eq!(audience.default_mode, "mention");
        assert_eq!(audience.admit("-100", GROUP, "1", false), "not addressed");
    }
}
