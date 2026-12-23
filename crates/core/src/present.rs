//! What the window shows, apart from how it is drawn, handed to a [`Frontend`] that draws it.

use std::collections::HashSet;

use crate::chat::ImageKey;
use crate::decode::Pixels;
use crate::ids::PaneId;
use crate::strip::{SlotGeometry, StripGeometry};

pub mod model;
mod presenter;

pub(crate) use presenter::clock;
pub use presenter::{
    OverviewView, Presenter, pending_approval_for_acp, pending_approval_for_control, short_count,
    short_duration,
};

/// Text the window sets: plain, or with inline Markdown (emphasis, code, links) for the frontend
/// to style.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Styled {
    #[default]
    Empty,
    Plain(String),
    Markdown(String),
}

impl Styled {
    pub fn plain(text: &str) -> Self {
        Self::Plain(text.to_owned())
    }

    /// Makes inline Markdown of `text`, its bare web addresses made links.
    pub fn markdown(text: &str) -> Self {
        Self::Markdown(crate::markdown::linked(text))
    }
}

/// An image the window shows: pixels at hand, such as a thumbnail or QR code.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Image {
    #[default]
    None,
    Pixels(Pixels),
}

/// The window's look and dark/light appearance mode, as the settings keep them.
pub use crate::settings::{Appearance, Look};

/// A change to the transcript's rows. They change one by one as the conversation goes, so they
/// aren't part of a global's state.
#[derive(Debug, Clone, PartialEq)]
pub enum EntriesChange {
    /// Replaces every row, as for another session.
    Reset(Vec<model::Entry>),
    Push(model::Entry),
    /// Replaces row `index`; a frontend keeps what of it stays, such as its blocks' selection.
    Set(usize, model::Entry),
}

/// Which built-in local speech model weights to download or remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechModel {
    Kokoro,
    Whisper,
}

/// What the window does on its own desktop, which is yours; wartend may run where nobody sits.
/// A failure comes back as `Event::SeatFailed`, except a notification's: a desktop without a
/// notification service would show an error for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seat {
    /// Opens a web page or mail in the desktop's browser; anything else is refused (see
    /// `desktop::is_web_link`).
    OpenUrl(String),
    /// Shows a notification. Its texts come from other sessions' records: show them as text.
    Notify { summary: String, body: String },
    /// Reads the clipboard's image; answered by `Event::Pasted`.
    PasteImage,
    /// Asks the desktop's folder picker for a folder; answered by `Event::Picked`.
    PickFolder(crate::ipc::ActId),
    /// Brings forward the window of the program that runs process `pid`.
    FocusWindowOf { pid: u32 },
    /// Opens a session's folder in the desktop's file manager.
    OpenFolder(std::path::PathBuf),
    /// Starts `editor` on a folder or a file: a session's folder, `config.toml`.
    OpenInEditor {
        editor: crate::editor::Editor,
        path: std::path::PathBuf,
    },
    /// Reads `text` aloud through `engine`; answered by `Event::SpeechEnded(id)`.
    Speak {
        id: crate::ids::SpeechId,
        text: String,
        engine: crate::tts::TtsEngine,
        language: crate::tts::SpeechLanguage,
        voice: Option<String>,
        custom_command: Option<String>,
    },
    /// Stops any utterance currently being read aloud.
    StopSpeaking,
    /// Starts recording microphone audio for speech-to-text dictation.
    StartDictation {
        id: crate::ids::DictationId,
        engine: crate::stt::SttEngine,
        language: crate::tts::SpeechLanguage,
        prompt: Option<String>,
        custom_command: Option<String>,
    },
    /// Stops recording and transcribes the recorded audio; answered by `Event::DictationFinished`.
    StopDictation { id: crate::ids::DictationId },
    /// Cancels an active recording without transcribing.
    CancelDictation,
    /// Downloads built-in speech model weights via `warte-speech download`; answered by
    /// `Event::SpeechModelChanged`.
    DownloadSpeechModel(SpeechModel),
    /// Removes built-in speech model weights via `warte-speech remove`; answered by
    /// `Event::SpeechModelChanged`.
    RemoveSpeechModel(SpeechModel),
    /// Keeps a change to one of the window's keys in the `config.toml` of the machine the
    /// window runs on; `Event::SettingsNotKept` tells if it couldn't be kept.
    KeepSetting(crate::settings::Change),
    /// Loads paired wartends from this machine's `pairings.json`; answered by
    /// `Event::MachinesLoaded`.
    LoadMachines,
    /// Renames a paired wartend in `pairings.json`; answered by `Event::MachinesLoaded` or
    /// `Event::MachineNote`.
    RenameMachine { from: String, to: String },
    /// Forgets a paired wartend in `pairings.json`; answered by `Event::MachinesLoaded`.
    ForgetMachine(String),
    /// Scans OS-paired Bluetooth machines advertising wartend's RFCOMM service; answered by
    /// `Event::BluetoothScanned`.
    ScanBluetooth,
    /// Opens Windows' Bluetooth settings (`ms-settings:bluetooth`).
    OpenBluetoothSettings,
    /// Pairs with another wartend by pasted address or endpoint + short code, saves it to
    /// `pairings.json`, and answers with `Event::MachinePaired`.
    PairMachine {
        target: String,
        code: String,
        name: String,
    },
    /// Builds the full join URLs for an active invitation using this machine's listening address,
    /// Bluetooth adapter address, and certificate fingerprint; answered by
    /// `Event::InviteResolved`.
    ResolveInvite {
        served: crate::ipc::Serving,
        invited: crate::ipc::Invited,
    },
}

