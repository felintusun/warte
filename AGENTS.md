# Working on Warte

Every coding agent here reads this file. Decisions about Warte go in the repository, not in one
agent's memory, where the others can't see them: in a check if one can hold it, else in `docs/`, and
here only if an agent would go wrong without it. Delete a line here once a check covers it or it is
no longer true.

## Checks

- While you work: `just feedback <package> [test filter]` for the crate you changed (`warte-core`,
  `warte-host`, `warten`, `warte-server` or `warte-speech`), and its dependents after touching
  `warte-core`.
- Before you hand in: `just lint` and `just test`, and `just lint-wasm` after a change to
  `warte-core`, `warten` or `warte-server`. A bare `cargo test` skips the server and speech, and can
  fail the image decoder's tests for what your shell left open.
- When a rule fails, fix the code. Don't add `#[allow]` or `ast-grep-ignore`, and don't change a rule
  or its exceptions.
- Look at a change to the window in the running app. `just try` starts one apart from the user's
  daemon and settings.
- Check what tests here miss: the `#[cfg]` branches of the other platforms, and caches, background
  work and overlays that must end or reset when the session or server changes.

## Code

- State has one owner, reached by message: no `Box`, `Arc`, locks or cells. A state is an enum, not
  `bool`s and `Option`s that can combine into nonsense.
- A failure is never turned into a default. A wrapped error is a typed `#[source]`, not a string.
- A change to a type in `crates/core/src/ipc.rs`, or to one it carries from elsewhere (`Settings`,
  `Change`), bumps `PROTOCOL`. Nothing checks this.
- The window is drawn twice, in Slint (`ui/`) and, for the web page and Android, in Dioxus
  (`crates/server/src/web`). A change to one usually belongs in the other.
- Code that isn't about one program (`Backend` lists them) isn't named for one. What differs is a
  `Backend` match or the program's own module.
- A program behaves as it does without Warte, and reaches the window in its own protocol, never
  translated into another program's.
- Don't copy a program's sessions, transcripts or settings. Read them where the program keeps them,
  or ask through its protocol.
- Read "How it is kept safe" in `docs/remote.md` before you change pairing or what a device may do.

## Commits

- The title says what changes for the user, without a `feat:` or `fix:`, the body why. Leave out which
  checks you ran. Name the model in a `Co-Authored-By:` line.
- Unfinished work is committed on a branch of its own, not left on main.
- Push main only when the user says so. It takes signed, linear commits only.

## Text

- Docs, interface text and comments are short, plain English, to "you". No selling.
- A comment says why, or names a trap. It doesn't restate the code or tell what changed.
- `docs/features.md` says only what the window doesn't show. Correct it when a change makes it untrue.
  The README stays short.
