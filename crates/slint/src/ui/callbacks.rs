//! The window's callbacks: each sends what was done to the app as a [`WindowAction`] or
//! [`PaneAction`], and holds nothing but the way there.

use std::path::PathBuf;

use async_channel::Sender;
use slint::{ComponentHandle, Model as _};

use crate::app::{Event, PaneAction, PermissionMode, SessionTarget, WindowAction};
use crate::cjk::CjkLanguage;
use crate::generated::{
    AppWindow, Appearance, ApprovalDecision, ChangeLayout, ChangeScope, ChangesActions, Clipboard,
    ComposerActions, Focus, HanLanguage, LineBreak, Look, Machines, MarkdownPreviewActions, Nav,
    PaneId as SlintPaneId, PaneView, PeekActions, PeerMessages, Preferences, PreviewAnnotationKind,
    PreviewLayout, PreviewMode, Program, ProjectSort, PromptActions, SendKey, SessionActions,
    Sessions, Shell, SideActions, SignInWith, Strip, Theme, TranscriptActions, Usage,
};
use crate::ids::{PaneId, RequestId, SessionId};
use crate::ipc::HostedId;
use crate::overview::SessionRef;
use crate::settings::{self, Zoom};

/// A way to the app, for a callback to keep.
#[derive(Clone)]
struct Actions(Sender<Event>);

impl Actions {
    fn send(&self, action: WindowAction) {
        if self.0.try_send(Event::Action(action)).is_err() {
            tracing::debug!("an action after the app stopped");
        }
    }

    fn send_in(&self, pane: PaneId, action: PaneAction) {
        if self.0.try_send(Event::PaneAction { pane, action }).is_err() {
            tracing::debug!("a pane action after the app stopped");
        }
    }

    /// Makes a callback that sends `action`.
    fn on(&self, action: fn() -> WindowAction) -> impl Fn() + 'static {
        let actions = self.clone();
        move || actions.send(action())
    }

    /// Makes a callback taking a row's index from Slint, which counts in `i32`.
    fn on_index(&self, action: fn(usize) -> WindowAction) -> impl Fn(i32) + 'static {
        let actions = self.clone();
        move |index| match usize::try_from(index) {
            Ok(index) => actions.send(action(index)),
            Err(error) => tracing::debug!(%error, index, "a negative row index"),
        }
    }

    fn on_text(
        &self,
        action: fn(String) -> WindowAction,
    ) -> impl Fn(slint::SharedString) + 'static {
        let actions = self.clone();
        move |text| actions.send(action(text.into()))
    }

    /// Makes a callback taking a session's id, as the lists hold it.
    fn on_session(
        &self,
        action: fn(SessionId) -> WindowAction,
    ) -> impl Fn(slint::SharedString) + 'static {
        let actions = self.clone();
        move |id| match SessionId::try_from(String::from(id)) {
            Ok(id) => actions.send(action(id)),
            Err(error) => tracing::warn!(%error, "a session the lists shouldn't hold"),
        }
    }

    /// Parses Slint's [`SlintPaneId`] newtype struct at the boundary.
    fn parse_pane(id: &SlintPaneId) -> Option<PaneId> {
        match id.value.as_str().parse::<PaneId>() {
            Ok(pane) => Some(pane),
            Err(error) => {
                tracing::warn!(%error, raw = %id.value, "an invalid pane id from the window");
                None
            }
        }
    }

    fn on_pane(&self, action: fn() -> PaneAction) -> impl Fn(SlintPaneId) + 'static {
        let actions = self.clone();
        move |col| {
            if let Some(pane) = Self::parse_pane(&col) {
                actions.send_in(pane, action());
            }
        }
    }

    fn on_pane_index(
        &self,
        action: fn(usize) -> PaneAction,
    ) -> impl Fn(SlintPaneId, i32) + 'static {
        let actions = self.clone();
        move |col, index| {
            let Some(pane) = Self::parse_pane(&col) else {
                return;
            };
            match usize::try_from(index) {
                Ok(index) => actions.send_in(pane, action(index)),
                Err(error) => tracing::debug!(%error, index, "a negative row index"),
            }
        }
    }

    fn on_pane_index_text(
        &self,
        action: fn(usize, String) -> PaneAction,
    ) -> impl Fn(SlintPaneId, i32, slint::SharedString) + 'static {
        let actions = self.clone();
        move |col, index, text| {
            let Some(pane) = Self::parse_pane(&col) else {
                return;
            };
            match usize::try_from(index) {
                Ok(index) => actions.send_in(pane, action(index, text.into())),
                Err(error) => tracing::debug!(%error, index, "a negative row index"),
            }
        }
    }

    fn on_pane_indexes(
        &self,
        action: fn(usize, usize) -> PaneAction,
    ) -> impl Fn(SlintPaneId, i32, i32) + 'static {
        let actions = self.clone();
        move |col, outer, inner| {
            let Some(pane) = Self::parse_pane(&col) else {
                return;
            };
            match (usize::try_from(outer), usize::try_from(inner)) {
                (Ok(outer), Ok(inner)) => actions.send_in(pane, action(outer, inner)),
                (Err(error), _) | (_, Err(error)) => {
                    tracing::debug!(%error, outer, inner, "a negative row index");
                }
            }
        }
    }

    fn on_pane_text(
        &self,
        action: fn(String) -> PaneAction,
    ) -> impl Fn(SlintPaneId, slint::SharedString) + 'static {
        let actions = self.clone();
        move |col, text| {
            if let Some(pane) = Self::parse_pane(&col) {
                actions.send_in(pane, action(text.into()));
            }
        }
    }

    fn on_pane_request(
        &self,
        action: fn(RequestId) -> PaneAction,
    ) -> impl Fn(SlintPaneId, slint::SharedString) + 'static {
        let actions = self.clone();
        move |col, request| {
            let Some(pane) = Self::parse_pane(&col) else {
                return;
            };
            match RequestId::try_from(String::from(request)) {
                Ok(request) => actions.send_in(pane, action(request)),
                Err(error) => tracing::warn!(%error, "an empty request id from the window"),
            }
        }
    }
}

