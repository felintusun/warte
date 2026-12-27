//! The agents Warte runs over ACP, and what each does its own way.

pub(super) mod agy;
mod cursor;
mod opencode;

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::Value;
use tokio::process::Child;

use crate::external::acp::{self, PlanEntry, RpcError, SessionMeta, ToolCall};
use crate::external::tool_input::{KnownCall, TodoWriteInput};
use crate::external::wire::ToolName;

/// The agents Warte runs through the Agent Client Protocol, and what each does its own way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum Agent {
    Agy,
    Opencode,
    Cursor,
}

impl Agent {
    /// Returns the program that speaks ACP.
    pub(super) fn program(self) -> &'static str {
        match self {
            Self::Agy => agy::PROGRAM,
            Self::Opencode => opencode::PROGRAM,
            Self::Cursor => cursor::PROGRAM,
        }
    }

    /// Returns the arguments that make it speak ACP on stdio.
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Agy => agy::ARGUMENTS,
            Self::Opencode => opencode::ARGUMENTS,
            Self::Cursor => cursor::ARGUMENTS,
        }
    }

    /// Returns how to get it, told when it isn't on PATH.
    pub(super) fn install_hint(self) -> &'static str {
        match self {
            Self::Agy => agy::INSTALL_HINT,
            Self::Opencode => opencode::INSTALL_HINT,
            Self::Cursor => cursor::INSTALL_HINT,
        }
    }

    /// Returns whether the agent loads a session of its own again (`session/load`), so that
    /// Warte can continue it.
    pub(super) fn loads_sessions(self) -> bool {
        match self {
            Self::Agy | Self::Opencode | Self::Cursor => true,
        }
    }

    /// Returns whether resuming a session replays its history over `session/load` because Warte
    /// doesn't read the agent's transcript files directly.
    pub(super) fn resume_replays(self) -> bool {
        match self {
            Self::Agy => false,
            Self::Opencode | Self::Cursor => true,
        }
    }

    /// Returns whether the agent takes `session/fork`.
    pub(super) fn can_fork(self) -> bool {
        self.backend().can_fork()
    }

    pub(super) fn backend(self) -> crate::provider::Backend {
        match self {
            Self::Agy => crate::provider::Backend::Agy,
            Self::Opencode => crate::provider::Backend::Opencode,
            Self::Cursor => crate::provider::Backend::Cursor,
        }
    }

    /// Returns whether it keeps records of the subagents and swarms it starts, which Warte
    /// shows as the session's background tasks (see [`brain`](super::brain)).
    pub(super) fn keeps_subagents(self) -> bool {
        match self {
            Self::Agy => true,
            Self::Opencode | Self::Cursor => false,
        }
    }

    /// Returns whether the agent supports steering a running `session/prompt` turn by sending
    /// another `session/prompt` before the active turn finishes.
    pub(super) fn supports_steering(self) -> bool {
        match self {
            Self::Agy => true,
            Self::Opencode | Self::Cursor => false,
        }
    }

    /// Returns whether the agent answers `GetSettings` / `ApplyFlagSettings` even before a
    /// `thought_level` config option has been announced.
    pub(super) fn reports_settings(self) -> bool {
        match self {
            Self::Agy => true,
            Self::Opencode | Self::Cursor => false,
        }
    }

    /// Returns the mode to apply right after opening a session when the agent ignores its own
    /// settings file on ACP open.
    pub(super) fn startup_mode(self) -> Option<String> {
        match self {
            Self::Agy => agy::startup_mode(),
            Self::Opencode | Self::Cursor => None,
        }
    }

    /// Returns session metadata sent on `session/new`, `session/resume`, `session/load`, and
    /// `session/fork`, if the agent defines any.
    pub(super) fn session_meta(
        self,
        reply_language: Option<crate::tts::SpeechLanguage>,
    ) -> Option<SessionMeta> {
        match self {
            Self::Agy => Some(agy::session_meta(reply_language)),
            Self::Opencode | Self::Cursor => None,
        }
    }

    /// Returns whether [`Self::session_meta`] carries the initial reply language so the first
    /// user prompt doesn't need to repeat it.
    pub(super) fn carries_reply_language_in_meta(self) -> bool {
        match self {
            Self::Agy => true,
            Self::Opencode | Self::Cursor => false,
        }
    }

    /// Extracts an agent-specific review note from a permission request, if any.
    pub(super) fn permission_note(self, asked: &acp::PermissionAsked) -> Option<String> {
        match self {
            Self::Agy => agy::auto_review_note(asked),
            Self::Opencode | Self::Cursor => None,
        }
    }

    /// Returns the arguments that make it print its plan's quotas (see
    /// [`quotas`](super::quotas::quotas)); `None` for an agent with no quotas to say.
    pub(super) fn quotas_arguments(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Agy => Some(agy::QUOTAS_ARGUMENTS),
            Self::Opencode | Self::Cursor => None,
        }
    }

    /// Returns whether it reports its plan's quotas, which the window shows as the plan's
    /// limits.
    pub(super) fn reports_quotas(self) -> bool {
        self.quotas_arguments().is_some()
    }

    /// Returns the arguments it sends with a tool call before the call's own, as opencode
    /// sends the working folder first.
    pub(super) fn early_arguments(self) -> &'static [&'static str] {
        match self {
            Self::Agy | Self::Cursor => &[],
            Self::Opencode => opencode::EARLY_ARGUMENTS,
        }
    }

    /// Starts the agent's `program` in `cwd`, with ACP on its stdio.
    pub(super) fn start(self, program: &Path, cwd: &Path) -> std::io::Result<Child> {
        crate::spawn::command(program)
            .args(self.arguments())
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    }

    /// Returns a tool call named `name` that Warte acts on, as the window knows it: a message,
    /// a list of the sessions, a swarm's new member, a question. `None` for any other, which
    /// the window shows as the agent gives it.
    pub(super) fn tool(self, name: &str, call: &ToolCall) -> Option<KnownCall> {
        match self {
            Self::Agy => agy::tool(name, call),
            Self::Opencode | Self::Cursor => None,
        }
    }

    /// Maps normalized tool names (lowercased `name` or fallback `title`) specific to `self`.
    pub(super) fn extra_tool(
        self,
        name: &str,
        call: &ToolCall,
        raw: &Value,
        as_known: fn(&KnownCall, Value) -> (ToolName, Value),
        plan_todos: fn(&[PlanEntry]) -> TodoWriteInput,
    ) -> Option<(ToolName, Value)> {
        match self {
            Self::Agy => agy::extra_tool(name, call, raw, as_known),
            Self::Opencode => opencode::extra_tool(name, call, raw, as_known, plan_todos),
            Self::Cursor => None,
        }
    }

    /// Returns whether the agent refused a prompt for want of a valid sign-in: by ACP's code,
    /// or in its own words.
    pub(super) fn sign_in_refused(self, error: &RpcError) -> bool {
        error.sign_in_refused()
            || match self {
                Self::Agy => agy::sign_in_refused(error),
                Self::Opencode | Self::Cursor => false,
            }
    }
}

