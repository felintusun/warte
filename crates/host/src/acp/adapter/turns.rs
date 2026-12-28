//! Turn lifecycle, prompt queueing, and mid-turn steering for an ACP session.

use std::collections::HashMap;

use serde_json::Value;

use crate::agent::{Command, Event};
use crate::app::Mode;
use crate::external::acp::{self, Prompted, RpcError, StopReason, ToolCall, ToolStatus};
use crate::external::wire::{
    self, ApiMessage, AssistantError, ContentBlock, ModelUsage, ResultKind, System, TurnResult,
    Usage,
};
use crate::ids::{MessageId, PromptId};
use crate::sessions::LiveStatus;

use super::calls::{CallState, Entry};
use super::peers::MAX_COALESCED_PEER_BYTES;
use super::usage::is_quota_exhausted;
use super::{Adapter, Asked, Effect, RpcId};
use crate::acp::outbox::acp_peer_prompt;

/// Maximum bytes of `!` shell rows included as context on the next model prompt (the window
/// transcript keeps the full captured output).
const MAX_MODEL_SHELL_BYTES: usize = 16 * 1024;

/// Why a prompt's turn failed, as the window is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure<'a> {
    /// The agent said why, and the window shows its words.
    Said(&'a str),
    /// The agent's sign-in was refused, and the window offers to sign in and try again.
    SignIn(&'a str),
}

/// How a main-session prompt turn finished.
#[derive(Debug, Clone, Copy)]
pub(super) enum TurnOutcome<'a> {
    Completed(&'a Prompted),
    Failed(Failure<'a>),
}

/// Whether a batch being steered just arrived (needs `Queued` emitted first) or was popped from
/// `self.queue` (already marked `Queued`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SteerSource {
    Fresh,
    FromQueue,
}

/// Whether a prompt turn is running on the main session, and whether a single mid-turn steer is
/// awaiting handoff acknowledgment.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum Turn {
    #[default]
    Idle,
    /// A single `session/prompt` owns the active turn.
    Running { owner: RpcId },
    /// One mid-turn steer (`owner`) was sent while `previous` was running and hasn't been
    /// acknowledged yet. Further prompts wait in `queue` until `previous` hands off or `owner`
    /// is refused.
    Steering {
        previous: RpcId,
        owner: RpcId,
        /// Kept while unacknowledged so refusal can restore the queue and acceptance can emit
        /// `CommandLifecycle::Started`.
        pending: Vec<Queued>,
        /// Reply language carried by this steer, committed to `announced_reply_language` only
        /// once the steer is accepted.
        reply_language: Option<crate::tts::SpeechLanguage>,
    },
}

/// Something to be prompted with once the agent is free (or steered into a running turn).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Queued {
    /// The user's prompt, keeping attached images and recent `!` shell rows separate from
    /// editable text.
    User {
        id: PromptId,
        shell_rows: Vec<String>,
        images: Vec<acp::PromptBlock>,
        text: String,
    },
    /// Another session's message, in its envelope.
    Peer { id: PromptId, envelope: String },
}

impl Adapter {
    pub(super) fn is_busy(&self) -> bool {
        matches!(self.turn, Turn::Running { .. } | Turn::Steering { .. })
    }

    /// Returns whether the agent can accept a steered `session/prompt` mid-turn right now.
    /// At most one unacknowledged steer may be in flight, and agy rejects steering while a
    /// permission or form prompt is waiting for the user.
    pub(super) fn can_steer_now(&self) -> bool {
        self.agent.supports_steering()
            && matches!(self.turn, Turn::Running { .. })
            && self.acp_session().is_some()
            && self.permissions.is_empty()
            && self.forms.is_empty()
    }

    /// Returns the session's live status for its published record.
    pub(in crate::acp) fn status(&self) -> LiveStatus {
        let waiting =
            !self.permissions.is_empty() || !self.waiting.is_empty() || !self.forms.is_empty();
        match (waiting, &self.turn) {
            (true, _) => LiveStatus::Waiting,
            (false, Turn::Running { .. } | Turn::Steering { .. }) => LiveStatus::Busy,
            (false, Turn::Idle) => LiveStatus::Idle,
        }
    }