/// One slot projected for display: pure geometry plus whether its pane is parked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PresentedSlot {
    pub slot: SlotGeometry,
    pub parked: bool,
}

/// The strip projected for a [`Frontend`]: pure spatial geometry enriched with parked flags and
/// off-screen waiting attention markers.
#[derive(Debug, Clone, PartialEq)]
pub struct PresentedStrip {
    pub slots: Vec<PresentedSlot>,
    pub scroll_x: f32,
    pub total_width_px: f32,
    pub viewport_width_px: f32,
    pub waiting_left: Vec<PaneId>,
    pub waiting_right: Vec<PaneId>,
}

impl PresentedStrip {
    /// Projects pure [`StripGeometry`] with each pane's waiting and parked state.
    pub fn from_geometry(
        geometry: &StripGeometry,
        is_waiting: impl Fn(PaneId) -> bool,
        is_parked: impl Fn(PaneId) -> bool,
    ) -> Self {
        Self {
            slots: geometry
                .slots
                .iter()
                .copied()
                .map(|slot| PresentedSlot {
                    parked: is_parked(slot.id),
                    slot,
                })
                .collect(),
            scroll_x: geometry.scroll_x,
            total_width_px: geometry.total_width_px,
            viewport_width_px: geometry.viewport_width_px,
            waiting_left: geometry
                .offscreen_left
                .iter()
                .copied()
                .filter(|&id| is_waiting(id))
                .collect(),
            waiting_right: geometry
                .offscreen_right
                .iter()
                .copied()
                .filter(|&id| is_waiting(id))
                .collect(),
        }
    }
}

/// A command targeted at one open session pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneCommand {
    SetDraft(String),
    FocusComposer,
    FocusSide,
    ScrollToEnd,
    /// Shows a loaded transcript at its end, once the list has measured its way there.
    OpenAtEnd,
    /// Opens the list of what runs.
    ShowTasks,
    /// Sets the model the menu has chosen.
    ModelIndex(i32),
    /// Sets the mode the menu has chosen.
    ModeIndex(i32),
    /// Sets the effort the menu has chosen.
    EffortIndex(i32),
    /// Opens one of the composer's menus, as `/model` or `/effort` asks.
    OpenMenu(Menu),
    /// Asks for the session's new name, as a bare `/rename` does.
    AskRename,
    /// Sets whether the plan shown is being reviewed.
    Reviewing(bool),
}

