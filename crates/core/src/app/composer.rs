//! The composer: sending a draft or a shell command, slash commands, and stepping through
//! earlier prompts.

use std::collections::BTreeMap;

use crate::chat::Body;
use crate::decode::Picture;
use crate::external::wire;
use crate::ids::PromptId;
use crate::present::{Frontend, Menu};

use super::folder_trust::Held;
use super::{App, Doing, LimitWait, SentPrompt, SignIn, TrustGate};

/// Where the composer is among the session's prompts, as Up and Down step through them. What you
/// change on the way is kept until you send, and the draft from before comes back then.
#[derive(Debug, Default)]
pub(super) struct Recall {
    step: Step,
    /// The prompts you changed after recalling them, by their index.
    edits: BTreeMap<usize, String>,
}

#[derive(Debug, Default)]
enum Step {
    /// The draft is the user's own.
    #[default]
    Writing,
    /// The draft is prompt `index` of the session's, oldest first; `draft` is what was
    /// written before, given back once Down steps past the newest.
    Recalled { index: usize, draft: String },
}

impl Recall {
    /// Steps back among `prompts`, with `shown` in the composer, and returns the text to show if
    /// there is an older one.
    pub(super) fn older(&mut self, prompts: &[String], shown: &str) -> Option<String> {
        let (index, draft) = match &self.step {
            Step::Writing => (prompts.len().checked_sub(1)?, shown.to_owned()),
            Step::Recalled { index, draft } => (index.checked_sub(1)?, draft.clone()),
        };
        let text = self.text(prompts, index)?;
        self.keep_edit(prompts, shown);
        self.step = Step::Recalled { index, draft };
        Some(text)
    }

    /// Steps forward among `prompts`, with `shown` in the composer, and returns the text to
    /// show, past the newest the draft from before; `None` unless a prompt is recalled.
    pub(super) fn newer(&mut self, prompts: &[String], shown: &str) -> Option<String> {
        self.keep_edit(prompts, shown);
        let Step::Recalled { index, draft } = std::mem::take(&mut self.step) else {
            return None;
        };
        let next = index.saturating_add(1);
        let Some(text) = self.text(prompts, next) else {
            return Some(draft);
        };
        self.step = Step::Recalled { index: next, draft };
        Some(text)
    }

    /// Returns whether Up has an older prompt to bring, among `count`.
    pub(super) fn has_older(&self, count: usize) -> bool {
        match &self.step {
            Step::Writing => count > 0,
            Step::Recalled { index, .. } => *index > 0,
        }
    }

    /// Returns whether an earlier prompt is in the composer, as it was sent or changed since.
    pub(super) fn recalling(&self) -> bool {
        matches!(self.step, Step::Recalled { .. })
    }

    /// Starts over and returns the draft put aside while a prompt was recalled, else "".
    fn finish(&mut self) -> String {
        match std::mem::take(self).step {
            Step::Writing => String::new(),
            Step::Recalled { draft, .. } => draft,
        }
    }

    fn text(&self, prompts: &[String], index: usize) -> Option<String> {
        self.edits
            .get(&index)
            .or_else(|| prompts.get(index))
            .cloned()
    }

    fn keep_edit(&mut self, prompts: &[String], shown: &str) {
        let Step::Recalled { index, .. } = &self.step else {
            return;
        };
        if prompts.get(*index).is_some_and(|prompt| prompt == shown) {
            self.edits.remove(index);
        } else {
            self.edits.insert(*index, shown.to_owned());
        }
    }
}

