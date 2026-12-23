//! Side-by-side session panes: residency (`Live` vs. `Parked`), strip layout, focus, and routing
//! work to each open pane.

use std::path::{Path, PathBuf};

use crate::agent::Agent;
use crate::ids::{PaneId, SessionId};
use crate::ipc::{self, ActId, Generation, HostedState, Watched};
use crate::present::{Command, Frontend, PresentedStrip};
use crate::provider::{self, Resume};
use crate::sessions::LiveStatus;
use crate::settings::{self, SavedPane, SavedSlotWidth, SavedStrip};
use crate::strip::{SlotWidth, StripGeometry, StripOp, Visibility};

use super::{
    App, ClaudeTrustAsk, INITIALIZE, LivePane, Location, ModelChoice, Modes, PaneDirty, Refresh,
    Request, SignIn, TrustGate, Watch, WindowDirty,
};

/// Lightweight metadata kept for a pane parked far from the viewport. A parked pane holds no
/// conversation, process, asks, or panel caches in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParkedPane {
    pub id: PaneId,
    pub folder: PathBuf,
    pub session_id: SessionId,
    pub title: Option<String>,
    pub backend: provider::Backend,
    pub sign_in_with: provider::SignInWith,
    pub status: LiveStatus,
}

impl ParkedPane {
    pub(super) fn display_title(&self) -> &str {
        self.title.as_deref().unwrap_or("Session")
    }
}

/// Session-open operation held while asking whether to close the oldest pane at the limit.
#[derive(Debug, Clone)]
pub(super) enum PendingOpen {
    NewSession {
        folder: PathBuf,
        backend: provider::Backend,
        sign_in: provider::SignInWith,
    },
    ExistingSession {
        folder: PathBuf,
        id: SessionId,
    },
}

/// Pending confirmation to close `oldest` before opening `open`.
#[derive(Debug, Clone)]
pub(super) struct PendingCloseOldest {
    pub oldest: PaneId,
    pub open: PendingOpen,
}

impl LivePane {
    /// Returns whether this live pane currently displays `id`, either owned or watched.
    pub(super) fn shows_session(&self, id: &SessionId) -> bool {
        self.status.session_id.as_ref() == Some(id)
            || self
                .watch
                .as_ref()
                .is_some_and(|watch| &watch.session.id == id)
    }

    /// Returns whether this live pane is currently waiting for your answer.
    pub(super) fn is_waiting(&self) -> bool {
        !self.asks.is_empty()
    }

    /// Returns a human-readable title for this live pane.
    pub(super) fn display_title(&self) -> &str {
        self.status.title.as_deref().unwrap_or("New session")
    }

    /// Returns whether this live pane is an unused blank new session that can be reused when
    /// opening a saved session without leaving an empty slot behind.
    pub(super) fn is_blank_stub(&self) -> bool {
        self.status.session_id.is_none()
            && self.watch.is_none()
            && self.chat.entries.is_empty()
            && self.draft.trim().is_empty()
            && self.attached.is_empty()
            && !self.status.in_turn()
    }
}

impl<F: Frontend> App<F> {
    /// Returns whether side-by-side panes are active in this window.
    pub(super) fn side_by_side_active(&self) -> bool {
        self.settings
            .effective_side_by_side(self.side_by_side_default)
    }

    /// Marks all window-wide and focused-pane parts dirty for the next render pass.
    pub(super) fn mark_all_dirty(&mut self) {
        self.dirty = WindowDirty::all();
        self.pane.dirty = PaneDirty::all();
    }

    /// Returns the folder of the window's active location: the project page's folder or the
    /// focused pane's folder when in the workspace.
    pub(super) fn active_folder(&self) -> Option<&Path> {
        match &self.location {
            Location::Start | Location::Machines => None,
            Location::Project(path) => Some(path.as_path()),
            Location::Workspace => {
                (!self.pane.folder.as_os_str().is_empty()).then_some(self.pane.folder.as_path())
            }
        }
    }

    /// Returns the folder of the currently targeted pane, falling back to [`Self::active_folder`]
    /// when no pane folder is set yet.
    pub(super) fn pane_folder(&self) -> Option<&Path> {
        (!self.pane.folder.as_os_str().is_empty())
            .then_some(self.pane.folder.as_path())
            .or_else(|| self.active_folder())
    }

