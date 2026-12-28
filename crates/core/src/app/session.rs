//! A session: opening it, attaching to it, continuing it, and letting it go.

use std::path::{Path, PathBuf};

use crate::agent::Agent;
use crate::chat::Chat;
use crate::external::wire::{ControlRequest, RenameSource, TranscriptLine};
use crate::ids::SessionId;
use crate::ipc::{self, Hosted, Read, Target, ToDaemon};
use crate::link;
use crate::present::{Command, Frontend};
use crate::provider::{self, Resume};
use crate::sessions;
use crate::settings::{Change, OpenSession};

use super::panes::PendingOpen;
use super::{
    ApiKeyKept, App, INITIALIZE, LivePane, Location, PoppingOut, Reading, Refresh, Request, SignIn,
    Watch,
};

impl<F: Frontend> App<F> {
    /// Lets go of the process. One the user used, or with something under way, runs on in the
    /// daemon, for this window or another to come back to (it is listed as running). One only
    /// opened to read ends, as its transcript resumes it as it was.
    pub(super) fn let_go(&mut self) {
        let under_way = self.under_way();
        if let Some(process) = self.pane.process.take() {
            if under_way || process.used() {
                if let Some(id) = &self.pane.status.session_id {
                    for item in &mut self.hosted {
                        if &item.session == id {
                            item.attached = false;
                        }
                    }
                }
                process.detach();
            } else {
                let pid = process.pid();
                if let Some(id) = &self.pane.status.session_id {
                    self.hosted.retain(|item| &item.session != id);
                }
                if let Some(pid) = pid {
                    self.live.retain(|running| running.pid != pid);
                }
            }
        }
    }

    /// Keeps the session shown open once you used it, so the start page lists it until you
    /// close it, also after a restart.
    pub(super) fn keep_open(&mut self) {
        let Some(session) = self.pane.status.session_id.clone() else {
            return;
        };
        let Some(folder) = self.pane_folder().map(Path::to_path_buf) else {
            return;
        };
        if !self.pane.process.as_ref().is_some_and(Agent::used) {
            return;
        }
        let open = OpenSession {
            session,
            folder,
            backend: self.pane.status.backend,
        };
        if !self.settings.open_sessions.contains(&open) {
            self.change_settings(Change::KeepOpen(open));
        }
    }

    /// Names the session shown `title`, through its process, which keeps the name in the
    /// session's transcript: the session lists here, Claude Code's `/resume` and other sessions
    /// then know it by that name.
    pub(super) fn rename_session(&mut self, title: &str) {
        let title = title.trim();
        if title.is_empty() || self.pane.watch.is_some() || !self.pane.status.capabilities().rename
        {
            return;
        }
        let Some(session_id) = self.pane.status.session_id.clone() else {
            self.pane
                .chat
                .info("A new session is named once it has started; send it something first.");
            self.view.scroll_to_end();
            return;
        };
        // A session resting since it was opened has no process yet: it starts to take the name.
        if !self.ensure_process() {
            self.pane
                .chat
                .info("The session is named once it runs; trust its folder first.");
            self.view.scroll_to_end();
            return;
        }
        let request = ControlRequest::RenameSession {
            title: title.to_owned(),
            source: RenameSource::Host,
            session_id,
        };
        self.request(request, Request::Rename(title.to_owned()));
    }

    /// Takes the name the process kept for the session.
    pub(super) fn renamed(&mut self, title: String) {
        self.pane.status.title = Some(title);
        self.dirty.sessions = true;
        // The lists read the name back from the transcript.
        self.load_sessions();
        self.refresh_overview();
    }

    /// Takes session `id` off the open ones. Its process ends if Warte runs it and no window
    /// shows it; one shown runs on there.
    pub(super) fn close_session(&mut self, id: SessionId) {
        if let Some(hosted) = self
            .hosted
            .iter()
            .find(|hosted| hosted.session == id && !hosted.attached)
            && link::send(&self.link, ToDaemon::EndHosted { hosted: hosted.id }).is_err()
        {
            self.fail("Lost the Warte daemon.");
        }
        self.change_settings(Change::Close(id));
        self.refresh_overview();
    }