    /// Enqueues or immediately steers/starts a user prompt.
    pub(super) fn enqueue_user_prompt(
        &mut self,
        id: PromptId,
        shell_rows: Vec<String>,
        images: &[wire::ImageBlock],
        text: String,
    ) -> Vec<Effect> {
        let image_blocks = command_image_blocks(images);
        if image_blocks.is_empty() && text.is_empty() {
            return Vec::new();
        }
        let queued = Queued::User {
            id,
            shell_rows,
            images: image_blocks,
            text,
        };
        if self.can_steer_now() && self.queue.is_empty() {
            self.steer_batch(vec![queued], SteerSource::Fresh)
        } else {
            self.queue.push_back(queued);
            if self.is_busy() {
                vec![Effect::ToWindow(Event::CommandLifecycle {
                    prompt: id,
                    state: wire::CommandState::Queued,
                })]
            } else {
                self.next_turn()
            }
        }
    }

    /// Handles a JSON-RPC result for a `session/prompt` request.
    pub(super) fn prompt_answered(&mut self, rpc_id: RpcId, result: Value) -> Vec<Effect> {
        let mut effects = Vec::new();
        match std::mem::take(&mut self.turn) {
            Turn::Steering {
                previous,
                owner,
                pending,
                reply_language,
            } if previous == rpc_id => {
                // Handoff acknowledged: commit the steered prompt(s) as Started and steer any
                // newly queued prompt.
                effects.extend(self.commit_accepted_steer(&pending, reply_language));
                self.turn = Turn::Running { owner };
                effects.extend(self.steer_queued());
                return effects;
            }
            Turn::Steering {
                owner,
                pending,
                reply_language,
                ..
            } if owner == rpc_id => {
                effects.extend(self.commit_accepted_steer(&pending, reply_language));
                self.turn = Turn::Idle;
            }
            Turn::Running { owner } if owner == rpc_id => {
                self.turn = Turn::Idle;
            }
            other @ (Turn::Idle | Turn::Running { .. } | Turn::Steering { .. }) => {
                self.turn = other;
                return Vec::new();
            }
        }
        match serde_json::from_value::<Prompted>(result) {
            Ok(prompted) => effects.extend(self.turn_ended(TurnOutcome::Completed(&prompted))),
            Err(error) => {
                let said = format!("its answer to the prompt can't be read: {error}");
                effects.extend(self.turn_ended(TurnOutcome::Failed(Failure::Said(&said))));
            }
        }
        effects
    }

    /// Handles a JSON-RPC error for a `session/prompt` request.
    pub(super) fn prompt_refused(&mut self, rpc_id: RpcId, error: &RpcError) -> Vec<Effect> {
        let message = error.message.as_str();
        match std::mem::take(&mut self.turn) {
            Turn::Steering {
                previous,
                owner,
                pending,
                ..
            } if owner == rpc_id => {
                // The agent refused a mid-turn steer (for example because a permission prompt
                // opened concurrently): restore the active turn owner and re-queue the batch.
                // Because `Started` and `announced_reply_language` weren't committed yet, the
                // prompt stays `Queued` (editable/cancellable) and keeps any language directive.
                self.turn = Turn::Running { owner: previous };
                for item in pending.into_iter().rev() {
                    self.queue.push_front(item);
                }
                tracing::debug!(
                    message,
                    agent = %self.agent,
                    "mid-turn steer refused; re-queued for next turn"
                );
                return Vec::new();
            }
            Turn::Steering {
                previous,
                owner,
                pending,
                reply_language,
            } if previous == rpc_id => {
                let mut effects = self.commit_accepted_steer(&pending, reply_language);
                self.turn = Turn::Running { owner };
                effects.extend(self.steer_queued());
                return effects;
            }
            Turn::Running { owner } if owner == rpc_id => {
                self.turn = Turn::Idle;
            }
            other @ (Turn::Idle | Turn::Running { .. } | Turn::Steering { .. }) => {
                self.turn = other;
                return Vec::new();
            }
        }
        let failure = if self.agent.sign_in_refused(error) {
            Failure::SignIn(message)
        } else {
            Failure::Said(message)
        };
        self.turn_ended(TurnOutcome::Failed(failure))
    }

    /// Commits a steered batch once the agent has accepted it: emits `Started` for every item
    /// and updates `announced_reply_language` if the batch carried a user prompt.
    fn commit_accepted_steer(
        &mut self,
        batch: &[Queued],
        reply_language: Option<crate::tts::SpeechLanguage>,
    ) -> Vec<Effect> {
        if matches!(batch.first(), Some(Queued::User { .. })) {
            self.announced_reply_language = reply_language;
        }
        lifecycle_effects(batch, wire::CommandState::Started)
    }