    /// Allocates a fresh pane identifier unique within this window.
    pub(super) fn next_pane_id(&mut self) -> PaneId {
        let id = self.next_pane_id;
        self.next_pane_id = id.next();
        id
    }

    /// Returns whether pane `id` currently waits on the user.
    pub(super) fn pane_waiting(&self, id: PaneId) -> bool {
        if self.pane.id == id {
            return self.pane.is_waiting();
        }
        if let Some(live) = self.other_live.iter().find(|pane| pane.id == id) {
            return live.is_waiting();
        }
        self.parked_panes
            .iter()
            .find(|pane| pane.id == id)
            .is_some_and(|parked| parked.status == LiveStatus::Waiting)
    }

    /// Returns whether pane `id` is currently parked.
    pub(super) fn pane_parked(&self, id: PaneId) -> bool {
        self.pane.id != id && self.parked_panes.iter().any(|pane| pane.id == id)
    }

    fn pane_can_park(&self, id: PaneId) -> bool {
        self.pane.id != id
            && self
                .other_live
                .iter()
                .find(|pane| pane.id == id)
                .is_some_and(|live| live.status.session_id.is_some())
    }

    /// Syncs residency (`InView`/`Adjacent` live, `Distant` parked), `Presenter`, and the
    /// frontend with the current [`crate::strip::Strip`] geometry.
    pub(super) fn sync_strip(&mut self) {
        let geometry = self.strip.geometry();
        self.reconcile_residency(&geometry);
        let presented = PresentedStrip::from_geometry(
            &geometry,
            |id| self.pane_waiting(id),
            |id| self.pane_parked(id),
        );
        self.view.sync_strip(&presented);
        self.view.select_column(self.pane.id);
        self.save_strip();
    }

    /// Persists the open side-by-side strip to `state.json` when it differs from what is kept.
    pub(super) fn save_strip(&mut self) {
        if !self.side_by_side_active() {
            return;
        }
        let mut columns = Vec::new();
        let mut focused = 0_usize;
        let focused_id = self.strip.focused_id();
        for slot in self.strip.slots() {
            let entry = if self.pane.id == slot.id {
                self.pane.status.session_id.as_ref().and_then(|session| {
                    (!self.pane.folder.as_os_str().is_empty()).then(|| {
                        (
                            session.clone(),
                            self.pane.folder.clone(),
                            self.pane.status.backend,
                        )
                    })
                })
            } else if let Some(live) = self.other_live.iter().find(|pane| pane.id == slot.id) {
                live.status.session_id.as_ref().and_then(|session| {
                    (!live.folder.as_os_str().is_empty())
                        .then(|| (session.clone(), live.folder.clone(), live.status.backend))
                })
            } else {
                self.parked_panes
                    .iter()
                    .find(|pane| pane.id == slot.id)
                    .and_then(|parked| {
                        (!parked.folder.as_os_str().is_empty()).then(|| {
                            (
                                parked.session_id.clone(),
                                parked.folder.clone(),
                                parked.backend,
                            )
                        })
                    })
            };
            let Some((session, folder, backend)) = entry else {
                continue;
            };
            if Some(slot.id) == focused_id {
                focused = columns.len();
            }
            columns.push(SavedPane {
                session,
                folder,
                backend,
                width: encode_width(slot.width),
                maximized: slot.maximized,
            });
        }
        let next = SavedStrip { columns, focused };
        if next != self.settings.saved_strip {
            self.change_settings(settings::Change::SaveStrip(next));
        }
    }

