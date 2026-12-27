//! Local `!` inline shell execution state for an ACP session.

use crate::agent::Event;
use crate::external::wire::{UserContent, UserLine};

use super::{Adapter, Effect, ShellId};

impl Adapter {
    /// Starts a user-typed `!` shell command in the session's working folder.
    pub(super) fn run_shell(&mut self, command: String) -> Vec<Effect> {
        let row = |text: String| {
            Effect::ToWindow(Event::User(UserLine::replayed(UserContent::Text(text))))
        };
        if self.shell_running.is_some() {
            return vec![
                row(format!("<bash-input>{}</bash-input>", escaped(&command))),
                row(
                    "<bash-stdout></bash-stdout><bash-stderr>A shell command is still running.\
                     </bash-stderr><bash-exit-code>1</bash-exit-code>"
                        .to_owned(),
                ),
            ];
        }
        self.next_local += 1;
        let id = ShellId(self.next_local);
        self.shell_running = Some(id);
        vec![
            row(format!("<bash-input>{}</bash-input>", escaped(&command))),
            Effect::RunShell { id, command },
        ]
    }

    /// Reports the finished output of a `!` shell command started by [`Self::run_shell`].
    pub(in crate::acp) fn shell_done(
        &mut self,
        id: ShellId,
        stdout: &str,
        stderr: &str,
        exit_code: i32,
    ) -> Vec<Effect> {
        if self.shell_running != Some(id) {
            return Vec::new();
        }
        self.shell_running = None;
        vec![Effect::ToWindow(Event::User(UserLine::replayed(
            UserContent::Text(format!(
                "<bash-stdout>{}</bash-stdout><bash-stderr>{}</bash-stderr><bash-exit-code>{exit_code}</bash-exit-code>",
                escaped(stdout),
                escaped(stderr),
            )),
        )))]
    }

    /// Cancels an active `!` shell command on user interrupt and emits the interrupted output row.
    pub(super) fn interrupt_shell(&mut self) -> Vec<Effect> {
        if self.shell_running.take().is_none() {
            return Vec::new();
        }
        vec![
            Effect::CancelShell,
            Effect::ToWindow(Event::User(UserLine::replayed(UserContent::Text(
                "<bash-stdout></bash-stdout><bash-stderr>[interrupted]</bash-stderr>\
                 <bash-exit-code>130</bash-exit-code>"
                    .to_owned(),
            )))),
        ]
    }

    /// Shows a `!` command as not run when the session failed to open.
    pub(super) fn shell_failed(&self, command: &str) -> Vec<Effect> {
        let agent = self.agent;
        let row = |text: String| {
            Effect::ToWindow(Event::User(UserLine::replayed(UserContent::Text(text))))
        };
        vec![
            row(format!("<bash-input>{}</bash-input>", escaped(command))),
            row(format!(
                "<bash-stdout></bash-stdout><bash-stderr>Not run: {agent} isn't running.</bash-stderr>\
                 <bash-exit-code>1</bash-exit-code>"
            )),
        ]
    }

    /// Shows a `!` command as not run, in the rows shown for one: the agent has no shell
    /// beside the conversation.
    pub(super) fn shell_refused(&self, command: &str) -> Vec<Effect> {
        let agent = self.agent;
        let row = |text: String| {
            Effect::ToWindow(Event::User(UserLine::replayed(UserContent::Text(text))))
        };
        vec![
            row(format!("<bash-input>{}</bash-input>", escaped(command))),
            row(format!(
                "<bash-stdout></bash-stdout><bash-stderr>Not run: {agent} sessions don't run ! \
                 commands. Ask {agent} to run it, or run it in a terminal.</bash-stderr>\
                 <bash-exit-code>1</bash-exit-code>"
            )),
        ]
    }
}

/// Escapes `&`, `<` and `>` as Claude Code does in its `<bash-…>` rows.
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
