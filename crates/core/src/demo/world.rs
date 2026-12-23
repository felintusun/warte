//! The demo's world in place of a disk: a small Rust project and the session that worked in it.

use std::path::Path;

use uuid::{Uuid, uuid};
use web_time::{Duration, SystemTime};

use super::words::Words;
use crate::external::wire::TranscriptLine;
use crate::ids::SessionId;
use crate::sessions::{ProjectInfo, SessionInfo};

/// The session the demo opens on: it shows Changes, line comments and plan comments.
pub const SHOWCASE: Uuid = uuid!("f1e2a3b4-c5d6-47e8-9a0b-1c2d3e4f5a6b");
/// The chart the demo's Claude draws and reads.
pub const BURST_CHART: &[u8] = include_bytes!("../../../../web/demo/rate_limit_chart.png");

const TRANSCRIPT: Words = Words(include_str!(
    "../../../../web/demo/f1e2a3b4-c5d6-47e8-9a0b-1c2d3e4f5a6b.jsonl"
));

/// Returns the folder the demo works in.
pub fn folder() -> &'static Path {
    Path::new("/home/you/code/feature-showcase")
}

/// Returns when the session was last written, as the lists show it.
fn last_written() -> Option<SystemTime> {
    SystemTime::now().checked_sub(Duration::from_mins(2))
}

/// Returns a transcript's title, as Claude Code wrote it in.
fn title(transcript: &str) -> Option<String> {
    transcript
        .lines()
        .filter_map(|line| serde_json::from_str::<TranscriptLine>(line).ok())
        .find_map(|line| {
            if let TranscriptLine::AiTitle { ai_title } = line {
                Some(ai_title)
            } else {
                None
            }
        })
}

/// Returns the last readable sentence the assistant wrote in `transcript`, for cards.
fn last_said(transcript: &str) -> Option<String> {
    transcript
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<TranscriptLine>(line).ok())
        .find_map(|line| match line {
            TranscriptLine::Assistant {
                message,
                is_sidechain: false,
            } => crate::sessions::assistant_sentence(&message.content),
            TranscriptLine::User { .. }
            | TranscriptLine::Assistant {
                is_sidechain: true, ..
            }
            | TranscriptLine::System(_)
            | TranscriptLine::CustomTitle { .. }
            | TranscriptLine::AiTitle { .. }
            | TranscriptLine::Summary { .. }
            | TranscriptLine::WorktreeState { .. }
            | TranscriptLine::Other => None,
        })
}

/// Lists the sessions saved in `cwd`, newest first.
pub fn saved(cwd: &Path) -> Vec<SessionInfo> {
    if cwd != folder() {
        return Vec::new();
    }
    title(&TRANSCRIPT)
        .map(|title| SessionInfo {
            backend: crate::provider::Backend::Claude,
            id: SessionId::from(SHOWCASE),
            title,
            modified: last_written(),
            worktree: None,
            last_said: last_said(&TRANSCRIPT),
        })
        .into_iter()
        .collect()
}

/// Lists the folders Claude Code was used in: the demo's one.
pub fn projects() -> Vec<ProjectInfo> {
    vec![ProjectInfo {
        path: folder().to_path_buf(),
        modified: last_written(),
    }]
}

/// Lists the demo's folder with its saved session.
pub fn overview() -> Vec<crate::ipc::ProjectOverview> {
    vec![crate::ipc::ProjectOverview {
        path: folder().to_path_buf(),
        modified: last_written(),
        sessions: saved(folder()),
    }]
}

/// Returns the transcript at `path`, found by the session id it is named after.
pub fn transcript(path: &Path) -> Option<&'static str> {
    let id = Uuid::try_parse(path.file_stem()?.to_str()?).ok()?;
    (id == SHOWCASE).then(|| TRANSCRIPT.as_str())
}

/// Returns demo file changes for `session`, so the Changes review panel and inline line
/// annotations work in both the desktop and browser demos.
pub fn changes(session: &SessionId) -> crate::changes::ChangeSet {
    use crate::changes::{ChangeSet, ContentId, FileChange, Kind, LeftOut, Review, Who};

    let Ok(id) = Uuid::try_parse(session.as_str()) else {
        return ChangeSet::default();
    };
    if id == SHOWCASE {
        let root = folder().to_path_buf();
        return ChangeSet {
            files: vec![
                FileChange {
                    root: root.clone(),
                    path: Path::new("src/rate_limit.rs").to_path_buf(),
                    kind: Kind::Changed,
                    who: Who::Agent,
                    added: 10,
                    removed: 5,
                    review: Review::NotReviewed,
                    now: Some(ContentId([0x11; 32])),
                    touched: Some(2),
                },
                FileChange {
                    root: root.clone(),
                    path: Path::new("src/config.rs").to_path_buf(),
                    kind: Kind::Added,
                    who: Who::Agent,
                    added: 19,
                    removed: 0,
                    review: Review::NotReviewed,
                    now: Some(ContentId([0x22; 32])),
                    touched: Some(1),
                },
                FileChange {
                    root,
                    path: Path::new("docs/rate-limiter.md").to_path_buf(),
                    kind: Kind::Added,
                    who: Who::Agent,
                    added: 24,
                    removed: 0,
                    review: Review::NotReviewed,
                    now: Some(ContentId([0x23; 32])),
                    touched: Some(1),
                },
            ],
            left_out: LeftOut::default(),
        };
    }
    ChangeSet::default()
}