    /// Restores the last open side-by-side strip from `state.json`. Visible and adjacent panes
    /// attach or load at once; distant panes stay parked until scrolled near.
    pub(super) fn restore_strip(&mut self) {
        if !self.side_by_side_active() || self.settings.saved_strip.columns.is_empty() {
            return;
        }
        let cap = self.settings.effective_column_cap();
        let saved = self.settings.saved_strip.clone();
        let mut seen = std::collections::HashSet::new();
        let mut entries = Vec::new();
        let mut slot_specs = Vec::new();
        for entry in saved.columns.into_iter().take(cap) {
            if entry.folder.as_os_str().is_empty() || !seen.insert(entry.session.clone()) {
                continue;
            }
            let id = self.next_pane_id();
            let title = self.known_session_title(&entry.session);
            let parked = ParkedPane {
                id,
                folder: entry.folder,
                session_id: entry.session,
                title,
                backend: entry.backend,
                sign_in_with: provider::SignInWith::Account,
                status: LiveStatus::Idle,
            };
            slot_specs.push((id, decode_width(entry.width), entry.maximized));
            entries.push(parked);
        }
        if entries.is_empty() {
            return;
        }
        let focused_index = saved.focused.min(entries.len() - 1);
        let focused_parked = entries.remove(focused_index);
        let focused_id = focused_parked.id;
        let focused_folder = focused_parked.folder;

        // Focused pane starts live; all other restored panes start parked so distant ones never
        // allocate a transcript or spawn a process until scrolled near.
        let mut focused_live = LivePane::new(
            focused_id,
            focused_folder.clone(),
            focused_parked.backend,
            None,
        );
        focused_live.status.session_id = Some(focused_parked.session_id);
        focused_live.status.title = focused_parked.title;
        focused_live.status.sign_in_with = focused_parked.sign_in_with;
        self.pane = focused_live;
        self.other_live.clear();
        self.parked_panes = entries;
        self.strip.restore(slot_specs, focused_index);
        self.switch_project_sessions(&focused_folder);
        self.location = Location::Workspace;
        self.load_sessions();
        self.reconnect_pane_in_place(focused_id);
        self.sync_parked_statuses();
        self.sync_strip();
        self.mark_all_dirty();
    }

    /// Parks panes that moved into [`Visibility::Distant`] and unparks panes that re-entered
    /// [`Visibility::InView`] or [`Visibility::Adjacent`].
    fn reconcile_residency(&mut self, geometry: &StripGeometry) {
        let to_park: Vec<PaneId> = geometry
            .slots
            .iter()
            .filter(|slot| slot.visibility == Visibility::Distant && self.pane_can_park(slot.id))
            .map(|slot| slot.id)
            .collect();
        let to_unpark: Vec<PaneId> = geometry
            .slots
            .iter()
            .filter(|slot| slot.visibility != Visibility::Distant && self.pane_parked(slot.id))
            .map(|slot| slot.id)
            .collect();

        for id in to_park {
            self.park_pane(id);
        }
        for id in to_unpark {
            self.unpark_pane(id);
        }
    }

    /// Drops pane `id`'s entire [`LivePane`] (conversation, process attachment, caches) and keeps
    /// only [`ParkedPane`] metadata so off-screen waiting markers still work.
    fn park_pane(&mut self, id: PaneId) {
        let parked = self.with_live_pane(id, |app| {
            let session_id = app.pane.status.session_id.clone()?;
            let status = if !app.pane.asks.is_empty() {
                LiveStatus::Waiting
            } else if app.pane.status.in_turn() {
                LiveStatus::Busy
            } else if let Some(watch) = &app.pane.watch {
                watch.session.status
            } else {
                LiveStatus::Idle
            };
            let parked = ParkedPane {
                id,
                folder: app.pane.folder.clone(),
                session_id,
                title: app.pane.status.title.clone(),
                backend: app.pane.status.backend,
                sign_in_with: app.pane.status.sign_in_with,
                status,
            };
            app.let_go();
            app.stop();
            app.close_peek();
            app.close_markdown_preview();
            app.forget_watch();
            app.view.clear_column_entries();
            Some(parked)
        });
        let Some(Some(parked)) = parked else {
            return;
        };
        if let Some(pos) = self.other_live.iter().position(|pane| pane.id == id) {
            self.other_live.swap_remove(pos);
            self.parked_panes.push(parked);
        }
        self.images_need_prune = true;
    }

