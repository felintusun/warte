//! What the demo's Claude does, picked by a word in the prompt.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize as _;
use serde_json::Map;

use super::script::{Interrupted, Out, Turn, input};
use super::world as demo;
use crate::app::{Mode, PermissionMode};
use crate::external::tool_input::{BashInput, EditInput, GrepInput, ReadInput};
use crate::external::wire::{
    Account, CommandInfo, ContentBlock, GivenAnswers, Initialized, ModelInfo, PermissionResult,
    PlanInput, Question, QuestionOption, Questions, ReceivedImage, Rule, RuleDestination,
    Suggestion, ToolInput, ToolName, UserContent, UserLine,
};

/// Plays the turn for `prompt`, to its end or an interrupt.
pub async fn play(turn: Turn, prompt: String) {
    let lowered = prompt.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lowered.contains(word));
    let played = if has(&["refused", "question"]) {
        questions(&turn).await
    } else if has(&["benchmark", "bench"]) {
        benchmark(&turn).await
    } else if has(&["per client", "plan"]) {
        plan(&turn).await
    } else if has(&["chart", "draw", "plot", "image", "picture"]) {
        chart(&turn).await
    } else if has(&["retries", "retry", "fix"]) {
        fix(&turn).await
    } else {
        guide(&turn).await
    };
    match played {
        Ok(said) => turn.finish(said),
        Err(Interrupted) => turn.interrupted(),
    }
}

const GUIDE: &str =
    "This is **Warte's demo**. The window is the real one; Claude is played by a script, so \
what you type runs nothing and isn't kept.

Things to try:

- **Fix the retries**: Claude reads, explains and edits, and asks before it changes a file
- **Run the benchmark**: a command waiting for your permission, with a rule to always allow it
- **Plan a limit per client**: a plan you comment on part by part
- **What should a refused request get?**: questions with a preview beside each answer
- **Draw the burst chart**: an image in a tool's card
- `/btw why a burst of 40?`: a side question, answered beside the conversation
- `! git log --oneline`: a shell command

The palette button at the top switches the look.";

async fn guide(turn: &Turn) -> Result<&'static str, Interrupted> {
    turn.say(GUIDE).await?;
    Ok("Guided.")
}

const RETRY_OLD: &str = "        self.tokens -= 1.0;
        true
    }";

const RETRY_NEW: &str = "        self.tokens -= 1.0;
        true
    }

    /// Returns how long until the next request is allowed, for a refused one's `Retry-After`.
    pub fn retry_after(&self) -> Duration {
        let missing = (1.0 - self.tokens).max(0.0);
        Duration::from_secs_f64(missing / f64::from(self.config.requests_per_sec))
    }";

const RETRY_ANALYSIS: &str = "## What's going on

`allow` only says **no**, not for how long:

```rust
if self.tokens < 1.0 {
    return false;
}
```

So a refused client tries again at once and is refused again. For 100 requests, with a burst of \
40 and 20 tokens a second:

| Client | Sent | Refused | Done after |
|---|---:|---:|---:|
| tries again every 10 ms | 340 | 240 | 3 s |
| waits for the next token | 160 | 60 | 3 s |

Both finish at the same time; the first only makes more work. The bucket knows when its next token \
comes, so it can tell the client.";

const RETRY_DONE: &str = "Fixed. `retry_after` returns the time to the next token, 50 ms for an \
empty bucket:

| Tokens left | `retry_after` |
|---:|---:|
| 0.0 | **50 ms** |
| 0.5 | **25 ms** |
| 1.0 | **0 ms** |

All 7 tests pass. `allow` is unchanged; the server can now send the time as `Retry-After`.";