impl<F: Frontend> App<F> {
    pub(super) fn send(&mut self, text: &str) {
        self.pane.draft.clear();
        let text = normalized(text.trim());
        let text = text.as_ref();
        if text.is_empty() && self.pane.attached.is_empty() {
            self.send_notes();
            return;
        }
        // Nothing runs before the folder is trusted: the prompt waits in the composer.
        if !matches!(self.pane.trust_gate, TrustGate::Open) {
            self.wait_for_trust(text);
            return;
        }
        // In the terminal these start over; the CLI behind a pipe doesn't.
        if matches!(text, "/clear" | "/new") {
            self.clear_draft();
            self.new_session(self.pane.status.backend, self.pane.status.sign_in_with);
            return;
        }
        // Claude Code asks for this, but only its terminal has it.
        if text == "/login" {
            self.clear_draft();
            self.pane.status.sign_in = SignIn::Asked;
            return;
        }
        // The terminal's `/btw` takes over the input; here it asks beside the conversation.
        if let Some(question) = text.strip_prefix("/btw")
            && (question.is_empty() || question.starts_with(char::is_whitespace))
        {
            self.clear_draft();
            self.ask_side(question);
            return;
        }
        if self.pane.watch.is_some() {
            return;
        }
        // Named here, so the window's lists take the name at once.
        if let Some(title) = text.strip_prefix("/rename")
            && (title.is_empty() || title.starts_with(char::is_whitespace))
            && self.pane.status.capabilities().rename
        {
            self.clear_draft();
            if title.trim().is_empty() {
                self.view.ask_rename();
            } else {
                self.rename_session(title);
            }
            return;
        }
        // Behind a pipe these print their usage; the terminal opens a picker, as the menus do.
        if text == "/model" {
            self.clear_draft();
            self.view.open_menu(Menu::Model);
            return;
        }
        if let Some(argument) = text.strip_prefix("/effort")
            && (argument.is_empty() || argument.starts_with(char::is_whitespace))
            && self.pane.status.capabilities().effort
        {
            let argument = argument.trim();
            if argument.is_empty() {
                self.clear_draft();
                self.open_effort_menu();
                return;
            }
            let offered = self
                .pane
                .status
                .effort_levels()
                .iter()
                .find(|level| level.to_string().eq_ignore_ascii_case(argument))
                .cloned();
            if let Some(level) = offered {
                self.clear_draft();
                self.set_effort(level);
                return;
            }
            // `/effort auto` and others the menu doesn't offer: Claude Code sets them itself.
            self.pane.status.effort_stale = true;
        }
        // The window empties the composer as it sends, so a prompt that isn't sent goes back
        // into it.
        if !self.pane.asks.is_empty() {
            self.put_draft(text);
            self.pane.chat.info("Answer the question above first.");
            self.view.scroll_to_end();
            return;
        }
        if let Some(command) = shell_command(text) {
            if !self.pane.status.capabilities().inline_shell {
                self.put_draft(text);
                self.pane.chat.info(format!(
                    "{} doesn't run shell commands.",
                    self.pane.status.backend.agent()
                ));
                self.view.scroll_to_end();
                return;
            }
            self.run_shell(text, command.trim());
            return;
        }
        // While no process can start yet (its folder's trust is still read, or asked about), the
        // prompt waits in the composer.
        if !self.ready_for_prompt() {
            self.wait_for_trust(text);
            return;
        }
        // Your notes go with a prompt, after your words; a command to the program (`/compact`)
        // goes without them.
        let notes = if text.starts_with('/') {
            None
        } else {
            self.take_notes()
        };
        self.clear_draft();
        let images = std::mem::take(&mut self.pane.attached);
        self.view.render_attached(&self.pane.attached);
        match notes {
            Some(notes) if text.is_empty() => self.send_prompt(&notes, &images),
            Some(notes) => self.send_prompt(&format!("{text}\n\n{notes}"), &images),
            None => self.send_prompt(text, &images),
        }
    }

    /// Sends the notes waiting as a message of their own, leaving what is in the composer. They
    /// keep waiting while nothing can be sent.
    pub(super) fn send_notes(&mut self) {
        if self.notes_waiting() == 0 || self.pane.watch.is_some() {
            return;
        }
        if !self.pane.asks.is_empty() {
            self.pane.chat.info("Answer the question above first.");
            self.view.scroll_to_end();
            return;
        }
        if !matches!(self.pane.trust_gate, TrustGate::Open) || !self.ready_for_prompt() {
            self.pane.trust_gate.hold(Held::Notes);
            return;
        }
        if let Some(notes) = self.take_notes() {
            self.send_prompt(&notes, &[]);
        }
    }

    /// Starts a process if none runs, and returns whether one can take a prompt.
    fn ready_for_prompt(&mut self) -> bool {
        // Sent past the card on how to sign in: the process running can't take up a new sign-in.
        if self.pane.status.sign_in.waits_for_user() && !self.under_way() {
            self.pane.status.sign_in = SignIn::Unknown;
            self.stop();
        }
        self.ensure_process()
    }

