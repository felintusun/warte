//! Antigravity (`agy`) binary details, protocol quirks, and tool mappings.

use std::path::Path;
use std::process::Stdio;

use serde_json::Value;

use crate::external::acp::{
    self, AgyArguments, AgyQuestion, AntigravitySessionMeta, RpcError, SessionMeta, SwarmAction,
    SystemPromptMeta, ToolCall,
};
use crate::external::agy;
use crate::external::tool_input::{
    AgentInput, CheckMessagesInput, KnownCall, ListSessionsInput, SendMessageInput,
    StartSessionInput,
};
use crate::external::wire::{Question, QuestionOption, Questions, ToolName};
use crate::ids::SessionId;

use super::parse_arguments;
use crate::acp::listing::DeleteError;

/// The tool agy sees Warte's messaging tool as, by the MCP server's name and the tool's.
const SEND_TOOL: &str = "mcp_warte_send_message";
/// Warte's tool listing the sessions, as agy names it.
const LIST_TOOL: &str = "mcp_warte_list_sessions";
/// Warte's tool checking queued peer messages mid-turn, as agy names it.
const CHECK_TOOL: &str = "mcp_warte_check_messages";
/// Warte's tool starting a new session, as agy names it.
const START_TOOL: &str = "mcp_warte_start_session";

pub(super) const PROGRAM: &str = "agy";
pub(super) const ARGUMENTS: &[&str] = &["acp", "--disable-telemetry"];
pub(super) const INSTALL_HINT: &str = "install it from antigravity.google";
pub(super) const QUOTAS_ARGUMENTS: &[&str] = &["usage", "--json"];

/// Returns the mode agy's own settings file asks for at startup, since `agy acp` opens
/// sessions in `"default"` regardless of its settings file.
pub(super) fn startup_mode() -> Option<String> {
    crate::files::agy_startup_mode()
}

/// Returns Antigravity session metadata opting Warte's tiny messaging MCP server into eager tool
/// loading (agy 1.5.26+ loads client MCP tools lazily otherwise) and carrying any initial reply
/// language instruction via `systemPrompt.append`.
pub(super) fn session_meta(reply_language: Option<crate::tts::SpeechLanguage>) -> SessionMeta {
    let system_prompt = reply_language
        .and_then(crate::tts::SpeechLanguage::reply_instruction)
        .map(|instruction| SystemPromptMeta {
            append: instruction.to_owned(),
        });
    SessionMeta {
        antigravity: AntigravitySessionMeta {
            eager_mcp_servers: vec!["warte".to_owned()],
            system_prompt,
        },
    }
}

/// Returns whether `error` is agy refusing a prompt for want of a valid sign-in.
pub(super) fn sign_in_refused(error: &RpcError) -> bool {
    error.message.contains("UNAUTHENTICATED")
        || error.message.contains("not logged into Antigravity")
        || error.message.contains("Authentication required")
}

/// Maps agy's named tool calls that Warte acts on into [`KnownCall`].
pub(super) fn tool(name: &str, call: &ToolCall) -> Option<KnownCall> {
    let given: AgyArguments = parse_arguments(name, call);
    match name {
        SEND_TOOL => Some(KnownCall::SendMessage(SendMessageInput {
            to: given.to.unwrap_or_default(),
            message: given.message.unwrap_or_default(),
        })),
        LIST_TOOL => Some(KnownCall::ListSessions(ListSessionsInput {})),
        CHECK_TOOL => Some(KnownCall::CheckMessages(CheckMessagesInput {})),
        START_TOOL => given.backend.map(|backend| {
            KnownCall::StartSession(StartSessionInput {
                backend,
                cwd: given.cwd,
                model: given.model,
                prompt: given.prompt,
            })
        }),
        // A swarm's board, read as a message to it.
        "post_message" => Some(KnownCall::SendMessage(SendMessageInput {
            to: "the board".to_owned(),
            message: given.text.unwrap_or_default(),
        })),
        "swarm" if given.action == Some(SwarmAction::Add) => Some(KnownCall::Agent(AgentInput {
            description: "Joins the swarm".to_owned(),
            prompt: given.brief.unwrap_or_default(),
            subagent_type: given.name,
        })),
        "ask_question" => Some(KnownCall::Questions(questions(given.questions))),
        _ => None,
    }
}

/// Maps normalized tool names (lowercased `name` or fallback `title`) specific to agy.
pub(super) fn extra_tool(
    name: &str,
    call: &ToolCall,
    raw: &Value,
    as_known: fn(&KnownCall, Value) -> (ToolName, Value),
) -> Option<(ToolName, Value)> {
    let given: AgyArguments = super::parse_arguments_quiet(call);
    let title = || call.title.clone().unwrap_or_default();
    match name {
        "invoke_subagent" => Some(as_known(
            &KnownCall::Agent(AgentInput {
                description: given
                    .role
                    .or_else(|| given.subagent_name.clone())
                    .unwrap_or_else(title),
                prompt: given.prompt.unwrap_or_default(),
                subagent_type: given.subagent_name,
            }),
            raw.clone(),
        )),
        _ => None,
    }
}

/// Extracts agy's auto-review note from a permission request's `_meta`, if present.
pub(super) fn auto_review_note(asked: &acp::PermissionAsked) -> Option<String> {
    asked
        .permission_meta()
        .and_then(|meta| meta.antigravity)
        .and_then(|ag| ag.auto_review)
        .and_then(|review| {
            review
                .reason
                .as_deref()
                .or_else(|| {
                    review
                        .trigger
                        .as_ref()
                        .and_then(acp::AutoReviewTrigger::label)
                })
                .map(str::trim)
                .filter(|note| !note.is_empty())
                .map(str::to_owned)
        })
}

/// Resolves an agy conversation id by checking its on-disk brain directory.
pub(crate) fn resolve_conversation(id: &SessionId) -> Option<String> {
    agy::brain().and_then(|brain| {
        brain
            .join(id.as_str())
            .is_dir()
            .then(|| id.as_str().to_owned())
    })
}

/// Deletes a saved agy conversation through `agy conversations clean --yes -- <id>`.
pub(crate) async fn delete_session(
    program: &Path,
    id: &SessionId,
    wait: std::time::Duration,
) -> Result<(), DeleteError> {
    let mut command = crate::spawn::command(program);
    command
        .args(["conversations", "clean", "--yes", "--", id.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(wait, command.output())
        .await
        .map_err(|_late| DeleteError::TimedOut)?
        .map_err(DeleteError::Start)?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = stderr.trim();
    let detail = if detail.is_empty() {
        stdout.trim()
    } else {
        detail
    };
    let detail = if detail.is_empty() {
        format!("agy exited with {}", output.status)
    } else {
        detail.to_owned()
    };
    Err(DeleteError::CliFailed(detail))
}

/// Returns agy's questions as Claude Code's AskUserQuestion asks them.
fn questions(asked: Vec<AgyQuestion>) -> Questions {
    Questions {
        questions: asked
            .into_iter()
            .map(|asked| Question {
                question: asked.question,
                header: String::new(),
                options: asked
                    .options
                    .into_iter()
                    .map(|label| QuestionOption {
                        label,
                        description: String::new(),
                        preview: String::new(),
                        rest: serde_json::Map::new(),
                    })
                    .collect(),
                multi_select: asked.is_multi_select,
                rest: serde_json::Map::new(),
            })
            .collect(),
        answers: std::collections::BTreeMap::new(),
        annotations: std::collections::BTreeMap::new(),
        rest: serde_json::Map::new(),
    }
}