    /// Opens the session shown in a window of its own, and goes to its project's page here.
    /// One this window runs is let go of, used or not, and the window opens once the daemon
    /// says no window shows it ([`Self::pop_out_if_free`]): the new window then takes it over
    /// rather than following it.
    pub(super) fn pop_out(&mut self) {
        let Some(folder) = self.pane_folder().map(Path::to_path_buf) else {
            return;
        };
        let Some(session) = self.pane.status.session_id.clone() else {
            return;
        };
        match self.pane.process.take() {
            Some(process) => {
                process.detach();
                self.popping_out.push(PoppingOut {
                    session,
                    folder: folder.clone(),
                });
            }
            None => self.view.command(Command::PopOut {
                folder: folder.clone(),
                session,
            }),
        }
        if !self.other_live.is_empty() || !self.parked_panes.is_empty() {
            let pane_id = self.pane.id;
            self.close_pane(pane_id);
        } else {
            self.clear_strip();
            self.enter_project(folder);
        }
    }

    /// Opens the windows sessions pop out into, each once no window shows it: let go of, or
    /// ended meanwhile.
    pub(super) fn pop_out_if_free(&mut self) {
        let (shown, free): (Vec<PoppingOut>, Vec<PoppingOut>) =
            std::mem::take(&mut self.popping_out)
                .into_iter()
                .partition(|popping| {
                    self.hosted
                        .iter()
                        .any(|hosted| hosted.session == popping.session && hosted.attached)
                });
        self.popping_out = shown;
        for PoppingOut { session, folder } in free {
            self.view.command(Command::PopOut { folder, session });
        }
    }

    /// Leaves the session shown for another, letting go of its process.
    pub(super) fn leave(&mut self) {
        self.view.clear_selection();
        self.close_peek();
        self.let_go();
        self.stop();
        // A process let go of runs on, listed by its record, which the list read while it was
        // this window's left out; nothing else would read it again for up to a minute.
        self.list_live();
    }

    pub(super) fn new_session(
        &mut self,
        backend: provider::Backend,
        sign_in: provider::SignInWith,
    ) {
        let Some(folder) = self.active_folder().map(Path::to_path_buf) else {
            return;
        };
        self.open_new_in_folder(folder, backend, sign_in);
    }

    pub(super) fn open_new_in_folder(
        &mut self,
        folder: PathBuf,
        backend: provider::Backend,
        sign_in: provider::SignInWith,
    ) {
        if self.needs_close_oldest(false) {
            self.request_close_oldest(PendingOpen::NewSession {
                folder,
                backend,
                sign_in,
            });
            return;
        }
        self.prepare_pane_for_open(folder, false);
        self.location = Location::Workspace;
        self.reset_session(None, None, backend);
        // agy and opencode sign in themselves.
        self.pane.status.sign_in_with = if !backend.capabilities(sign_in).api_key_sign_in {
            provider::SignInWith::Account
        } else {
            sign_in
        };
        self.start(None);
        self.mark_all_dirty();
        self.view.focus_composer();
    }

    /// Shows session `id`, or a new one with `id` `None`, in a fresh pane: what the pane held
    /// belongs to the session shown before. The process was let go of already.
    pub(super) fn reset_session(
        &mut self,
        id: Option<SessionId>,
        title: Option<String>,
        backend: provider::Backend,
    ) {
        self.close_markdown_preview();
        self.forget_watch();
        let pane_id = self.pane.id;
        let folder = self.pane.folder.clone();
        let left = std::mem::replace(
            &mut self.pane,
            LivePane::new(pane_id, folder, backend, None),
        );
        // The model picked is kept for later processes of the same program.
        self.pane.status.model_choice = left.status.model_choice;
        // The composer is the window's: the images pasted go with its draft.
        self.pane.attached = left.attached;
        self.pane.draft = left.draft;
        // The command line's prompt waits for the session it continues to be shown.
        self.pane.held_prompt = left.held_prompt;
        // Claude Code's sign-in is the account's; what failed on it belongs to the session it
        // was sent in.
        self.pane.status.sign_in = match left.status.sign_in {
            SignIn::Refused { .. } => SignIn::Refused { failed: None },
            known @ (SignIn::Unknown | SignIn::SignedIn | SignIn::Asked) => known,
        };
        self.pane.status.session_id = id;
        self.pane.status.title = title;
        self.pane.chat.clear();
        // A session that was to be continued once its sign-in was picked isn't, once another is
        // shown.
        self.choosing_sign_in = None;
        self.stop_speaking();
        self.cancel_dictation();
        self.sync_stt_project_topic();
        self.pane.dirty.side = true;
        // The project page's filter would hide running sessions from the top bar's list.
        self.session_filter.clear();
        self.dirty.sessions = true;
        self.show_recall();
    }