    /// Steers queued item(s) into the running turn once blocking permissions/forms or a prior
    /// steer handoff have cleared.
    pub(super) fn steer_queued(&mut self) -> Vec<Effect> {
        if !self.can_steer_now() {
            return Vec::new();
        }
        let batch = self.pop_next_batch();
        if batch.is_empty() {
            return Vec::new();
        }
        self.steer_batch(batch, SteerSource::FromQueue)
    }

    /// Pops the next prompt batch from `self.queue`: one user prompt, or consecutive peer
    /// messages at the front of the queue up to [`MAX_COALESCED_PEER_BYTES`].
    fn pop_next_batch(&mut self) -> Vec<Queued> {
        let Some(first) = self.queue.pop_front() else {
            return Vec::new();
        };
        let mut bytes = match &first {
            Queued::Peer { envelope, .. } => envelope.len(),
            Queued::User { .. } => return vec![first],
        };
        let mut batch = vec![first];
        while let Some(Queued::Peer { envelope, .. }) = self.queue.front() {
            let next_bytes = bytes.saturating_add(envelope.len()).saturating_add(2);
            if next_bytes > MAX_COALESCED_PEER_BYTES {
                break;
            }
            if let Some(next) = self.queue.pop_front() {
                bytes = next_bytes;
                batch.push(next);
            }
        }
        batch
    }

    /// Steers `batch` into the active `session/prompt` turn by sending another `session/prompt`
    /// and moving into [`Turn::Steering`] until the previous owner acknowledges handoff.
    /// `CommandLifecycle::Started` and `announced_reply_language` are held until acceptance so a
    /// refused steer stays `Queued` and preserves any language switch.
    pub(super) fn steer_batch(&mut self, batch: Vec<Queued>, source: SteerSource) -> Vec<Effect> {
        let Some(session) = self.acp_session().map(str::to_owned) else {
            return Vec::new();
        };
        let Turn::Running { owner: previous } = self.turn else {
            return Vec::new();
        };
        if batch.is_empty() {
            return Vec::new();
        }
        let mut effects = match source {
            SteerSource::Fresh => lifecycle_effects(&batch, wire::CommandState::Queued),
            SteerSource::FromQueue => Vec::new(),
        };
        let prompt = self.build_prompt_blocks(&batch);
        let reply_language = self.reply_language;
        let (rpc_id, req) = self.request_with_id(
            acp::ClientCall::Prompt(acp::PromptParams {
                session_id: session,
                prompt,
            }),
            Asked::Prompt,
        );
        self.turn = Turn::Steering {
            previous,
            owner: rpc_id,
            pending: batch,
            reply_language,
        };
        effects.push(req);
        effects
    }

    /// Builds ACP `PromptBlock`s for a batch without mutating `announced_reply_language`.
    fn build_prompt_blocks(&self, batch: &[Queued]) -> Vec<acp::PromptBlock> {
        match batch.first() {
            Some(Queued::User {
                shell_rows,
                images,
                text,
                ..
            }) => {
                let mut blocks = images.clone();
                let directive = match (self.announced_reply_language, self.reply_language) {
                    (None, Some(lang)) => lang.reply_instruction().map(|s| format!("[{s}]\n\n")),
                    (Some(old), Some(new)) if old != new => {
                        new.reply_switch_instruction().map(|s| format!("[{s}]\n\n"))
                    }
                    (Some(_), None) => Some(
                        "[The user turned off the reply language setting. From this turn onward, supersede any earlier reply language instruction and answer in the user's input language.]\n\n"
                            .to_owned(),
                    ),
                    (None, None) | (Some(_), Some(_)) => None,
                };
                if let Some(directive) = directive {
                    blocks.push(acp::PromptBlock::Text { text: directive });
                }
                if !shell_rows.is_empty() {
                    blocks.push(acp::PromptBlock::Text {
                        text: format_shell_context(shell_rows),
                    });
                }
                if !text.is_empty() {
                    blocks.push(acp::PromptBlock::Text { text: text.clone() });
                }
                blocks
            }
            Some(Queued::Peer { .. }) => {
                let mut envelopes = Vec::with_capacity(batch.len());
                for item in batch {
                    if let Queued::Peer { envelope, .. } = item {
                        envelopes.push(envelope.as_str());
                    }
                }
                vec![acp::PromptBlock::Text {
                    text: acp_peer_prompt(&envelopes.join("\n\n")),
                }]
            }
            None => Vec::new(),
        }
    }