pub(crate) fn wire(window: &AppWindow, events: &Sender<Event>) {
    let actions = Actions(events.clone());

    let shell = window.global::<Shell>();
    shell.on_open_url(actions.on_text(WindowAction::OpenUrl));
    shell.on_show_usage(actions.on(|| WindowAction::ShowUsage));
    shell.on_syntax_colours_changed(actions.on(|| WindowAction::RecolourCode));
    shell.on_break_line(|text, from, to| break_line(&text, from, to));
    shell.on_composer_height_chosen({
        let actions = actions.clone();
        move |height_px| {
            let kept = u16::try_from(height_px)
                .ok()
                .filter(|height_px| *height_px > 0);
            actions.send(WindowAction::ComposerHeight(kept));
        }
    });
    shell.on_zoom({
        let actions = actions.clone();
        move |direction| {
            let zoom = match direction.signum() {
                1 => Zoom::In,
                -1 => Zoom::Out,
                _ => Zoom::Reset,
            };
            actions.send(WindowAction::Zoom(zoom));
        }
    });
    shell.on_enlarge_image({
        let actions = actions.clone();
        move |key| {
            if let Ok(key) = key.as_str().parse::<warte_core::chat::ImageKey>() {
                actions.send(WindowAction::ImageEnlarge(key));
            }
        }
    });

    let strip = window.global::<Strip>();
    strip.on_focus_pane({
        let actions = actions.clone();
        move |col| {
            if let Some(pane) = Actions::parse_pane(&col) {
                actions.send(WindowAction::FocusPane(pane));
            }
        }
    });
    strip.on_close_pane({
        let actions = actions.clone();
        move |col| {
            if let Some(pane) = Actions::parse_pane(&col) {
                actions.send(WindowAction::ClosePane(pane));
            }
        }
    });
    strip.on_focus_delta({
        let actions = actions.clone();
        move |delta| {
            if let Ok(delta) = isize::try_from(delta) {
                actions.send(WindowAction::FocusPaneDelta(delta));
            }
        }
    });
    strip.on_focus_first(actions.on(|| WindowAction::FocusFirstPane));
    strip.on_focus_last(actions.on(|| WindowAction::FocusLastPane));
    strip.on_move_delta({
        let actions = actions.clone();
        move |delta| {
            if let Ok(delta) = isize::try_from(delta) {
                actions.send(WindowAction::MovePaneDelta(delta));
            }
        }
    });
    strip.on_cycle_preset(actions.on(|| WindowAction::CycleSlotWidth));
    strip.on_toggle_maximize(actions.on(|| WindowAction::ToggleMaximizePane));
    strip.on_set_slot_width({
        let actions = actions.clone();
        move |col, width_px| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(width_px) = u16::try_from(width_px)
                && width_px > 0
            {
                actions.send(WindowAction::SetSlotWidth {
                    pane,
                    width_px: f32::from(width_px),
                });
            }
        }
    });
    strip.on_scroll_strip({
        let actions = actions.clone();
        move |delta_px| {
            let clamped = delta_px.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            if let Ok(delta_px) = i16::try_from(clamped) {
                actions.send(WindowAction::ScrollStrip(f32::from(delta_px)));
            }
        }
    });
    strip.on_viewport_resized({
        let actions = actions.clone();
        move |width_px| {
            if let Ok(width_px) = u16::try_from(width_px)
                && width_px > 0
            {
                actions.send(WindowAction::ViewportResized(f32::from(width_px)));
            }
        }
    });
    strip.on_confirm_close_oldest(actions.on(|| WindowAction::ConfirmCloseOldest));
    strip.on_cancel_close_oldest(actions.on(|| WindowAction::CancelCloseOldest));

    let composer = window.global::<ComposerActions>();
    composer.on_send(actions.on_pane_text(PaneAction::Send));
    composer.on_draft_edited(actions.on_pane_text(PaneAction::DraftEdited));
    composer.on_pick_command(actions.on_pane_index(PaneAction::PickCommand));
    composer.on_run_command(actions.on_pane_index(PaneAction::RunCommand));
    composer.on_discard_notes(actions.on_pane(|| PaneAction::DiscardNotes));
    composer.on_paste_image(actions.on_pane(|| PaneAction::PasteImage));
    composer.on_remove_image(actions.on_pane_index(PaneAction::RemoveImage));
    composer.on_toggle_shell(actions.on_pane(|| PaneAction::ToggleShell));
    composer.on_toggle_dictation(actions.on_pane(|| PaneAction::ToggleDictation));
    composer.on_recall_older(actions.on_pane(|| PaneAction::RecallOlder));
    composer.on_recall_newer(actions.on_pane(|| PaneAction::RecallNewer));
    composer.on_edit_queued({
        let actions = actions.clone();
        move |col, id| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(prompt) = id.parse::<warte_core::ids::PromptId>()
            {
                actions.send_in(pane, PaneAction::EditQueuedPrompt(prompt));
            }
        }
    });
    composer.on_edit_last_queued(actions.on_pane(|| PaneAction::EditLastQueuedPrompt));
    composer.on_save_queued({
        let actions = actions.clone();
        move |col, id, text| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(prompt) = id.parse::<warte_core::ids::PromptId>()
            {
                actions.send_in(
                    pane,
                    PaneAction::SaveQueuedPrompt(prompt, String::from(text)),
                );
            }
        }
    });
    composer.on_cancel_edit_queued(actions.on_pane(|| PaneAction::CancelEditQueuedPrompt));
    composer.on_cancel_queued({
        let actions = actions.clone();
        move |col, id| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(prompt) = id.parse::<warte_core::ids::PromptId>()
            {
                actions.send_in(pane, PaneAction::CancelQueuedPrompt(prompt));
            }
        }
    });
    composer.on_restore_queued({
        let actions = actions.clone();
        move |col, id| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(prompt) = id.parse::<warte_core::ids::PromptId>()
            {
                actions.send_in(pane, PaneAction::RestoreQueuedPrompt(prompt));
            }
        }
    });

    let session = window.global::<SessionActions>();
    session.on_interrupt(actions.on_pane(|| PaneAction::Interrupt));
    session.on_stop_task({
        let actions = actions.clone();
        move |col, task| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            match warte_core::external::wire::TaskId::try_from(task.to_string()) {
                Ok(task) => actions.send_in(pane, PaneAction::StopTask(task)),
                Err(error) => tracing::warn!(%error, %task, "an unknown task to stop"),
            }
        }
    });
    session.on_stop_all_tasks(actions.on_pane(|| PaneAction::StopAllTasks));
    session.on_end_hosted({
        let actions = actions.clone();
        move |col, hosted| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            match hosted.parse::<HostedId>() {
                Ok(hosted) => actions.send_in(pane, PaneAction::EndHosted(hosted)),
                Err(error) => tracing::warn!(%error, %hosted, "an unknown child session to end"),
            }
        }
    });
    session.on_choose_model(actions.on_pane_index(PaneAction::ChooseModel));
    session.on_choose_mode(actions.on_pane_index(PaneAction::ChooseMode));
    session.on_choose_effort(actions.on_pane_index(PaneAction::ChooseEffort));
    session.on_rename(actions.on_pane_text(PaneAction::RenameSession));
    session.on_continue_here(actions.on_pane(|| PaneAction::ContinueHere));
    session.on_go_to_window(actions.on_pane(|| PaneAction::GoToWindow));
    session.on_try_sign_in_again(actions.on_pane(|| PaneAction::TrySignInAgain));
    session.on_dismiss_sign_in(actions.on_pane(|| PaneAction::DismissSignIn));
    session.on_trust_folder(actions.on_pane(|| PaneAction::TrustFolder));
    session.on_start_without_folder_settings(
        actions.on_pane(|| PaneAction::StartWithoutFolderSettings),
    );
    session.on_trust_for_claude_code(actions.on_pane(|| PaneAction::TrustForClaudeCode));
    session.on_not_for_claude_code(actions.on_pane(|| PaneAction::NotForClaudeCode));
    session.on_show_tasks({
        let weak = window.as_weak();
        move |col| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let panes = window.global::<Strip>().get_panes();
            let Some(rows) = panes.as_any().downcast_ref::<slint::VecModel<PaneView>>() else {
                return;
            };
            for index in 0..rows.row_count() {
                if let Some(mut item) = rows.row_data(index)
                    && item.id == col
                {
                    item.tasks_wanted = item.tasks_wanted.wrapping_add(1);
                    rows.set_row_data(index, item);
                    break;
                }
            }
        }
    });

    let usage = window.global::<Usage>();
    usage.on_close(actions.on(|| WindowAction::HideUsage));
    usage.on_refresh(actions.on(|| WindowAction::RefreshUsage));
    usage.on_select_tab(actions.on_index(WindowAction::SelectUsageTab));
    session.on_open_worktree(actions.on_pane(|| PaneAction::OpenWorktree));
    session.on_open_in_editor(actions.on_pane(|| PaneAction::OpenInEditor));
    session.on_pop_out(actions.on_pane(|| PaneAction::PopOut));
    let theme = window.global::<Theme>();
    theme.on_choose_look({
        let actions = actions.clone();
        move |look| {
            actions.send(WindowAction::ChooseLook(match look {
                Look::Gruvbox => settings::Look::Gruvbox,
                Look::Plain => settings::Look::Plain,
                Look::Catppuccin => settings::Look::Catppuccin,
                Look::TokyoNight => settings::Look::TokyoNight,
                Look::RosePine => settings::Look::RosePine,
                Look::Everforest => settings::Look::Everforest,
                Look::Nord => settings::Look::Nord,
                Look::Modus => settings::Look::Modus,
                Look::ModusColorblind => settings::Look::ModusColorblind,
                Look::BlueTui => settings::Look::BlueTui,
                Look::AmberCrt => settings::Look::AmberCrt,
                Look::Classic95 => settings::Look::Classic95,
            }));
        }
    });
    theme.on_choose_appearance({
        let actions = actions.clone();
        move |appearance| {
            actions.send(WindowAction::ChooseAppearance(match appearance {
                Appearance::Auto => settings::Appearance::Auto,
                Appearance::Dark => settings::Appearance::Dark,
                Appearance::Light => settings::Appearance::Light,
            }));
        }
    });
    window.global::<Preferences>().on_choose_send_key({
        let actions = actions.clone();
        move |key| {
            actions.send(WindowAction::SendWith(match key {
                SendKey::Enter => settings::SendKey::Enter,
                SendKey::CtrlEnter => settings::SendKey::CtrlEnter,
            }));
        }
    });
    window.global::<Preferences>().on_choose_peer_messages({
        let actions = actions.clone();
        move |peer_messages| {
            actions.send(WindowAction::PeerMessages(match peer_messages {
                PeerMessages::AskEachSender => settings::PeerMessages::AskEachSender,
                PeerMessages::LetAllIn => settings::PeerMessages::LetAllIn,
            }));
        }
    });
    window.global::<Preferences>().on_set_notifications({
        let actions = actions.clone();
        move |enabled| actions.send(WindowAction::Notifications(enabled))
    });
    window.global::<Preferences>().on_set_side_by_side({
        let actions = actions.clone();
        move |enabled| actions.send(WindowAction::SetSideBySide(enabled))
    });
    window.global::<Preferences>().on_set_pane_limit({
        let actions = actions.clone();
        move |cap| {
            if let Ok(cap) = u8::try_from(cap) {
                actions.send(WindowAction::SetPaneLimit(cap));
            }
        }
    });
    window.global::<Preferences>().on_set_single_keys({
        let actions = actions.clone();
        move |enabled| actions.send(WindowAction::SingleKeyShortcuts(enabled))
    });
    window
        .global::<Preferences>()
        .on_choose_editor(actions.on_index(WindowAction::ChooseEditor));
    window.global::<Preferences>().on_set_tts_enabled({
        let actions = actions.clone();
        move |enabled| actions.send(WindowAction::TtsEnabled(enabled))
    });
    window.global::<Preferences>().on_set_tts_auto_read({
        let actions = actions.clone();
        move |enabled| actions.send(WindowAction::TtsAutoRead(enabled))
    });
    window
        .global::<Preferences>()
        .on_set_tts_reply_in_language({
            let actions = actions.clone();
            move |enabled| actions.send(WindowAction::TtsReplyInLanguage(enabled))
        });
    window
        .global::<Preferences>()
        .on_choose_tts_language(actions.on_index(WindowAction::ChooseTtsLanguage));
    window
        .global::<Preferences>()
        .on_set_tts_voice(actions.on_text(WindowAction::SetTtsVoice));
    window
        .global::<Preferences>()
        .on_choose_tts_engine(actions.on_index(WindowAction::ChooseTtsEngine));
    window
        .global::<Preferences>()
        .on_set_tts_command(actions.on_text(WindowAction::SetTtsCommand));
    window.global::<Preferences>().on_download_tts_model(
        actions.on(|| WindowAction::DownloadSpeechModel(crate::present::SpeechModel::Kokoro)),
    );
    window.global::<Preferences>().on_remove_tts_model(
        actions.on(|| WindowAction::RemoveSpeechModel(crate::present::SpeechModel::Kokoro)),
    );
    window.global::<Preferences>().on_set_stt_enabled({
        let actions = actions.clone();
        move |enabled| actions.send(WindowAction::SttEnabled(enabled))
    });
    window.global::<Preferences>().on_choose_stt_language({
        let actions = actions.clone();
        move |index| {
            if let Some(&language) = usize::try_from(index)
                .ok()
                .and_then(|i| crate::tts::SpeechLanguage::ALL.get(i))
            {
                actions.send(WindowAction::ChooseSttLanguage(language));
            }
        }
    });
    window.global::<Preferences>().on_choose_stt_domain({
        let actions = actions.clone();
        move |index| {
            if let Some(&domain) = usize::try_from(index)
                .ok()
                .and_then(|i| crate::stt::SttDomain::ALL.get(i))
            {
                actions.send(WindowAction::ChooseSttDomain(domain));
            }
        }
    });
    window
        .global::<Preferences>()
        .on_set_stt_project_topic(actions.on_text(WindowAction::SetSttProjectTopic));
    window
        .global::<Preferences>()
        .on_choose_stt_engine(actions.on_index(WindowAction::ChooseSttEngine));
    window
        .global::<Preferences>()
        .on_set_stt_command(actions.on_text(WindowAction::SetSttCommand));
    window.global::<Preferences>().on_download_stt_model(
        actions.on(|| WindowAction::DownloadSpeechModel(crate::present::SpeechModel::Whisper)),
    );
    window.global::<Preferences>().on_remove_stt_model(
        actions.on(|| WindowAction::RemoveSpeechModel(crate::present::SpeechModel::Whisper)),
    );
    window
        .global::<Preferences>()
        .on_load_doctor(actions.on(|| WindowAction::LoadDoctor));
    window
        .global::<Preferences>()
        .on_open_config(actions.on(|| WindowAction::OpenConfig));
    window
        .global::<Preferences>()
        .on_shut_down(actions.on(|| WindowAction::ShutDown));

    let machines = window.global::<Machines>();
    machines.on_open(actions.on(|| WindowAction::OpenMachines));
    machines.on_connect(actions.on_text(WindowAction::ConnectMachine));
    machines.on_connect_local(actions.on(|| WindowAction::ConnectLocalMachine));
    machines.on_rename_server({
        let actions = actions.clone();
        move |from, to| {
            actions.send(WindowAction::RenameMachine {
                from: from.into(),
                to: to.into(),
            });
        }
    });
    machines.on_forget_server(actions.on_text(WindowAction::ForgetMachine));
    machines.on_scan_bluetooth(actions.on(|| WindowAction::ScanBluetooth));
    machines.on_open_bluetooth_settings(actions.on(|| WindowAction::OpenBluetoothSettings));
    machines.on_pair_machine({
        let actions = actions.clone();
        move |target, code, name| {
            actions.send(WindowAction::PairMachine {
                target: target.into(),
                code: code.into(),
                name: name.into(),
            });
        }
    });
    machines.on_load_devices(actions.on(|| WindowAction::LoadDevices));
    machines.on_forget_device(actions.on_index(WindowAction::ForgetDevice));
    machines.on_request_invite(actions.on(|| WindowAction::RequestInvite));
    machines.on_clear_invite(actions.on(|| WindowAction::ClearInvite));
    machines.on_copy_address(actions.on_text(WindowAction::CopyAddress));
    machines.on_refresh(actions.on(|| WindowAction::RefreshMachines));
    window.global::<Preferences>().on_choose_han_language({
        let actions = actions.clone();
        move |language| {
            actions.send(WindowAction::HanLanguage(match language {
                HanLanguage::Japanese => CjkLanguage::Japanese,
                HanLanguage::SimplifiedChinese => CjkLanguage::SimplifiedChinese,
                HanLanguage::TraditionalChinese => CjkLanguage::TraditionalChinese,
                HanLanguage::Korean => CjkLanguage::Korean,
            }));
        }
    });
    let side = window.global::<SideActions>();
    side.on_ask(actions.on_pane_text(PaneAction::AskSide));
    side.on_toggle(actions.on_pane(|| PaneAction::ToggleSide));
    side.on_dismiss(actions.on_pane(|| PaneAction::DismissSide));
    side.on_copy(actions.on_pane_index(PaneAction::CopySide));
    side.on_to_conversation(actions.on_pane(|| PaneAction::SideToConversation));
    side.on_branch(actions.on_pane(|| PaneAction::BranchSide));

    let peek = window.global::<PeekActions>();
    peek.on_follow({
        let actions = actions.clone();
        move |col, task| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            match warte_core::external::wire::TaskId::try_from(task.to_string()) {
                Ok(task) => actions.send_in(pane, PaneAction::OpenPeek(task)),
                Err(error) => tracing::warn!(%error, %task, "an unknown task to follow"),
            }
        }
    });
    peek.on_follow_hosted({
        let actions = actions.clone();
        move |col, hosted| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            match hosted.parse::<HostedId>() {
                Ok(hosted) => actions.send_in(pane, PaneAction::OpenHostedPeek(hosted)),
                Err(error) => tracing::warn!(%error, %hosted, "an unknown child session to follow"),
            }
        }
    });
    peek.on_open_session(actions.on_pane(|| PaneAction::OpenPeekedSession));
    peek.on_close(actions.on_pane(|| PaneAction::ClosePeek));

    let changes = window.global::<ChangesActions>();
    changes.on_show(actions.on_pane(|| PaneAction::ShowChanges));
    changes.on_close(actions.on_pane(|| PaneAction::CloseChanges));
    changes.on_choose_scope({
        let actions = actions.clone();
        move |col, scope| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            actions.send_in(
                pane,
                PaneAction::ChangesScope(match scope {
                    ChangeScope::Turn => crate::changes::Scope::Turn,
                    ChangeScope::SinceLooked => crate::changes::Scope::SinceLooked,
                    ChangeScope::Session => crate::changes::Scope::Session,
                }),
            );
        }
    });
    changes.on_choose_layout({
        let actions = actions.clone();
        move |col, layout| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            actions.send_in(
                pane,
                PaneAction::ChangesLayout(match layout {
                    ChangeLayout::Folders => crate::changes::Layout::Folders,
                    ChangeLayout::Recent => crate::changes::Layout::Recent,
                }),
            );
        }
    });
    changes.on_select(actions.on_pane_index(PaneAction::SelectChangedFile));
    changes.on_toggle_reviewed(actions.on_pane(|| PaneAction::ToggleReviewed));
    changes.on_edit_comment(actions.on_pane_index(PaneAction::EditLineComment));
    changes.on_set_comment(actions.on_pane_index_text(PaneAction::SetLineComment));
    changes.on_cancel_comment(actions.on_pane(|| PaneAction::CancelLineComment));
    changes.on_send_comments(actions.on_pane(|| PaneAction::SendLineComments));
    changes.on_preview_markdown(actions.on_pane(|| PaneAction::PreviewChangedMarkdown));

    let sessions = window.global::<Sessions>();
    let new_session_action = |program| {
        use crate::provider::{Backend, SignInWith};
        let (backend, sign_in) = match program {
            Program::Claude => (Backend::Claude, SignInWith::Account),
            Program::ClaudeApiKey => (Backend::Claude, SignInWith::ApiKey),
            Program::Agy => (Backend::Agy, SignInWith::Account),
            Program::Opencode => (Backend::Opencode, SignInWith::Account),
            Program::Cursor => (Backend::Cursor, SignInWith::Account),
        };
        WindowAction::NewSession(backend, sign_in)
    };
    sessions.on_new_session({
        let actions = actions.clone();
        move |program| actions.send(new_session_action(program))
    });
    sessions.on_new_session_in_project({
        let actions = actions.clone();
        move |program| {
            use crate::provider::{Backend, SignInWith};
            let (backend, sign_in) = match program {
                Program::Claude => (Backend::Claude, SignInWith::Account),
                Program::ClaudeApiKey => (Backend::Claude, SignInWith::ApiKey),
                Program::Agy => (Backend::Agy, SignInWith::Account),
                Program::Opencode => (Backend::Opencode, SignInWith::Account),
                Program::Cursor => (Backend::Cursor, SignInWith::Account),
            };
            actions.send(WindowAction::NewSessionInProject(backend, sign_in));
        }
    });
    sessions.on_open(actions.on_session(WindowAction::OpenSession));
    sessions.on_open_folder(actions.on_session(WindowAction::OpenSessionFolder));
    sessions.on_open_in_editor(actions.on_session(WindowAction::OpenSessionInEditor));
    sessions.on_end(actions.on_session(WindowAction::EndSession));
    sessions.on_toggle_older(actions.on(|| WindowAction::ToggleOlderSessions));
    sessions.on_clean_up({
        let actions = actions.clone();
        move |program| {
            use crate::provider::Backend;
            let backend = match program {
                Program::Claude | Program::ClaudeApiKey => Backend::Claude,
                Program::Agy => Backend::Agy,
                Program::Opencode => Backend::Opencode,
                Program::Cursor => Backend::Cursor,
            };
            actions.send(WindowAction::CleanUpSessions(backend));
        }
    });
    sessions.on_request_delete(actions.on_session(WindowAction::RequestDeleteSession));
    sessions.on_confirm_delete(actions.on(|| WindowAction::ConfirmDeleteSession));
    sessions.on_cancel_delete(actions.on(|| WindowAction::CancelDeleteSession));
    sessions.on_continue_with({
        let actions = actions.clone();
        move |sign_in| {
            actions.send(WindowAction::ContinueWith(Some(match sign_in {
                SignInWith::Account => crate::provider::SignInWith::Account,
                SignInWith::ApiKey => crate::provider::SignInWith::ApiKey,
            })));
        }
    });
    sessions.on_cancel_continue(actions.on(|| WindowAction::ContinueWith(None)));
    sessions.on_new_api_key_session(actions.on_text(|model| {
        WindowAction::NewApiKeySession(Some(model).filter(|model| !model.is_empty()))
    }));
    let preferences = window.global::<Preferences>();
    preferences.on_store_api_key({
        let actions = actions.clone();
        move |text| {
            actions.send(WindowAction::StoreApiKey(crate::app::PastedKey::new(
                text.as_str(),
            )));
        }
    });
    preferences.on_remove_api_key(actions.on(|| WindowAction::RemoveApiKey));
    preferences.on_set_new_projects_in(actions.on_text(WindowAction::SetNewProjectsIn));
    preferences.on_browse_new_projects_in(actions.on(|| WindowAction::BrowseNewProjectsIn));
    preferences.on_load_program_defaults(actions.on(|| WindowAction::LoadProgramDefaults));
    preferences.on_choose_default_model({
        let actions = actions.clone();
        move |program, index| {
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            let backend = match program {
                Program::Claude | Program::ClaudeApiKey => crate::provider::Backend::Claude,
                Program::Agy => crate::provider::Backend::Agy,
                Program::Opencode => crate::provider::Backend::Opencode,
                Program::Cursor => crate::provider::Backend::Cursor,
            };
            actions.send(WindowAction::SetProgramDefaultModel { backend, index });
        }
    });
    preferences.on_choose_default_mode({
        let actions = actions.clone();
        move |program, index| {
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            let backend = match program {
                Program::Claude | Program::ClaudeApiKey => crate::provider::Backend::Claude,
                Program::Agy => crate::provider::Backend::Agy,
                Program::Opencode => crate::provider::Backend::Opencode,
                Program::Cursor => crate::provider::Backend::Cursor,
            };
            actions.send(WindowAction::SetProgramDefaultMode { backend, index });
        }
    });

    let nav = window.global::<Nav>();
    nav.on_open_start(actions.on(|| WindowAction::OpenStart));
    nav.on_open_project_page(
        actions.on_text(|folder| WindowAction::EnterProject(PathBuf::from(folder))),
    );
    nav.on_jump_to({
        let actions = actions.clone();
        // The presenter gave each item its folder, its session's id, and the daemon's id for
        // it if the daemon runs it; one whose session id doesn't read opens its project.
        move |folder, session, hosted| {
            let folder = PathBuf::from(String::from(folder));
            let Ok(session) = SessionId::try_from(String::from(session)) else {
                actions.send(WindowAction::EnterProject(folder));
                return;
            };
            let opens = match hosted.parse::<HostedId>() {
                Ok(hosted) => SessionRef::Hosted { hosted, session },
                Err(_) => SessionRef::Session(session),
            };
            actions.send(WindowAction::JumpTo(SessionTarget { folder, opens }));
        }
    });
    nav.on_answer_waiting({
        let actions = actions.clone();
        move |hosted, request_id, digest, decision| {
            let Ok(hosted) = hosted.parse::<HostedId>() else {
                tracing::warn!(%hosted, "an answer for an unknown hosted session");
                return;
            };
            let decision = match decision {
                ApprovalDecision::AllowOnce => crate::ipc::ApprovalDecision::AllowOnce,
                ApprovalDecision::AllowAlways => crate::ipc::ApprovalDecision::AllowAlways,
                ApprovalDecision::Reject => crate::ipc::ApprovalDecision::Reject,
            };
            let Ok(request_id) = RequestId::try_from(String::from(request_id)) else {
                tracing::warn!("an empty request id from the needs-you popover");
                return;
            };
            let Ok(digest) = String::from(digest).parse::<crate::ipc::ApprovalDigest>() else {
                tracing::warn!("an invalid approval digest from the needs-you popover");
                return;
            };
            actions.send(WindowAction::AnswerWaiting {
                hosted,
                request_id,
                digest,
                decision,
            });
        }
    });
    nav.on_next_waiting(actions.on(|| WindowAction::NextWaiting));
    nav.on_back(actions.on(|| WindowAction::Back));
    nav.on_browse_new_project_parent(actions.on(|| WindowAction::BrowseNewProjectParent));
    nav.on_create_project({
        let actions = actions.clone();
        move |parent, name| {
            actions.send(WindowAction::CreateProject {
                parent: parent.into(),
                name: name.into(),
            });
        }
    });
    nav.on_clear_new_project_error(actions.on(|| WindowAction::ClearNewProjectError));
    nav.on_filter_cards(|cards, query| {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return cards;
        }
        let filtered: Vec<_> = cards
            .iter()
            .filter(|card| {
                card.name.to_lowercase().contains(&needle)
                    || card.shown.to_lowercase().contains(&needle)
                    || card.last_said.to_lowercase().contains(&needle)
            })
            .collect();
        slint::ModelRc::new(slint::VecModel::from(filtered))
    });
    nav.on_filter_switcher(|items, query| {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return items;
        }
        let filtered: Vec<_> = items
            .iter()
            .filter(|item| {
                item.title.to_lowercase().contains(&needle)
                    || item.project_name.to_lowercase().contains(&needle)
                    || item.detail.to_lowercase().contains(&needle)
            })
            .collect();
        slint::ModelRc::new(slint::VecModel::from(filtered))
    });
    // Checked by the daemon, while the dialog stays open: what is wrong is said there, with the
    // path still in its field to correct (`View::set_project_problem`).
    sessions.on_open_project(actions.on_text(WindowAction::OpenProject));
    sessions.on_browse_project(actions.on(|| WindowAction::BrowseProject));
    sessions.on_refresh_projects(actions.on(|| WindowAction::ListProjects));
    sessions.on_filter_edited(actions.on_text(WindowAction::FilterSessions));

    nav.on_use_usual_look(actions.on(|| WindowAction::UseUsualLook));
    nav.on_dismiss_notice(actions.on(|| WindowAction::DismissNotice));
    nav.on_toggle_pin_project(
        actions.on_text(|path| WindowAction::TogglePinProject(PathBuf::from(path))),
    );
    nav.on_toggle_hide_project(
        actions.on_text(|path| WindowAction::ToggleHideProject(PathBuf::from(path))),
    );
    nav.on_remove_project(actions.on_text(|path| WindowAction::RemoveProject(PathBuf::from(path))));
    nav.on_close_session(actions.on_session(WindowAction::CloseSession));
    nav.on_set_project_sort({
        let actions = actions.clone();
        move |sort| {
            actions.send(WindowAction::SetProjectSort(match sort {
                ProjectSort::PinnedFirst => settings::ProjectSort::PinnedFirst,
                ProjectSort::Recent => settings::ProjectSort::Recent,
            }));
        }
    });
    nav.on_toggle_show_hidden_projects(actions.on(|| WindowAction::ToggleShowHiddenProjects));
    nav.on_toggle_show_all_projects(actions.on(|| WindowAction::ToggleShowAllProjects));
    nav.on_start_filter_edited(actions.on_text(WindowAction::FilterStartProjects));

    let transcript = window.global::<TranscriptActions>();
    transcript.on_toggle(actions.on_pane_index(PaneAction::Toggle));
    transcript.on_toggle_group(actions.on_pane_index(PaneAction::ToggleRun));
    transcript.on_copy_entry(actions.on_pane_index(PaneAction::CopyEntry));
    transcript.on_preview_entry(actions.on_pane_index(PaneAction::PreviewEntry));
    transcript.on_speak_entry(actions.on_pane_index(PaneAction::SpeakEntry));
    transcript.on_stop_speaking(actions.on_pane(|| PaneAction::StopSpeaking));

    let preview = window.global::<MarkdownPreviewActions>();
    preview.on_close(actions.on_pane(|| PaneAction::CloseMarkdownPreview));
    preview.on_set_layout({
        let actions = actions.clone();
        move |col, layout| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            let layout = match layout {
                PreviewLayout::Popout => warte_core::present::model::PreviewLayout::Popout,
                PreviewLayout::Docked => warte_core::present::model::PreviewLayout::Docked,
                PreviewLayout::Full => warte_core::present::model::PreviewLayout::Full,
            };
            actions.send_in(pane, PaneAction::SetPreviewLayout(layout));
        }
    });
    preview.on_set_mode({
        let actions = actions.clone();
        move |col, mode| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            let mode = match mode {
                PreviewMode::Rendered => warte_core::present::model::PreviewMode::Rendered,
                PreviewMode::Source => warte_core::present::model::PreviewMode::Source,
                PreviewMode::Diff => warte_core::present::model::PreviewMode::Diff,
            };
            actions.send_in(pane, PaneAction::SetPreviewMode(mode));
        }
    });
    preview.on_select_section({
        let actions = actions.clone();
        move |col, index, extend| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(index) = usize::try_from(index)
            {
                actions.send_in(pane, PaneAction::SelectPreviewSection { index, extend });
            }
        }
    });
    preview.on_select_heading_section({
        let actions = actions.clone();
        move |col, section_index| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(section_index) = usize::try_from(section_index)
            {
                actions.send_in(
                    pane,
                    PaneAction::SelectPreviewHeadingSection { section_index },
                );
            }
        }
    });
    preview.on_annotate_selection({
        let actions = actions.clone();
        move |col, owner, selected, kind| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            actions.send_in(
                pane,
                PaneAction::AnnotatePreviewSelection {
                    owner: owner.into(),
                    selected: selected.into(),
                    kind: annotation_kind_from_slint(kind),
                },
            );
        }
    });
    preview.on_annotate_source_selection({
        let actions = actions.clone();
        move |col, anchor, cursor, kind| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let (Ok(anchor), Ok(cursor)) = (usize::try_from(anchor), usize::try_from(cursor))
            {
                actions.send_in(
                    pane,
                    PaneAction::AnnotatePreviewSourceSelection {
                        anchor,
                        cursor,
                        kind: annotation_kind_from_slint(kind),
                    },
                );
            }
        }
    });
    preview.on_clear_range(actions.on_pane(|| PaneAction::ClearPreviewRange));
    preview.on_start_annotation({
        let actions = actions.clone();
        move |col, index, kind| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            let section = usize::try_from(index).ok();
            actions.send_in(
                pane,
                PaneAction::StartPreviewAnnotation {
                    section,
                    kind: annotation_kind_from_slint(kind),
                },
            );
        }
    });
    preview.on_set_draft_kind({
        let actions = actions.clone();
        move |col, kind| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            actions.send_in(
                pane,
                PaneAction::SetPreviewDraftKind(annotation_kind_from_slint(kind)),
            );
        }
    });
    preview.on_save_new_annotation(actions.on_pane_text(PaneAction::SaveNewPreviewAnnotation));
    preview.on_cancel_annotation(actions.on_pane(|| PaneAction::CancelPreviewAnnotation));
    preview.on_edit_annotation(actions.on_pane_index(PaneAction::EditPreviewAnnotation));
    preview.on_update_annotation({
        let actions = actions.clone();
        move |col, index, kind, text| {
            if let Some(pane) = Actions::parse_pane(&col)
                && let Ok(index) = usize::try_from(index)
            {
                actions.send_in(
                    pane,
                    PaneAction::UpdatePreviewAnnotation {
                        index,
                        kind: annotation_kind_from_slint(kind),
                        text: text.into(),
                    },
                );
            }
        }
    });
    preview.on_remove_annotation(actions.on_pane_index(PaneAction::RemovePreviewAnnotation));
    preview.on_flag_lock_violations(actions.on_pane(|| PaneAction::FlagPreviewLockViolations));
    preview.on_send_comments(actions.on_pane(|| PaneAction::SendPreviewComments));

    let prompt = window.global::<PromptActions>();
    prompt.on_allow(actions.on_pane_request(PaneAction::Allow));
    prompt.on_allow_always(actions.on_pane_request(PaneAction::AllowAlways));
    prompt.on_deny({
        let actions = actions.clone();
        move |col, request, feedback| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            match RequestId::try_from(String::from(request)) {
                Ok(request) => actions.send_in(
                    pane,
                    PaneAction::Deny {
                        request,
                        feedback: feedback.into(),
                    },
                ),
                Err(error) => tracing::warn!(%error, "an empty request id from prompt deny"),
            }
        }
    });
    prompt.on_answer(actions.on_pane_request(PaneAction::AnswerQuestions));
    prompt.on_edit_comment(actions.on_pane_index(PaneAction::EditComment));
    prompt.on_cancel_comment(actions.on_pane(|| PaneAction::CancelComment));
    prompt.on_toggle_option(
        actions.on_pane_indexes(|question, option| PaneAction::ToggleOption { question, option }),
    );
    prompt.on_set_other(
        actions.on_pane_index_text(|question, text| PaneAction::SetOther { question, text }),
    );
    prompt.on_set_notes(
        actions.on_pane_index_text(|question, text| PaneAction::SetNotes { question, text }),
    );
    prompt.on_set_comment(
        actions.on_pane_index_text(|section, text| PaneAction::SetComment { section, text }),
    );
    prompt.on_approve_plan({
        let actions = actions.clone();
        move |col, request, accept_edits, overall| {
            let Some(pane) = Actions::parse_pane(&col) else {
                return;
            };
            let Ok(request) = RequestId::try_from(String::from(request)) else {
                tracing::warn!("an empty request id from plan approval");
                return;
            };
            let mode = if accept_edits {
                PermissionMode::AcceptEdits
            } else {
                PermissionMode::Default
            };
            actions.send_in(
                pane,
                PaneAction::ApprovePlan {
                    request,
                    mode,
                    overall: overall.into(),
                },
            );
        }
    });

    window
        .global::<Clipboard>()
        .on_copy(actions.on_text(WindowAction::Copy));

    // An area fence sends the focus round (see `AreaFence`): from the fence it moved to, a Tab
    // (or Shift+Tab) goes on into the area, once the focus event at hand is done.
    let weak = window.as_weak();
    window.global::<Focus>().on_step(move |forward| {
        let weak = weak.clone();
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let key = if forward {
                slint::platform::Key::Tab
            } else {
                slint::platform::Key::Backtab
            };
            let text = slint::SharedString::from(key);
            window
                .window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            window
                .window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
            window.global::<Focus>().set_going_round(false);
        });
    });

    // Closing ends the process first (it gets a moment to tidy up), then the event loop.
    window.window().on_close_requested(move || {
        actions.send(WindowAction::Quit);
        slint::CloseRequestResponse::HideWindow
    });
}

