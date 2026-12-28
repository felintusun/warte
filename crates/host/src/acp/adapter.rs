//! The ACP adapter's sans-io state machine: session lifecycle, turns, steering, peer inbox
//! gating, `!` shell commands, tool calls, permissions, and forms.

mod calls;
mod forms;
mod peers;
mod permissions;
mod shell;
#[cfg(test)]
mod tests;
mod turns;
mod usage;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::agent::{Command, Event};
use crate::app::Mode;
use crate::external::acp::{
    self, AgentMethod, AvailableCommand, Change, Chunk, ConfigOption, Incoming, Notified,
    PermissionAsked, PlanEntry, PlanStatus, RpcError,
};
use crate::external::agy;
use crate::external::tool_input::{StartSessionInput, Todo, TodoStatus, TodoWriteInput};
use crate::external::wire::{
    self, Account, ApiMessage, AppliedSettings, AssistantError, CommandInfo, ContentBlock,
    ControlResponse, Effort, EffortLevel, Initialized, ModeId, ModelInfo, ProgramMode,
    ProgramModes, SettingsAnswer, System, ToolName, Usage, UserContent, UserLine,
};
use crate::ids::{MessageId, RequestId, SessionId, ToolUseId};

pub(super) use calls::named;
pub(crate) use usage::plan_limits;

use super::Agent;
use super::outbox::PermissionClass;
use calls::{Entry, tool_result_effects};
use forms::Form;
use peers::WaitingPeer;
use permissions::Permission;
use turns::{Queued, Turn};
use usage::{ContextUsed, context_report, limit_windows};

/// JSON-RPC's code for a method the receiver doesn't have.
const METHOD_NOT_FOUND: i64 = -32601;

/// A call of Warte's messaging tool, by the connection it came on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct CallId(pub(super) u64);

/// A JSON-RPC request sent to the ACP agent, numbered monotonically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RpcId(u64);

/// A local `!` inline shell command started by the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct ShellId(u64);

/// How the session starts: afresh, going on with a conversation of the agent's, or forking one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Start {
    New,
    /// The agent's id for the conversation; the window reads its history itself (agy's records).
    Resume(String),
    /// The agent's id for a conversation whose history the window can't read itself, such as
    /// opencode's. The window shows `session/load`'s replay instead.
    ResumeReplay(String),
    /// The agent's id for a conversation to fork with `session/fork`.
    Fork(String),
}

/// How the agent starts Warte's messaging tool: this program, the socket at which the tool
/// reaches the adapter, and whether this session may start further sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolServer {
    pub(super) program: PathBuf,
    pub(super) socket: PathBuf,
    pub(super) allow_spawn: bool,
}

/// What the adapter asks its I/O loop to do.
#[derive(Debug)]
pub(super) enum Effect {
    /// A command to the agent.
    ToAgent(acp::ToAgent),
    /// An event to the window, through the daemon.
    ToWindow(Event),
    /// The session goes by the agent's id for the conversation from now on. Its record names
    /// it, for other sessions and the running list.
    Named(SessionId),
    /// A message to deliver (see [`super::outbox`]), then answer the call.
    Send {
        call: CallId,
        to: String,
        message: String,
        class: PermissionClass,
    },
    /// The running sessions, to answer the call with.
    List(CallId),
    /// Start a new detached session in wartend, then answer the call with its name.
    StartSession {
        call: CallId,
        input: StartSessionInput,
    },
    /// Answer a Warte MCP tool call immediately (for example, refusing a forbidden action).
    AnswerTool {
        call: CallId,
        answer: super::tool::Answer,
    },
    /// The subagents agy keeps for `conversation` may have changed; if they did, the window is
    /// told their tasks (see [`super::brain`]).
    Subagents { conversation: String },
    /// Ask how much of the plan's quotas is used (see [`Adapter::quotas_told`]), for the
    /// window's `get_usage` request or, without one, for the sidebar's bars.
    Quotas { request: Option<RequestId> },
    /// Run a user-typed `!` shell command in the session's working folder; its output comes back
    /// through [`Adapter::shell_done`].
    RunShell { id: ShellId, command: String },
    /// Stop the running `!` shell command.
    CancelShell,
}

/// Where the connection to the agent is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// `initialize` is asked.
    Connecting,
    /// The session is asked for. A loaded session first replays its history, which the window
    /// reads from the agent's records unless it shows the replay.
    Opening { loading: bool },
    /// The agent's id for the session.
    Ready(String),
    /// It couldn't be opened; nothing more goes to the agent.
    Failed,
}

/// Whether an incoming ACP notification or request targets this adapter's session.
enum SessionRoute {
    Main,
    Foreign,
}

/// What a request to the agent was for, by its id.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Asked {
    Initialize,
    Open,
    /// The model, for the window's request if it asked.
    Model {
        request: Option<RequestId>,
        model: String,
    },
    /// One of the agent's modes, for the window's request (or `None` for the startup default).
    Mode {
        request: Option<RequestId>,
        mode: String,
    },
    /// A reasoning effort level (`thought_level` config option), for the window's request.
    Effort {
        request: RequestId,
        effort: EffortLevel,
    },
    /// Clean session close (`session/close`) as the adapter shuts down.
    Close,
    /// A `session/prompt` turn on the main session.
    Prompt,
}