    /// Re-attaches, watches, or resumes live pane `id`'s session in place without moving slots.
    /// Used both when unparking a pane and when reconnecting to wartend after a line loss.
    pub(super) fn reconnect_pane_in_place(&mut self, id: PaneId) {
        self.with_live_pane(id, |app| {
            let Some(session_id) = app.pane.status.session_id.clone() else {
                return;
            };
            let folder = app.pane.folder.clone();
            if folder.as_os_str().is_empty() {
                return;
            }
            app.pane.watch = None;
            if let Some(hosted) = app
                .hosted
                .iter()
                .find(|item| item.session == session_id && !item.attached)
                .cloned()
            {
                for item in &mut app.hosted {
                    if item.id == hosted.id {
                        item.attached = true;
                    }
                }
                app.load_session(session_id, folder);
                let key = app.next_key();
                match Agent::attach(&app.link, key, hosted.id) {
                    Ok(process) => {
                        app.pane.process = Some(process);
                        app.request(INITIALIZE, Request::Initialize);
                    }
                    Err(error) => app.fail(error.to_string()),
                }
            } else if let Some(live) = app
                .live
                .iter()
                .find(|session| session.id == session_id)
                .cloned()
            {
                app.load_session(session_id.clone(), folder.clone());
                app.pane.watch = Some(Watch {
                    place: ipc::Place::Session {
                        cwd: folder,
                        id: session_id,
                    },
                    session: live,
                    offset: 0,
                    reading: Refresh::Reading,
                    watched: None,
                });
            } else {
                app.load_session(session_id.clone(), folder);
                app.start(Some(Resume::Continue(session_id)));
            }
            app.pane.dirty = PaneDirty::all();
        });
    }

    /// Converts a [`ParkedPane`] back into a [`LivePane`] and reloads its session in place.
    fn unpark_pane(&mut self, id: PaneId) {
        let Some(pos) = self.parked_panes.iter().position(|pane| pane.id == id) else {
            return;
        };
        let parked = self.parked_panes.swap_remove(pos);
        let mut live = LivePane::new(id, parked.folder, parked.backend, None);
        live.status.session_id = Some(parked.session_id);
        live.status.title = parked.title;
        live.status.sign_in_with = parked.sign_in_with;
        live.status.modes = Modes::of(parked.backend);
        self.other_live.push(live);
        self.reconnect_pane_in_place(id);
    }

    /// Updates each parked pane's [`LiveStatus`] from the daemon's hosted and live session
    /// lists, refreshing off-screen waiting markers when any parked pane's waiting state flips.
    pub(super) fn sync_parked_statuses(&mut self) {
        let mut waiting_changed = false;
        for parked in &mut self.parked_panes {
            let was_waiting = parked.status == LiveStatus::Waiting;
            let next = if let Some(hosted) = self
                .hosted
                .iter()
                .find(|item| item.session == parked.session_id)
            {
                match hosted.state {
                    HostedState::Waiting { .. } => LiveStatus::Waiting,
                    HostedState::Busy => LiveStatus::Busy,
                    HostedState::Idle => LiveStatus::Idle,
                }
            } else if let Some(live) = self
                .live
                .iter()
                .find(|session| session.id == parked.session_id)
            {
                live.status
            } else {
                LiveStatus::Idle
            };
            parked.status = next;
            if was_waiting != (next == LiveStatus::Waiting) {
                waiting_changed = true;
            }
        }
        if waiting_changed {
            self.sync_strip();
        }
    }

    /// Returns whether opening another pane would exceed the configured limit and therefore
    /// needs confirmation to close the oldest pane.
    pub(super) fn needs_close_oldest(&self, allow_reuse_blank: bool) -> bool {
        self.side_by_side_active()
            && self.strip.at_cap()
            && !(allow_reuse_blank && self.pane.is_blank_stub())
    }

    /// Prompts the user to close the oldest pane before executing `open`.
    pub(super) fn request_close_oldest(&mut self, open: PendingOpen) {
        let Some(oldest) = self.strip.oldest_unfocused() else {
            return;
        };
        let oldest_title = if self.pane.id == oldest {
            self.pane.display_title().to_owned()
        } else if let Some(live) = self.other_live.iter().find(|pane| pane.id == oldest) {
            live.display_title().to_owned()
        } else {
            self.parked_panes
                .iter()
                .find(|pane| pane.id == oldest)
                .map_or_else(
                    || "Session".to_owned(),
                    |parked| parked.display_title().to_owned(),
                )
        };
        let limit = self.strip.config().max_slots;
        self.pending_close_oldest = Some(PendingCloseOldest { oldest, open });
        self.view
            .command(Command::CloseOldestPrompt(Some((oldest_title, limit))));
    }