    /// Returns the folder a session works in: its worktree if it has one, else where its
    /// process runs, else, for a saved one, the project's.
    pub(super) fn session_folder(&self, id: &SessionId) -> Option<PathBuf> {
        if self.pane.status.session_id.as_ref() == Some(id)
            && let Some(worktree) = self.current_worktree()
        {
            return Some(worktree.path.clone());
        }
        if let Some(live) = self.live.iter().find(|live| &live.id == id) {
            return Some(
                live.worktree
                    .as_ref()
                    .map_or(&live.cwd, |worktree| &worktree.path)
                    .clone(),
            );
        }
        if let Some(saved) = self.sessions.iter().find(|saved| &saved.id == id)
            && let Some(worktree) = &saved.worktree
        {
            return Some(worktree.path.clone());
        }
        if let Some(hosted) = self.hosted.iter().find(|hosted| &hosted.session == id) {
            return Some(hosted.cwd.clone());
        }
        self.active_folder().map(Path::to_path_buf)
    }

    /// Shows a saved session and continues it; one running elsewhere is only watched.
    pub(super) fn open_session(&mut self, id: SessionId) {
        let folder = self.resume_folder_for(&id);
        self.open_session_in_folder(folder, id);
    }

    /// Continues a session named on the command line with `--resume`, keeping `--backend` when
    /// `session/list` hasn't populated the session's record yet.
    pub(super) fn resume_from_command_line(&mut self, id: SessionId, backend: provider::Backend) {
        let folder = self.resume_folder_for(&id);
        self.open_session_in_folder_with_fallback(folder, id, Some(backend));
    }

    fn resume_folder_for(&self, id: &SessionId) -> PathBuf {
        self.hosted
            .iter()
            .find(|hosted| &hosted.session == id)
            .map(|hosted| hosted.cwd.clone())
            .or_else(|| {
                self.live
                    .iter()
                    .find(|session| &session.id == id)
                    .map(|session| session.cwd.clone())
            })
            .or_else(|| self.active_folder().map(Path::to_path_buf))
            .unwrap_or_default()
    }

    /// Opens session `id` in `folder`: focuses its pane if already open, attaches to a hosted
    /// session, watches a live session, or continues a saved session.
    pub(super) fn open_session_in_folder(&mut self, folder: PathBuf, id: SessionId) {
        self.open_session_in_folder_with_fallback(folder, id, None);
    }

    fn open_session_in_folder_with_fallback(
        &mut self,
        folder: PathBuf,
        id: SessionId,
        fallback: Option<provider::Backend>,
    ) {
        if let Some(pane_id) = self.pane_of_session(&id)
            && !self.pane_is_watched(pane_id)
        {
            self.focus_pane(pane_id);
            return;
        }
        if self.needs_close_oldest(true) {
            self.request_close_oldest(PendingOpen::ExistingSession { folder, id });
            return;
        }
        if let Some(hosted) = self
            .hosted
            .iter()
            .find(|hosted| hosted.session == id && !hosted.attached)
            .cloned()
        {
            self.attach(&hosted);
            return;
        }
        if self.live.iter().any(|session| session.id == id) {
            self.watch_live(&id);
            return;
        }
        if folder.as_os_str().is_empty() {
            return;
        }
        let backend = self.backend_of_or(&id, fallback);
        // With a key kept, you pick what the session signs in with. We go to the session at once,
        // as the choice is asked there, not on the project page.
        if backend
            .capabilities(provider::SignInWith::Account)
            .api_key_sign_in
            && self.api_key == ApiKeyKept::Kept
        {
            self.prepare_pane_for_open(folder.clone(), true);
            self.location = Location::Workspace;
            let known = self.sessions.iter().find(|session| session.id == id);
            let title = known.map(|session| session.title.clone());
            let worktree = known.and_then(|session| session.worktree.clone());
            self.reset_session(Some(id.clone()), title, backend);
            self.pane.status.worktree = worktree;
            self.choosing_sign_in = Some(id.clone());
            self.load_session(id, folder);
            self.mark_all_dirty();
            return;
        }
        self.continue_session_in_folder(folder, id, backend, provider::SignInWith::Account);
    }

    /// Returns the program session `id` ran, as the list, the running records or its
    /// transcript says.
    pub(super) fn backend_of(&self, id: &SessionId) -> provider::Backend {
        self.backend_of_or(id, None)
    }