/// Finds `program` on PATH; on Windows npm's `opencode.cmd` too, which Windows runs through its
/// shell.
pub(super) fn on_path(program: &str) -> Option<PathBuf> {
    crate::on_path::find(std::ffi::OsStr::new(program))
}

/// Reads the arguments of tool call `name`, as far as the agent has given them. None yet, or
/// ones Warte can't read (which are logged), read as none.
fn parse_arguments<Arguments>(name: &str, call: &ToolCall) -> Arguments
where
    Arguments: serde::de::DeserializeOwned + Default,
{
    let Some(input) = call.raw_input.clone() else {
        return Arguments::default();
    };
    match serde_json::from_value::<Option<Arguments>>(input) {
        Ok(given) => given.unwrap_or_default(),
        Err(error) => {
            tracing::warn!(%error, tool = name, "a tool's arguments Warte can't read");
            Arguments::default()
        }
    }
}

/// Quiet variant for optional normalized-name extraction where other tools may share a name.
fn parse_arguments_quiet<Arguments>(call: &ToolCall) -> Arguments
where
    Arguments: serde::de::DeserializeOwned + Default,
{
    let Some(input) = call.raw_input.clone() else {
        return Arguments::default();
    };
    serde_json::from_value::<Option<Arguments>>(input)
        .ok()
        .flatten()
        .unwrap_or_default()
}
