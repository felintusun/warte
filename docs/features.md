# Warte Reference

This document covers behavior, configuration files, keyboard shortcuts, and limits that are not
visible in the Warte window.

## Programs and folder trust

Warte runs the Claude Code, agy, opencode, or Cursor CLI (`cursor-agent`) binary already installed
on your machine. Each program runs with your user permissions, sign-in, and settings. Warte does
not add a sandbox around the agent process.

- Set the `CLAUDE_BIN` environment variable if you want Warte to run a specific `claude` binary
  instead of the one on your `PATH`.
- When `claudeInChromeDefaultEnabled` is enabled in Claude Code's settings, Warte passes `--chrome`
  when starting Claude Code.
- Only your user account can read the daemon socket and Warte's state files. Warte only listens on
  the network if you configure remote access (see [docs/remote.md](remote.md)).

Before Warte starts a session in a folder you have not trusted yet, it reads the project's agent
configuration files without following symbolic links and asks you to confirm.

- Trusting a folder for Claude Code also records the folder in `~/.claude.json`, because Claude
  Code only applies project permission rules for folders listed there.
- Claude Code and opencode can start once without loading folder settings. agy and Cursor CLI
  cannot, so you must trust the folder first (including when another session starts them).

## Sessions and background lifetime

Sessions stay active in the background after you switch views or close the window if you have sent
a prompt or shell command, or if the agent is currently running or waiting for your input.

- If you open a session only to read it, the session closes when you leave it.
- A background session with no open window stops automatically after 60 minutes of inactivity, or
  when you shut down the daemon. You can resume the session at any time by opening it again.
- Removing a project from Warte only removes it from the project list. The project folder and all
  session transcripts stay on disk.
- Background tasks and subagents keep running when you stop a turn.
- On Windows, killing a session terminates every process that the agent started. If a session exits
  on its own or stops after 60 minutes of inactivity, background processes that it started keep
  running.

When you open a session that is already running in a terminal or editor, Warte follows its output
in read-only mode without interrupting the running process. **Go to its window** focuses the
terminal window under niri only. **Continue here as a copy** forks the session so two processes do
not write to the same session at the same time.

On Windows, Warte registers `HKCU\Software\Classes\AppUserModelId\io.github.felintusun.warte` so
desktop notifications display under Warte's name. You can delete this registry key at any time.

## Permissions, reviews, and changes

Permission buttons become active 0.7 seconds after a request appears, and each answer applies only
to that specific request. This prevents a stray click or `Enter` keypress from approving a new
request. When a permission card appears, keyboard focus moves to the card (never directly to
**Allow**), unless you are actively typing in the composer.

In a plan or Markdown review, hold `Shift` and click to select a range of sections. Notes on
Markdown files and comments in Changes stay in the tray above the composer and are sent with your
next message, or on their own if your draft is empty. Slash commands such as `/compact` are sent
without attached notes. Your notes stay saved if you close a review, but they are cleared when you
switch to another session.

Changes compares your working folder (or git worktree) before and after each turn for sessions that
Warte runs. It skips files matched by `.gitignore`, `.git`, nested repositories and worktrees,
binary files, and files larger than 1 MiB. Warte stores turn snapshots in
`~/.local/state/warte/changes/` and removes snapshots that have not been viewed for 30 days.

## Messages between sessions

Warte assigns each session a stable name derived from its session ID and folder (for example,
`proud-moth-warte-27`), so other sessions can keep messaging it across restarts.

- In non-Claude sessions, the first message from a new sender waits for your approval (either once
  or for the rest of the session). An unverified sender can only be approved once. A refused
  message is never delivered to the agent.
- Claude Code sessions follow Claude Code's `crossSessionInbound` setting.
- Non-Claude sessions can ask to start another session in the same repository. A session started
  this way cannot start further sessions through Warte's tool. Note that this only restricts
  Warte's built-in tool, not shell commands that the agent has permission to run.

## Shell commands, images, and usage limits

Messages starting with `!` run a shell command in Claude Code and agy sessions. In opencode and
Cursor CLI sessions, a leading `!` is sent as ordinary text.

- Only one `!` command runs at a time, and stopping a turn also stops a running `!` command.
- Claude Code runs `!` commands itself. For agy, Warte runs the command locally and attaches the
  command and up to 16 KiB of output to your next prompt.

When you paste an image with `Ctrl+V`, Warte strips its metadata and scales it to at most 2,576 px
on the long edge and 4,784 visual tokens. Animated images send only their first frame. On Linux and
Windows, Warte decodes images in a separate helper process that has no network access and cannot
read your files. On Windows, the window itself reads a pasted image only if the program that you
copied it from offers a bitmap and no PNG.