/// What the window is told to do rather than show: state the app sets now and then (the
/// draft, a menu's choice), focus, and moving about.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Copy(String),
    /// A command for one open session pane.
    Pane(PaneId, PaneCommand),
    /// Clears the transcript's text selection, on moving elsewhere.
    ClearSelection,
    /// Closes the folder list, as the folder typed in it opened.
    ProjectsOpened,
    /// Closes the New project dialog, as the folder was made.
    NewProjectCreated,
    /// Focuses the start page or the project page shown.
    FocusPage,
    /// Opens or closes the session switcher inside a session.
    ToggleSwitcher,
    /// Opens the New project dialog from the start page.
    OpenNewProject,
    /// Asks to close the oldest pane when opening another hits the limit; `None` dismisses the
    /// confirmation dialog.
    CloseOldestPrompt(Option<(String, usize)>),
    /// Asks for your attention for the window, as its session waits on you: the desktop
    /// marks it (Windows flashes its taskbar button) until you come to it, and does nothing
    /// while you are in it.
    RequestAttention,
    /// Sets the composer's height in logical pixels; `None` fits it to its text.
    ComposerHeight(Option<u16>),
    /// Sets the base text size in logical pixels, which everything else is sized from.
    TextSize(f32),
    Look(Look),
    Appearance(Appearance),
    /// Colours the code shown again, after the look or the desktop's dark or light changed.
    /// Only a window that colours code acts on it.
    RecolourCode,
    /// Draws the code the window's own thread coloured (`Event::CodeColoured`). A window that
    /// doesn't colour code is never told.
    DrawColouredCode,
    Quit,
    /// Tells which session the window shows; `None` for a new one not started yet. A frontend
    /// that its system ends and starts again, such as an app, opens it again.
    SessionShown(Option<crate::ids::SessionId>),
    /// Opens a window of its own for `session`, in `folder`, which this window let go of. A
    /// frontend of one window alone opens none.
    PopOut {
        folder: std::path::PathBuf,
        session: crate::ids::SessionId,
    },
    /// Switches this window in-place to this machine's local wartend.
    SwitchLocal,
    /// Switches this window in-place to the paired wartend named here.
    SwitchServer(String),
}

/// A menu beside the composer that a slash command opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    Model,
    Effort,
}

/// Draws the window. It is told the state of each part as it changes, with what it was told
/// before, and what to do.
pub trait Frontend {
    fn nav(&mut self, old: Option<&model::Nav>, nav: &model::Nav);
    fn sessions(&mut self, old: Option<&model::Sessions>, sessions: &model::Sessions);
    fn preferences(&mut self, old: Option<&model::Preferences>, preferences: &model::Preferences);
    fn usage(&mut self, old: Option<&model::Usage>, usage: &model::Usage);
    fn machines(&mut self, old: Option<&model::Machines>, machines: &model::Machines);
    /// Brings the strip of panes in line with `strip`. A single-pane frontend (such as the
    /// web/Android page) keeps showing only the focused pane.
    fn strip(&mut self, _strip: &PresentedStrip) {}
    fn session(&mut self, pane: PaneId, old: Option<&model::Session>, session: &model::Session);
    fn composer(&mut self, pane: PaneId, old: Option<&model::Composer>, composer: &model::Composer);
    fn entries(&mut self, pane: PaneId, change: EntriesChange);
    fn prompt(&mut self, pane: PaneId, old: Option<&model::Prompt>, prompt: &model::Prompt);
    fn peek(&mut self, pane: PaneId, old: Option<&model::Peek>, peek: &model::Peek);
    fn changes(&mut self, pane: PaneId, old: Option<&model::Changes>, changes: &model::Changes);
    fn side(&mut self, pane: PaneId, old: Option<&model::Side>, side: &model::Side);
    /// Shows the newest prompt, pinned above the conversation.
    fn transcript(
        &mut self,
        pane: PaneId,
        old: Option<&model::Transcript>,
        transcript: &model::Transcript,
    );
    fn markdown_preview(
        &mut self,
        pane: PaneId,
        old: Option<&model::MarkdownPreview>,
        preview: &model::MarkdownPreview,
    );
    /// Shows image `key`'s pixels, or why it can't be shown.
    fn show_image(&mut self, key: ImageKey, shown: Result<&Pixels, String>);
    /// Upgrades the open lightbox to `pixels` if it is still showing `key`.
    fn enlarge_image(&mut self, _key: ImageKey, _pixels: &Pixels) {}
    /// Lets go of every image but those in `shown`, after the conversation was replaced.
    fn keep_images(&mut self, shown: &HashSet<ImageKey>);
    fn command(&mut self, command: Command);
    /// Does something on the desktop the frontend is on (see [`Seat`]).
    fn seat(&mut self, _seat: Seat) {}
}