async fn fix(turn: &Turn) -> Result<&'static str, Interrupted> {
    turn.say("I'll look at what a refused request is told first.")
        .await?;
    let limiter = turn.path("src/rate_limit.rs");
    turn.run(
        ToolName::Read,
        input(&ReadInput::whole(limiter.clone())),
        "     1\t//! A token-bucket rate limiter.\n     2\t\n     3\tuse std::time::{Duration, Instant};",
        400,
    )
    .await?;
    turn.run(
        ToolName::Grep,
        input(&GrepInput {
            pattern: "allow\\(".to_owned(),
            path: Some(turn.path("src")),
            glob: None,
        }),
        "src/rate_limit.rs:13:    pub fn allow(&mut self, now: Instant) -> bool {\nsrc/server.rs:41:        if !limiter.allow(Instant::now()) {",
        350,
    )
    .await?;
    turn.run(
        ToolName::Bash,
        command(
            "cargo run -q --example retries",
            "Simulate a client that tries again at once",
        ),
        "sent 340   allowed 100   refused 240   in 3.0 s",
        800,
    )
    .await?;
    turn.say(RETRY_ANALYSIS).await?;
    let change = input(&EditInput::once(
        limiter.clone(),
        RETRY_OLD.to_owned(),
        RETRY_NEW.to_owned(),
    ));
    let edit = turn.call(ToolName::Edit, change.clone());
    let suggestions = [Suggestion::SetMode {
        mode: Mode::Known(PermissionMode::AcceptEdits),
    }];
    let answer = turn
        .ask(ToolName::Edit, change, &edit, &suggestions)
        .await?;
    if !allowed(&answer) {
        turn.result(&edit, declined(&answer), true);
        turn.say("Left `rate_limit.rs` as it was.").await?;
        return Ok("Declined.");
    }
    turn.result(
        &edit,
        text(format!(
            "The file {} has been updated successfully.",
            limiter.display()
        )),
        false,
    );
    turn.run(
        ToolName::Bash,
        command("cargo test", "Run the tests"),
        "running 7 tests\n.......\ntest result: ok. 7 passed; 0 failed; 0 ignored",
        1200,
    )
    .await?;
    turn.say(RETRY_DONE).await?;
    Ok("Fixed.")
}

async fn benchmark(turn: &Turn) -> Result<&'static str, Interrupted> {
    turn.say("I'll run the `allow` benchmark, to see what the refill costs.")
        .await?;
    let bench = command("cargo bench --bench allow", "Run the allow benchmark");
    let bash = turn.call(ToolName::Bash, bench.clone());
    let suggestions = [Suggestion::AddRules {
        rules: vec![Rule {
            tool_name: "Bash".to_owned(),
            rule_content: Some("cargo bench:*".to_owned()),
        }],
        destination: RuleDestination::LocalSettings,
    }];
    let answer = turn.ask(ToolName::Bash, bench, &bash, &suggestions).await?;
    if !allowed(&answer) {
        turn.result(&bash, declined(&answer), true);
        turn.say("Skipped the benchmark.").await?;
        return Ok("Declined.");
    }
    turn.wait(1500).await?;
    turn.result(
        &bash,
        text(
            "allow/full-bucket      time:   [4.12 ns 4.15 ns 4.18 ns]\n                       change: [+1.2% +1.8% +2.5%]\n\
             allow/empty-bucket     time:   [3.01 ns 3.03 ns 3.05 ns]\n                       change: [+0.9% +1.4% +2.0%]",
        ),
        false,
    );
    turn.say(
        "The refill costs under 2%: about 4 ns for an allowed request, 3 ns for a refused one. \
         Reading the clock takes longer than that.",
    )
    .await?;
    Ok("Benchmarked.")
}

const CLIENTS_PLAN: &str = "# Plan: a limit per client

## Context

All clients share one bucket, so one busy client uses up the tokens of everyone else.

## Changes

1. Add `ClientLimits`, which keeps a `RateLimiter` for each `ClientId` and makes one at a client's \
first request.
2. Drop a client's bucket once it is full again: a new one would be the same.
3. Keep at most `max_clients` buckets, 10,000 by default; past that, new clients share one.
4. Read `max_clients` from `RateLimitConfig`, beside `requests_per_sec` and `burst`.

## Not in this change

- Other limits for some clients: later, once someone asks.
- Limits shared by several servers: that needs a store they all reach.

## Verification

- A test where one client is refused while another is still allowed.
- `cargo clippy --all-targets -- -D warnings` and `cargo test`.
";

async fn plan(turn: &Turn) -> Result<&'static str, Interrupted> {
    turn.say("I've read `rate_limit.rs` and `config.rs`. Here's how I'd limit each client.")
        .await?;
    let plan = input(&PlanInput {
        plan: CLIENTS_PLAN.to_owned(),
        rest: Map::new(),
    });
    let exit = turn.call(ToolName::ExitPlanMode, plan.clone());
    let answer = turn.ask(ToolName::ExitPlanMode, plan, &exit, &[]).await?;
    if allowed(&answer) {
        turn.result(
            &exit,
            text("User has approved your plan. You can now start coding."),
            false,
        );
        turn.say("Approved. I'll start with `ClientLimits` and its test.")
            .await?;
        Ok("Approved.")
    } else {
        turn.result(&exit, declined(&answer), true);
        turn.say("Understood. I'll work your comments into the plan.")
            .await?;
        Ok("Revising.")
    }
}