    /// Confirms closing the oldest pane and performs the deferred open.
    pub(super) fn confirm_close_oldest(&mut self) {
        self.view.command(Command::CloseOldestPrompt(None));
        let Some(PendingCloseOldest { oldest, open }) = self.pending_close_oldest.take() else {
            return;
        };
        self.close_pane(oldest);
        match open {
            PendingOpen::NewSession {
                folder,
                backend,
                sign_in,
            } => {
                self.open_new_in_folder(folder, backend, sign_in);
            }
            PendingOpen::ExistingSession { folder, id } => {
                if self.active_folder() != Some(folder.as_path()) {
                    self.switch_project_sessions(&folder);
                    self.open_session_in_folder(folder, id);
                    self.load_sessions();
                } else {
                    self.open_session_in_folder(folder, id);
                }
            }
        }
    }

    /// Cancels a pending close-oldest confirmation without closing any pane.
    pub(super) fn cancel_close_oldest(&mut self) {
        self.pending_close_oldest = None;
        self.view.command(Command::CloseOldestPrompt(None));
    }

    /// Runs `f` with live pane `id` temporarily targeted as `self.pane` and `self.view`'s active
    /// pane, returning `None` if `id` is closed or currently parked.
    pub(super) fn with_live_pane<R>(
        &mut self,
        id: PaneId,
        f: impl FnOnce(&mut Self) -> R,
    ) -> Option<R> {
        if self.pane.id == id {
            self.view.select_column(id);
            return Some(f(self));
        }
        let pos = self.other_live.iter().position(|pane| pane.id == id)?;
        let focused_id = self.pane.id;
        let target = self.other_live.swap_remove(pos);
        let focused = std::mem::replace(&mut self.pane, target);
        self.other_live.push(focused);
        self.view.select_column(id);

        let result = f(self);

        if let Some(focused_pos) = self
            .other_live
            .iter()
            .position(|pane| pane.id == focused_id)
        {
            let focused_live = self.other_live.swap_remove(focused_pos);
            let target_after = std::mem::replace(&mut self.pane, focused_live);
            self.other_live.push(target_after);
        }
        self.view.select_column(self.pane.id);
        Some(result)
    }

    /// Runs `f` on every live open pane (background live panes first, then the focused pane).
    pub(super) fn for_each_live_pane(&mut self, mut f: impl FnMut(&mut Self)) {
        let other_ids: Vec<PaneId> = self.other_live.iter().map(|pane| pane.id).collect();
        for id in other_ids {
            self.with_live_pane(id, &mut f);
        }
        f(self);
    }

    /// Finds the live pane whose process owns `generation`.
    pub(super) fn pane_of_generation(&self, generation: Generation) -> Option<PaneId> {
        if self
            .pane
            .process
            .as_ref()
            .is_some_and(|process| process.key() == generation)
        {
            return Some(self.pane.id);
        }
        self.other_live
            .iter()
            .find(|pane| {
                pane.process
                    .as_ref()
                    .is_some_and(|process| process.key() == generation)
            })
            .map(|pane| pane.id)
    }

    /// Finds an open pane (live or parked) already showing session `id`.
    pub(super) fn pane_of_session(&self, id: &SessionId) -> Option<PaneId> {
        if self.strip.is_empty() {
            return None;
        }
        if self.pane.shows_session(id) {
            return Some(self.pane.id);
        }
        self.other_live
            .iter()
            .find(|pane| pane.shows_session(id))
            .map(|pane| pane.id)
            .or_else(|| {
                self.parked_panes
                    .iter()
                    .find(|parked| &parked.session_id == id)
                    .map(|parked| parked.id)
            })
    }

    /// Returns whether open pane `id` is currently watching (rather than owning) its session.
    pub(super) fn pane_is_watched(&self, id: PaneId) -> bool {
        if self.pane.id == id {
            return self.pane.watch.is_some();
        }
        self.other_live
            .iter()
            .find(|pane| pane.id == id)
            .is_some_and(|live| live.watch.is_some())
    }

    /// Finds the live pane awaiting a terminal trust check for `request`.
    pub(super) fn pane_of_trust_request(&self, request: ActId) -> Option<PaneId> {
        let matches = |live: &LivePane| {
            matches!(
                live.trust_gate,
                TrustGate::Checking { request: asked, .. } if asked == request
            )
        };
        if matches(&self.pane) {
            return Some(self.pane.id);
        }
        self.other_live
            .iter()
            .find(|live| matches(live))
            .map(|live| live.id)
    }

