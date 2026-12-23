//! Where the window is: the start page, the projects and their sessions, and jumping to a
//! session that needs you.

use std::path::{Path, PathBuf};

use crate::cleanup;
use crate::ids::SessionId;
use crate::ipc::{ActFailure, ActId, CreateProjectError, LocalAct, ProjectName, Read};
use crate::overview;
use crate::present::Frontend;
use crate::provider;
use crate::sessions::SessionInfo;
use crate::settings;
use crate::sidebar;
use crate::trust;

use super::{Acting, App, Deleting, Location, PendingDelete, Reading, SessionTarget};

impl<F: Frontend> App<F> {
    pub(super) fn refresh_overview(&mut self) {
        let home = dirs::home_dir();
        let options = overview::Options {
            marks: &self.settings.project_marks,
            recent: &self.settings.recent_projects,
            sort: self.settings.project_sort,
            open: &self.settings.open_sessions,
        };
        self.built_overview = overview::build_with(
            &self.overview,
            &self.live,
            &self.hosted,
            home.as_deref(),
            &options,
        );
        self.dirty.overview = true;
    }

    pub(super) fn touch_recent_project(&mut self, path: &Path) {
        if dirs::home_dir().as_deref() == Some(path) {
            return;
        }
        let now_secs = web_time::SystemTime::now()
            .duration_since(web_time::SystemTime::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        let recently_recorded = self.settings.recent_projects.first().is_some_and(|recent| {
            recent.path == path && now_secs.saturating_sub(recent.opened_secs) < 60
        });
        if recently_recorded {
            return;
        }
        self.change_settings(settings::Change::TouchProject {
            path: path.to_path_buf(),
            opened_secs: now_secs,
        });
        self.refresh_overview();
    }

    pub(super) fn load_overview(&mut self) {
        if self.listing_overview.wanted() {
            let open = self.settings.open_sessions.clone();
            self.read(Read::Overview { open }, Reading::Overview);
        }
    }

    pub(super) fn open_start(&mut self) {
        if matches!(&self.location, Location::Machines) {
            self.machines.leave_page();
        }
        if !self.side_by_side_active() && matches!(&self.location, Location::Workspace) {
            self.leave();
            self.pane.watch = None;
            self.pane.chat.clear();
            self.reset_session(None, None, self.default_backend);
            self.clear_strip();
        }
        self.view.clear_selection();
        self.location = Location::Start;
        self.sync_stt_project_topic();
        self.session_filter.clear();
        self.show_older_sessions = false;
        self.deleting = Deleting::Not;
        self.sessions.clear();
        self.load_overview();
        self.list_live();
        self.mark_all_dirty();
        self.view.focus_page();
    }

    pub(super) fn enter_project(&mut self, path: PathBuf) {
        if matches!(&self.location, Location::Machines) {
            self.machines.leave_page();
        }
        if !self.side_by_side_active() {
            if matches!(&self.location, Location::Workspace) {
                self.leave();
                self.pane.watch = None;
                self.pane.chat.clear();
                self.clear_strip();
            }
            // Reset backend/sign-in back to the default so "New session here" doesn't inherit
            // `claude-api-key` or another backend from an earlier session.
            self.reset_session(None, None, self.default_backend);
        }
        self.view.clear_selection();
        self.touch_recent_project(&path);
        self.switch_project_sessions(&path);
        self.location = Location::Project(path);
        self.sync_stt_project_topic();
        self.session_filter.clear();
        self.show_older_sessions = false;
        self.deleting = Deleting::Not;
        self.load_sessions();
        self.list_live();
        self.mark_all_dirty();
        self.view.focus_page();
    }

    pub(super) fn back(&mut self) {
        match &self.location {
            Location::Start => {}
            Location::Project(_) | Location::Machines => self.open_start(),
            Location::Workspace => {
                let folder = self.pane.folder.clone();
                if folder.as_os_str().is_empty() {
                    self.open_start();
                } else {
                    self.enter_project(folder);
                }
            }
        }
    }

    pub(super) fn jump_to(&mut self, SessionTarget { folder, opens }: SessionTarget) {
        let session = match opens {
            overview::SessionRef::Hosted {
                hosted: hosted_id,
                session,
            } => {
                if let Some(hosted) = self
                    .hosted
                    .iter()
                    .find(|hosted| hosted.id == hosted_id)
                    .cloned()
                {
                    if let Some(pane_id) = self.pane_of_session(&hosted.session)
                        && !self.pane_is_watched(pane_id)
                    {
                        self.focus_pane(pane_id);
                        return;
                    }
                    if !hosted.attached {
                        self.attach(&hosted);
                        return;
                    }
                }
                // Ended since, or shown in another window.
                session
            }
            overview::SessionRef::Session(session) => session,
        };
        if let Some(pane_id) = self.pane_of_session(&session)
            && !self.pane_is_watched(pane_id)
        {
            self.focus_pane(pane_id);
            return;
        }
        if self.active_folder() != Some(folder.as_path()) {
            self.switch_project_sessions(&folder);
            self.open_session_in_folder(folder, session);
            self.load_sessions();
        } else {
            self.open_session_in_folder(folder, session);
        }
    }

    pub(super) fn next_waiting(&mut self) {
        let Some(first) = self.built_overview.waiting.first() else {
            return;
        };
        let current = self.pane.status.session_id.as_ref();
        let chosen = self
            .built_overview
            .waiting
            .iter()
            .find(|item| Some(item.opens.session()) != current)
            .unwrap_or(first)
            .clone();
        self.jump_to(SessionTarget {
            folder: chosen.project_path,
            opens: chosen.opens,
        });
    }

    pub(super) fn create_project(&mut self, parent: &str, typed: String) {
        let name = match ProjectName::try_from(typed) {
            Ok(name) => name,
            Err(refused) => {
                self.view.set_new_project_error(&refused.to_string());
                return;
            }
        };
        let parent_path = if parent.trim().is_empty() {
            let Some(dir) = self.settings.effective_projects_dir() else {
                self.view
                    .set_new_project_error("Choose a folder to create it in.");
                return;
            };
            dir
        } else {
            PathBuf::from(parent.trim())
        };
        self.view.set_new_project_error("");
        self.ask_daemon_here(
            LocalAct::CreateProject {
                parent: parent_path,
                name,
            },
            Acting::CreatingProject,
        );
    }

    pub(super) fn project_created(
        &mut self,
        request: ActId,
        result: Result<PathBuf, CreateProjectError>,
    ) {
        if !matches!(self.acting.remove(&request), Some(Acting::CreatingProject)) {
            return;
        }
        match result {
            Ok(path) => {
                if !trust::trusted_in_warte(&path, &self.settings) {
                    self.change_settings(settings::Change::Trust(path.clone()));
                }
                self.view.new_project_created();
                self.touch_recent_project(&path);
                self.sessions.clear();
                self.open_new_in_folder(path, self.default_backend, provider::SignInWith::Account);
                self.load_sessions();
                self.load_overview();
            }
            Err(error) => self.view.set_new_project_error(&error.to_string()),
        }
    }

    pub(super) fn set_new_projects_in(&mut self, folder: Option<PathBuf>) {
        self.change_settings(settings::Change::NewProjectsIn(folder));
        let shown = self
            .settings
            .effective_projects_dir()
            .map_or_default(|dir| dir.to_string_lossy().into_owned());
        self.view.set_new_projects_in(&shown);
        self.view.set_new_project_parent(&shown);
    }

    /// Keeps `self.sessions` when staying in `cwd`; otherwise seeds it from `self.overview` so
    /// `Earlier` never blanks out while `Read::Sessions` runs.
    pub(super) fn switch_project_sessions(&mut self, cwd: &Path) {
        if self.active_folder() == Some(cwd) {
            return;
        }
        self.sessions = self
            .overview
            .iter()
            .find(|project| project.path == cwd)
            .map_or_else(Vec::new, |project| project.sessions.clone());
    }

    /// Lists the working directory's sessions anew, e.g. once a new one has its title.
    pub(super) fn load_sessions(&mut self) {
        let Some(cwd) = self.active_folder().map(Path::to_path_buf) else {
            return;
        };
        // Those listed already are summed up again only if their transcript changed.
        let read = Read::Sessions {
            cwd: cwd.clone(),
            limit: 200,
            known: self.sessions.clone(),
        };
        self.read(read, Reading::Sessions { cwd });
        if self.answers.contains_key(&self.last_act) {
            self.sessions_request = Some(self.last_act);
        }
    }

    pub(super) fn sessions_listed(&mut self, cwd: &Path, sessions: Vec<SessionInfo>) {
        self.backfill_pane_titles(&sessions);
        if self.active_folder() != Some(cwd) {
            return;
        }
        self.sessions = sessions;
        self.dirty.sessions = true;
    }

    /// Starts a fresh session with `backend` that reviews the project's older sessions, proposes
    /// what to remove, and cleans up only after approval.
    pub(super) fn start_cleanup_session(&mut self, backend: provider::Backend) {
        let Some(folder) = self.active_folder().map(Path::to_path_buf) else {
            return;
        };
        let own = self.own_mark();
        let rows = sidebar::rows(&sidebar::Listing {
            own: own.and_then(|mark| self.own_session(mark)),
            live: &self.live,
            hosted: &self.hosted,
            saved: &self.sessions,
            shown: self.pane.status.session_id.as_ref(),
            folder: &folder,
            filter: "",
            show_older: true,
        });
        let running: Vec<(String, String)> = rows
            .into_iter()
            .filter_map(|row| match row {
                sidebar::Row::Running(row) => Some((row.id.as_str().to_owned(), row.title)),
                sidebar::Row::RunningHeading { .. }
                | sidebar::Row::EarlierHeading { .. }
                | sidebar::Row::Earlier(_)
                | sidebar::Row::OlderToggle { .. } => None,
            })
            .collect();
        let running_refs: Vec<cleanup::RunningSession<'_>> = running
            .iter()
            .map(|(id, title)| cleanup::RunningSession { id, title })
            .collect();
        let prompt = cleanup::prompt(backend, &folder, &running_refs);
        self.deleting = Deleting::Not;
        self.new_session(backend, provider::SignInWith::Account);
        self.send(&prompt);
    }

    /// Opens the confirmation dialog for deleting a saved agy or opencode session.
    pub(super) fn request_delete_session(&mut self, id: SessionId) {
        if self.is_session_running(&id) {
            return;
        }
        let Some(saved) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        if !saved.backend.can_delete_session() {
            return;
        }
        self.deleting = Deleting::Confirming(PendingDelete {
            id,
            title: saved.title.clone(),
            backend: saved.backend,
        });
        self.dirty.sessions = true;
    }

    /// Sends the confirmed session deletion to the daemon.
    pub(super) fn confirm_delete_session(&mut self) {
        let pending = match std::mem::take(&mut self.deleting) {
            Deleting::Confirming(pending) => pending,
            other @ (Deleting::Not | Deleting::Failed(_)) => {
                self.deleting = other;
                return;
            }
        };
        self.dirty.sessions = true;
        if self.is_session_running(&pending.id) {
            self.deleting = Deleting::Failed("That session is still running.".to_owned());
            return;
        }
        self.ask_daemon_here(
            LocalAct::DeleteSession {
                backend: pending.backend,
                session: pending.id.clone(),
            },
            Acting::DeleteSession(pending.id),
        );
    }

    pub(super) fn session_deleted(&mut self, id: &SessionId, result: Result<(), ActFailure>) {
        match result {
            Ok(()) => {
                self.deleting = Deleting::Not;
                self.sessions.retain(|session| &session.id != id);
                self.dirty.sessions = true;
                self.load_sessions();
                self.load_overview();
            }
            Err(failure) => {
                self.deleting = Deleting::Failed(failure.to_string());
                self.dirty.sessions = true;
            }
        }
    }

    fn is_session_running(&self, id: &SessionId) -> bool {
        self.pane.shows_session(id)
            || self.other_live.iter().any(|pane| pane.shows_session(id))
            || self
                .parked_panes
                .iter()
                .any(|parked| &parked.session_id == id)
            || self.live.iter().any(|live| &live.id == id)
            || self.hosted.iter().any(|hosted| &hosted.session == id)
    }
}
