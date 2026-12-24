# Features

What Warte does that the window doesn't tell you itself: what it promises, where it keeps things,
its keys and its limits.

## The programs it runs

A session runs Claude Code, agy (Google's Antigravity CLI), opencode or Cursor's CLI
(`cursor-agent`), with your rights, sign-in and settings, as in a terminal. Warte adds no sandbox of
its own. It offers the programs its daemon finds on your PATH, and Claude Code also where
`CLAUDE_BIN` names it. [agy, opencode and Cursor's CLI](#agy-opencode-and-cursors-cli) says how the
others differ from Claude Code.

Claude Code doesn't follow `claudeInChromeDefaultEnabled` in the mode Warte runs it in, so Warte
passes `--chrome` when you have it on.

Only you can read the daemon's socket and Warte's state files. It listens on the network only if you
ask it to ([remote.md](remote.md)).

## Trust before anything runs

![A cloned folder's hook, environment and MCP server, listed before anything runs](screenshots/trust.webp)

A folder's hooks, MCP servers and instructions take effect the moment a session starts there. The
window asks first, for any folder that neither you in a terminal nor this window has trusted. It
reads `.claude/settings.json`, `.claude/settings.local.json`, `.mcp.json`, `opencode.json`,
`opencode.jsonc`, `.opencode/`, `.gemini/` and `AGENTS.md`, without following links, and lists:

- hooks, and the command, URL, MCP tool or model each one uses;
- MCP servers, with their command lines;
- helpers, plugins and plugin marketplaces;
- environment variables, by name;
- permission rules that skip asking, other folders the session may work in, and the permission mode
  it starts in;
- every other setting, by name.

It says when a file can't be read and how many entries a long list leaves out. It doesn't list what
Cursor's CLI reads from `.cursor/` yet, so look there yourself before you trust a folder for it.

Trusting a folder for Claude Code also records it in `~/.claude.json`, since Claude Code applies a
folder's permission rules only there. Claude Code and opencode can start once without the folder's
settings. agy and Cursor's CLI can't, so their folder must be trusted first, also when another
session starts them.

## The conversation

Your last message stays at the top while it is out of view; click it to go back to it. Two or more
tool calls in a row fold into one line, but never one that waits for your permission.

## Permissions and questions

![An edit waiting for permission, its diff shown in full](screenshots/edit-permission.webp)

![Claude's questions as choices, with a code preview beside the selected one](screenshots/questions.webp)

The answers are Claude Code's own, with the rules it suggests, such as "Yes, and don't ask again for
npm test commands in ~/code/app". The card shows exactly the input you approve. The buttons respond
0.7 seconds after a request appears, and an answer counts only for the request it was given for, so
a stray click can't approve something else.

## Plans and Markdown files

![A plan under review, with comments on two of its steps](screenshots/plan-review.webp)

You can comment on any part of a plan, or of a Markdown file a tool wrote: suggest a new wording, ask
not to change it, or ask to remove it. Select text, or Shift+click a second part, for a range. When
the next revision comes, the view says if a part you asked not to change did.

**Keep planning** sends Claude your comments, each with the part it is about. **Approve** puts them
into the plan as notes, and Claude receives an "Approved Plan (edited by user)".

Notes on Markdown files and comments on [changes](#changes) wait above the composer and go with your
next message, or alone when you send nothing else. A command such as `/compact` goes without them.
Closing a view keeps them. Switching to another session drops them.

## Changes

![The changes view showing what the last turn edited, with per-line diffs and review marks](screenshots/changes.webp)

The daemon looks at the session's folder, or its worktree, before and after each turn, so it shows
what a turn changed, whoever changed it:

- "Claude's edit": one of Claude's edit tools named the file in that turn.
- "by a command": it changed in a turn without them, as a formatter would change it.
- "between turns": it changed outside any turn.

"Since you looked" starts when you last closed the view. A reviewed mark stays until the file changes
again.

Left out are files `.gitignore` names, `.git`, repositories and worktrees inside the folder, binary
files and files over 1 MiB; the view says how many. Only sessions Warte runs are looked at. The
snapshots are in `~/.local/state/warte/changes/`, and go when nobody looked at the session for 30
days.

## Start page

![The start page with a pinned project, recent projects and a session waiting for you](screenshots/start.webp)

`warten` without a folder opens the start page. A session is **Open** from the first prompt or `!`
command you send in it until you close it with its **×**, also while its process rests. Closing it
ends the process if Warte runs it and no window shows it.

Removing a project from Warte keeps its folder and transcripts. It comes back when you open the
folder again.

## Sessions

A hand marks a session that needs you, a dot one that is working, a ring an idle one.

**Delete session…** (agy and opencode) uses the program's own way to delete it. **Clean up** starts a
session that looks through the project's older sessions, proposes what to archive, compact or remove,
and does it with the program's own commands after you approve.

**Rename**, or `/rename NAME`, is kept in the session's transcript by Claude Code, so its `/resume`
and other sessions know the name too.

### How long a session runs

A session you sent a prompt or a `!` command keeps running when you switch away or close the window,
and so does one that is working or waiting for you. Opened again, it shows what it asked meanwhile. A
session you only read ends when you leave it. One that no window shows ends after an hour without
activity, or when you shut down the daemon, and continues when you open it.

### Sessions running elsewhere

A desktop notification comes when any session on the machine starts waiting for you. On Windows,
Warte registers its name for this under
`HKCU\Software\Classes\AppUserModelId\io.github.felintusun.warte`, which you can delete.

Opening a session that runs elsewhere, such as in a terminal, follows it without touching it. **Go to
its window** focuses its terminal (niri only). **Continue here as a copy** forks it, since two
programs shouldn't drive one session.

### Side by side

Sessions open as panes in a strip that scrolls sideways. This is on by default, except under niri,
Sway, Hyprland and i3, where **Pop out** gives each session a window for the window manager to
arrange. Settings → Sessions changes it, and how many panes may be open (2 to 16, 10 by default).

| Keys | What they do |
| --- | --- |
| Ctrl+Alt+Left / Right | Focus the pane to the left or right |
| Ctrl+Alt+Home / End | Focus the first or last pane |
| Ctrl+Alt+Shift+Left / Right | Move the focused pane along the strip |
| Ctrl+Alt+R | Cycle the focused pane's width (a third, a half, two thirds) |
| Ctrl+Alt+F | Give the focused pane the whole window width, and back |
| Ctrl+Alt+W | Close the focused pane (the session keeps running) |

Shift with the mouse wheel scrolls the strip, and dragging the gap between two panes sets the left
one's width. Panes far out of view leave memory until you scroll back; one that waits for you shows
as a marker at the edge. Open panes come back when you start Warte again.

### Open in your editor

**Open in** opens the session's folder, or its worktree, in VS Code, Cursor, Zed, Sublime Text,
IntelliJ IDEA or RustRover, whichever is on your PATH. You choose one in Settings → Sessions, or name
another program, which gets the folder as its one argument, in `config.toml`:

```toml
editor = { other = "C:/Program Files/Notepad++/notepad++.exe" }
```

A window in a browser doesn't offer it.

### Messages between sessions

Other sessions message a session by its name. Claude Code makes that name from the process ID, so it
changes with each restart. Warte makes it from the session's ID and folder instead, such as
`proud-moth-warte-27`, so it stays.

In a session of another program than Claude Code, a new sender's first message waits until you let it
in, once or for the rest of the session. A message you turn down never reaches the agent. A sender
that matches no session record is marked unverified and can only be let in once. Settings → Sessions
can let all messages in.

A Claude Code session follows Claude Code's `crossSessionInbound` setting. By default that holds a
message between a session that bypasses permissions and one that asks. Warte can't let a held message
in, so the conversation says that it is held and when it expires.

A session of another program than Claude Code can ask you to let it start a session of any installed
program in the same repository. The two can message each other at once, and the new one can't start further sessions.
These limits are the tool's: a session that may run commands can start sessions in other ways.

## What runs beside the turn

A chip counts the subagents and background commands. Click it to follow or stop them. They keep
running when you stop the turn.

## Side questions (`/btw`)

![A side question answered in a panel beside the conversation](screenshots/side-question.webp)

`/btw …` asks Claude with the conversation's context, without adding to the conversation or running
tools. You can put the answer into your draft or branch it into a session of its own.

## Shell commands (`!`)

In a Claude Code session, a message that starts with `!` runs as a shell command. Claude Code runs it,
and the command and its output go to Claude with your next prompt. One runs at a time. Stopping it
stops Claude's turn too. In other programs' sessions `!` is ordinary text.

## Images

Ctrl+V attaches the clipboard's PNG, JPEG, GIF or WebP. Warte removes its metadata and scales it to
what the models take: 2,576 px on the long edge, at most 4,784 visual tokens. An animation is sent as
its first frame.

On Linux the window never decodes an image itself. A separate process does, which first gives up
files, sockets, other processes and running new code, and has limited memory and time, so a crafted
image can take over only that process. On Windows that process isn't locked down yet, and the window
reads a pasted image's pixels itself.

## The composer

Up on the first line goes to the start of what you wrote, and Up again to the session's earlier
prompts. Down comes back. Your draft is kept, also after you send an earlier prompt.

→ or Tab puts a listed slash command into your draft, and Enter runs it. `/model` and `/effort` open
their menus; `/effort high` sets the level at once.

Drag the top edge to set the height; a double click fits it to the text again.

## Usage limits

When a turn stops at a usage limit, the daemon continues it 30 seconds after the limit resets, with
Claude Code's own prompt, also with the window closed or, within a minute of waking, after the
computer slept. A session that waits for this doesn't end for being idle. Esc, Stop or a prompt of
your own cancels the wait.

## Signing in

Claude Code's `/login` doesn't work in the mode Warte runs it in. Run `claude auth login` in a
terminal, then press "Try again", which restarts Claude Code and sends the failed message again. agy
renews its sign-in by itself, so try again first; if that keeps failing, run `agy` in a terminal.

**An Anthropic API key** you store in Settings → Account is kept in your desktop's keyring. "Claude
Code with the API key…" in the New session menu starts a session billed to it by the token; your
other sessions keep your own sign-in. Only the daemon reads the key back, and it gives it to that one
Claude Code process. While a key is stored, Warte asks which of the two to use when you continue a
Claude Code session.

## The keyboard

Tab stays within an area (the top bar, the page, the conversation, the composer with Claude's
question, the side panel), and F6 moves to the next.

| Keys | What they do |
| --- | --- |
| F6 / Shift+F6 | Go to the next or previous area |
| Ctrl+K | Switch to any session; on the start and project pages, filter |
| Alt+N | Answer other sessions that need you, without leaving this one |
| Alt+Left or Alt+Up | Go back to the project page, then the start page |
| Ctrl+N | New session; on the start page, new project |
| Ctrl+O | Open a folder, on the start page |
| Ctrl+, | Settings |
| Ctrl+= / Ctrl+- / Ctrl+0 | Zoom in, out, and back |
| Menu or Shift+F10 | Open a session row's menu |
| Esc | Interrupt the turn, with nothing written |

When a session asks for permission, focus goes to the card but never onto Allow, so a stray Enter
approves nothing. It stays in the composer if you are writing.

In Changes and in a Markdown file, ? lists the keys. You can turn the single-letter ones off in
Settings → Sessions.

## Settings

Settings are in `~/.config/warte/config.toml`, which you can edit; a change reaches every open window
at once. Warte changes only the key you changed, keeps your comments, and removes a key set back to
its default. What it keeps for itself is in `~/.local/state/warte/state.json`.

How the window looks and behaves is kept on the machine the window runs on, or in the browser for the
page, also when it reaches another machine's daemon. The daemon keeps the rest. The colours you
choose in a window on another machine are for that machine, so you see where you are:

```toml
[servers.desktop]
look = "nord"
```

**Programs** changes each program's own default model and mode in the program's own settings file, so
terminal sessions use them too.

**Input** has the language of text in Han characters alone, which Chinese, Japanese and Korean draw
differently. Text with kana is set as Japanese and text with Hangul as Korean.

**Daemon** shuts the daemon down, which ends every session in every window. A newly installed Warte
takes over only after that.

**Doctor** shows where Warte finds each program, editor and its own files.

## agy, opencode and Cursor's CLI

`warten --backend agy DIR`, `--backend opencode` or `--backend cursor` starts that program. A tool
card shows a call as the program describes it, and a request has the program's own choices, without
the field to say what to do instead, as its protocol has no room for one. Warte shows a session's
history from the program's own records, or as the program replays it, and keeps no copy.

| | Claude Code | agy | opencode | Cursor's CLI |
| --- | --- | --- | --- | --- |
| Shell commands (`!`) | yes | no | no | no |
| Side questions (`/btw`) | yes | no | no | no |
| Comments on plans | yes | no | no | no |
| Copying a session | yes | yes | yes | no |
| Usage limits | yes | yes | no | no |

agy takes a mode you switch to with your next prompt. `--permission-mode` takes Claude Code's modes,
so agy refuses it. Its subagents and swarm show among the background tasks, from
`~/.gemini/antigravity-cli/brain/`, and are updated as its tool calls and turns end. agy shares its
quotas among groups of models; the chip shows your model's group.

Cursor's CLI uses the sign-in of `cursor-agent login`. Warte doesn't show its questions and plans yet
(`cursor/ask_question`, `cursor/create_plan`). Settings shows its default model without changing it.
It can't delete a chat, so **Clean up** lists them and removes them after you approve.

On Windows, killing a session ends every process its program started. One that ends by itself, or
after an idle hour, leaves what it started on purpose, such as a dev server.

## Look

![The same conversation in light Gruvbox](screenshots/light.webp)

The window uses Gruvbox, dark or light as your desktop asks; the palette button has other looks. Text
is Fira Sans and Fira Code where they are installed, in the size your desktop sets.

## Speech

Speech input and output are off until you turn them on in Settings → Speech. What you dictate goes
into your draft and is never sent on its own.

On Linux, `warte-speech` runs Kokoro-82M (text to speech) and Whisper (speech to text) on your
machine, in a sandbox without network that can only read the models. You download the models
yourself, in Settings or with `warte-speech download`; they come from `huggingface.co` and are checked
by SHA-256. `allow_model_downloads = false` in `config.toml` forbids downloads.

You can use a tool of your own instead: `spd-say`, `espeak-ng`, `say`, Windows Speech, whisper.cpp or
any command.

**Agent replies in this language** asks the model to answer in your speech output language, and to
keep code, paths and command output as they are.
