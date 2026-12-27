//! The ACP adapter (`wartend --agy-adapter`): runs agy or opencode over the Agent Client
//! Protocol for the daemon, in place of `claude`, with the session's inbox for other sessions.

pub(crate) mod adapter;
mod agents;
pub(crate) mod brain;
mod inbox;
mod listing;
mod local;
pub(crate) mod outbox;
mod quotas;
mod tool;

pub(crate) use agents::Agent;
pub(crate) use listing::{ExternalSession, ListingError, delete_session, list_sessions};
pub(crate) use quotas::{QuotaError, agy_quotas};

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::PathBuf;

use tokio::io::AsyncWriteExt as _;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::mpsc;

use crate::agent;
use crate::external::agy;
use crate::external::tool_input::StartSessionInput;
use crate::external::wire::{BackgroundTask, System};
use crate::folder::{Folder, FolderError};
use crate::ids::{RequestId, SessionId};
use crate::ipc::{self, ActId, Channel, Deframer, FromDaemon, PROTOCOL, SpawnedSession, ToDaemon};
use crate::link::{NotGreeted, greeted};
use crate::provider::{Conversation, FolderConfiguration, Launch, Origin, SignInWith};
use crate::sessions::{ClaudeHome, MessagingName, same_repository};
use crate::settings::{self, PeerMessages};
use crate::trust;
use adapter::{Adapter, CallId, Effect, ShellId, Start, ToolServer};
use agents::on_path;
use listing::resolve_conversation;
use local::{Contained, Ending, Own, ToolListener, ToolWrite, spawn_shell};
use outbox::{Job, Outcome, Places, SendArguments};
use quotas::quotas;

/// The first argument that makes this program an ACP session's adapter.
pub const ADAPTER_FLAG: &str = "--agy-adapter";
/// The first argument that makes it the messaging tool an agent starts.
pub const TOOL_FLAG: &str = "--agy-tool";
/// What the loop is told and hasn't heard yet, at most.
const QUEUE: usize = 256;
/// The most one call of the tool may send, as much as a peer may post to the inbox.
const TOOL_CALL_BYTES: u64 = 1024 * 1024;
/// How long the agent gets to end once its input closed, before it is killed.
const GRACE: std::time::Duration = std::time::Duration::from_secs(3);
/// Maximum stdout/stderr bytes kept per `!` inline shell command (overflow is drained to EOF).
const MAX_SHELL_OUTPUT: usize = 256 * 1024;
/// Fixed window after a `!` shell exits to collect buffered stdout/stderr before handing any
/// pipes still held open by a background child (such as `server &`) to a discard task.
const SHELL_PIPE_DRAIN: std::time::Duration = std::time::Duration::from_millis(100);
/// The adapter's command line, as `spawn` writes it.
#[derive(Debug, clap::Parser)]
#[command(name = "wartend --agy-adapter", disable_help_flag = true)]
struct Args {
    /// The agent this adapter serves.
    #[arg(long, value_enum, default_value_t = Agent::Agy)]
    agent: Agent,
    #[arg(long)]
    cwd: PathBuf,
    /// A new session, under this id (or the new id of a forked session).
    #[arg(long = "session-id", value_parser = session_id, conflicts_with = "resume")]
    session_id: Option<SessionId>,
    /// A session to continue.
    #[arg(long, value_parser = session_id, conflicts_with = "fork")]
    resume: Option<SessionId>,
    /// A session to fork into `--session-id`.
    #[arg(long, value_parser = session_id)]
    fork: Option<SessionId>,
    #[arg(long)]
    model: Option<String>,
    /// The session that started this one through `start_session`.
    #[arg(long = "spawned-by")]
    spawned_by: Option<String>,
    /// ISO 639-1 language code when speech output asks the model to reply in its language.
    #[arg(long = "reply-language")]
    reply_language: Option<String>,
}

