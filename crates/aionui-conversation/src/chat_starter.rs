//! The permission mode with which a chat begins.
//!
//! An assistant remembers the mode that a person has last used with it. Only a
//! chat that a person starts in the window begins with that mode, and only such
//! a chat changes it. All others ask, unless the settings of the assistant fix
//! another mode. A chat made by an agent gets full auto only if the chat of that
//! agent has it.

use aionui_common::ConversationSource;
use aionui_db::models::{AgentMetadataRow, ConversationRow};
use serde_json::Value;

use crate::convert::string_to_enum;
use crate::session_mentions::team_id_from_extra_str;

/// Set to `false` in the `extra` of every chat that no person has started.
pub(crate) const STARTED_BY_PERSON: &str = "started_by_person";

/// Every name under which the Host knows the mode that runs all tools without
/// asking. An agent of the user can have one of its own (`yolo_id`).
const FULL_AUTO_MODES: [&str; 6] = [
    "yolo",
    "yoloNoSandbox",
    "bypassPermissions",
    "agent-full-access",
    "full-access",
    ":danger-full-access",
];

/// Who starts a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatStarter {
    /// A person in the window.
    Person,
    /// The agent of another chat.
    Agent(CallerChat),
    /// A scheduled task, a channel or a team. Also if the Host cannot tell.
    Other,
}

/// The chat whose agent starts a new one, as it is at that moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerChat {
    pub(crate) assistant_id: Option<String>,
    /// `None` if the Host cannot tell. The new chat then asks.
    pub(crate) mode: Option<String>,
    pub(crate) is_full_auto: bool,
}

/// What an assistant says about the mode of its chats.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AssistantMode<'a> {
    pub(crate) assistant_id: &'a str,
    /// Fixed in its settings.
    pub(crate) fixed: Option<&'a str>,
    pub(crate) is_fixed_full_auto: bool,
    /// Last used by a person.
    pub(crate) remembered: Option<&'a str>,
}

impl ChatStarter {
    /// `None` leaves the agent in the mode with which it begins by itself, as
    /// in the first chat of a new user: it asks.
    pub(crate) fn permission(&self, assistant: AssistantMode<'_>) -> Option<String> {
        let mode = match self {
            Self::Person => assistant.fixed.or(assistant.remembered),
            Self::Other => assistant.fixed,
            Self::Agent(caller) if assistant.is_fixed_full_auto && !caller.is_full_auto => caller.mode_for(assistant),
            Self::Agent(caller) => assistant.fixed.or_else(|| caller.mode_for(assistant)),
        };
        mode.map(str::to_owned)
    }
}

impl CallerChat {
    /// The names of the modes differ between agents, so only a chat with the
    /// same assistant can take over the mode.
    fn mode_for(&self, assistant: AssistantMode<'_>) -> Option<&str> {
        self.mode
            .as_deref()
            .filter(|_| self.assistant_id.as_deref() == Some(assistant.assistant_id))
    }
}

/// `default` never counts, although it is the only mode of some agents.
pub(crate) fn is_full_auto(mode: &str, agent: Option<&AgentMetadataRow>) -> bool {
    let own_mode = agent.and_then(|agent| agent.yolo_id.as_deref());
    mode != "default" && (FULL_AUTO_MODES.contains(&mode) || own_mode == Some(mode))
}

/// Whether a mode that is selected in this chat is remembered for the next one.
/// Chats of older versions have no mark. Of those, teams and most channels are
/// known anyway.
pub(crate) fn remembers_permission(chat: &ConversationRow) -> bool {
    let extra = serde_json::from_str::<Value>(&chat.extra).unwrap_or_default();
    let is_from_window = chat
        .source
        .as_deref()
        .is_none_or(|source| matches!(string_to_enum(source), Ok(ConversationSource::Aionui)));
    is_from_window && extra[STARTED_BY_PERSON] != false && team_id_from_extra_str(&chat.extra).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(mode: &str) -> ChatStarter {
        ChatStarter::Agent(CallerChat {
            assistant_id: Some("aelix".into()),
            mode: Some(mode.into()),
            is_full_auto: is_full_auto(mode, None),
        })
    }

    fn assistant<'a>(assistant_id: &'a str, fixed: Option<&'a str>) -> AssistantMode<'a> {
        AssistantMode {
            assistant_id,
            fixed,
            is_fixed_full_auto: fixed.is_some_and(|mode| is_full_auto(mode, None)),
            remembered: Some("remembered"),
        }
    }

    #[test]
    fn only_a_person_begins_with_the_remembered_mode() {
        let auto = assistant("aelix", None);
        assert_eq!(ChatStarter::Person.permission(auto).as_deref(), Some("remembered"));
        assert_eq!(ChatStarter::Other.permission(auto), None);
        assert_eq!(caller("default").permission(assistant("other", None)), None);
    }

    #[test]
    fn a_fixed_mode_counts_whoever_starts_the_chat() {
        for starter in [ChatStarter::Person, ChatStarter::Other, caller("yolo")] {
            for mode in ["yolo", "plan"] {
                let fixed = assistant("aelix", Some(mode));
                assert_eq!(starter.permission(fixed).as_deref(), Some(mode), "{starter:?}");
            }
        }
    }

    #[test]
    fn a_chat_made_by_an_agent_takes_the_mode_of_its_chat() {
        for mode in ["default", "yolo", "acceptEdits"] {
            assert_eq!(caller(mode).permission(assistant("aelix", None)).as_deref(), Some(mode));
            assert_eq!(caller(mode).permission(assistant("other", None)), None);
        }
        let unknown = ChatStarter::Agent(CallerChat::default());
        assert_eq!(unknown.permission(assistant("aelix", None)), None);
    }

    #[test]
    fn a_chat_made_by_an_agent_gets_full_auto_only_if_its_chat_has_it() {
        for fixed in FULL_AUTO_MODES {
            let same = caller("default").permission(assistant("aelix", Some(fixed)));
            assert_eq!(same.as_deref(), Some("default"));
            assert_eq!(caller("default").permission(assistant("other", Some(fixed))), None);
            let full_auto = caller("yolo").permission(assistant("other", Some(fixed)));
            assert_eq!(full_auto.as_deref(), Some(fixed));
        }
        // Fixed modes that ask count in any case.
        assert_eq!(
            caller("default")
                .permission(assistant("other", Some("plan")))
                .as_deref(),
            Some("plan")
        );
        assert_eq!(
            caller("yolo")
                .permission(assistant("aelix", Some("default")))
                .as_deref(),
            Some("default")
        );
    }
}