fn annotation_kind_from_slint(kind: PreviewAnnotationKind) -> warte_core::plan::AnnotationKind {
    match kind {
        PreviewAnnotationKind::Comment => warte_core::plan::AnnotationKind::Comment,
        PreviewAnnotationKind::Replace => warte_core::plan::AnnotationKind::Replace,
        PreviewAnnotationKind::Remove => warte_core::plan::AnnotationKind::Remove,
        PreviewAnnotationKind::Keep => warte_core::plan::AnnotationKind::Keep,
    }
}

/// Puts a line break in `text` in place of what lies between the byte offsets `from` and `to`,
/// as the text box gives them, and returns it with the caret's offset after the break. An
/// offset outside the text or inside a character moves to the boundary before it.
fn break_line(text: &str, from: i32, to: i32) -> LineBreak {
    let at = |offset: i32| text.floor_char_boundary(usize::try_from(offset).unwrap_or(0));
    let (start, end) = (at(from.min(to)), at(from.max(to)));
    let mut broken = String::with_capacity(text.len() + 1);
    broken.push_str(text.get(..start).unwrap_or(text));
    broken.push('\n');
    broken.push_str(text.get(end..).unwrap_or(""));
    LineBreak {
        text: broken.into(),
        caret: i32::try_from(start + 1).unwrap_or(i32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test_case("ab", 1, 1 => ("a\nb".to_owned(), 2); "at the caret")]
    #[test_case("abcd", 3, 1 => ("a\nd".to_owned(), 2); "over a selection")]
    #[test_case("", 0, 0 => ("\n".to_owned(), 1); "an empty draft")]
    // 今 is three bytes: an offset inside it goes before it.
    #[test_case("今日", 4, 4 => ("今\n日".to_owned(), 4); "inside the second character")]
    #[test_case("今日", 2, 2 => ("\n今日".to_owned(), 1); "inside the first character")]
    #[test_case("ab", 99, -5 => ("\n".to_owned(), 1); "outside the draft")]
    fn a_line_break_replaces_the_selection_at_the_caret(
        text: &str,
        from: i32,
        to: i32,
    ) -> (String, i32) {
        let LineBreak { text, caret } = break_line(text, from, to);
        (text.into(), caret)
    }
}