    fn backend_of_or(
        &self,
        id: &SessionId,
        fallback: Option<provider::Backend>,
    ) -> provider::Backend {
        self.sessions
            .iter()
            .find(|session| &session.id == id)
            .map(|session| session.backend)
            .or_else(|| {
                self.live
                    .iter()
                    .find(|session| &session.id == id)
                    .map(|session| session.backend)
            })
            .or_else(|| {
                self.hosted
                    .iter()
                    .find(|hosted| &hosted.session == id)
                    .map(|hosted| hosted.backend)
            })
            .or_else(|| {
                let home = self.claude_home()?;
                let cwd = self.active_folder()?;
                sessions::find_transcript(home, cwd, id).map(|path| sessions::backend_of(&path))
            })
            .or_else(|| sessions::is_agy_brain_session(id).then_some(provider::Backend::Agy))
            .unwrap_or_else(|| {
                fallback.unwrap_or_else(|| {
                    // A session in a folder that nothing lists is Claude Code's, whose transcript
                    // is written as its first turn ends.
                    self.active_folder()
                        .map_or(self.pane.status.backend, |_| provider::Backend::Claude)
                })
            })
    }

    /// Continues the session waiting for your pick, signed in with `sign_in`; `None` doesn't
    /// continue it.
    pub(super) fn continue_with(&mut self, sign_in: Option<provider::SignInWith>) {
        let Some(id) = self.choosing_sign_in.take() else {
            return;
        };
        if let Some(sign_in) = sign_in {
            let backend = self.backend_of(&id);
            self.continue_session(id, backend, sign_in);
        }
    }

    /// Continues session `id`, which no process runs, in this window.
    pub(super) fn continue_session(
        &mut self,
        id: SessionId,
        backend: provider::Backend,
        sign_in: provider::SignInWith,
    ) {
        let Some(folder) = self.active_folder().map(Path::to_path_buf) else {
            return;
        };
        self.continue_session_in_folder(folder, id, backend, sign_in);
    }

    pub(super) fn continue_session_in_folder(
        &mut self,
        folder: PathBuf,
        id: SessionId,
        backend: provider::Backend,
        sign_in: provider::SignInWith,
    ) {
        self.prepare_pane_for_open(folder.clone(), true);
        self.location = Location::Workspace;
        let known = self.sessions.iter().find(|session| session.id == id);
        let title = known.map(|session| session.title.clone());
        let worktree = known.and_then(|session| session.worktree.clone());
        self.reset_session(Some(id.clone()), title, backend);
        self.pane.status.worktree = worktree;
        self.pane.status.sign_in_with = sign_in;
        self.load_session(id.clone(), folder);
        self.start(Some(Resume::Continue(id)));
        self.mark_all_dirty();
        self.view.focus_composer();
    }

    /// Shows a session the daemon runs, which no window shows: its transcript as saved, if it
    /// has one yet, then what it asked meanwhile and what it says.
    pub(super) fn attach(&mut self, hosted: &Hosted) {
        let id = &hosted.session;
        for item in &mut self.hosted {
            if item.id == hosted.id {
                item.attached = true;
            }
        }
        let changed_project = self.active_folder() != Some(hosted.cwd.as_path());
        self.prepare_pane_for_open(hosted.cwd.clone(), true);
        if changed_project {
            self.switch_project_sessions(&hosted.cwd);
            self.location = Location::Workspace;
            self.load_sessions();
        } else {
            self.location = Location::Workspace;
        }
        let title = self
            .sessions
            .iter()
            .find(|session| &session.id == id)
            .map(|session| session.title.clone());
        let backend = hosted.backend;
        self.reset_session(Some(id.clone()), title, backend);
        self.pane.status.sign_in_with = hosted.sign_in;
        self.load_session(id.clone(), hosted.cwd.clone());
        let key = self.next_key();
        match Agent::attach(&self.link, key, hosted.id) {
            Ok(process) => self.pane.process = Some(process),
            Err(error) => {
                self.fail(error.to_string());
                return;
            }
        }
        // What the process offers, again: the window that started it asked before.
        self.request(INITIALIZE, Request::Initialize);
        self.mark_all_dirty();
        self.view.focus_composer();
    }

    /// Loads a session's transcript in the background, looking for it: a worktree the session
    /// entered may have moved it.
    pub(super) fn load_session(&mut self, id: SessionId, cwd: PathBuf) {
        let place = ipc::Place::Session {
            cwd,
            id: id.clone(),
        };
        let pane = self.pane.id;
        self.read(
            Read::Transcript { place, from: 0 },
            Reading::Session { pane, id },
        );
    }