The Windows helper runs in an AppContainer. Windows keeps the container's profile, which is named
`Warte.ImageDecoder`, after the first image is decoded. You can delete the profile at any time, and
Warte creates it again when it needs it.

When a turn stops because you hit a usage limit, the daemon retries automatically 30 seconds after
the limit resets, or within 60 seconds after the computer wakes from sleep. Sessions waiting for a
limit reset do not time out for inactivity. Press `Esc`, click **Stop**, or send a new prompt to
cancel the wait.

## Signing in

Interactive `/login` prompts cannot run behind a pipe. When sign-in is needed, the sign-in bar
shows the command to run in a terminal. Click **Try again** after signing in to restart the
session and resend the failed prompt.

If you store an Anthropic API key in Settings, Warte saves it in your desktop keyring. Only the
daemon reads the key back, and it passes the key only to sessions that you explicitly start with
the API key.

## Side-by-side panes

Side-by-side panes are turned off by default under niri, Sway, Hyprland, and i3, where you can use
**Pop out** to let your window manager arrange windows. Hold `Shift` while scrolling the mouse
wheel to scroll the pane strip horizontally, and drag the divider between two panes to resize the
left pane.

## Keyboard shortcuts

`Tab` and `Shift+Tab` move focus within the current area of the window. `F6` and `Shift+F6` move
between areas. Inside Changes and Markdown review, press `?` to view the review shortcuts.

| Shortcut | Action |
| --- | --- |
| `F6` / `Shift+F6` | Move to the next or previous area |
| `Ctrl+K` | Open the session switcher, or focus the filter on the start and project pages |
| `Alt+N` | Open sessions that are waiting for your input |
| `Alt+C` | Open or close Changes |
| `Alt+Left` / `Alt+Up` | Go back to the project page, then to the start page |
| `Ctrl+N` | Start a new session, or add a new project on the start page |
| `Ctrl+O` | Open a folder on the start page |
| `Ctrl+,` | Open Settings |
| `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | Zoom in, zoom out, and reset zoom |
| `Menu` / `Shift+F10` | Open the context menu for a session row |
| `Esc` | Interrupt the current turn when the composer is empty |
| `Ctrl+Alt+Left` / `Right` | Focus the pane to the left or right |
| `Ctrl+Alt+Home` / `End` | Focus the first or last pane |
| `Ctrl+Alt+Shift+Left` / `Right` | Move the focused pane left or right along the strip |
| `Ctrl+Alt+R` | Cycle the focused pane width |
| `Ctrl+Alt+F` | Maximize the focused pane, or restore its width |
| `Ctrl+Alt+W` | Close the focused pane (the session keeps running in the background) |

In the composer, press `Up` and `Down` to walk through previous prompts while preserving your
current draft. Press `Right` or `Tab` to insert the highlighted slash command. Double-click the top
edge of the composer to reset its height.

## Configuration files and hidden settings

| File | Purpose |
| --- | --- |
| `~/.config/warte/config.toml` | User settings. Manual edits apply immediately to open windows, and Warte preserves your comments. |
| `~/.local/state/warte/state.json` | Local window state (open panes, recent folders, UI state). |
| `~/.local/state/warte/changes/` | Turn diff snapshots (removed after 30 days unused). |

Window appearance and UI behavior are stored on the machine running the window. Daemon settings
stay on the machine running the daemon.

The following `config.toml` options are not exposed in the Settings dialog:

```toml
# Launch a custom editor (Warte passes the folder path as the single argument):
editor = { other = "C:/Program Files/Notepad++/notepad++.exe" }

# Prevent Warte from downloading built-in speech models from Hugging Face:
allow_model_downloads = false

# Override the theme when connected to a specific paired remote wartend:
[servers.desktop]
look = "nord"
```

## Program-specific behavior

Warte does not copy any program's sessions or transcripts. It reads them from the program's own
storage or requests them through the program's protocol.

- **Permission modes:** agy, opencode, and Cursor CLI use their own permission modes, so they
  reject `--permission-mode`. If you switch modes while a turn is running, the new mode takes
  effect on the next turn. Their permission prompts do not support free-text replies.
- **agy:** Follow-up prompts and incoming peer messages are steered directly into a running turn.
  Warte reads agy subagents and swarm activity from `~/.gemini/antigravity-cli/brain/` as tool
  calls and turns complete.
- **Cursor CLI:** Interactive questions (`cursor/ask_question`) and plans (`cursor/create_plan`)
  are not displayed yet. Settings shows Cursor's default model as read-only.

## Speech

Speech input and output stay disabled until you turn them on in Settings. Dictated text is inserted
into your draft and is never sent automatically.

On Linux, `warte-speech` runs Kokoro-82M and Whisper without network access. Model files downloaded
from Hugging Face are verified against pinned SHA-256 checksums.
