//! Cursor (`cursor-agent`) binary details.
//!
//! Cursor's tools are drawn from ACP's tool kinds alone, and its question and plan requests
//! arrive as methods of its own (`cursor/ask_question`, `cursor/create_plan`).

// Its installer puts `agent` beside it, a name other CLIs take too.
pub(super) const PROGRAM: &str = "cursor-agent";
pub(super) const ARGUMENTS: &[&str] = &["acp"];
pub(super) const INSTALL_HINT: &str = "install it from cursor.com/cli";
