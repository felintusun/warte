//! The bars over the composer that ask something of the session (`ui/app.slint`): a session
//! another process runs, watched; a folder not trusted yet; signing in to Claude Code.

use dioxus::prelude::*;
use warte_core::app::{PaneAction, WindowAction};

use crate::web::View;
use crate::web::widgets::{Button, Icon, IconButton, Lucide, take_focus};

/// In place of the composer while a session another process runs is shown: keep watching it or
/// continue here as a copy.
#[component]
pub fn WatchBar() -> Element {
    let view = use_context::<View>();
    let session = view.session.read();
    rsx! {
        div { class: "dock-bar",
            div { class: "dock-bar-heading",
                Icon { icon: Lucide::Eye }
                div { class: "dock-bar-text secondary", "{session.watch_text}" }
            }
            div { class: "dock-bar-actions",
                if session.can_fork {
                    Button {
                        primary: true,
                        icon: Lucide::Copy,
                        onclick: move |_| view.pane(PaneAction::ContinueHere),
                        "Continue here as a copy"
                    }
                }
            }
        }
    }
}

/// Before a session starts in a folder not trusted yet: what the folder would run there.
#[component]
pub fn TrustBar() -> Element {
    let view = use_context::<View>();
    let dialogs = use_context::<super::pages::DialogOpen>();
    let session = view.session.read();
    let runs = !session.trust_runs.is_empty();
    let is_claude = session.program == "Claude Code";
    let is_opencode = session.program == "opencode";
    let is_agy = session.program == "agy";
    rsx! {
        div { class: "dock-bar warned",
            div { class: "dock-bar-heading",
                Icon { icon: Lucide::ShieldExclamationPoint, class: "warning" }
                div { class: "dock-bar-text",
                    if is_claude {
                        "Do you trust the files in {session.project}? Claude Code runs its hooks and settings on start."
                    } else {
                        "Do you trust the files in {session.project}? {session.program} reads its settings on start."
                    }
                }
            }
            // What it would run, as read from its settings and .mcp.json (plain text, as
            // written there); a long list scrolls.
            div { class: "dock-bar-note",
                if runs {
                    "Its settings run or set:"
                } else {
                    "Its settings run nothing and allow nothing more."
                }
            }
            if runs {
                div { class: "dock-bar-runs",
                    for (index, line) in session.trust_runs.iter().enumerate() {
                        div { key: "{index}", "{line}" }
                    }
                }
            }
            // As the terminal's dialog lets one go on without them; asked again at the next start.
            div { class: "dock-bar-note",
                if is_claude {
                    "Without its settings, no MCP servers or claude.ai connectors run either, yours included. Trusting it also trusts it for Claude Code in the terminal."
                } else if is_opencode {
                    "Without its settings, this folder's opencode.json and .opencode/ don't apply."
                } else {
                    "agy has no option to skip this folder's settings; open another folder if you don't trust it."
                }
            }
            div { class: "dock-bar-actions",
                // The dialog of folders, over the question, which stays if none is chosen.
                if is_agy {
                    button {
                        class: "button",
                        onmounted: take_focus,
                        onclick: move |_| dialogs.open_folder(view),
                        "Open another folder"
                    }
                } else {
                    Button { onclick: move |_| dialogs.open_folder(view), "Open another folder" }
                    // The focus comes here as the question shows, never to "Trust this folder": a
                    // stray Enter never trusts an untrusted folder.
                    button {
                        class: "button",
                        onmounted: take_focus,
                        onclick: move |_| view.pane(PaneAction::StartWithoutFolderSettings),
                        "Start without its settings"
                    }
                }
                Button {
                    primary: true,
                    onclick: move |_| view.pane(PaneAction::TrustFolder),
                    "Trust this folder"
                }
            }
        }
    }
}

/// How to sign in: the CLI behind a pipe can't sign in itself, so Warte shows the program's
/// sign-in command to run in a terminal, and trying again restarts the session.
#[component]
pub fn SignInBar() -> Element {
    let view = use_context::<View>();
    let session = view.session.read();
    let command = session.sign_in_command.clone();
    rsx! {
        div { class: "dock-bar warned",
            div { class: "dock-bar-heading",
                Icon { icon: Lucide::LogIn, class: "warning" }
                div { class: "dock-bar-text strong", "Sign in to {session.program}" }
            }
            div { class: "dock-bar-note",
                "{session.sign_in_help}"
            }
            div { class: "dock-bar-command",
                code { "{command}" }
                IconButton {
                    icon: Lucide::Copy,
                    label: "Copy the command".to_owned(),
                    onclick: move |_| view.act(WindowAction::Copy(command.clone())),
                }
            }
            div { class: "dock-bar-actions",
                Button {
                    onclick: move |_| view.pane(PaneAction::DismissSignIn),
                    "Not now"
                }
                Button {
                    primary: true,
                    onclick: move |_| view.pane(PaneAction::TrySignInAgain),
                    "Try again"
                }
            }
        }
    }
}