#[derive(Debug)]
pub(super) struct Adapter {
    agent: Agent,
    /// The session's id: the window's at first, then the agent's once the session is open, as
    /// the agent lists and loads it by that.
    id: SessionId,
    cwd: PathBuf,
    start: Start,
    tool: ToolServer,
    phase: Phase,
    /// Capabilities advertised by the agent in `initialize`.
    can_resume: bool,
    can_close: bool,
    /// Explicit `--model` requested at launch, applied once the session opens.
    requested_model: Option<String>,
    /// The model in use.
    model: Option<String>,
    models: Vec<acp::Model>,
    /// The id of the model's option, for an agent that sets models in `configOptions`
    /// (opencode 2.3.0, agy 1.5+).
    model_config_id: Option<String>,
    /// The id of the reasoning effort option (`thought_level`), its offered levels, and the
    /// current level for the active model.
    thought_level_config_id: Option<String>,
    thought_levels: Vec<EffortLevel>,
    thought_level: Option<EffortLevel>,
    /// Initial mode to apply once the session opens when the agent's ACP server ignores its own
    /// settings file.
    initial_mode: Option<String>,
    /// The agent's modes, as it opened the session with them.
    modes: Vec<acp::SessionMode>,
    /// The mode the agent is in, by its id.
    mode: Option<String>,
    /// The id of the mode's option, for an agent that sets modes in `configOptions`.
    mode_config_id: Option<String>,
    /// The slash commands `available_commands_update` announced.
    commands: Vec<CommandInfo>,
    /// The prompt's text so far in `session/load`'s replay, from `user_message_chunk`s.
    replay_user: String,
    next_rpc: u64,
    asked: HashMap<RpcId, Asked>,
    /// What the window said before the session was open.
    held: Vec<Command>,
    /// The window's `initialize`, answered once the session is open.
    initialize: Option<RequestId>,
    /// Whether a prompt turn is under way, and which RPC id owns it.
    turn: Turn,
    queue: VecDeque<Queued>,
    /// Running `!` inline shell command, if any.
    shell_running: Option<ShellId>,
    /// The turn's text, for its result.
    said: String,
    next_local: u64,
    entries: HashMap<String, Entry>,
    permissions: HashMap<RequestId, Permission>,
    /// The agent's id for the tool call behind each call of Warte's tool.
    calls: HashMap<CallId, String>,
    /// How full the model's context is, once the agent said.
    context: Option<ContextUsed>,
    /// Other sessions' messages waiting to come in, by the request asking the window.
    waiting: HashMap<RequestId, WaitingPeer>,
    /// The senders the user let in for the session, by the names they gave.
    senders_let_in: BTreeSet<String>,
    /// The agent's forms the window was asked as questions, by the request asking.
    forms: HashMap<RequestId, Form>,
    /// The plan's quotas as last told, so that switching models updates the bars at once.
    last_quotas: Option<agy::Quotas>,
    /// The tool calls finished this turn, for asking for the quotas every few calls.
    turn_tools: usize,
    /// Optional language instruction when speech output asks the model to reply in its language.
    reply_language: Option<crate::tts::SpeechLanguage>,
    /// The reply language last announced to the agent in this session, so mid-session switches
    /// explicitly supersede the earlier language instead of contradicting it.
    announced_reply_language: Option<crate::tts::SpeechLanguage>,
}

impl Adapter {
    pub(super) fn new(
        agent: Agent,
        id: SessionId,
        cwd: PathBuf,
        start: Start,
        model: Option<String>,
        tool: ToolServer,
    ) -> Self {
        Self {
            agent,
            id,
            cwd,
            start,
            tool,
            phase: Phase::Connecting,
            can_resume: false,
            can_close: false,
            requested_model: model.clone(),
            model,
            models: Vec::new(),
            model_config_id: None,
            thought_level_config_id: None,
            thought_levels: Vec::new(),
            thought_level: None,
            initial_mode: None,
            modes: Vec::new(),
            mode: None,
            mode_config_id: None,
            commands: Vec::new(),
            replay_user: String::new(),
            next_rpc: 0,
            asked: HashMap::new(),
            held: Vec::new(),
            initialize: None,
            turn: Turn::Idle,
            queue: VecDeque::new(),
            shell_running: None,
            said: String::new(),
            next_local: 0,
            entries: HashMap::new(),
            permissions: HashMap::new(),
            calls: HashMap::new(),
            context: None,
            waiting: HashMap::new(),
            senders_let_in: BTreeSet::new(),
            forms: HashMap::new(),
            last_quotas: None,
            turn_tools: 0,
            reply_language: None,
            announced_reply_language: None,
        }
    }

    /// Sets or clears the language the agent is asked to reply in on subsequent user prompts.
    pub(super) fn set_reply_language(&mut self, language: Option<crate::tts::SpeechLanguage>) {
        self.reply_language = language;
    }

    /// Sets the mode to apply right after opening the session when the agent's ACP server
    /// starts sessions in `"default"` regardless of its settings file.
    pub(super) fn set_initial_mode(&mut self, mode: Option<String>) {
        self.initial_mode = mode;
    }

    /// Sends `session/close` when the window closes the adapter and the agent advertised support,
    /// so subagents and background tasks stop cleanly.
    pub(super) fn closing(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.shell_running.take().is_some() {
            effects.push(Effect::CancelShell);
        }
        if !self.can_close {
            return effects;
        }
        let Some(session) = self.acp_session().map(str::to_owned) else {
            return effects;
        };
        effects.push(self.request(
            acp::ClientCall::CloseSession(acp::CloseSessionParams {
                session_id: session,
            }),
            Asked::Close,
        ));
        effects
    }

    /// Asks the agent to initialize.
    pub(super) fn start(&mut self) -> Vec<Effect> {
        let initialize = self.request(
            acp::ClientCall::Initialize(acp::InitializeParams {
                protocol_version: 1,
                client_capabilities: acp::ClientCapabilities {
                    fs: acp::FileCapabilities {
                        read_text_file: false,
                        write_text_file: false,
                    },
                    terminal: false,
                    elicitation: acp::ElicitationCapabilities {
                        form: acp::FormCapabilities {},
                    },
                },
                client_info: acp::ClientInfo {
                    name: "warte".to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                },
            }),
            Asked::Initialize,
        );
        vec![initialize]
    }

    fn request(&mut self, call: acp::ClientCall, asked: Asked) -> Effect {
        self.request_with_id(call, asked).1
    }

    fn request_with_id(&mut self, call: acp::ClientCall, asked: Asked) -> (RpcId, Effect) {
        self.next_rpc += 1;
        let id = RpcId(self.next_rpc);
        self.asked.insert(id, asked);
        (
            id,
            Effect::ToAgent(acp::ToAgent::Request(acp::Request {
                jsonrpc: acp::JsonRpc::TwoPointZero,
                id: id.0,
                call,
            })),
        )
    }