    /// Shows a prompt in the conversation and hands it to the process, queued behind a turn
    /// under way.
    fn send_prompt(&mut self, text: &str, images: &[Picture]) {
        let prompt = PromptId::new_random();
        let queued = self.under_way();
        if queued {
            self.pane.chat.queue_user(prompt, text, images.to_vec());
        } else {
            self.pane.chat.user_images(images);
            if !text.is_empty() {
                self.pane.chat.send_user(prompt, text);
                self.show_recall();
            }
        }
        self.pane.last_prompt = Some(SentPrompt {
            text: text.to_owned(),
            images: images.to_vec(),
        });
        // Until Claude Code names the session, its first prompt does.
        if self.pane.status.title.is_none()
            && let Some(title) = provisional_title(text)
        {
            self.pane.status.title = Some(title.to_owned());
        }
        self.start_turn(prompt, images, text, !queued);
    }

    /// Hands a prompt to the running process, which starts a turn with it.
    pub(super) fn start_turn(
        &mut self,
        prompt: PromptId,
        images: &[Picture],
        text: &str,
        scroll: bool,
    ) {
        // The user goes on themselves, or the wait is over.
        self.pane.status.limit_wait = LimitWait::Idle;
        self.pane.status.turns.sent(prompt);
        self.pane.status.doing = Doing::Starting;
        if std::mem::take(&mut self.pane.status.tasks_left_running) {
            self.pane.dirty.tasks = true;
        }
        self.start_listening();
        let shell_rows = std::mem::take(&mut self.pane.shell_rows);
        self.write(|process| process.prompt(prompt, &shell_rows, images, text));
        self.keep_open();
        if scroll {
            self.view.scroll_to_end();
        }
    }

    /// Opens inline editing for a queued ACP prompt.
    pub(super) fn edit_queued_prompt(&mut self, prompt: PromptId) {
        if self.pane.watch.is_some() || !self.pane.status.capabilities().editable_queue {
            return;
        }
        self.pane.chat.start_edit_queued(prompt);
    }

    /// Opens inline editing for the newest editable queued ACP prompt, if any.
    pub(super) fn edit_last_queued_prompt(&mut self) {
        if self.pane.watch.is_some() || !self.pane.status.capabilities().editable_queue {
            return;
        }
        if let Some(prompt) = self.pane.chat.last_editable_queued() {
            self.pane.chat.start_edit_queued(prompt);
        }
    }

    /// Closes inline editing for a queued ACP prompt without changing it and returns focus to
    /// the composer.
    pub(super) fn cancel_edit_queued_prompt(&mut self) {
        if self.pane.chat.cancel_edit_queued() {
            self.view.focus_composer();
        }
    }

    /// Sends an edit for a queued ACP prompt; the dock updates once the ACP adapter confirms it
    /// was still queued.
    pub(super) fn save_queued_prompt(&mut self, prompt: PromptId, text: &str) {
        if self.pane.watch.is_some() || !self.pane.status.capabilities().editable_queue {
            self.cancel_edit_queued_prompt();
            return;
        }
        let trimmed = normalized(text.trim());
        let trimmed = trimmed.as_ref();
        if trimmed.is_empty() {
            self.cancel_queued_prompt(prompt);
            return;
        }
        let Some(current) = self.pane.chat.editable_queued(prompt) else {
            self.cancel_edit_queued_prompt();
            return;
        };
        if trimmed == current {
            self.cancel_edit_queued_prompt();
            return;
        }
        let updated = trimmed.to_owned();
        self.cancel_edit_queued_prompt();
        self.write(|process| process.edit_queued(prompt, updated));
    }

    /// Cancels a queued ACP prompt before the agent picks it up, or dismisses a not-sent item.
    pub(super) fn cancel_queued_prompt(&mut self, prompt: PromptId) {
        if self.pane.watch.is_some() {
            return;
        }
        let was_editing = self.pane.chat.editing_queued == Some(prompt);
        let is_pending = self.pane.chat.editable_queued(prompt).is_some();
        if is_pending && !self.pane.status.capabilities().editable_queue {
            return;
        }
        let send_cancel = self.pane.chat.begin_cancel_queued(prompt);
        if was_editing {
            self.view.focus_composer();
        }
        if send_cancel {
            self.write(|process| process.cancel_queued(prompt));
        }
    }