fn session_id(id: &str) -> Result<SessionId, String> {
    SessionId::try_from(id.to_owned()).map_err(|error| error.to_string())
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Arguments(#[from] clap::Error),
    #[error("the adapter needs --session-id or --resume")]
    NoSession,
    #[error("{0} has no session {1}")]
    NoConversation(Agent, SessionId),
    #[error("couldn't list {0}'s sessions: {1}")]
    Listing(Agent, #[source] ListingError),
    #[error("continuing {0} sessions isn't supported yet")]
    ResumeNotSupported(Agent),
    #[error("forking {0} sessions isn't supported yet")]
    ForkNotSupported(Agent),
    #[cfg(unix)]
    #[error("no runtime folder (XDG_RUNTIME_DIR)")]
    NoRuntime,
    #[cfg(windows)]
    #[error("couldn't open the pipe for Warte's tool: {0}")]
    ToolPipe(#[source] ipc::Error),
    #[cfg(windows)]
    #[error("couldn't make a random name for the tool's pipe: {0}")]
    Random(#[source] getrandom::Error),
    #[error(
        "no folder of Claude Code's to publish the session's record in ($CLAUDE_CONFIG_DIR or a home folder)"
    )]
    NoClaudeHome,
    #[cfg(unix)]
    #[error("couldn't make the session's folder: {0}")]
    Folder(#[source] std::io::Error),
    #[error("{} isn't on PATH; {}", .0, .0.install_hint())]
    NotOnPath(Agent),
    #[error("couldn't make the job that ends the agent's processes with the session: {0}")]
    Contain(#[source] std::io::Error),
    #[error("couldn't start {0}: {1}")]
    Start(Agent, #[source] std::io::Error),
    #[error("couldn't find this program: {0}")]
    Program(#[source] std::io::Error),
    #[error(transparent)]
    Inbox(#[from] inbox::Error),
    #[error("couldn't run: {0}")]
    Runtime(#[source] std::io::Error),
}

/// Runs the adapter until the window's side closes or the agent ends.
pub fn run_adapter() -> std::process::ExitCode {
    match adapter() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // The window shows what the adapter says on stderr.
            eprintln!("Warte: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Runs the messaging tool the agent starts (see [`tool`]).
pub fn run_tool() -> std::process::ExitCode {
    tool::run()
}

fn adapter() -> Result<(), Error> {
    let args = <Args as clap::Parser>::try_parse_from(std::env::args_os().skip(1))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?;
    let adapted = runtime.block_on(adapt(args));
    // Threads of the runtime's still read the agent's pipes where a process it started holds
    // them open (Node behind a launcher killed on Windows), and would hold the adapter's exit,
    // and with it the end of that process, forever.
    runtime.shutdown_background();
    adapted
}

/// Returns how you want other sessions' messages let in, as the settings say now. Settings
/// that can't be read ask about each new sender, so that nobody comes in unasked.
fn peer_messages() -> PeerMessages {
    match settings::load() {
        Ok(settings) => settings.peer_messages,
        Err(error) => {
            tracing::warn!(%error, "the settings can't be read: asking about each new sender");
            PeerMessages::AskEachSender
        }
    }
}

/// Returns the reply language currently configured for speech output, if `config.toml` can be
/// read cleanly; `Err` preserves the session's existing reply language instead of clearing it.
async fn live_reply_language() -> Option<Option<crate::tts::SpeechLanguage>> {
    tokio::task::spawn_blocking(|| {
        settings::load()
            .ok()
            .map(|loaded| loaded.tts_reply_language())
    })
    .await
    .ok()
    .flatten()
}

/// What the loop is told.
#[derive(Debug)]
enum Heard {
    Window(Option<String>),
    Agent(Option<String>),
    AgentLog(String),
    /// Another session's message, and whether you want each new sender asked about.
    Peer(inbox::IncomingPost, PeerMessages),
    Tool(CallId, tool::Request, ToolWrite),
    /// A background tool call's answer, ready to send back to the tool, plus a newly spawned
    /// peer's messaging name to let in.
    ToolDone(CallId, tool::Answer, Option<String>),
    Quotas(Option<RequestId>, Result<agy::Quotas, QuotaError>),
    ShellDone {
        id: ShellId,
        stdout: String,
        stderr: String,
        exit_code: i32,
    },
}

async fn adapt(args: Args) -> Result<(), Error> {
    let Args {
        agent,
        cwd,
        session_id,
        resume,
        fork,
        model,
        spawned_by,
        reply_language,
    } = args;
    let (id, start) = starting(agent, session_id, resume, fork).await?;
    // The name the daemon knows the session by, as it names Claude Code's (see `spawn`).
    let name = MessagingName::of(&id, &cwd);
    let own = Own::make(agent)?;
    let tools = ToolListener::bind(&own)?;
    let claude = ClaudeHome::of_user().ok_or(Error::NoClaudeHome)?;
    let inbox = inbox::Inbox::open(&claude, agent, &id, &cwd, &name)?;
    tracing::info!(inbox = %inbox.socket().display(), %name, "the session's inbox is open");
    let program = on_path(agent.program()).ok_or(Error::NotOnPath(agent))?;
    // Held until the adapter ends: on Windows the agent's processes end with it, unless the
    // agent ended by itself.
    let contained = Contained::agents().map_err(Error::Contain)?;
    let mut process = agent
        .start(&program, &cwd)
        .map_err(|source| Error::Start(agent, source))?;
    let program = std::env::current_exe().map_err(Error::Program)?;
    let allow_spawn = spawned_by.is_none();
    let mut adapter = Adapter::new(
        agent,
        id.clone(),
        cwd.clone(),
        start.clone(),
        model,
        ToolServer {
            program,
            socket: own.tool(),
            allow_spawn,
        },
    );
    adapter.set_initial_mode(agent.startup_mode());
    if let Some(parent) = spawned_by {
        adapter.let_sender_in(parent);
    }
    adapter.set_reply_language(
        reply_language
            .as_deref()
            .and_then(crate::tts::SpeechLanguage::from_iso_code),
    );

    let (heard, mut hearing) = mpsc::channel::<Heard>(QUEUE);
    let mut agent_in = process.stdin.take();
    if let Some(said) = process.stdout.take() {
        tokio::spawn(hear_lines(said, heard.clone(), |line| {
            Some(Heard::Agent(line))
        }));
    }
    if let Some(logged) = process.stderr.take() {
        tokio::spawn(hear_lines(logged, heard.clone(), |line| {
            line.map(Heard::AgentLog)
        }));
    }
    tokio::spawn(hear_lines(tokio::io::stdin(), heard.clone(), |line| {
        Some(Heard::Window(line))
    }));
    let (posted, posts) = mpsc::channel::<inbox::IncomingPost>(QUEUE);
    tokio::spawn(hear_posts(posts, heard.clone()));
    tokio::spawn(hear_tool_calls(tools, heard.clone()));
    let mut out = Out {
        window: tokio::io::stdout(),
        agent: agent_in.take(),
        program: agent,
        inbox,
        places: Places::of_user(&claude),
        claude,
        cwd,
        calls: HashMap::new(),
        name,
        allow_spawn,
        tasks: Vec::new(),
        shell: None,
        heard,
    };
    let started = adapter.start();
    out.carry_out(&mut adapter, started).await;
    // Told to end, it ends as when its input closes, and takes its files away.
    let mut ending = Ending::listen().map_err(Error::Runtime)?;
    // Once the window's side closed, when the agent has had its while to end: Cursor's CLI
    // (2026.12.10) doesn't end as its input closes, and its output would never end the loop.
    let mut agent_due: Option<tokio::time::Instant> = None;
    let mut waited = false;
    loop {
        let said = tokio::select! {
            () = ending.told() => break,
            () = out.inbox.take(&posted) => continue,
            () = tokio::time::sleep_until(agent_due.unwrap_or_else(tokio::time::Instant::now)),
                if agent_due.is_some() => {
                waited = true;
                break;
            }
            said = hearing.recv() => said,
        };
        let Some(said) = said else { break };
        if matches!(said, Heard::Window(None)) {
            if agent_due.is_none() {
                agent_due = Some(tokio::time::Instant::now() + GRACE);
            }
            // Tell agents that advertise `session/close` to end the session cleanly (stopping
            // subagents and flushing state) before closing stdin.
            let closing = adapter.closing();
            out.carry_out(&mut adapter, closing).await;
            out.agent = None;
            continue;
        }
        if let Heard::ToolDone(call, mut answer, spawned_peer) = said {
            if let Some(peer) = spawned_peer {
                adapter.let_sender_in(peer);
            }
            adapter.note_pending_peers(&mut answer);
            adapter.tool_told(call, &answer);
            out.answer(call, answer).await;
            out.sync_status(&adapter);
            continue;
        }
        if matches!(said, Heard::Window(Some(_)))
            && let Some(language) = live_reply_language().await
        {
            // Re-read the live speech reply language off the async loop so switching language in
            // Settings applies on the next turn without blocking or clearing on transient errors.
            adapter.set_reply_language(language);
        }
        let ControlFlow::Continue(effects) = out.heard(&mut adapter, said) else {
            break;
        };
        out.carry_out(&mut adapter, effects).await;
    }
    // Its input closed, the agent ends; one that doesn't within a while is killed.
    if let Some(handle) = out.shell.take() {
        handle.abort();
    }
    drop(out);
    let grace = if waited {
        std::time::Duration::ZERO
    } else {
        GRACE
    };
    let ended = match tokio::time::timeout(grace, process.wait()).await {
        // It ended by itself: `contained`, dropped as the adapter ends, lets what it left
        // running on purpose go on.
        Ok(ended) => ended,
        Err(_late) => {
            if let Err(error) = process.start_kill() {
                tracing::warn!(%error, %agent, "couldn't kill the agent");
            }
            contained.end_with_adapter();
            process.wait().await
        }
    };
    tracing::info!(?ended, %agent, "the agent ended");
    drop(own);
    Ok(())
}

/// Returns the session's id and how it starts: new with `session_id`, a fork of `fork`, or
/// `resume` continued.
async fn starting(
    agent: Agent,
    session_id: Option<SessionId>,
    resume: Option<SessionId>,
    fork: Option<SessionId>,
) -> Result<(SessionId, Start), Error> {
    match (session_id, resume, fork) {
        (Some(id), None, None) => Ok((id, Start::New)),
        (Some(id), None, Some(of)) => {
            if !agent.can_fork() {
                return Err(Error::ForkNotSupported(agent));
            }
            let conversation = resolve_conversation(agent, &of)
                .await
                .map_err(|source| Error::Listing(agent, source))?
                .ok_or(Error::NoConversation(agent, of))?;
            Ok((id, Start::Fork(conversation)))
        }
        (None, Some(id), None) => {
            if !agent.loads_sessions() {
                return Err(Error::ResumeNotSupported(agent));
            }
            let conversation = resolve_conversation(agent, &id)
                .await
                .map_err(|source| Error::Listing(agent, source))?
                .ok_or_else(|| Error::NoConversation(agent, id.clone()))?;
            let start = if agent.resume_replays() {
                // Their histories Warte doesn't read: `session/load` replays them.
                Start::ResumeReplay(conversation)
            } else {
                Start::Resume(conversation)
            };
            Ok((id, start))
        }
        _ => Err(Error::NoSession),
    }
}

/// Tells the loop each line `read` gives, and its end, as `heard_as` makes them; `None` from
/// it tells nothing.
async fn hear_lines<Read>(
    read: Read,
    heard: mpsc::Sender<Heard>,
    heard_as: impl Fn(Option<String>) -> Option<Heard>,
) where
    Read: tokio::io::AsyncRead + Unpin,
{
    let mut lines = BufReader::new(read).lines();
    loop {
        // An input that fails to read has ended.
        let line = lines.next_line().await.ok().flatten();
        let ended = line.is_none();
        if let Some(said) = heard_as(line)
            && heard.send(said).await.is_err()
        {
            tracing::debug!("the adapter's loop ended before its input did");
            return;
        }
        if ended {
            return;
        }
    }
}

/// Tells the loop each post to the session's inbox, with how you want new senders let in as
/// the settings say when it comes.
async fn hear_posts(mut posts: mpsc::Receiver<inbox::IncomingPost>, heard: mpsc::Sender<Heard>) {
    while let Some(post) = posts.recv().await {
        let peer_messages = tokio::task::spawn_blocking(peer_messages)
            .await
            .unwrap_or(PeerMessages::AskEachSender);
        if heard.send(Heard::Peer(post, peer_messages)).await.is_err() {
            return;
        }
    }
}

/// Tells the loop each call of Warte's tool, numbered as they come, with where its answer
/// goes.
async fn hear_tool_calls(tools: ToolListener, heard: mpsc::Sender<Heard>) {
    let mut next = 0;
    loop {
        let (read, write) = match tools.accept().await {
            Ok(call) => call,
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                tracing::warn!(%error, "the tool's pipe closed: its calls go unheard");
                return;
            }
            Err(error) => {
                tracing::debug!(%error, "a call of the tool that didn't come through");
                continue;
            }
        };
        next += 1;
        let call = CallId(next);
        let heard = heard.clone();
        tokio::spawn(async move {
            let mut line = String::new();
            let read = BufReader::new(read.take(TOOL_CALL_BYTES))
                .read_line(&mut line)
                .await;
            match read.ok().and_then(|_| serde_json::from_str(&line).ok()) {
                Some(request) => {
                    if heard.send(Heard::Tool(call, request, write)).await.is_err() {
                        tracing::debug!("a tool call after the adapter's loop ended");
                    }
                }
                None => tracing::debug!("a tool call that isn't one"),
            }
        });
    }
}

/// Where the adapter's effects go.
#[derive(Debug)]
struct Out {
    window: tokio::io::Stdout,
    agent: Option<ChildStdin>,
    /// Which agent it is.
    program: Agent,
    /// Where other sessions post to this one, under the session's id and name.
    inbox: inbox::Inbox,
    /// Where the running sessions' records and inboxes are, for the messaging tool.
    places: Places,
    /// Claude Code's folder, for checking folder trust when starting a Claude Code session.
    claude: ClaudeHome,
    /// The folder the session works in.
    cwd: PathBuf,
    /// The tool's calls waiting for their answer.
    calls: HashMap<CallId, ToolWrite>,
    /// The session's name for messaging, which the messages it sends come from.
    name: MessagingName,
    /// Whether this session is permitted to start further sessions.
    allow_spawn: bool,
    /// The subagents last told to the window.
    tasks: Vec<BackgroundTask>,
    /// In-flight `!` inline shell task, if any.
    shell: Option<tokio::task::JoinHandle<()>>,
    /// Where what is asked in the background comes back to the loop.
    heard: mpsc::Sender<Heard>,
}

impl Out {
    /// Gives the adapter what the loop heard, and returns what it says to do; `Break` once
    /// the agent has ended.
    fn heard(&mut self, adapter: &mut Adapter, said: Heard) -> ControlFlow<(), Vec<Effect>> {
        let effects = match said {
            Heard::Window(Some(line)) => adapter.window_said(&line),
            Heard::Window(None) => {
                // The daemon closed the session's input: the agent's goes too, and it ends.
                self.agent = None;
                Vec::new()
            }
            Heard::Agent(Some(line)) => adapter.agent_said(&line),
            Heard::Agent(None) => return ControlFlow::Break(()),
            Heard::AgentLog(line) => {
                eprintln!("{}: {line}", self.program);
                Vec::new()
            }
            Heard::Peer(post, peer_messages) => {
                adapter.peer(post.content, post.verified_sender.as_deref(), peer_messages)
            }
            Heard::Tool(call, request, write) => {
                self.calls.insert(call, write);
                match request {
                    tool::Request::Send { to, message } => adapter.tool_called(call, to, message),
                    tool::Request::List => adapter.listing_asked(call),
                    tool::Request::CheckMessages => adapter.check_messages_asked(call),
                    tool::Request::StartSession {
                        backend,
                        cwd,
                        model,
                        prompt,
                    } => adapter.start_session_asked(
                        call,
                        StartSessionInput {
                            backend,
                            cwd,
                            model,
                            prompt,
                        },
                    ),
                }
            }
            Heard::ToolDone(..) => Vec::new(),
            Heard::Quotas(request, told) => adapter.quotas_told(request, told),
            Heard::ShellDone {
                id,
                stdout,
                stderr,
                exit_code,
            } => adapter.shell_done(id, &stdout, &stderr, exit_code),
        };
        ControlFlow::Continue(effects)
    }

    /// Does what the adapter said. What the tool is answered goes back to the adapter,
    /// as the agent tells nothing of an MCP tool's result.
    async fn carry_out(&mut self, adapter: &mut Adapter, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::ToAgent(message) => match message.to_line() {
                    Ok(line) => {
                        if let Some(agent) = self.agent.as_mut()
                            && write_line(agent, &line).await.is_err()
                        {
                            tracing::debug!("the agent's input closed");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "a line for the agent that can't be written: not sent");
                    }
                },
                Effect::ToWindow(event) => self.tell(&event).await,
                Effect::Named(id) => self.named(&id),
                Effect::Send {
                    call,
                    to,
                    message,
                    class,
                } => {
                    let mut told = self
                        .carried(Job::Send(SendArguments { to, message, class }))
                        .await;
                    adapter.note_pending_peers(&mut told);
                    adapter.tool_told(call, &told);
                    self.answer(call, told).await;
                }
                Effect::List(call) => {
                    let mut told = self.carried(Job::List).await;
                    adapter.note_pending_peers(&mut told);
                    adapter.tool_told(call, &told);
                    self.answer(call, told).await;
                }
                Effect::StartSession { call, input } => self.start_session(call, input),
                Effect::AnswerTool { call, answer } => self.answer(call, answer).await,
                Effect::Subagents { conversation } => self.subagents(conversation).await,
                Effect::Quotas { request } => self.ask_quotas(request),
                Effect::RunShell { id, command } => self.run_shell(id, command),
                Effect::CancelShell => {
                    if let Some(handle) = self.shell.take() {
                        handle.abort();
                    }
                }
            }
        }
        self.sync_status(adapter);
    }

    /// Publishes the session's current live status in its inbox record when it changes.
    fn sync_status(&mut self, adapter: &Adapter) {
        if let Err(error) = self.inbox.set_status(adapter.status()) {
            tracing::warn!(%error, "couldn't update the session's live status");
        }
    }

    /// Asks the daemon to start a detached session in the background; the answer comes back
    /// to the loop.
    fn start_session(&self, call: CallId, input: StartSessionInput) {
        if !self.allow_spawn {
            let heard = self.heard.clone();
            let told = tool::Answer {
                text: "Sessions started by another session cannot start further sessions."
                    .to_owned(),
                error: true,
            };
            tokio::spawn(async move {
                if heard.send(Heard::ToolDone(call, told, None)).await.is_err() {
                    tracing::debug!("a start_session refusal finished after the adapter ended");
                }
            });
            return;
        }
        let default_cwd = self.cwd.clone();
        let claude = self.claude.clone();
        let caller = self.name.to_string();
        let heard = self.heard.clone();
        tokio::spawn(async move {
            let answer = tokio::task::spawn_blocking(move || {
                spawn_in_daemon(&claude, &default_cwd, caller, input)
            })
            .await
            .unwrap_or_else(|error| Err(SpawnSessionError::Task(error)));
            let (told, spawned_peer) = match answer {
                Ok((program, cwd, spawned)) => {
                    let peer = spawned.name.clone();
                    (
                        tool::Answer {
                            text: format!(
                                "Started {program} session in {}.\nName: {}\nSession ID: {}\nUse \
                                 send_message with to={:?} to talk to it.",
                                cwd.display(),
                                spawned.name,
                                spawned.session,
                                spawned.name,
                            ),
                            error: false,
                        },
                        Some(peer),
                    )
                }
                Err(error) => (
                    tool::Answer {
                        text: error.to_string(),
                        error: true,
                    },
                    None,
                ),
            };
            if heard
                .send(Heard::ToolDone(call, told, spawned_peer))
                .await
                .is_err()
            {
                tracing::debug!("a start_session finished after the adapter's loop ended");
            }
        });
    }

    /// Asks the agent for its plan's quotas in the background; the answer comes back to the
    /// loop.
    fn ask_quotas(&self, request: Option<RequestId>) {
        let agent = self.program;
        let cwd = self.cwd.clone();
        let heard = self.heard.clone();
        tokio::spawn(async move {
            let told = quotas(agent, cwd).await;
            if heard.send(Heard::Quotas(request, told)).await.is_err() {
                tracing::debug!("the plan's quotas came after the adapter's loop ended");
            }
        });
    }

    /// Runs a user-typed `!` shell command in `self.cwd` in the background; aborting the handle
    /// drops the child with `kill_on_drop(true)`.
    fn run_shell(&mut self, id: ShellId, command: String) {
        if let Some(handle) = self.shell.take() {
            handle.abort();
        }
        let cwd = self.cwd.clone();
        let heard = self.heard.clone();
        self.shell = Some(tokio::spawn(async move {
            let (stdout, stderr, exit_code) = run_local_shell(&cwd, &command).await;
            if heard
                .send(Heard::ShellDone {
                    id,
                    stdout,
                    stderr,
                    exit_code,
                })
                .await
                .is_err()
            {
                tracing::debug!("the shell command finished after the adapter's loop ended");
            }
        }));
    }

    /// Sends an event to the window, through the daemon.
    async fn tell(&mut self, event: &agent::Event) {
        match serde_json::to_string(event) {
            Ok(line) => {
                if write_line(&mut self.window, &line).await.is_err() {
                    tracing::debug!("the window's side closed");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "an event for the window that can't be written: not sent");
            }
        }
    }

    /// Tells the window the subagents the agent keeps for `conversation`, if they changed.
    async fn subagents(&mut self, conversation: String) {
        let Ok(conversation) = SessionId::try_from(conversation) else {
            tracing::debug!("a conversation id that isn't agy's: no subagents read");
            return;
        };
        let tasks = brain::tasks(&conversation);
        if tasks != self.tasks {
            self.tasks.clone_from(&tasks);
            self.tell(&agent::Event::System(System::BackgroundTasksChanged {
                tasks,
            }))
            .await;
        }
    }

    /// Carries out a call of Warte's tool (see [`outbox::carry_out`]).
    async fn carried(&self, job: Job) -> tool::Answer {
        let sender = self.name.clone();
        let places = self.places.clone();
        let carried =
            tokio::task::spawn_blocking(move || outbox::carry_out(&places, &sender, &job))
                .await
                .unwrap_or(Outcome::Refused(outbox::Refusal::Failed));
        let (text, error) = carried.told();
        tool::Answer { text, error }
    }

    async fn answer(&mut self, call: CallId, answer: tool::Answer) {
        let Some(mut write) = self.calls.remove(&call) else {
            return;
        };
        let line = match serde_json::to_string(&answer) {
            Ok(line) => line,
            Err(error) => {
                // Dropping the socket ends the call, which the tool then reports as failed.
                tracing::warn!(%error, "an answer for the tool that can't be written: not sent");
                return;
            }
        };
        if write_line(&mut write, &line).await.is_err() {
            tracing::debug!("the tool's call went away");
        }
    }

    /// Renames the session to the agent's id: its record says so, with the name that id gives
    /// it, for other sessions and the running list.
    fn named(&mut self, id: &SessionId) {
        self.name = MessagingName::of(id, &self.cwd);
        if let Err(error) = self.inbox.rename(id, &self.name) {
            tracing::warn!(%error, "couldn't publish the session under the agent's id");
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum SpawnSessionError {
    #[error(transparent)]
    Folder(#[from] FolderError),
    #[error(
        "start_session stays within this project and its git worktrees; {} is outside {}",
        target.display(),
        allowed.display()
    )]
    OutsideProject { target: PathBuf, allowed: PathBuf },
    #[error(
        "{} isn't trusted in Warte, and {} has no option to start without its settings",
        folder.display(),
        backend.program()
    )]
    Untrusted {
        backend: crate::provider::Backend,
        folder: PathBuf,
    },
    #[error("couldn't reach Warte's daemon: {0}")]
    Ipc(#[from] ipc::Error),
    #[error(transparent)]
    Greet(#[from] NotGreeted),
    #[error("{0}")]
    Start(#[from] ipc::StartFailure),
    #[error("Warte's daemon ended before starting the session")]
    Closed,
    #[error("Warte failed while starting the session: {0}")]
    Task(#[source] tokio::task::JoinError),
}

/// Connects to the running daemon and asks it to start a detached session within the caller's
/// project or git worktrees.
fn spawn_in_daemon(
    claude: &ClaudeHome,
    default_cwd: &std::path::Path,
    parent: String,
    input: StartSessionInput,
) -> Result<(&'static str, PathBuf, SpawnedSession), SpawnSessionError> {
    let cwd = Folder::at(input.cwd.unwrap_or_else(|| default_cwd.to_path_buf()))?.into_path();
    if !same_repository(default_cwd, &cwd) {
        return Err(SpawnSessionError::OutsideProject {
            target: cwd,
            allowed: default_cwd.to_path_buf(),
        });
    }
    let folder = ipc::Folder::open()?;
    let mut channel = Channel::connect(&folder)?;
    let mut deframer = Deframer::default();
    channel.send(&ToDaemon::Hello { protocol: PROTOCOL })?;
    let hello = channel.recv(&mut deframer)?;
    let hosted = channel.recv(&mut deframer)?;
    let greeting = greeted(hello, hosted)?;
    let trusted = greeting
        .settings
        .as_ref()
        .is_ok_and(|settings| trust::trusted_in_warte(&cwd, settings))
        || trust::accepted_in_terminal(claude, &cwd);
    let folder_configuration =
        if !input.backend.capabilities(SignInWith::Account).folder_trust || trusted {
            FolderConfiguration::Read
        } else if input.backend.skips_folder_settings() {
            FolderConfiguration::Skipped
        } else {
            return Err(SpawnSessionError::Untrusted {
                backend: input.backend,
                folder: cwd,
            });
        };
    let request = ActId::default().next();
    let launch = Launch {
        backend: input.backend,
        cwd: cwd.clone(),
        conversation: Conversation::New(SessionId::new_random()),
        model: input.model,
        folder_configuration,
        sign_in: SignInWith::Account,
        origin: Origin::Session { parent },
        reply_language: None,
    };
    channel.send(&ToDaemon::Spawn {
        request,
        launch,
        prompt: input.prompt,
    })?;
    loop {
        match channel.recv(&mut deframer)? {
            FromDaemon::Spawned {
                request: answered,
                result,
            } if answered == request => {
                return Ok((input.backend.program(), cwd, result?));
            }
            FromDaemon::ShuttingDown => return Err(SpawnSessionError::Closed),
            FromDaemon::Hello { .. }
            | FromDaemon::Started { .. }
            | FromDaemon::Failed { .. }
            | FromDaemon::Output { .. }
            | FromDaemon::Ended { .. }
            | FromDaemon::Done { .. }
            | FromDaemon::Trusted { .. }
            | FromDaemon::ClaudeTrust { .. }
            | FromDaemon::Hosted(_)
            | FromDaemon::HostedPeek { .. }
            | FromDaemon::Refused { .. }
            | FromDaemon::Answer { .. }
            | FromDaemon::OverviewChunk { .. }
            | FromDaemon::Lines { .. }
            | FromDaemon::Changed(_)
            | FromDaemon::SettingsNotKept(_)
            | FromDaemon::SettingsRead(_)
            | FromDaemon::ApiKeyStored { .. }
            | FromDaemon::Created { .. }
            | FromDaemon::TurnChanged { .. }
            | FromDaemon::Spawned { .. }
            | FromDaemon::Waking { .. }
            | FromDaemon::Woke { .. }
            | FromDaemon::Invited { .. } => {}
        }
    }
}

async fn write_line(
    to: &mut (impl tokio::io::AsyncWrite + Unpin),
    line: &impl std::fmt::Display,
) -> std::io::Result<()> {
    to.write_all(format!("{line}\n").as_bytes()).await?;
    to.flush().await
}

/// Runs a user-typed `!` shell command in `cwd`, draining stdout/stderr to EOF without closing
/// the pipes early (avoiding SIGPIPE), killing the entire process tree if aborted, and returning
/// promptly once the shell exits even if a background child inherited the pipes.
async fn run_local_shell(cwd: &std::path::Path, command: &str) -> (String, String, i32) {
    let (mut child, mut guard) = match spawn_shell(cwd, command) {
        Ok(spawned) => spawned,
        Err(error) => return (String::new(), format!("couldn't start shell: {error}"), 1),
    };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut out = BoundedOutput::default();
    let mut err = BoundedOutput::default();
    let mut out_buf = [0_u8; 8192];
    let mut err_buf = [0_u8; 8192];
    let mut wait_error: Option<std::io::Error> = None;
    let exit_code;
    loop {
        tokio::select! {
            read = read_pipe(&mut stdout, &mut out_buf), if stdout.is_some() => {
                if let Some(error) = apply_pipe_read(read, &out_buf, &mut stdout, &mut out) {
                    err.note_error("stdout", &error);
                }
            }
            read = read_pipe(&mut stderr, &mut err_buf), if stderr.is_some() => {
                if let Some(error) = apply_pipe_read(read, &err_buf, &mut stderr, &mut err) {
                    err.note_error("stderr", &error);
                }
            }
            waited = child.wait() => {
                guard.disarm();
                match waited {
                    Ok(status) => exit_code = status.code().unwrap_or(1),
                    Err(error) => {
                        wait_error = Some(error);
                        exit_code = 1;
                    }
                }
                break;
            }
        }
    }
    // Collect any buffered output written just before the shell exited within one fixed
    // deadline, so a chatty background child can't postpone completion forever.
    let drain_deadline = tokio::time::Instant::now() + SHELL_PIPE_DRAIN;
    while stdout.is_some() || stderr.is_some() {
        tokio::select! {
            read = read_pipe(&mut stdout, &mut out_buf), if stdout.is_some() => {
                if let Some(error) = apply_pipe_read(read, &out_buf, &mut stdout, &mut out) {
                    err.note_error("stdout", &error);
                }
            }
            read = read_pipe(&mut stderr, &mut err_buf), if stderr.is_some() => {
                if let Some(error) = apply_pipe_read(read, &err_buf, &mut stderr, &mut err) {
                    err.note_error("stderr", &error);
                }
            }
            () = tokio::time::sleep_until(drain_deadline) => break,
        }
    }
    // Keep draining any pipe still held open by a background child until EOF so it doesn't hit
    // SIGPIPE/EPIPE on its next write while the adapter stays open.
    if let Some(pipe) = stdout {
        tokio::spawn(drain_pipe_to_eof(pipe));
    }
    if let Some(pipe) = stderr {
        tokio::spawn(drain_pipe_to_eof(pipe));
    }
    let out_text = out.finish();
    let mut err_text = err.finish();
    if let Some(error) = wait_error {
        if !err_text.is_empty() && !err_text.ends_with('\n') {
            err_text.push('\n');
        }
        err_text.push_str("couldn't wait for shell: ");
        err_text.push_str(&error.to_string());
    }
    (out_text, err_text, exit_code)
}

/// Captures up to [`MAX_SHELL_OUTPUT`] bytes while allowing callers to keep draining to EOF.
#[derive(Default)]
struct BoundedOutput {
    kept: Vec<u8>,
    truncated: bool,
    read_error: Option<String>,
}

impl BoundedOutput {
    fn push(&mut self, chunk: &[u8]) {
        if self.kept.len() < MAX_SHELL_OUTPUT {
            let room = MAX_SHELL_OUTPUT - self.kept.len();
            if chunk.len() <= room {
                self.kept.extend_from_slice(chunk);
            } else {
                if let Some(head) = chunk.get(..room) {
                    self.kept.extend_from_slice(head);
                }
                self.truncated = true;
            }
        } else {
            self.truncated = true;
        }
    }

    fn note_error(&mut self, stream: &str, error: &std::io::Error) {
        if self.read_error.is_none() {
            self.read_error = Some(format!("couldn't read {stream}: {error}"));
        }
    }

    fn finish(self) -> String {
        let mut text = String::from_utf8_lossy(&self.kept).into_owned();
        if self.truncated {
            text.push_str("\n… (output truncated)");
        }
        if let Some(error) = self.read_error {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&error);
        }
        text
    }
}

async fn read_pipe(
    pipe: &mut Option<impl tokio::io::AsyncRead + Unpin>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match pipe {
        Some(reader) => reader.read(buf).await,
        None => Ok(0),
    }
}

async fn drain_pipe_to_eof(mut pipe: impl tokio::io::AsyncRead + Unpin) {
    let mut scratch = [0_u8; 8192];
    while matches!(pipe.read(&mut scratch).await, Ok(n) if n > 0) {}
}

fn apply_pipe_read<R>(
    result: std::io::Result<usize>,
    buf: &[u8],
    pipe: &mut Option<R>,
    target: &mut BoundedOutput,
) -> Option<std::io::Error> {
    match result {
        Ok(0) => {
            *pipe = None;
            None
        }
        Ok(n) => {
            if let Some(chunk) = buf.get(..n) {
                target.push(chunk);
            }
            None
        }
        Err(error) => {
            *pipe = None;
            Some(error)
        }
    }
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_load_and_fork_according_to_capabilities() {
        assert!(Agent::Opencode.loads_sessions());
        assert!(Agent::Opencode.can_fork());
        assert!(Agent::Agy.loads_sessions());
        assert!(Agent::Agy.can_fork());
        assert!(Agent::Cursor.loads_sessions());
        assert!(!Agent::Cursor.can_fork());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_shell_drains_output_past_cap_without_breaking_command() {
        let dir = std::env::temp_dir().join(format!("warte-shell-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let marker = dir.join("done.flag");
        if marker.exists() {
            std::fs::remove_file(&marker).expect("removed stale marker");
        }
        // Emit > 300 KiB of stdout, then create `done.flag` to prove the command wasn't killed
        // by SIGPIPE/EPIPE when output exceeded MAX_SHELL_OUTPUT.
        let command = format!(
            "awk 'BEGIN {{ for (i = 0; i < 40000; i++) print \"0123456789\" }}' && touch '{}'",
            marker.display()
        );
        let (stdout, stderr, exit_code) = run_local_shell(&dir, &command).await;
        assert_eq!(exit_code, 0, "stderr: {stderr}");
        assert!(
            marker.exists(),
            "command must finish cleanly past output cap without SIGPIPE"
        );
        assert!(stdout.ends_with("… (output truncated)"));
        std::fs::remove_dir_all(&dir).expect("cleaned temp dir");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_shell_returns_promptly_when_background_child_keeps_pipes_open() {
        let dir = std::env::temp_dir();
        let (stdout, stderr, exit_code) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            run_local_shell(&dir, "sleep 15 & echo $!"),
        )
        .await
        .expect("shell must not wait for background child to exit");
        assert_eq!(exit_code, 0, "stderr: {stderr}");
        let bg_pid: i32 = stdout.trim().parse().expect("background pid printed");
        if let Some(pid) = rustix::process::Pid::from_raw(bg_pid)
            && let Err(error) = rustix::process::kill_process(pid, rustix::process::Signal::KILL)
        {
            assert_eq!(error, rustix::io::Errno::SRCH);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_shell_does_not_block_on_chatty_background_child() {
        let dir = std::env::temp_dir();
        // Background child prints every 20 ms for 4 s; fixed drain deadline must return well
        // before that without resetting on every chunk.
        let command =
            "(i=0; while [ $i -lt 200 ]; do echo tick; sleep 0.02; i=$((i+1)); done) & echo $!";
        let (stdout, stderr, exit_code) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_local_shell(&dir, command),
        )
        .await
        .expect("chatty background child must not postpone drain forever");
        assert_eq!(exit_code, 0, "stderr: {stderr}");
        let bg_pid: i32 = stdout
            .lines()
            .find_map(|line| line.trim().parse().ok())
            .expect("background pid printed");
        if let Some(pid) = rustix::process::Pid::from_raw(bg_pid)
            && let Err(error) = rustix::process::kill_process(pid, rustix::process::Signal::KILL)
        {
            assert_eq!(error, rustix::io::Errno::SRCH);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_shell_keeps_draining_pipes_for_quiet_background_child() {
        let dir = std::env::temp_dir().join(format!("warte-shell-bg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let fifo = dir.join("done.fifo");
        if fifo.exists() {
            std::fs::remove_file(&fifo).expect("removed stale fifo");
        }
        let mk = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(mk.success());

        // Background child sleeps past SHELL_PIPE_DRAIN (100 ms), then prints to stdout and
        // signals `done.fifo`. If stdout was closed after the drain deadline, `echo late` would
        // die to SIGPIPE and `done.fifo` would never be written.
        let command = format!(
            "(sleep 0.25 && echo late && echo ok > '{}') & echo started",
            fifo.display()
        );
        let (stdout, stderr, exit_code) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_local_shell(&dir, &command),
        )
        .await
        .expect("foreground shell returns promptly");
        assert_eq!(exit_code, 0, "stderr: {stderr}");
        assert_eq!(stdout, "started\n");

        let fifo_read = fifo.clone();
        let signal = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::task::spawn_blocking(move || std::fs::read_to_string(&fifo_read)),
        )
        .await
        .expect("background child must survive writing past the drain deadline")
        .expect("join")
        .expect("read fifo");
        assert_eq!(signal, "ok\n");
        std::fs::remove_dir_all(&dir).expect("cleaned temp dir");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropping_shell_guard_kills_child_process_group() {
        let dir = std::env::temp_dir();
        let (mut child, guard) =
            spawn_shell(&dir, "sleep 30 & echo $!; wait").expect("spawned shell");
        let stdout = child.stdout.take().expect("stdout pipe");
        let mut reader = BufReader::new(stdout);
        let mut pid_line = String::new();
        reader.read_line(&mut pid_line).await.expect("read pid");
        let child_pid: i32 = pid_line.trim().parse().expect("child pid");
        assert!(child_pid > 0);

        // Simulate user interrupt aborting the shell task: dropping child + guard kills the
        // entire process group, closing the pipe inherited by `sleep 30`.
        drop(guard);
        drop(child);

        let mut rest = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            reader.read_to_end(&mut rest),
        )
        .await
        .expect("pipe must reach EOF promptly once child process group is killed")
        .expect("read to EOF");
    }
}