    /// Returns the MCP servers the agent starts for the session: Warte's messaging tool.
    fn mcp_servers(&self) -> Vec<acp::McpServer> {
        let mut args = vec![PathBuf::from(super::TOOL_FLAG), self.tool.socket.clone()];
        if !self.tool.allow_spawn {
            args.push(PathBuf::from(super::tool::NO_SPAWN_FLAG));
        }
        vec![acp::McpServer {
            name: "warte".to_owned(),
            command: self.tool.program.clone(),
            args,
            env: Vec::new(),
        }]
    }

    /// Answers a request of the agent's under the id it came with.
    fn answer(id: Value, reply: acp::Reply<acp::PermissionAnswer>) -> Effect {
        Effect::ToAgent(acp::ToAgent::Answer(acp::Answer {
            jsonrpc: acp::JsonRpc::TwoPointZero,
            id,
            reply,
        }))
    }

    /// Tells the agent to stop the turn under way.
    fn cancel(session: String) -> Effect {
        Effect::ToAgent(acp::ToAgent::Notice(acp::Notice {
            jsonrpc: acp::JsonRpc::TwoPointZero,
            notice: acp::ClientNotice::Cancel(acp::CancelParams {
                session_id: session,
            }),
        }))
    }

    fn local_id(&mut self, kind: &str) -> String {
        self.next_local += 1;
        format!("{}-{kind}-{}", self.agent, self.next_local)
    }

    pub(super) fn local_request(
        &mut self,
        kind: fn(crate::provider::Backend) -> crate::ids::RequestKind,
    ) -> RequestId {
        self.next_local += 1;
        RequestId::local(kind(self.agent.backend()), self.next_local)
    }

    fn acp_session(&self) -> Option<&str> {
        match &self.phase {
            Phase::Ready(session) => Some(session),
            Phase::Connecting | Phase::Opening { .. } | Phase::Failed => None,
        }
    }

    /// Classifies whether an incoming notification or request targets this adapter's session.
    /// Unknown session ids fail closed as [`SessionRoute::Foreign`].
    fn route_session(&self, session: Option<&str>) -> SessionRoute {
        let Some(session) = session else {
            return SessionRoute::Main;
        };
        match &self.phase {
            Phase::Ready(main) if main == session => SessionRoute::Main,
            Phase::Opening { .. } => match &self.start {
                Start::Resume(target) | Start::ResumeReplay(target) if target == session => {
                    SessionRoute::Main
                }
                Start::New | Start::Fork(_) | Start::Resume(_) | Start::ResumeReplay(_) => {
                    SessionRoute::Foreign
                }
            },
            Phase::Connecting | Phase::Ready(_) | Phase::Failed => SessionRoute::Foreign,
        }
    }

    /// Looks at the subagents' records, for an agent that keeps them. They change as its tool
    /// calls and turns end.
    fn subagents(&self) -> Option<Effect> {
        self.agent
            .keeps_subagents()
            .then(|| self.acp_session())
            .flatten()
            .map(|session| Effect::Subagents {
                conversation: session.to_owned(),
            })
    }

    /// Takes a line from the agent.
    pub(super) fn agent_said(&mut self, line: &str) -> Vec<Effect> {
        let incoming = match serde_json::from_str::<Incoming>(line) {
            Ok(incoming) => incoming,
            Err(error) => {
                tracing::debug!(%error, "a line from the agent that isn't JSON-RPC");
                return Vec::new();
            }
        };
        match incoming {
            Incoming::Response { id, result, error } => {
                let Some(rpc_id) = id.as_u64().map(RpcId) else {
                    return Vec::new();
                };
                let Some(asked) = self.asked.remove(&rpc_id) else {
                    return Vec::new();
                };
                match error {
                    Some(error) => self.refused(rpc_id, asked, &error),
                    None => self.answered(rpc_id, asked, result.unwrap_or(Value::Null)),
                }
            }
            Incoming::Notification {
                method: AgentMethod::SessionUpdate,
                params,
            } => match serde_json::from_value::<Notified>(params) {
                Ok(notified) => match self.route_session(notified.session_id.as_deref()) {
                    SessionRoute::Main => self.updated(notified.update),
                    SessionRoute::Foreign => {
                        tracing::debug!(
                            session = notified.session_id.as_deref().unwrap_or(""),
                            "session/update for an unknown session: dropped"
                        );
                        Vec::new()
                    }
                },
                Err(error) => {
                    tracing::debug!(%error, "an update Warte doesn't read");
                    Vec::new()
                }
            },
            Incoming::Request {
                id,
                method: AgentMethod::RequestPermission,
                params,
            } => match serde_json::from_value::<PermissionAsked>(params) {
                Ok(asked) => match self.route_session(asked.session_id.as_deref()) {
                    SessionRoute::Main => self.asked_permission(id, asked),
                    SessionRoute::Foreign => vec![Self::answer(
                        id,
                        acp::Reply::Result(acp::PermissionAnswer {
                            outcome: acp::Outcome::Cancelled,
                        }),
                    )],
                },
                Err(error) => {
                    tracing::warn!(%error, "a permission request Warte can't read: denied");
                    vec![Self::answer(
                        id,
                        acp::Reply::Result(acp::PermissionAnswer {
                            outcome: acp::Outcome::Cancelled,
                        }),
                    )]
                }
            },
            Incoming::Request {
                id,
                method: AgentMethod::ElicitationCreate,
                params,
            } => match serde_json::from_value::<acp::Elicitation>(params) {
                Ok(form) => match self.route_session(form.session_id.as_deref()) {
                    SessionRoute::Main => self.asked_form(id, form),
                    SessionRoute::Foreign => {
                        vec![Self::form_answer(id, acp::ElicitationAnswer::Cancel)]
                    }
                },
                Err(error) => {
                    tracing::warn!(%error, "a form Warte can't read: cancelled");
                    vec![Self::form_answer(id, acp::ElicitationAnswer::Cancel)]
                }
            },
            Incoming::Request { id, method, .. } => {
                tracing::debug!(?method, "a request of the agent's Warte doesn't serve");
                vec![Self::answer(
                    id,
                    acp::Reply::Error(acp::RpcErrorBody {
                        code: METHOD_NOT_FOUND,
                        message: "Warte doesn't serve this".to_owned(),
                    }),
                )]
            }
            Incoming::Notification { method, .. } => {
                tracing::debug!(?method, "a notification Warte doesn't read");
                Vec::new()
            }
        }
    }