async fn questions(turn: &Turn) -> Result<&'static str, Interrupted> {
    turn.say("There are a few ways to do this. Two questions first.")
        .await?;
    let option = |label: &str, description: &str, preview: &str| QuestionOption {
        label: label.to_owned(),
        description: description.to_owned(),
        preview: preview.to_owned(),
        rest: Map::new(),
    };
    let question = |question: &str, header: &str, multi_select, options| Question {
        question: question.to_owned(),
        header: header.to_owned(),
        options,
        multi_select,
        rest: Map::new(),
    };
    let asked = input(&Questions {
        questions: vec![
            question(
                "What should a refused request get?",
                "Refusal",
                false,
                vec![
                    option(
                        "429 with Retry-After",
                        "Refuse at once and say when to try again. Simple, and most clients know it.",
                        "HTTP/1.1 429 Too Many Requests\nRetry-After: 1",
                    ),
                    option(
                        "Wait for a token",
                        "Hold the request until it is allowed. Clients see no error, but connections stay open.",
                        "while !limiter.allow(Instant::now()) {\n    sleep(limiter.retry_after()).await;\n}",
                    ),
                    option(
                        "Close the connection",
                        "Costs the server least. Clients can't tell a limit from an outage.",
                        "",
                    ),
                ],
            ),
            question(
                "Where should refusals be reported?",
                "Reports",
                true,
                vec![
                    option("Log", "One line per client and minute.", ""),
                    option("Metrics", "A counter for each route.", ""),
                    option("Response", "The limit and what is left, as headers.", ""),
                ],
            ),
        ],
        answers: BTreeMap::new(),
        annotations: BTreeMap::new(),
        rest: Map::new(),
    });
    let ask = turn.call(ToolName::AskUserQuestion, asked.clone());
    let answer = turn
        .ask(ToolName::AskUserQuestion, asked, &ask, &[])
        .await?;
    let answers = given_answers(&answer)
        .iter()
        .map(|(question, picked)| format!("- **{question}** {picked}"))
        .collect::<Vec<_>>()
        .join("\n");
    turn.result(
        &ask,
        text("User has answered your questions."),
        !allowed(&answer),
    );
    if answers.is_empty() {
        turn.say("No answers, so I'll keep the plain 429 for now.")
            .await?;
    } else {
        turn.say(&format!("Thanks. Going with what you chose:\n\n{answers}"))
            .await?;
    }
    Ok("Answered.")
}

/// Returns the answers the window gave to AskUserQuestion, by question.
fn given_answers(answer: &PermissionResult) -> BTreeMap<String, String> {
    match answer {
        PermissionResult::Allow {
            updated_input: ToolInput::AsAsked(given),
            ..
        } => GivenAnswers::deserialize(given).map_or_else(
            |error| {
                tracing::warn!(%error, "answers the demo can't read");
                BTreeMap::new()
            },
            |given| given.answers,
        ),
        PermissionResult::Allow {
            updated_input: ToolInput::Answered(questions),
            ..
        } => questions.answers.clone(),
        PermissionResult::Allow {
            updated_input: ToolInput::Plan(_),
            ..
        }
        | PermissionResult::Deny { .. } => BTreeMap::new(),
    }
}

async fn chart(turn: &Turn) -> Result<&'static str, Interrupted> {
    turn.run(
        ToolName::Bash,
        command(
            "cargo run -q --example burst_chart -- docs/rate_limit_chart.png",
            "Chart the tokens through a burst",
        ),
        "wrote docs/rate_limit_chart.png (760×300)",
        900,
    )
    .await?;
    let read = turn.call(
        ToolName::Read,
        input(&ReadInput::whole(turn.path("docs/rate_limit_chart.png"))),
    );
    turn.wait(300).await?;
    turn.result(
        &read,
        UserContent::Blocks(vec![ContentBlock::Image {
            source: Some(ReceivedImage::Base64 {
                data: BASE64.encode(demo::BURST_CHART),
            }),
        }]),
        false,
    );
    turn.say(
        "The orange line is the tokens left: the spike uses up the burst of 40, the red bars are \
         the requests refused then, and the bucket fills again once the spike is over. The chart \
         opens in the tool's card above.",
    )
    .await?;
    Ok("Charted.")
}

fn allowed(answer: &PermissionResult) -> bool {
    matches!(answer, PermissionResult::Allow { .. })
}