    /// Moves a not-sent prompt (or a cancellable ACP queued prompt) and its attached images back
    /// into the composer draft.
    pub(super) fn restore_queued_prompt(&mut self, prompt: PromptId) {
        if self.pane.watch.is_some() {
            return;
        }
        let is_pending = self.pane.chat.editable_queued(prompt).is_some();
        if is_pending && !self.pane.status.capabilities().editable_queue {
            return;
        }
        let Some((text, images, send_cancel)) = self.pane.chat.take_for_restore(prompt) else {
            return;
        };
        if !images.is_empty() {
            self.pane.attached.extend(images);
            self.view.render_attached(&self.pane.attached);
        }
        if !text.is_empty() {
            let draft = self.pane.draft.clone();
            let merged = if draft.trim().is_empty() {
                text
            } else {
                format!("{draft}\n{text}")
            };
            self.put_draft(&merged);
        }
        self.view.focus_composer();
        if send_cancel {
            self.write(|process| process.cancel_queued(prompt));
        }
    }

    /// Runs a `!` command, as in the terminal. Claude Code runs it beside the conversation and
    /// replays its echo and then its output, which the conversation shows as they come. Images
    /// attached stay for the next prompt.
    pub(super) fn run_shell(&mut self, written: &str, command: &str) {
        if command.is_empty() {
            self.clear_draft();
            return;
        }
        // Claude Code runs one at a time and would refuse this; it waits in the composer.
        if self.pane.chat.shell_running() {
            self.put_draft(written);
            self.pane.chat.info("A shell command is still running.");
            self.view.scroll_to_end();
            return;
        }
        if !self.ensure_process() {
            self.put_draft(written);
            return;
        }
        self.clear_draft();
        self.write(|process| process.run_shell(command));
        self.keep_open();
        self.view.scroll_to_end();
    }

    /// Lists the slash commands the draft could become.
    pub(super) fn draft_edited(&mut self, draft: &str) {
        draft.clone_into(&mut self.pane.draft);
        let draft = normalized(draft);
        self.view.set_shell_mode(shell_command(&draft).is_some());
        self.view
            .set_argument_hint(argument_hint(&draft, &self.pane.status.commands));
        let matches: Vec<usize> = match draft.strip_prefix('/') {
            Some(typed) if !typed.contains(char::is_whitespace) => self
                .pane
                .status
                .commands
                .iter()
                .enumerate()
                .filter(|(_, command)| command.name.starts_with(typed) && command.name != typed)
                .take(8)
                .map(|(index, _)| index)
                .collect(),
            _ => Vec::new(),
        };
        if self.pane.command_matches == matches {
            return;
        }
        let shown: Vec<&wire::CommandInfo> = matches
            .iter()
            .filter_map(|index| self.pane.status.commands.get(*index))
            .collect();
        self.view.render_commands(&shown);
        self.pane.command_matches = matches;
    }

    /// Returns the command at `index` in the list matching the draft.
    pub(super) fn matching_command(&self, index: usize) -> Option<&wire::CommandInfo> {
        self.pane
            .command_matches
            .get(index)
            .and_then(|at| self.pane.status.commands.get(*at))
    }

    /// Puts the command in the draft, with a space after it if it takes an argument.
    pub(super) fn pick_command(&mut self, index: usize) {
        let Some(command) = self.matching_command(index) else {
            return;
        };
        let picked = if command.argument_hint.is_empty() {
            format!("/{}", command.name)
        } else {
            format!("/{} ", command.name)
        };
        self.put_draft(&picked);
        self.view.focus_composer();
    }

    pub(super) fn run_command(&mut self, index: usize) {
        let Some(command) = self.matching_command(index) else {
            return;
        };
        let sent = format!("/{}", command.name);
        self.send(&sent);
    }