    /// Takes the agent's answer to a request.
    fn answered(&mut self, rpc_id: RpcId, asked: Asked, result: Value) -> Vec<Effect> {
        match asked {
            Asked::Initialize => {
                if let Ok(init) = serde_json::from_value::<acp::InitializeResult>(result) {
                    let sessions = init.agent_capabilities.session_capabilities;
                    self.can_resume = sessions.resume.is_some();
                    self.can_close = sessions.close.is_some();
                }
                let meta = self.agent.session_meta(self.reply_language);
                let (call, loading) = match &self.start {
                    Start::New => (
                        acp::ClientCall::NewSession(acp::NewSessionParams {
                            cwd: self.cwd.clone(),
                            mcp_servers: self.mcp_servers(),
                            meta,
                        }),
                        false,
                    ),
                    Start::Resume(session) if self.can_resume => (
                        acp::ClientCall::ResumeSession(acp::ResumeSessionParams {
                            session_id: session.clone(),
                            cwd: self.cwd.clone(),
                            mcp_servers: self.mcp_servers(),
                            meta,
                        }),
                        false,
                    ),
                    Start::Resume(session) | Start::ResumeReplay(session) => (
                        acp::ClientCall::LoadSession(acp::LoadSessionParams {
                            session_id: session.clone(),
                            cwd: self.cwd.clone(),
                            mcp_servers: self.mcp_servers(),
                            meta,
                        }),
                        true,
                    ),
                    Start::Fork(session) => (
                        acp::ClientCall::ForkSession(acp::ForkSessionParams {
                            session_id: session.clone(),
                            cwd: self.cwd.clone(),
                            mcp_servers: self.mcp_servers(),
                            meta,
                        }),
                        false,
                    ),
                };
                self.phase = Phase::Opening { loading };
                vec![self.request(call, Asked::Open)]
            }
            Asked::Open => {
                let opened: acp::Opened = match serde_json::from_value(result) {
                    Ok(opened) => opened,
                    Err(error) => match &self.start {
                        Start::New | Start::Fork(_) => {
                            return self.failed(
                                &format!(
                                    "its answer to opening the session can't be read: {error}"
                                ),
                                false,
                            );
                        }
                        // The session asked for is open whatever else the answer says.
                        Start::Resume(_) | Start::ResumeReplay(_) => {
                            tracing::warn!(%error, agent = %self.agent, "the answer to loading the session can't be read: its models and modes are left out");
                            acp::Opened::default()
                        }
                    },
                };
                // A load answers without the id: the session is the one asked for.
                let session = match (&self.start, opened.session_id) {
                    (Start::Resume(session) | Start::ResumeReplay(session), _) => session.clone(),
                    (Start::New | Start::Fork(_), Some(session)) => session,
                    (Start::New | Start::Fork(_), None) => {
                        return self.failed(&format!("{} opened no session", self.agent), false);
                    }
                };
                let mut effects = Vec::new();
                if matches!(self.start, Start::ResumeReplay(_)) {
                    effects.extend(self.flush_replay_user());
                }
                let named = SessionId::for_external(self.agent.backend(), &session);
                if named != self.id {
                    self.id = named.clone();
                    effects.push(Effect::Named(named));
                }
                if let Some(models) = opened.models {
                    self.models = models.available_models;
                    if self.model.is_none() {
                        self.model = models.current_model_id;
                    }
                }
                if let Some(modes) = opened.modes {
                    self.modes = modes.available_modes;
                    self.mode = modes.current_mode_id;
                }
                if !opened.config_options.is_empty() {
                    self.apply_config_options(&opened.config_options);
                }
                if self.agent.carries_reply_language_in_meta() {
                    self.announced_reply_language = self.reply_language;
                }
                self.phase = Phase::Ready(session.clone());
                effects.push(Effect::ToWindow(Event::System(System::Init {
                    session_id: self.id.clone(),
                    model: self.model.clone().unwrap_or_default(),
                    permission_mode: Mode::Unknown(self.mode.clone().unwrap_or_default()),
                    cwd: self.cwd.clone(),
                })));
                if let Some(model) = self.requested_model.take() {
                    effects.push(self.set_model_request(session.clone(), model, None));
                } else if self.agent.reports_quotas() {
                    effects.push(Effect::Quotas { request: None });
                }
                let held_sets_mode = self.held.iter().any(|command| {
                    matches!(
                        command,
                        Command::ControlRequest {
                            request: wire::ControlRequest::SetProgramMode { .. },
                            ..
                        }
                    )
                });
                if !held_sets_mode
                    && let Some(desired) = self.initial_mode.take()
                    && self.mode.as_deref() != Some(desired.as_str())
                    && self.modes.iter().any(|offered| offered.id == desired)
                {
                    effects.push(self.set_mode_request(session, desired, None));
                }
                if let Some(request) = self.initialize.take() {
                    effects.push(self.initialized(request));
                }
                for command in std::mem::take(&mut self.held) {
                    effects.extend(self.window_command(command));
                }
                effects.extend(self.next_turn());
                effects.extend(self.subagents());
                effects
            }
            Asked::Model { request, model } => {
                if let Ok(updated) = serde_json::from_value::<acp::ConfigOptionUpdateResult>(result)
                    && !updated.config_options.is_empty()
                {
                    self.apply_config_options(&updated.config_options);
                } else {
                    self.model = Some(model);
                }
                let mut effects: Vec<Effect> = request
                    .map(|request| success(request, Value::Object(Map::new())))
                    .into_iter()
                    .collect();
                if let Some(quotas) = &self.last_quotas {
                    let limits = plan_limits(quotas, self.active_model_name());
                    effects.push(Effect::ToWindow(Event::RateLimits(wire::RateLimits {
                        windows: limit_windows(&limits),
                    })));
                } else if self.agent.reports_quotas() {
                    effects.push(Effect::Quotas { request: None });
                }
                effects
            }
            Asked::Mode { request, mode } => {
                let mut reported_mode = None;
                if let Ok(updated) = serde_json::from_value::<acp::ConfigOptionUpdateResult>(result)
                    && !updated.config_options.is_empty()
                {
                    reported_mode = updated
                        .config_options
                        .iter()
                        .find(|option| {
                            option.category.as_deref() == Some("mode")
                                || (option.category.is_none() && option.id == "mode")
                        })
                        .and_then(|option| option.current_value.clone());
                    self.apply_config_options(&updated.config_options);
                }
                let actual = reported_mode.unwrap_or_else(|| mode.clone());
                self.mode = Some(actual.clone());
                if actual != mode {
                    tracing::warn!(
                        requested = mode,
                        actual,
                        agent = %self.agent,
                        "the agent stayed in another mode instead of switching"
                    );
                    let sync = Effect::ToWindow(Event::System(System::ProgramMode {
                        mode: ModeId::from(actual.clone()),
                    }));
                    return match request {
                        Some(request) => vec![
                            sync,
                            failure(
                                request,
                                &format!(
                                    "{} stayed in {actual} instead of switching to {mode}",
                                    self.agent
                                ),
                            ),
                        ],
                        None => vec![sync],
                    };
                }
                match request {
                    Some(request) => vec![success(request, Value::Object(Map::new()))],
                    None => vec![Effect::ToWindow(Event::System(System::ProgramMode {
                        mode: ModeId::from(actual),
                    }))],
                }
            }
            Asked::Effort { request, effort } => {
                if let Ok(updated) = serde_json::from_value::<acp::ConfigOptionUpdateResult>(result)
                    && !updated.config_options.is_empty()
                {
                    self.apply_config_options(&updated.config_options);
                } else {
                    self.thought_level = Some(effort);
                }
                vec![success(request, Value::Object(Map::new()))]
            }
            Asked::Close => Vec::new(),
            Asked::Prompt => self.prompt_answered(rpc_id, result),
        }
    }