    /// Finds the live pane awaiting a Claude Code trust check for `request`.
    pub(super) fn pane_of_claude_trust_request(&self, request: ActId) -> Option<PaneId> {
        let matches = |live: &LivePane| {
            matches!(
                live.claude_trust_ask,
                ClaudeTrustAsk::Checking { request: asked, .. } if asked == request
            )
        };
        if matches(&self.pane) {
            return Some(self.pane.id);
        }
        self.other_live
            .iter()
            .find(|live| matches(live))
            .map(|live| live.id)
    }

    /// Finds the live pane watching `watched` (either its watched session or its peeked subagent).
    pub(super) fn pane_of_watched(&self, watched: Watched) -> Option<PaneId> {
        let matches = |live: &LivePane| {
            live.watch
                .as_ref()
                .is_some_and(|watch| watch.watched == Some(watched))
                || live.peek.as_ref().is_some_and(|peek| peek.watches(watched))
        };
        if matches(&self.pane) {
            return Some(self.pane.id);
        }
        self.other_live
            .iter()
            .find(|live| matches(live))
            .map(|live| live.id)
    }

    /// Returns whether `id` is currently open in the strip.
    pub(super) fn has_pane(&self, id: PaneId) -> bool {
        !self.strip.is_empty()
            && (self.pane.id == id
                || self.other_live.iter().any(|pane| pane.id == id)
                || self.parked_panes.iter().any(|pane| pane.id == id))
    }

    /// Swaps `id` into `self.pane` as the focused live pane (unparking it first if parked),
    /// updating window location and project session list to match it.
    fn activate_pane(&mut self, id: PaneId) -> bool {
        if self.pane.id != id {
            if self.pane_parked(id) {
                self.unpark_pane(id);
            }
            let Some(pos) = self.other_live.iter().position(|pane| pane.id == id) else {
                return false;
            };
            self.view.clear_selection();
            let target = self.other_live.swap_remove(pos);
            let outgoing = std::mem::replace(&mut self.pane, target);
            self.other_live.push(outgoing);
        }
        if !self.pane.folder.as_os_str().is_empty() {
            let folder = self.pane.folder.clone();
            let prev_folder = match &self.location {
                Location::Project(path) => Some(path.as_path()),
                Location::Start | Location::Machines | Location::Workspace => None,
            };
            if prev_folder != Some(folder.as_path()) {
                self.switch_project_sessions(&folder);
                self.location = Location::Workspace;
                self.load_sessions();
            } else {
                self.location = Location::Workspace;
            }
            self.sync_stt_project_topic();
        }
        self.dirty = WindowDirty::all();
        true
    }

    /// Focuses open pane `id`, scrolling the strip to show it and switching to the workspace.
    /// When `id` was already visible in the workspace (e.g. clicked with the mouse), keyboard
    /// focus is left where the user clicked instead of jumping to the end of the composer.
    pub(super) fn focus_pane(&mut self, id: PaneId) -> bool {
        if !self.has_pane(id) {
            return false;
        }
        let was_in_workspace = matches!(self.location, Location::Workspace);
        let was_visible = was_in_workspace
            && self
                .strip
                .geometry()
                .slots
                .iter()
                .any(|slot| slot.id == id && slot.visibility == Visibility::InView);
        self.strip.apply(StripOp::Focus(id));
        if !self.activate_pane(id) {
            return false;
        }
        self.sync_strip();
        if !was_visible {
            self.view.focus_composer();
        }
        true
    }

    /// Applies a pure [`StripOp`] and reconciles focus and presentation if the focused pane
    /// changed.
    pub(super) fn apply_strip_op(&mut self, op: StripOp) {
        let prev_focus = self.strip.focused_id();
        self.strip.apply(op);
        let next_focus = self.strip.focused_id();
        if let Some(id) = next_focus
            && next_focus != prev_focus
        {
            self.activate_pane(id);
            self.sync_strip();
            self.view.focus_composer();
        } else {
            self.sync_strip();
        }
    }