    /// Prompts the agent with what waits, if it is free.
    pub(super) fn next_turn(&mut self) -> Vec<Effect> {
        if self.is_busy() {
            return Vec::new();
        }
        let Some(session) = self.acp_session().map(str::to_owned) else {
            return Vec::new();
        };
        let batch = self.pop_next_batch();
        if batch.is_empty() {
            return Vec::new();
        }
        let mut effects = vec![Effect::ToWindow(Event::System(System::Init {
            session_id: self.id.clone(),
            model: self.model.clone().unwrap_or_default(),
            permission_mode: Mode::Unknown(self.mode.clone().unwrap_or_default()),
            cwd: self.cwd.clone(),
        }))];
        let prompt = self.build_prompt_blocks(&batch);
        if matches!(batch.first(), Some(Queued::User { .. })) {
            self.announced_reply_language = self.reply_language;
        }
        effects.extend(lifecycle_effects(&batch, wire::CommandState::Started));
        self.turn_tools = 0;
        self.said.clear();
        let (rpc_id, req) = self.request_with_id(
            acp::ClientCall::Prompt(acp::PromptParams {
                session_id: session,
                prompt,
            }),
            Asked::Prompt,
        );
        self.turn = Turn::Running { owner: rpc_id };
        effects.push(req);
        effects
    }

    /// Ends the turn on the prompt's outcome and sends what waits next. A refused sign-in goes
    /// to the window as an HTTP 401 in the turn's result, so that it offers to sign in again
    /// rather than show the agent's words.
    pub(super) fn turn_ended(&mut self, outcome: TurnOutcome<'_>) -> Vec<Effect> {
        let mut effects = Vec::new();
        let (prompted, failure) = match outcome {
            // A turn the agent cut short ends as failed, saying why, so it doesn't read as done.
            TurnOutcome::Completed(prompted) => (
                Some(prompted),
                cut_short(prompted.stop_reason).map(Failure::Said),
            ),
            TurnOutcome::Failed(failure) => (None, Some(failure)),
        };
        let error = failure.map(|failure| match failure {
            Failure::Said(message) | Failure::SignIn(message) => message,
        });
        let agent = self.agent;
        if let Some(Failure::Said(error)) = failure {
            let id = MessageId::from(self.local_id("message"));
            let quota_hit = is_quota_exhausted(error);
            let text = if quota_hit {
                format!(
                    "{agent}: {error}\n\nSwitch to another model in the model menu below, or wait \
                     for the quota to reset."
                )
            } else {
                format!("{agent}: {error}")
            };
            effects.push(Effect::ToWindow(Event::Assistant {
                message: ApiMessage {
                    id,
                    content: vec![ContentBlock::Text { text }],
                    usage: Usage::default(),
                },
                parent_tool_use_id: None,
                error: Some(if quota_hit {
                    AssistantError::RateLimit
                } else {
                    AssistantError::Other
                }),
            }));
        }
        effects.extend(self.cancel_pending_permissions());
        effects.extend(self.cancel_pending_forms());
        let turn_cancelled =
            prompted.is_some_and(|prompted| prompted.stop_reason == acp::StopReason::Cancelled);
        // Calls the agent never answered for, or never gave arguments for, are done now.
        let open: Vec<String> = self
            .entries
            .iter_mut()
            .filter_map(|(id, entry)| match entry {
                Entry::Shown(shown) if shown.state != CallState::Done => {
                    if turn_cancelled {
                        match shown.drawn {
                            crate::call::Call::Named { .. } => {
                                if shown.state == CallState::Running {
                                    shown.state = CallState::Cancelled;
                                }
                                Some(id.clone())
                            }
                            // Leave open ACP calls for `Event::Result` -> `Chat::end_turn()` to
                            // mark cancelled rather than failed.
                            crate::call::Call::Acp(_) => {
                                shown.state = CallState::Done;
                                None
                            }
                        }
                    } else {
                        Some(id.clone())
                    }
                }
                Entry::Kept(_) => Some(id.clone()),
                Entry::Shown(_) => None,
            })
            .collect();
        for id in open {
            effects.extend(self.tool_call_update(&ToolCall {
                tool_call_id: id,
                status: Some(ToolStatus::Failed),
                ..ToolCall::default()
            }));
        }
        // A cancelled turn was stopped, not failed: by you, or by the agent itself, as opencode
        // stops when you reject a call.
        let failed = error.is_some();
        let model = self.model.clone().unwrap_or_else(|| agent.to_string());
        effects.push(Effect::ToWindow(Event::Result(TurnResult {
            subtype: if failed {
                ResultKind::ErrorDuringExecution
            } else {
                ResultKind::Success
            },
            is_error: failed,
            result: Some(std::mem::take(&mut self.said)),
            errors: error
                .map(|error| Value::String(error.to_owned()))
                .into_iter()
                .collect(),
            total_cost_usd: None,
            model_usage: HashMap::from([(
                model,
                ModelUsage {
                    context_window: self.context.map(|context| context.size),
                },
            )]),
            api_error_status: matches!(failure, Some(Failure::SignIn(_))).then_some(401),
            // The agent says how many tokens the turn took, not how long it took.
            duration_ms: None,
            usage: prompted
                .and_then(|prompted| prompted.usage.as_ref())
                .map_or_default(|used| Usage {
                    input_tokens: used.input_tokens,
                    cache_creation_input_tokens: used.cached_write_tokens,
                    cache_read_input_tokens: used.cached_read_tokens,
                    output_tokens: used.output_tokens,
                }),
        })));
        self.turn = Turn::Idle;
        effects.extend(self.subagents());
        if self.agent.reports_quotas() {
            effects.push(Effect::Quotas { request: None });
        }
        effects.extend(self.next_turn());
        effects
    }