    /// Takes the agent's refusal of a request.
    fn refused(&mut self, rpc_id: RpcId, asked: Asked, error: &RpcError) -> Vec<Effect> {
        let message = error.message.as_str();
        match asked {
            Asked::Initialize | Asked::Open => {
                let sign_in = self.agent.sign_in_refused(error);
                self.failed(message, sign_in)
            }
            Asked::Model {
                request: Some(request),
                ..
            }
            | Asked::Mode {
                request: Some(request),
                ..
            }
            | Asked::Effort { request, .. } => {
                vec![failure(request, message)]
            }
            Asked::Model { request: None, .. } => {
                tracing::warn!(message, agent = %self.agent, "the agent didn't take the model");
                Vec::new()
            }
            Asked::Mode {
                request: None,
                mode,
            } => {
                tracing::warn!(
                    message,
                    mode,
                    agent = %self.agent,
                    "the agent didn't take the initial mode"
                );
                Vec::new()
            }
            Asked::Close => Vec::new(),
            Asked::Prompt => self.prompt_refused(rpc_id, error),
        }
    }

    fn failed(&mut self, message: &str, sign_in: bool) -> Vec<Effect> {
        self.phase = Phase::Failed;
        let agent = self.agent;
        let mut effects = vec![Effect::ToWindow(Event::Assistant {
            message: ApiMessage {
                id: MessageId::from(format!("{agent}-failed")),
                content: vec![ContentBlock::Text {
                    text: format!("{agent} couldn't open the session: {message}"),
                }],
                usage: Usage::default(),
            },
            parent_tool_use_id: None,
            error: sign_in.then_some(AssistantError::AuthenticationFailed),
        })];
        if let Some(request) = self.initialize.take() {
            effects.push(failure(request, message));
        }
        for command in std::mem::take(&mut self.held) {
            if let Command::Prompt { id, .. } = command {
                effects.push(Effect::ToWindow(Event::CommandLifecycle {
                    prompt: id,
                    state: wire::CommandState::Cancelled,
                }));
            }
        }
        if self.shell_running.take().is_some() {
            effects.push(Effect::CancelShell);
        }
        effects.extend(self.cancel_pending_permissions());
        effects.extend(self.cancel_pending_forms());
        effects.extend(self.cancel_all_queued());
        effects
    }

    /// Answers the window's `initialize` with the agent's models and modes, and the mode it is
    /// in.
    fn initialized(&self, request: RequestId) -> Effect {
        let agent = self.agent;
        let initialized = Initialized {
            models: self
                .models
                .iter()
                .map(|model| ModelInfo {
                    value: model.model_id.clone(),
                    display_name: model.name.clone(),
                    resolved_model: String::new(),
                    description: String::new(),
                    effort_levels: if self.model.as_deref() == Some(model.model_id.as_str()) {
                        self.thought_levels.clone()
                    } else {
                        Vec::new()
                    },
                })
                .collect(),
            commands: self
                .commands
                .iter()
                .map(|command| CommandInfo {
                    name: command.name.clone(),
                    description: command.description.clone(),
                    argument_hint: command.argument_hint.clone(),
                })
                .collect(),
            account: Account {
                api_provider: agent.to_string(),
                ..Account::default()
            },
            claude_code_version: format!("{agent}, through Warte {}", env!("CARGO_PKG_VERSION")),
            current_permission_mode: None,
            program_modes: Some(ProgramModes {
                offered: self
                    .modes
                    .iter()
                    .map(|mode| ProgramMode {
                        id: ModeId::from(mode.id.clone()),
                        name: mode.name.clone(),
                        description: mode.description.clone().unwrap_or_default(),
                    })
                    .collect(),
                current: self.mode.clone().map(ModeId::from),
            }),
        };
        match serde_json::to_value(initialized) {
            Ok(response) => success(request, response),
            Err(error) => failure(request, &error.to_string()),
        }
    }

