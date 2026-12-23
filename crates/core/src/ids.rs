//! The ids Warte gives every program's sessions, calls, messages and requests in the same terms,
//! whichever program they come from.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

/// A session, as Claude Code names its transcript (`<id>.jsonl`) and takes it in `--resume`: a
/// UUID. Ids come from file names and records other processes write, and end up on `claude`'s
/// command line and in paths, so anything else (a file named `--settings=….jsonl`, a `../`) is
/// refused where it enters.
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize, derive_more::Display,
)]
#[serde(try_from = "String")]
pub struct SessionId(#[cfg_attr(test, generator(crate::ipc::generate::session_id_text()))] String);

#[derive(Debug, thiserror::Error)]
#[error("{0:?} isn't a session id")]
pub struct NotASessionId(String);

impl TryFrom<String> for SessionId {
    type Error = NotASessionId;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        // Of the forms uuid parses, only the hyphenated one is 36 characters long.
        if id.len() == 36 && uuid::Uuid::try_parse(&id).is_ok() {
            Ok(Self(id))
        } else {
            Err(NotASessionId(id))
        }
    }
}

impl From<uuid::Uuid> for SessionId {
    fn from(id: uuid::Uuid) -> Self {
        Self(id.hyphenated().to_string())
    }
}

/// The namespace of the name-based ids Warte gives sessions whose program's own id isn't a
/// UUID. Changing it changes those sessions' ids, and their Changes snapshots are lost.
const EXTERNAL_SESSIONS: uuid::Uuid = uuid::uuid!("cc254ad2-efe7-47f0-a854-d03ab1b39064");

impl SessionId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Makes a fresh id for a session started or forked here. Claude Code takes it with
    /// `--session-id`, so that it is known before the session's first prompt.
    pub fn new_random() -> Self {
        Self::from(uuid::Uuid::new_v4())
    }

    /// Returns the id Warte keeps for a session `backend` names `raw_id`: the id itself where
    /// it is a UUID (Claude Code's, agy's), else a name-based UUID made from it (opencode's).
    pub fn for_external(backend: crate::provider::Backend, raw_id: &str) -> Self {
        if let Ok(uuid) = Self::try_from(raw_id.to_owned()) {
            return uuid;
        }
        let name = format!("{}:{raw_id}", <&'static str>::from(backend));
        Self::from(uuid::Uuid::new_v5(&EXTERNAL_SESSIONS, name.as_bytes()))
    }
}

/// A tool call, which permission requests and results refer back to.
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Deserialize,
    Serialize,
    derive_more::From,
    derive_more::Display,
)]
#[serde(transparent)]
pub struct ToolUseId(String);

/// An API message, whose stream events and complete copy arrive separately.
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Deserialize,
    Serialize,
    derive_more::From,
)]
#[serde(transparent)]
pub struct MessageId(String);

/// A control request, either way: its answer names it. Always non-empty.
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize, derive_more::Display,
)]
#[serde(try_from = "String")]
pub struct RequestId(#[cfg_attr(test, generator(crate::ipc::generate::non_empty_text()))] String);

#[derive(Debug, thiserror::Error)]
#[error("a request id cannot be empty")]
pub struct NotARequestId;

impl TryFrom<String> for RequestId {
    type Error = NotARequestId;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if id.trim().is_empty() {
            Err(NotARequestId)
        } else {
            Ok(Self(id))
        }
    }
}

/// Which internal caller minted a local [`RequestId`], ensuring non-empty ids without
/// formatting raw strings at call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Gui,
    UsageInit,
    UsageQuery,
    DefaultsInit,
    AcpMessage(crate::provider::Backend),
    AcpForm(crate::provider::Backend),
    AcpPermission(crate::provider::Backend),
}

impl RequestId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Mints a guaranteed non-empty [`RequestId`] for an internal request.
    pub fn local(kind: RequestKind, seq: u64) -> Self {
        let text = match kind {
            RequestKind::Gui => format!("gui_{seq}"),
            RequestKind::UsageInit => "u_init".to_owned(),
            RequestKind::UsageQuery => "u_usage".to_owned(),
            RequestKind::DefaultsInit => "d_init".to_owned(),
            RequestKind::AcpMessage(backend) => format!("{}-message-{seq}", backend.agent()),
            RequestKind::AcpForm(backend) => format!("{}-form-{seq}", backend.agent()),
            RequestKind::AcpPermission(backend) => format!("{}-permission-{seq}", backend.agent()),
        };
        Self(text)
    }

    /// Mints a permission [`RequestId`] tied to `tool` (used by the scripted demo).
    pub fn for_tool_use(tool: &ToolUseId) -> Self {
        Self(format!("perm_{tool}"))
    }
}