    pub(super) fn edit_held_prompt(&mut self, id: PromptId, text: String) -> Vec<Effect> {
        for held in &mut self.held {
            if let Command::Prompt {
                id: held_id,
                text: held_text,
                ..
            } = held
                && *held_id == id
            {
                held_text.clone_from(&text);
                return vec![Effect::ToWindow(Event::PromptEdited { prompt: id, text })];
            }
        }
        Vec::new()
    }

    pub(super) fn cancel_held_prompt(&mut self, id: PromptId) -> Vec<Effect> {
        let before = self.held.len();
        self.held
            .retain(|held| !matches!(held, Command::Prompt { id: held_id, .. } if *held_id == id));
        if self.held.len() < before {
            vec![Effect::ToWindow(Event::CommandLifecycle {
                prompt: id,
                state: wire::CommandState::Cancelled,
            })]
        } else {
            Vec::new()
        }
    }

    pub(super) fn edit_queued_prompt(&mut self, id: PromptId, text: String) -> Vec<Effect> {
        for queued in &mut self.queue {
            if let Queued::User {
                id: queued_id,
                text: queued_text,
                ..
            } = queued
                && *queued_id == id
            {
                queued_text.clone_from(&text);
                return vec![Effect::ToWindow(Event::PromptEdited { prompt: id, text })];
            }
        }
        Vec::new()
    }

    pub(super) fn cancel_queued_prompt(&mut self, id: PromptId) -> Vec<Effect> {
        let before = self.queue.len();
        self.queue.retain(
            |queued| !matches!(queued, Queued::User { id: queued_id, .. } if *queued_id == id),
        );
        if self.queue.len() < before {
            vec![Effect::ToWindow(Event::CommandLifecycle {
                prompt: id,
                state: wire::CommandState::Cancelled,
            })]
        } else {
            Vec::new()
        }
    }

    /// Cancels your queued prompts. Other sessions' messages you let in stay queued: their
    /// senders were told they arrived.
    pub(super) fn cancel_queued_prompts(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        self.queue.retain(|queued| match queued {
            Queued::User { id, .. } => {
                effects.push(Effect::ToWindow(Event::CommandLifecycle {
                    prompt: *id,
                    state: wire::CommandState::Cancelled,
                }));
                false
            }
            Queued::Peer { .. } => true,
        });
        effects
    }

    /// Cancels every queued prompt and peer message when the session fails to open.
    pub(super) fn cancel_all_queued(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.queue)
            .into_iter()
            .map(|queued| {
                let prompt = match queued {
                    Queued::User { id, .. } | Queued::Peer { id, .. } => id,
                };
                Effect::ToWindow(Event::CommandLifecycle {
                    prompt,
                    state: wire::CommandState::Cancelled,
                })
            })
            .collect()
    }
}

/// Builds `CommandLifecycle` events with `state` for every prompt in `batch`.
fn lifecycle_effects(batch: &[Queued], state: wire::CommandState) -> Vec<Effect> {
    batch
        .iter()
        .map(|item| {
            let prompt = match item {
                Queued::User { id, .. } | Queued::Peer { id, .. } => *id,
            };
            Effect::ToWindow(Event::CommandLifecycle { prompt, state })
        })
        .collect()
}