    /// Takes a line from the window, a serialized [`Command`].
    pub(super) fn window_said(&mut self, line: &str) -> Vec<Effect> {
        let command = match serde_json::from_str::<Command>(line) {
            Ok(command) => command,
            Err(error) => return unreadable_from_window(line, &error),
        };
        match &self.phase {
            Phase::Ready(_) => self.window_command(command),
            Phase::Failed => match command {
                Command::ControlRequest { request_id, .. } => vec![failure(
                    request_id,
                    &format!("{} isn't running", self.agent),
                )],
                Command::Prompt { id, .. } => vec![Effect::ToWindow(Event::CommandLifecycle {
                    prompt: id,
                    state: wire::CommandState::Cancelled,
                })],
                Command::Shell { command } => self.shell_failed(&command),
                Command::ControlResponse { .. }
                | Command::Choose { .. }
                | Command::EditQueued { .. }
                | Command::CancelQueued { .. } => Vec::new(),
            },
            Phase::Connecting | Phase::Opening { .. } => match command {
                Command::ControlRequest {
                    request_id,
                    request: wire::ControlRequest::Initialize { .. },
                } => {
                    self.initialize = Some(request_id);
                    Vec::new()
                }
                Command::EditQueued { id, text } => self.edit_held_prompt(id, text),
                Command::CancelQueued { id } => self.cancel_held_prompt(id),
                held @ (Command::ControlRequest { .. }
                | Command::Prompt { .. }
                | Command::ControlResponse { .. }
                | Command::Choose { .. }
                | Command::Shell { .. }) => {
                    self.held.push(held);
                    Vec::new()
                }
            },
        }
    }

    /// Takes a command from the window: a prompt, a `!` command, a request or an answer.
    fn window_command(&mut self, command: Command) -> Vec<Effect> {
        match command {
            Command::ControlRequest {
                request_id,
                request,
            } => self.window_request(request_id, request),
            Command::ControlResponse { response } => self.window_answered(response),
            Command::Prompt {
                id,
                shell,
                images,
                text,
            } => self.enqueue_user_prompt(id, shell, &images, text),
            Command::Shell { command } => {
                if self
                    .agent
                    .backend()
                    .capabilities(crate::provider::SignInWith::Account)
                    .inline_shell
                {
                    self.run_shell(command)
                } else {
                    self.shell_refused(&command)
                }
            }
            Command::Choose { request_id, option } => self.window_chose(&request_id, &option),
            Command::EditQueued { id, text } => self.edit_queued_prompt(id, text),
            Command::CancelQueued { id } => self.cancel_queued_prompt(id),
        }
    }

    fn window_request(
        &mut self,
        request_id: RequestId,
        request: wire::ControlRequest,
    ) -> Vec<Effect> {
        let Some(session) = self.acp_session().map(str::to_owned) else {
            return vec![failure(
                request_id,
                &format!("{} isn't running", self.agent),
            )];
        };
        match request {
            wire::ControlRequest::Initialize { .. } => vec![self.initialized(request_id)],
            wire::ControlRequest::Interrupt => {
                let mut effects = vec![success(request_id, Value::Object(Map::new()))];
                effects.extend(self.cancel_queued_prompts());
                effects.extend(self.interrupt_shell());
                if self.is_busy() {
                    effects.push(Self::cancel(session));
                }
                effects.extend(self.cancel_pending_permissions());
                effects.extend(self.cancel_pending_forms());
                effects
            }
            wire::ControlRequest::SetModel { model } => {
                vec![self.set_model_request(session, model, Some(request_id))]
            }
            wire::ControlRequest::SetProgramMode { mode } => {
                let mode = mode.to_string();
                vec![self.set_mode_request(session, mode, Some(request_id))]
            }
            wire::ControlRequest::GetSettings
                if self.agent.reports_settings() || self.thought_level_config_id.is_some() =>
            {
                let answer = SettingsAnswer {
                    applied: AppliedSettings {
                        model: self.model.clone(),
                        effort: self.thought_level.clone(),
                        effort_levels: Some(self.thought_levels.clone()),
                    },
                };
                vec![success_as(request_id, &answer)]
            }
            wire::ControlRequest::ApplyFlagSettings { settings }
                if self.agent.reports_settings() || self.thought_level_config_id.is_some() =>
            {
                match self.thought_level_config_id.clone() {
                    Some(config_id) => vec![self.request(
                        acp::ClientCall::SetConfigOption(acp::SetConfigOptionParams {
                            session_id: session,
                            config_id,
                            value: settings.effort.to_string(),
                        }),
                        Asked::Effort {
                            request: request_id,
                            effort: settings.effort,
                        },
                    )],
                    None => vec![failure(
                        request_id,
                        "the model in use takes no effort level",
                    )],
                }
            }
            wire::ControlRequest::SetPermissionMode { .. } => {
                vec![failure(
                    request_id,
                    &format!("{} has modes of its own, not Claude Code's", self.agent),
                )]
            }
            wire::ControlRequest::GetUsage if self.agent.reports_quotas() => {
                vec![Effect::Quotas {
                    request: Some(request_id),
                }]
            }
            wire::ControlRequest::GetContextUsage => match self.context {
                Some(context) => vec![success_as(request_id, &context_report(context))],
                None => vec![failure(
                    request_id,
                    &format!("{} hasn't said how full the context is yet", self.agent),
                )],
            },
            wire::ControlRequest::StopTask { .. }
            | wire::ControlRequest::GetTaskOutput { .. }
            | wire::ControlRequest::SideQuestion { .. }
            | wire::ControlRequest::ApplyFlagSettings { .. }
            | wire::ControlRequest::GetSettings
            | wire::ControlRequest::RenameSession { .. }
            | wire::ControlRequest::GetUsage => {
                vec![failure(
                    request_id,
                    &format!("{} doesn't do this", self.agent),
                )]
            }
        }
    }