/// A prompt the window sent; Claude Code names it in the `command_lifecycle` lines that tell
/// how far it got.
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, derive_more::Display)]
#[serde(transparent)]
pub struct PromptId(#[cfg_attr(test, generator(crate::ipc::generate::uuid()))] uuid::Uuid);

#[derive(Debug, thiserror::Error)]
#[error("invalid prompt id")]
pub struct NotAPromptId(#[from] uuid::Error);

impl std::str::FromStr for PromptId {
    type Err = NotAPromptId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(Self(uuid::Uuid::try_parse(text)?))
    }
}

impl PromptId {
    /// Makes an id no other prompt has.
    pub fn new_random() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

/// Identifies one speech-output utterance between `App` and the desktop seat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, derive_more::Display)]
pub struct SpeechId(u64);

impl SpeechId {
    /// Returns the next utterance id.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Identifies one microphone dictation recording between `App` and the desktop seat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, derive_more::Display)]
pub struct DictationId(u64);

impl DictationId {
    /// Returns the next dictation id.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Identifies one shown conversation for asynchronous image decoding; bumped on reset so stale
/// jobs are cancelled and late results ignored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SessionGen(u64);

impl SessionGen {
    /// Returns the next conversation generation.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Identifies an open session pane within one window, never reused after the pane closes.
/// Formatted with a `pane-` prefix when crossing a frontend boundary so it cannot be confused
/// with a list index or a session UUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaneId(NonZeroU64);

#[derive(Debug, thiserror::Error)]
pub enum NotAPaneId {
    #[error("{0:?} isn't a pane id")]
    MissingPrefix(String),
    #[error("{text:?} isn't a pane id")]
    InvalidNumber {
        text: String,
        #[source]
        source: std::num::ParseIntError,
    },
}

impl PaneId {
    /// The first pane a window opens.
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    /// Returns the next pane id in sequence.
    #[must_use]
    pub const fn next(self) -> Self {
        match self.0.checked_add(1) {
            Some(next) => Self(next),
            None => Self::FIRST,
        }
    }
}

impl std::fmt::Display for PaneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pane-{}", self.0)
    }
}

impl std::str::FromStr for PaneId {
    type Err = NotAPaneId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let number = text
            .strip_prefix("pane-")
            .ok_or_else(|| NotAPaneId::MissingPrefix(text.to_owned()))?;
        let raw = number
            .parse::<NonZeroU64>()
            .map_err(|source| NotAPaneId::InvalidNumber {
                text: text.to_owned(),
                source,
            })?;
        Ok(Self(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_id_formats_and_parses_with_prefix() {
        let first = PaneId::FIRST;
        let second = first.next();
        assert_eq!(first.to_string(), "pane-1");
        assert_eq!(second.to_string(), "pane-2");
        assert_eq!("pane-1".parse::<PaneId>().expect("valid"), first);
        assert_eq!("pane-2".parse::<PaneId>().expect("valid"), second);
        for bad in [
            "",
            "1",
            "pane-0",
            "pane--1",
            "pane-abc",
            "col-1",
            "550e8400-e29b-41d4-a716-446655440000",
        ] {
            assert!(bad.parse::<PaneId>().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn request_id_rejects_empty_and_blank_strings() {
        assert!(RequestId::try_from(String::new()).is_err());
        assert!(RequestId::try_from("   \t\n".to_owned()).is_err());
        let valid = RequestId::try_from("req-1".to_owned()).expect("non-empty id");
        assert_eq!(valid.as_str(), "req-1");

        let from_empty_json: Result<RequestId, _> = serde_json::from_str("\"\"");
        assert!(from_empty_json.is_err());
        let from_blank_json: Result<RequestId, _> = serde_json::from_str("\"   \"");
        assert!(from_blank_json.is_err());
        let from_valid_json: RequestId = serde_json::from_str("\"gui_4\"").expect("valid id");
        assert_eq!(from_valid_json, RequestId::local(RequestKind::Gui, 4));
    }
}
