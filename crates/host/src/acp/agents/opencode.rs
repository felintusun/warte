//! OpenCode (`opencode`) binary details and tool mappings.

use serde_json::{Map, Value};

use crate::external::acp::{OpencodeArguments, OpencodeQuestionOption, PlanEntry, ToolCall};
use crate::external::tool_input::{
    AgentInput, CheckMessagesInput, KnownCall, ListSessionsInput, SendMessageInput,
    StartSessionInput, TodoWriteInput,
};
use crate::external::wire::{Question, QuestionOption, Questions, ToolName};

pub(super) const PROGRAM: &str = "opencode";
pub(super) const ARGUMENTS: &[&str] = &["acp"];
pub(super) const INSTALL_HINT: &str = "install it from opencode.ai";
pub(super) const EARLY_ARGUMENTS: &[&str] = &["cwd"];

/// Maps opencode's normalized tool names into Warte's known tool cards.
pub(super) fn extra_tool(
    name: &str,
    call: &ToolCall,
    raw: &Value,
    as_known: fn(&KnownCall, Value) -> (ToolName, Value),
    plan_todos: fn(&[PlanEntry]) -> TodoWriteInput,
) -> Option<(ToolName, Value)> {
    let given: OpencodeArguments = super::parse_arguments_quiet(call);
    let title = || call.title.clone().unwrap_or_default();
    match name {
        "todowrite" | "todo_write" => {
            let encoded = serde_json::to_value(plan_todos(&given.todos)).unwrap_or_else(|error| {
                tracing::warn!(%error, tool = %ToolName::TodoWrite, "a tool's input that can't be written");
                raw.clone()
            });
            Some((ToolName::TodoWrite, encoded))
        }
        "task" | "agent" => Some(as_known(
            &KnownCall::Agent(AgentInput {
                description: given.description.unwrap_or_else(title),
                prompt: given.prompt.unwrap_or_default(),
                subagent_type: given.subagent_type,
            }),
            raw.clone(),
        )),
        "warte_send_message" | "mcp__warte__send_message" => Some(as_known(
            &KnownCall::SendMessage(SendMessageInput {
                to: given.to.unwrap_or_default(),
                message: given.message.unwrap_or_default(),
            }),
            raw.clone(),
        )),
        "warte_list_sessions" | "mcp__warte__list_sessions" => Some(as_known(
            &KnownCall::ListSessions(ListSessionsInput {}),
            raw.clone(),
        )),
        "warte_check_messages" | "mcp__warte__check_messages" => Some(as_known(
            &KnownCall::CheckMessages(CheckMessagesInput {}),
            raw.clone(),
        )),
        "warte_start_session" | "mcp__warte__start_session" => given.backend.map(|backend| {
            as_known(
                &KnownCall::StartSession(StartSessionInput {
                    backend,
                    cwd: given.cwd,
                    model: given.model,
                    prompt: given.prompt,
                }),
                raw.clone(),
            )
        }),
        "question" => {
            let questions = Questions {
                questions: given
                    .questions
                    .into_iter()
                    .map(|asked| Question {
                        question: asked.question,
                        header: asked.header,
                        options: asked
                            .options
                            .into_iter()
                            .map(|option| match option {
                                OpencodeQuestionOption::Detailed { label, description } => {
                                    QuestionOption {
                                        label,
                                        description,
                                        preview: String::new(),
                                        rest: Map::new(),
                                    }
                                }
                                OpencodeQuestionOption::Plain(label) => QuestionOption {
                                    label,
                                    description: String::new(),
                                    preview: String::new(),
                                    rest: Map::new(),
                                },
                            })
                            .collect(),
                        multi_select: asked.multiple,
                        rest: Map::new(),
                    })
                    .collect(),
                answers: std::collections::BTreeMap::new(),
                annotations: std::collections::BTreeMap::new(),
                rest: Map::new(),
            };
            Some(as_known(&KnownCall::Questions(questions), raw.clone()))
        }
        _ => None,
    }
}