    /// Prepares the strip and `self.pane` before opening a session in `folder`.
    ///
    /// When side-by-side mode is off, replaces the single pane (detaching the current session).
    /// When side-by-side mode is on and at least one pane is already open, either reuses an
    /// unused blank pane (when `allow_reuse_blank` is set) or inserts a new slot to the right of
    /// the focused slot, leaving existing panes running untouched.
    pub(super) fn prepare_pane_for_open(&mut self, folder: PathBuf, allow_reuse_blank: bool) {
        if !self.side_by_side_active() {
            self.leave();
            self.pane.watch = None;
            self.pane.chat.clear();
            self.pane.folder = folder;
            if self.strip.is_empty() {
                self.strip.apply(StripOp::OpenRightOfFocus {
                    id: self.pane.id,
                    width: SlotWidth::default(),
                });
            }
            self.sync_strip();
            return;
        }

        if self.strip.is_empty() {
            self.pane.folder = folder;
            self.strip.apply(StripOp::OpenRightOfFocus {
                id: self.pane.id,
                width: SlotWidth::default(),
            });
            self.sync_strip();
            return;
        }

        if allow_reuse_blank && self.pane.is_blank_stub() {
            self.leave();
            self.pane.watch = None;
            self.pane.chat.clear();
            self.pane.folder = folder;
            self.sync_strip();
            return;
        }

        // Keep the existing focused pane alive and open a brand-new pane to its right.
        let id = self.next_pane_id();
        let inherited_model = self
            .pane
            .status
            .model_choice
            .as_ref()
            .map(|choice| ModelChoice {
                backend: choice.backend,
                model: choice.model.clone(),
            });
        let inherited_sign_in = match &self.pane.status.sign_in {
            SignIn::Refused { .. } => SignIn::Refused { failed: None },
            SignIn::Unknown => SignIn::Unknown,
            SignIn::SignedIn => SignIn::SignedIn,
            SignIn::Asked => SignIn::Asked,
        };
        let mut fresh = LivePane::new(id, folder, self.default_backend, inherited_model);
        fresh.status.sign_in = inherited_sign_in;
        let outgoing = std::mem::replace(&mut self.pane, fresh);
        self.other_live.push(outgoing);
        self.strip.apply(StripOp::OpenRightOfFocus {
            id,
            width: SlotWidth::default(),
        });
        self.sync_strip();
    }

    /// Closes open pane `id`, detaching its process (so the session keeps running in the daemon).
    /// Closing the last open pane returns to its project page (or the start page).
    pub(super) fn close_pane(&mut self, id: PaneId) {
        if !self.has_pane(id) {
            return;
        }
        if id != self.pane.id {
            self.with_live_pane(id, |app| {
                app.leave();
                app.close_markdown_preview();
                app.forget_watch();
            });
            self.other_live.retain(|pane| pane.id != id);
            self.parked_panes.retain(|pane| pane.id != id);
            self.strip.apply(StripOp::Close(id));
            self.sync_strip();
            self.dirty.overview = true;
            self.dirty.sessions = true;
            return;
        }

        let closed_folder = self.pane.folder.clone();
        self.leave();
        self.close_markdown_preview();
        self.forget_watch();
        self.pane.watch = None;
        self.pane.chat.clear();
        self.strip.apply(StripOp::Close(id));

        if let Some(next_id) = self.strip.focused_id()
            && (self.other_live.iter().any(|pane| pane.id == next_id)
                || self.parked_panes.iter().any(|pane| pane.id == next_id))
        {
            if self.pane_parked(next_id) {
                self.unpark_pane(next_id);
            }
            if let Some(pos) = self.other_live.iter().position(|pane| pane.id == next_id) {
                self.pane = self.other_live.swap_remove(pos);
            }
            let folder = self.pane.folder.clone();
            if !folder.as_os_str().is_empty() {
                self.switch_project_sessions(&folder);
                self.location = Location::Workspace;
                self.load_sessions();
                self.sync_stt_project_topic();
            }
            self.sync_strip();
            self.dirty = WindowDirty::all();
            self.view.focus_composer();
        } else {
            // Last open pane closed: return to its project page (or start page).
            let model_choice = self.pane.status.model_choice.take();
            self.pane = LivePane::new(
                PaneId::FIRST,
                PathBuf::new(),
                self.default_backend,
                model_choice,
            );
            self.sync_strip();
            if !closed_folder.as_os_str().is_empty() {
                self.enter_project(closed_folder);
            } else {
                self.open_start();
            }
        }
    }

    /// Closes every pane besides the focused one, used when disabling side-by-side mode.
    pub(super) fn collapse_to_single_pane(&mut self) {
        let others: Vec<PaneId> = self
            .other_live
            .iter()
            .map(|pane| pane.id)
            .chain(self.parked_panes.iter().map(|pane| pane.id))
            .collect();
        for id in others {
            self.close_pane(id);
        }
    }