/// Returns why the agent ended a turn early, in words; `None` for a turn it finished or you
/// interrupted.
fn cut_short(reason: StopReason) -> Option<&'static str> {
    match reason {
        StopReason::EndTurn | StopReason::Cancelled => None,
        StopReason::MaxTokens => Some("stopped: the answer reached the most it may write at once"),
        StopReason::MaxTurnRequests => {
            Some("stopped: the turn reached the most requests it may make")
        }
        StopReason::Refusal => Some("refused to go on"),
        StopReason::Other => Some("stopped, for a reason Warte doesn't know"),
    }
}

/// Turns a [`Command::Prompt`]'s attached images into `session/prompt`'s blocks.
fn command_image_blocks(images: &[wire::ImageBlock]) -> Vec<acp::PromptBlock> {
    images
        .iter()
        .map(|image| acp::PromptBlock::Image {
            mime_type: image.media_type(),
            data: image.data().to_owned(),
        })
        .collect()
}

/// Formats `!` shell rows as context for the next model prompt while bounding total size to
/// [`MAX_MODEL_SHELL_BYTES`] and keeping every `<bash-…>` tag intact for transcript replay.
fn format_shell_context(shell_rows: &[String]) -> String {
    let mut out = String::from(crate::chat::ACP_SHELL_CONTEXT_PREFIX);
    let mut used = 0_usize;
    for row in shell_rows {
        let remaining = MAX_MODEL_SHELL_BYTES.saturating_sub(used);
        if row.len() <= remaining {
            out.push_str(row);
            out.push('\n');
            used += row.len() + 1;
            continue;
        }
        if let Some(shortened) = shorten_shell_output_row(row, remaining) {
            out.push_str(&shortened);
            out.push('\n');
            used = used.saturating_add(shortened.len() + 1);
            continue;
        }
        if row.starts_with("<bash-input>") {
            // Keep the command header intact even if prior output filled the budget.
            let capped = cap_escaped_tag(row, "<bash-input>", "</bash-input>", 512);
            out.push_str(&capped);
            out.push('\n');
            used = used.saturating_add(capped.len() + 1);
        }
    }
    out
}

/// Shortens a `<bash-stdout>…</bash-stdout><bash-stderr>…</bash-stderr><bash-exit-code>…</bash-exit-code>`
/// row so its payload fits within `budget` bytes while keeping all closing XML tags intact.
fn shorten_shell_output_row(row: &str, budget: usize) -> Option<String> {
    let after_out = row.strip_prefix("<bash-stdout>")?;
    let (stdout, rest) = after_out.split_once("</bash-stdout><bash-stderr>")?;
    let (stderr, rest) = rest.split_once("</bash-stderr><bash-exit-code>")?;
    let (code, trailing) = rest.split_once("</bash-exit-code>")?;
    if !trailing.is_empty() {
        return None;
    }
    let notice = "\n… (truncated for model)";
    let overhead =
        "<bash-stdout></bash-stdout><bash-stderr></bash-stderr><bash-exit-code></bash-exit-code>"
            .len()
            + code.len()
            + notice.len() * 2;
    let payload_budget = budget.saturating_sub(overhead);
    // Preserve stderr when present (errors matter most to the model), giving the rest to stdout.
    let err_budget = stderr.len().min(payload_budget / 2);
    let out_budget = payload_budget.saturating_sub(err_budget);
    let short_out = truncate_escaped(stdout, out_budget, notice);
    let short_err = truncate_escaped(stderr, err_budget, notice);
    Some(format!(
        "<bash-stdout>{short_out}</bash-stdout><bash-stderr>{short_err}</bash-stderr><bash-exit-code>{code}</bash-exit-code>"
    ))
}

fn cap_escaped_tag(row: &str, open: &str, close: &str, limit: usize) -> String {
    let Some(inner) = row
        .strip_prefix(open)
        .and_then(|rest| rest.strip_suffix(close))
    else {
        return row.to_owned();
    };
    let short = truncate_escaped(inner, limit, "…");
    format!("{open}{short}{close}")
}

/// Truncates HTML-escaped text to at most `max_bytes` on a UTF-8 char boundary without splitting
/// an `&amp;` / `&lt;` / `&gt;` entity.
fn truncate_escaped(text: &str, max_bytes: usize, suffix: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut cut = text.floor_char_boundary(max_bytes);
    if let Some(prefix) = text.get(..cut)
        && let Some(amp) = prefix.rfind('&')
        && !prefix.get(amp..).is_some_and(|tail| tail.contains(';'))
    {
        cut = amp;
    }
    let mut out = text.get(..cut).unwrap_or("").to_owned();
    out.push_str(suffix);
    out
}