    /// Puts `text` in the composer and reads it as an edit, for the command list and the shell
    /// mode.
    pub(super) fn put_draft(&mut self, text: &str) {
        self.view.set_draft(text);
        self.draft_edited(text);
    }

    /// Empties the composer once its text is sent or run. If that was a recalled prompt, what
    /// you were writing before comes back.
    fn clear_draft(&mut self) {
        let draft = self.pane.recall.finish();
        self.put_draft(&draft);
        self.show_recall();
    }

    /// Appends `text` to the end of the pane's draft, separated by a blank line if non-empty.
    pub(super) fn append_draft(&mut self, text: &str) {
        let joined = if self.pane.draft.trim().is_empty() {
            text.to_owned()
        } else {
            format!("{}\n\n{text}", self.pane.draft.trim_end())
        };
        self.put_draft(&joined);
    }

    /// Returns the session's prompts as the conversation shows them, oldest first, including
    /// those of a resumed session's transcript, whichever window or terminal sent them.
    pub(super) fn prompts(&self) -> Vec<String> {
        self.pane
            .chat
            .entries
            .iter()
            .filter_map(|entry| {
                if let Body::User { text, .. } = &entry.body {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Tells the composer whether Up has an older prompt to bring, and whether one is shown.
    pub(super) fn show_recall(&mut self) {
        let count = self
            .pane
            .chat
            .entries
            .iter()
            .filter(|entry| matches!(entry.body, Body::User { .. }))
            .count();
        self.view.set_recall(
            self.pane.recall.has_older(count),
            self.pane.recall.recalling(),
        );
    }

    /// Shows the prompt before the one shown, or the newest, keeping the draft to come back to.
    pub(super) fn recall_older(&mut self) {
        let shown = self.pane.draft.clone();
        let recalled = self.pane.recall.older(&self.prompts(), &shown);
        self.show_recalled(recalled);
    }

    /// Shows the prompt after the one shown, or past the newest the draft as it was.
    pub(super) fn recall_newer(&mut self) {
        let shown = self.pane.draft.clone();
        let recalled = self.pane.recall.newer(&self.prompts(), &shown);
        self.show_recalled(recalled);
    }

    fn show_recalled(&mut self, recalled: Option<String>) {
        if let Some(text) = recalled {
            self.put_draft(&text);
            self.show_recall();
            self.view.focus_composer();
        }
    }

    /// Puts `!` in front of the draft or takes it away, for the `>_` button.
    pub(super) fn toggle_shell(&mut self) {
        let draft = self.pane.draft.clone();
        let toggled = match shell_command(&normalized(&draft)) {
            Some(command) => command.trim_start().to_owned(),
            None => format!("! {}", draft.trim_start()),
        };
        self.put_draft(&toggled);
        self.view.focus_composer();
    }
}

/// Reads the full-width `！` and `／` that input methods type in Japanese or Chinese mode as
/// `!` and `/` at a draft's start.
pub(super) fn normalized(draft: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = draft.strip_prefix('！') {
        format!("!{rest}").into()
    } else if let Some(rest) = draft.strip_prefix('／') {
        format!("/{rest}").into()
    } else {
        draft.into()
    }
}

/// Returns the command a normalized draft runs with `!`, if it is one and not a Markdown image
/// (`![…](…)`), which a pasted text may start with.
pub(super) fn shell_command(draft: &str) -> Option<&str> {
    draft
        .strip_prefix('!')
        .filter(|command| !command.starts_with('['))
}

/// Returns what the command in a normalized draft takes, to hint after it, while the draft is
/// the command and a space alone; empty otherwise.
pub(super) fn argument_hint<'a>(draft: &str, commands: &'a [wire::CommandInfo]) -> &'a str {
    draft
        .strip_prefix('/')
        .and_then(|typed| typed.strip_suffix(' '))
        .filter(|name| !name.contains(char::is_whitespace))
        .and_then(|name| commands.iter().find(|command| command.name == name))
        .map_or("", |command| command.argument_hint.as_str())
}

/// Returns the name a session goes by until Claude Code names it: the prompt's first line
/// with text. A slash command names nothing.
pub(super) fn provisional_title(prompt: &str) -> Option<&str> {
    prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .filter(|line| !normalized(line).starts_with('/'))
}