    /// Asks for another model, with `session/set_config_option` for an agent that uses
    /// `configOptions`, else with `session/set_model`.
    fn set_model_request(
        &mut self,
        session: String,
        model: String,
        request: Option<RequestId>,
    ) -> Effect {
        let call = match &self.model_config_id {
            Some(config_id) => acp::ClientCall::SetConfigOption(acp::SetConfigOptionParams {
                session_id: session,
                config_id: config_id.clone(),
                value: model.clone(),
            }),
            None => acp::ClientCall::SetModel(acp::SetModelParams {
                session_id: session,
                model_id: model.clone(),
            }),
        };
        self.request(call, Asked::Model { request, model })
    }

    /// Asks for another mode, with `session/set_config_option` for an agent that sets modes in
    /// `configOptions`, else with `session/set_mode`.
    fn set_mode_request(
        &mut self,
        session: String,
        mode: String,
        request: Option<RequestId>,
    ) -> Effect {
        let call = match &self.mode_config_id {
            Some(config_id) => acp::ClientCall::SetConfigOption(acp::SetConfigOptionParams {
                session_id: session,
                config_id: config_id.clone(),
                value: mode.clone(),
            }),
            None => acp::ClientCall::SetMode(acp::SetModeParams {
                session_id: session,
                mode_id: mode.clone(),
            }),
        };
        self.request(call, Asked::Mode { request, mode })
    }

    /// Reads models, modes, and reasoning effort (`thought_level`) from `configOptions`, for an
    /// agent that sends them there rather than in `Opened`. Returns the new mode if it changed.
    fn apply_config_options(&mut self, options: &[ConfigOption]) -> Option<String> {
        let mut mode_changed = None;
        let mut saw_thought_level = false;
        for option in options {
            let category = option.category.as_deref();
            if category == Some("model") || (category.is_none() && option.id == "model") {
                self.model_config_id = Some(option.id.clone());
                let models: Vec<acp::Model> = option
                    .choices()
                    .into_iter()
                    .map(|choice| acp::Model {
                        model_id: choice.value.clone(),
                        name: if choice.name.is_empty() {
                            choice.value.clone()
                        } else {
                            choice.name.clone()
                        },
                    })
                    .collect();
                if !models.is_empty() {
                    self.models = models;
                }
                if let Some(current) = &option.current_value {
                    let current_known = self
                        .model
                        .as_deref()
                        .is_some_and(|model| self.models.iter().any(|item| item.model_id == model));
                    if self.requested_model.is_none() || !current_known {
                        self.model = Some(current.clone());
                    }
                }
            } else if category == Some("thought_level")
                || (category.is_none() && option.id == "thought_level")
            {
                saw_thought_level = true;
                self.thought_level_config_id = Some(option.id.clone());
                self.thought_levels = option
                    .choices()
                    .into_iter()
                    .map(|choice| parse_effort(&choice.value))
                    .collect();
                self.thought_level = option
                    .current_value
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .map(parse_effort);
            } else if category == Some("mode") || (category.is_none() && option.id == "mode") {
                self.mode_config_id = Some(option.id.clone());
                let modes: Vec<acp::SessionMode> = option
                    .choices()
                    .into_iter()
                    .map(|choice| acp::SessionMode {
                        id: choice.value.clone(),
                        name: if choice.name.is_empty() {
                            choice.value.clone()
                        } else {
                            choice.name.clone()
                        },
                        description: choice.description.clone(),
                    })
                    .collect();
                if !modes.is_empty() {
                    self.modes = modes;
                }
                if let Some(current) = &option.current_value
                    && self.mode.as_ref() != Some(current)
                {
                    self.mode = Some(current.clone());
                    mode_changed = Some(current.clone());
                }
            }
        }
        // Switching to a model without reasoning effort (such as Orchestrator) omits
        // `thought_level` from `configOptions`: clear the previous model's levels.
        if !options.is_empty() && !saw_thought_level {
            self.thought_level_config_id = None;
            self.thought_levels.clear();
            self.thought_level = None;
        }
        mode_changed
    }

    fn flush_replay_user(&mut self) -> Vec<Effect> {
        if self.replay_user.is_empty() {
            return Vec::new();
        }
        let text = std::mem::take(&mut self.replay_user);
        vec![Effect::ToWindow(Event::User(UserLine::from_history(
            UserContent::Text(text),
        )))]
    }