/// Returns the demo unified diff for `path` in `session`.
pub fn diff(session: &SessionId, path: &Path) -> crate::changes::Diff {
    use crate::changes::{Diff, DiffLine, Hunk, LineKind};

    let same = |old: u32, new: u32, text: &str| DiffLine {
        kind: LineKind::Same,
        old: Some(old),
        new: Some(new),
        text: text.to_owned(),
    };
    let rem = |old: u32, text: &str| DiffLine {
        kind: LineKind::Removed,
        old: Some(old),
        new: None,
        text: text.to_owned(),
    };
    let add = |new: u32, text: &str| DiffLine {
        kind: LineKind::Added,
        old: None,
        new: Some(new),
        text: text.to_owned(),
    };

    let Ok(id) = Uuid::try_parse(session.as_str()) else {
        return Diff::default();
    };
    if id == SHOWCASE && path == Path::new("src/rate_limit.rs") {
        return Diff::fitted(vec![Hunk {
            lines: vec![
                same(12, 12, "impl RateLimiter {"),
                rem(13, "    pub fn allow(&mut self) -> bool {"),
                rem(14, "        if self.remaining == 0 {"),
                rem(15, "            return false;"),
                rem(16, "        }"),
                rem(17, "        self.remaining -= 1;"),
                add(13, "    pub fn allow(&mut self, now: Instant) -> bool {"),
                add(
                    14,
                    "        let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();",
                ),
                add(
                    15,
                    "        let added = elapsed * f64::from(self.config.requests_per_sec);",
                ),
                add(
                    16,
                    "        self.tokens = (self.tokens + added).min(f64::from(self.config.burst));",
                ),
                add(17, "        self.last_refill = now;"),
                add(18, "        if self.tokens < 1.0 {"),
                add(19, "            return false;"),
                add(20, "        }"),
                add(21, "        self.tokens -= 1.0;"),
                same(18, 22, "        true"),
                same(19, 23, "    }"),
                same(20, 24, "}"),
            ],
        }]);
    }
    if id == SHOWCASE && path == Path::new("docs/rate-limiter.md") {
        let lines: Vec<DiffLine> = SHOWCASE_MARKDOWN_DOC
            .lines()
            .enumerate()
            .map(|(index, text)| add(u32::try_from(index + 1).unwrap_or(u32::MAX), text))
            .collect();
        return Diff::fitted(vec![Hunk { lines }]);
    }
    if id == SHOWCASE && path == Path::new("src/config.rs") {
        let lines = [
            "//! Typed configuration for the rate limiter.",
            "",
            "use serde::Deserialize;",
            "",
            "#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]",
            "#[serde(deny_unknown_fields)]",
            "pub struct RateLimitConfig {",
            "    pub requests_per_sec: u32,",
            "    pub burst: u32,",
            "}",
            "",
            "impl Default for RateLimitConfig {",
            "    fn default() -> Self {",
            "        Self {",
            "            requests_per_sec: 20,",
            "            burst: 40,",
            "        }",
            "    }",
            "}",
        ]
        .iter()
        .enumerate()
        .map(|(idx, line)| add(u32::try_from(idx + 1).unwrap_or(1), line))
        .collect();
        return Diff::fitted(vec![Hunk { lines }]);
    }
    Diff::default()
}

/// Demo Markdown document for the `feature-showcase` project's Changes & Markdown review.
const SHOWCASE_MARKDOWN_DOC: &str = "\
# Token-Bucket Rate Limiter

## Overview

`RateLimiter` enforces a steady request rate while allowing short traffic bursts up to `burst`.
All time calculations take an explicit `Instant` so unit tests stay deterministic without sleeps.

## Architecture Diagram

```mermaid
flowchart TD
    Req[Incoming Request] --> Refill[Refill tokens<br/>clamped to burst = 40]
    Clock[Monotonic Instant] -.->|+requests_per_sec * elapsed| Refill
    Refill --> Check{tokens >= 1.0 ?}
    Check -->|Yes| Allow[tokens -= 1.0<br/>Allow request]
    Check -->|No| Deny[429 Too Many Requests]
```

## Configuration

| Field | Default | Meaning |
| --- | --- | --- |
| `requests_per_sec` | `20` | Sustained refill rate in tokens per second |
| `burst` | `40` | Maximum accumulated bucket capacity |

## Refill Algorithm

```rust
let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();
let added = elapsed * f64::from(self.config.requests_per_sec);
self.tokens = (self.tokens + added).min(f64::from(self.config.burst));
```

## Rollout Checklist

- Keep `#[serde(deny_unknown_fields)]` on `RateLimitConfig` so typos fail fast at startup.
- Emit a structured warning when a caller exhausts the burst allowance.
- Add benchmark coverage for steady-state and bursty traffic patterns.
";

/// Returns a demo Markdown file's contents for the Markdown review workbench.
pub fn markdown_file(path: &Path) -> Result<String, crate::ipc::MarkdownUnread> {
    if path.ends_with("docs/rate-limiter.md") || path.ends_with("rate-limiter.md") {
        Ok(SHOWCASE_MARKDOWN_DOC.to_owned())
    } else {
        Err(crate::ipc::MarkdownUnread::Failed(format!(
            "{} is not available in the demo.",
            path.display()
        )))
    }
}