    pub(super) fn session_loaded(
        &mut self,
        id: &SessionId,
        path: PathBuf,
        result: Result<(Chat, u64), ipc::Unread>,
    ) {
        // Another session may have been opened meanwhile.
        if self.pane.status.session_id.as_ref() != Some(id) {
            return;
        }
        // Watched, or until it is written, the folder it will be in.
        let follows = self
            .pane
            .watch
            .as_ref()
            .is_some_and(|watch| &watch.session.id == id);
        let watched = if follows {
            self.watch(Target::Transcript(ipc::Place::Path(path.clone())))
        } else {
            None
        };
        let watching = self
            .pane
            .watch
            .as_mut()
            .filter(|watch| &watch.session.id == id);
        match result {
            Ok((chat, offset)) => {
                self.pane.chat = chat;
                if watching.is_none() {
                    self.pane.chat.end_turn();
                }
                self.view.open_at_end();
                if let Some(watch) = watching {
                    watch.watched = watched;
                    watch.place = ipc::Place::Path(path);
                    watch.offset = offset;
                    if watch.reading.done() {
                        self.read_on();
                    }
                }
            }
            Err(unread) => {
                // One not written yet is watched for, and read once it is.
                if let Some(watch) = watching {
                    watch.watched = watched;
                    watch.place = ipc::Place::Path(path);
                    watch.reading = Refresh::Idle;
                }
                match unread {
                    ipc::Unread::NotWritten => {}
                    ipc::Unread::Failed(error) => {
                        self.fail(format!("Couldn't read the session: {error}"));
                    }
                }
            }
        }
        self.show_recall();
        if let Some(prompt) = self.pane.held_prompt.take() {
            self.send(&prompt);
        }
    }

    pub(super) fn transcript_grew(
        &mut self,
        id: &SessionId,
        result: Result<(Vec<TranscriptLine>, u64), ipc::Unread>,
    ) {
        let Some(watch) = self
            .pane
            .watch
            .as_mut()
            .filter(|watch| &watch.session.id == id)
        else {
            return;
        };
        let again = watch.reading.done();
        match result {
            Ok((lines, offset)) => {
                watch.offset = offset;
                self.pane.chat.replay(&lines);
            }
            Err(error) => tracing::warn!(%error, "couldn't read on in a watched session"),
        }
        if again {
            self.read_on();
        }
    }

    /// Shows a session another Claude Code process runs, following it as it goes.
    pub(super) fn watch_live(&mut self, id: &SessionId) {
        let Some(session) = self.live.iter().find(|session| &session.id == id).cloned() else {
            return;
        };
        let changed_project = self.active_folder() != Some(session.cwd.as_path());
        self.prepare_pane_for_open(session.cwd.clone(), true);
        if changed_project {
            self.switch_project_sessions(&session.cwd);
            self.location = Location::Workspace;
            self.load_sessions();
        } else {
            self.location = Location::Workspace;
        }
        // Its title, as the sidebar lists it; its name to message it by until it has one.
        let title = session
            .title
            .clone()
            .unwrap_or_else(|| session.name.clone());
        self.reset_session(Some(session.id.clone()), Some(title), session.backend);
        self.pane.status.sign_in_with = provider::SignInWith::Account;
        self.load_session(session.id.clone(), session.cwd.clone());
        self.pane.watch = Some(Watch {
            place: ipc::Place::Session {
                cwd: session.cwd.clone(),
                id: session.id.clone(),
            },
            session,
            offset: 0,
            reading: Refresh::Reading,
            watched: None,
        });
        self.mark_all_dirty();
    }

    /// Continues the watched session here, as a copy: the original runs on where it runs.
    pub(super) fn continue_here(&mut self) {
        let Some(watch) = self.pane.watch.take() else {
            return;
        };
        if !watch
            .session
            .backend
            .capabilities(provider::SignInWith::Account)
            .fork
        {
            let agent = watch.session.backend.agent();
            self.pane.watch = Some(watch);
            self.pane
                .chat
                .info(format!("{agent} sessions can't be copied yet."));
            return;
        }
        self.pane.status.session_id = None;
        self.pane.status.title = Some(format!("{} (copy)", watch.session.name));
        self.start(Some(Resume::Fork(watch.session.id)));
        self.dirty.sessions = true;
        self.view.focus_composer();
    }

    pub(super) fn go_to_window(&mut self) {
        let Some(watch) = &self.pane.watch else {
            return;
        };
        let pid = watch.session.pid;
        if pid == 0 {
            return;
        }
        self.view.seat(crate::present::Seat::FocusWindowOf { pid });
    }
}