    /// Takes a change in the session.
    fn updated(&mut self, update: Change) -> Vec<Effect> {
        match update {
            // Context usage, commands, modes, config options, and session title still apply
            // while a loaded session replays its history.
            Change::UsageUpdate { used, size } => {
                self.context = Some(ContextUsed { used, size });
                return vec![Effect::ToWindow(Event::System(System::ContextUsed {
                    used,
                    size,
                }))];
            }
            Change::AvailableCommandsUpdate { available_commands } => {
                self.commands = available_commands.into_iter().map(command_info).collect();
                if matches!(self.phase, Phase::Ready(_)) {
                    return vec![Effect::ToWindow(Event::System(System::Commands {
                        commands: self.commands.clone(),
                    }))];
                }
                return Vec::new();
            }
            Change::ConfigOptionUpdate { config_options } => {
                let changed = self.apply_config_options(&config_options);
                return if matches!(self.phase, Phase::Ready(_))
                    && let Some(mode) = changed
                {
                    vec![Effect::ToWindow(Event::System(System::ProgramMode {
                        mode: ModeId::from(mode),
                    }))]
                } else {
                    Vec::new()
                };
            }
            Change::CurrentModeUpdate { current_mode_id } => {
                self.mode = Some(current_mode_id.clone());
                return if matches!(self.phase, Phase::Ready(_)) {
                    vec![Effect::ToWindow(Event::System(System::ProgramMode {
                        mode: ModeId::from(current_mode_id),
                    }))]
                } else {
                    Vec::new()
                };
            }
            Change::SessionInfoUpdate { title: Some(title) }
                if matches!(self.phase, Phase::Ready(_)) && !title.trim().is_empty() =>
            {
                return vec![Effect::ToWindow(Event::System(System::SessionTitle {
                    title,
                }))];
            }
            Change::SessionInfoUpdate { .. } => return Vec::new(),
            Change::AgentMessageChunk { .. }
            | Change::AgentThoughtChunk { .. }
            | Change::UserMessageChunk { .. }
            | Change::ToolCall(_)
            | Change::ToolCallUpdate(_)
            | Change::Plan { .. }
            | Change::Other => {}
        }
        let replaying = matches!(self.phase, Phase::Opening { loading: true });
        if replaying && !matches!(self.start, Start::ResumeReplay(_)) {
            // A loaded session's history: the window reads it from the agent's records.
            return Vec::new();
        }
        match update {
            Change::UserMessageChunk {
                content: Some(Chunk::Text { text }),
            } if replaying => {
                self.replay_user.push_str(&text);
                Vec::new()
            }
            Change::AgentMessageChunk {
                content: Chunk::Text { text },
            } => {
                let mut effects = if replaying {
                    self.flush_replay_user()
                } else {
                    Vec::new()
                };
                self.said.push_str(&text);
                effects.push(Effect::ToWindow(Event::AgentMessageChunk { text }));
                effects
            }
            Change::AgentThoughtChunk {
                content: Chunk::Text { text },
            } => {
                let mut effects = if replaying {
                    self.flush_replay_user()
                } else {
                    Vec::new()
                };
                effects.push(Effect::ToWindow(Event::AgentThoughtChunk { text }));
                effects
            }
            Change::ToolCall(call) => {
                let mut effects = if replaying {
                    self.flush_replay_user()
                } else {
                    Vec::new()
                };
                effects.extend(self.tool_call(&call));
                effects
            }
            Change::ToolCallUpdate(call) => self.tool_call_update(&call),
            Change::Plan { entries } => self.plan_updated(&entries),
            Change::AgentMessageChunk { .. }
            | Change::AgentThoughtChunk { .. }
            | Change::UserMessageChunk { .. }
            | Change::SessionInfoUpdate { .. }
            | Change::CurrentModeUpdate { .. }
            | Change::AvailableCommandsUpdate { .. }
            | Change::ConfigOptionUpdate { .. }
            | Change::UsageUpdate { .. }
            | Change::Other => Vec::new(),
        }
    }

    fn plan_updated(&mut self, entries: &[PlanEntry]) -> Vec<Effect> {
        if entries.is_empty() {
            return Vec::new();
        }
        let input = match serde_json::to_value(plan_todos(entries)) {
            Ok(input) => input,
            Err(error) => {
                tracing::warn!(%error, "the agent's plan can't be written: not shown");
                return Vec::new();
            }
        };
        let id = ToolUseId::from(self.local_id("plan"));
        let tool_use = ContentBlock::ToolUse {
            id: id.clone(),
            name: ToolName::TodoWrite,
            input,
        };
        let mut effects = vec![self.tool_use_message(tool_use)];
        effects.extend(tool_result_effects(id, "Updated.".to_owned(), false));
        effects
    }

    /// Returns one of the calls Warte acts on (`Call::Named`) as the message that makes it.
    fn tool_use_message(&mut self, tool_use: ContentBlock) -> Effect {
        Effect::ToWindow(Event::Assistant {
            message: ApiMessage {
                id: MessageId::from(self.local_id("message")),
                content: vec![tool_use],
                usage: Usage::default(),
            },
            parent_tool_use_id: None,
            error: None,
        })
    }
}

/// A line from the window that Warte doesn't read. A control request is refused with the
/// reason, so the window doesn't wait on it; anything else is dropped.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandControlPeek {
    #[serde(rename = "ControlRequest")]
    control: CommandControlInner,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandControlInner {
    request_id: RequestId,
    #[serde(rename = "request")]
    _request: Value,
}

fn unreadable_from_window(line: &str, error: &serde_json::Error) -> Vec<Effect> {
    if let Ok(CommandControlPeek { control }) = serde_json::from_str(line) {
        return vec![failure(
            control.request_id,
            &format!("Warte can't read this request: {error}"),
        )];
    }
    tracing::warn!(%error, "a command from the window that can't be read: dropped");
    Vec::new()
}

fn parse_effort(value: &str) -> EffortLevel {
    match value.to_ascii_lowercase().parse::<Effort>() {
        Ok(known) => EffortLevel::Known(known),
        Err(_) => EffortLevel::Unknown(value.to_owned()),
    }
}

fn command_info(command: AvailableCommand) -> CommandInfo {
    CommandInfo {
        name: command.name,
        description: command.description,
        argument_hint: command.input.map_or_default(|input| input.hint),
    }
}

fn plan_todos(entries: &[PlanEntry]) -> TodoWriteInput {
    TodoWriteInput {
        todos: entries
            .iter()
            .map(|entry| Todo {
                content: entry.content.clone(),
                status: match entry.status {
                    PlanStatus::Pending => TodoStatus::Pending,
                    PlanStatus::InProgress => TodoStatus::InProgress,
                    PlanStatus::Completed => TodoStatus::Completed,
                    PlanStatus::Other => TodoStatus::Other,
                },
            })
            .collect(),
    }
}

/// Answers `request` with `response`, or with a failure if it can't be written.
fn success_as(request: RequestId, response: &impl serde::Serialize) -> Effect {
    match serde_json::to_value(response) {
        Ok(response) => success(request, response),
        Err(error) => failure(request, &format!("the answer can't be written: {error}")),
    }
}

fn success(request: RequestId, response: Value) -> Effect {
    Effect::ToWindow(Event::ControlAnswered(ControlResponse::Success {
        request_id: request,
        response,
    }))
}

fn failure(request: RequestId, error: &str) -> Effect {
    Effect::ToWindow(Event::ControlAnswered(ControlResponse::Error {
        request_id: request,
        error: error.to_owned(),
    }))
}