/// Makes a denial's result as Claude Code does: the denial's message as it was sent.
fn declined(answer: &PermissionResult) -> UserContent {
    match answer {
        PermissionResult::Deny { message, .. } => text(message.clone()),
        PermissionResult::Allow { .. } => text(crate::external::wire::DENIED_STOP),
    }
}

/// Makes a tool's result of text alone.
fn text(text: impl Into<String>) -> UserContent {
    UserContent::Text(text.into())
}

/// Bash's input: a command, and what it does.
fn command(command: &str, description: &str) -> serde_json::Value {
    input(&BashInput::command(
        command.to_owned(),
        Some(description.to_owned()),
    ))
}

/// Returns the answer to `initialize`: the models, commands and account the window lists.
pub fn initialized() -> Initialized {
    use crate::external::wire::{Effort, EffortLevel};
    let model =
        |value: &str, display_name: &str, resolved_model: &str, description: &str| ModelInfo {
            value: value.to_owned(),
            display_name: display_name.to_owned(),
            resolved_model: resolved_model.to_owned(),
            description: description.to_owned(),
            effort_levels: [
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::Xhigh,
                Effort::Max,
            ]
            .map(EffortLevel::Known)
            .to_vec(),
        };
    let command = |name: &str, description: &str, argument_hint: &str| CommandInfo {
        name: name.to_owned(),
        description: description.to_owned(),
        argument_hint: argument_hint.to_owned(),
    };
    Initialized {
        models: vec![
            model(
                "default",
                "Default (recommended)",
                "claude-opus-5-5",
                "Opus 5.5 for most work",
            ),
            model(
                "sonnet",
                "Sonnet",
                "claude-sonnet-5-5",
                "Sonnet 5.5, faster",
            ),
            model("haiku", "Haiku", "claude-haiku-5-5", "Haiku 5.5, fastest"),
        ],
        commands: vec![
            command(
                "compact",
                "Clear the conversation but keep a summary",
                "[instructions]",
            ),
            command("review", "Review a pull request", "[pr]"),
            command("init", "Write a CLAUDE.md for this project", ""),
            command("cost", "Show the cost of this session", ""),
        ],
        account: Account {
            email: "you@example.com".to_owned(),
            subscription_type: "max".to_owned(),
            organization: String::new(),
            api_provider: "firstParty".to_owned(),
        },
        claude_code_version: "2.1.316".to_owned(),
        current_permission_mode: None,
        program_modes: None,
    }
}

/// Returns the answer to a side question (`/btw`).
pub fn side_answer(question: &str) -> &'static str {
    let lowered = question.to_lowercase();
    if lowered.contains("40") || lowered.contains("burst") {
        "40 is two seconds' worth at 20 requests a second: enough for a page that loads many \
         things at once. A client that keeps sending still gets 20 a second. `burst` in \
         `RateLimitConfig` changes it."
    } else if lowered.contains("bucket") || lowered.contains("token") {
        "A token bucket fills at a steady rate up to a limit, and each request takes a token \
         out. Requests saved up while it was quiet can go at once; after that they go at the \
         rate it fills."
    } else {
        "On the side, without joining the conversation: the limiter only decides whether a \
         request goes through. What the request does is untouched."
    }
}

/// Plays a `!` command run "in the project": a few are played, the rest say they aren't.
pub fn shell(out: &Out, command: &str) {
    let command = command.trim();
    let (stdout, stderr) = if command.starts_with("git log") {
        (
            "d4e1f2a Refill the bucket continuously\n9b0c7e1 Read the limits from a typed config\n\
             51aa3f0 Set up CI with cargo-deny and clippy",
            "",
        )
    } else if command == "ls" || command.starts_with("ls ") {
        (
            "Cargo.lock\nCargo.toml\nREADME.md\ndocs\nexamples\nsrc\ntests",
            "",
        )
    } else if command.starts_with("cargo test") {
        (
            "running 7 tests\n.......\ntest result: ok. 7 passed; 0 failed; 0 ignored",
            "",
        )
    } else {
        (
            "",
            "The demo plays only a few commands: git log, ls and cargo test.",
        )
    };
    let replayed = |content: String| {
        out.event(&crate::agent::Event::User(UserLine::replayed(
            UserContent::Text(content),
        )));
    };
    replayed(format!("<bash-input>{command}</bash-input>"));
    replayed(format!(
        "<bash-stdout>{stdout}</bash-stdout><bash-stderr>{stderr}</bash-stderr>"
    ));
}