    /// Toggles side-by-side panes in Settings.
    pub(super) fn set_side_by_side(&mut self, enabled: bool) {
        self.change_settings(settings::Change::SideBySide(Some(enabled)));
        self.view.set_side_by_side(enabled);
        if !enabled {
            self.collapse_to_single_pane();
        }
    }

    /// Sets the maximum number of open panes in Settings.
    pub(super) fn set_pane_limit(&mut self, limit: u8) {
        self.change_settings(settings::Change::ColumnCap(limit));
        let effective = self.settings.effective_column_cap();
        self.strip.set_max_slots(effective);
        self.view
            .set_pane_limit(u8::try_from(effective).unwrap_or(10));
    }

    /// Looks up a known title for `session_id` across the project's sessions, overview, and live
    /// records so restored or unparked panes show their real title immediately.
    pub(super) fn known_session_title(&self, session_id: &SessionId) -> Option<String> {
        self.sessions
            .iter()
            .find(|session| &session.id == session_id)
            .map(|session| session.title.clone())
            .or_else(|| {
                self.overview
                    .iter()
                    .flat_map(|project| project.sessions.iter())
                    .find(|session| &session.id == session_id)
                    .map(|session| session.title.clone())
            })
            .or_else(|| {
                self.live
                    .iter()
                    .find(|live| &live.id == session_id)
                    .and_then(|live| live.title.clone())
            })
    }

    /// Backfills missing titles on every open pane (live and parked) from `sessions`.
    pub(super) fn backfill_pane_titles(&mut self, sessions: &[crate::sessions::SessionInfo]) {
        if self.pane.watch.is_none()
            && let Some(id) = &self.pane.status.session_id
            && let Some(found) = sessions.iter().find(|s| &s.id == id)
        {
            self.pane.status.title = Some(found.title.clone());
        }
        for live in &mut self.other_live {
            if live.watch.is_none()
                && let Some(id) = &live.status.session_id
                && let Some(found) = sessions.iter().find(|s| &s.id == id)
            {
                live.status.title = Some(found.title.clone());
            }
        }
        for parked in &mut self.parked_panes {
            if let Some(found) = sessions.iter().find(|s| s.id == parked.session_id) {
                parked.title = Some(found.title.clone());
            }
        }
    }

    /// Collects the PIDs of all processes currently owned by this window across all live panes.
    pub(super) fn own_pids(&self) -> Vec<u32> {
        self.pane
            .process
            .as_ref()
            .and_then(Agent::pid)
            .into_iter()
            .chain(
                self.other_live
                    .iter()
                    .filter_map(|live| live.process.as_ref().and_then(Agent::pid)),
            )
            .collect()
    }

    /// Clears the strip when leaving all sessions in single-pane mode.
    pub(super) fn clear_strip(&mut self) {
        if !self.other_live.is_empty() {
            self.images_need_prune = true;
        }
        self.other_live.clear();
        self.parked_panes.clear();
        self.cancel_close_oldest();
        let ids: Vec<PaneId> = self.strip.slots().iter().map(|slot| slot.id).collect();
        for id in ids {
            self.strip.apply(StripOp::Close(id));
        }
        self.sync_strip();
    }
}

fn rounded_u16(value: f32) -> u16 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let clamped = value.min(f32::from(u16::MAX));
    format!("{clamped:.0}").parse::<u16>().unwrap_or(u16::MAX)
}

fn encode_width(width: SlotWidth) -> SavedSlotWidth {
    match width {
        SlotWidth::ViewportShare(share) => {
            SavedSlotWidth::ProportionBps(rounded_u16(share.clamp(0.1, 1.0) * 10_000.0))
        }
        SlotWidth::LogicalPx(px) => SavedSlotWidth::FixedPx(rounded_u16(px)),
    }
}

fn decode_width(width: SavedSlotWidth) -> SlotWidth {
    match width {
        SavedSlotWidth::ProportionBps(bps) => {
            SlotWidth::ViewportShare(f32::from(bps.clamp(1000, 10_000)) / 10_000.0)
        }
        SavedSlotWidth::FixedPx(px) => SlotWidth::LogicalPx(f32::from(px)),
    }
}
