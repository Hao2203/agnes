# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

The `anthropic` and `openai` provider features are **off by default**, so use `--all-features` for full checks:

- Build: `cargo build --workspace --all-features`
- Format: `cargo fmt --all`
- Lint (CI gate): `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- Test all: `cargo test --workspace --all-features`
- Single test: `cargo test -p agnes-turn streams_deltas -- --nocapture`
- Docs (CI gate): `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features`
- Run the CLI: `cargo run -p agnes-cli -- <args>` (binary name is `agnes`)
- Offline smoke test: `cargo run -q -p agnes-cli -- --provider mock --print "hi"`

CI (`.github/workflows/ci.yml`) runs fmt check, clippy with `-D warnings`, the full test suite, and rustdoc with warnings denied. Workspace lints live in the root `Cargo.toml`; `clippy.toml` sets `max-fn-params-bools = 0`, so public APIs use enums or separate methods instead of `bool` parameters.

## Version control: jj

The repository is a git repo, but work is committed with **jj** (`.jj/`). `@` is the working-copy commit and `@-` its parent.

- Inspect with `jj status` / `jj log`.
- Commit only the paths that belong to the change: `jj commit -m "..." <paths>`. Changes outside those paths stay in the new working-copy commit.
- Do not use `git commit`/`checkout`/`reset`; they bypass jj's working-copy model. Keep unrelated dirty files (for example a stray deleted document) out of commits.

## Architecture

Dependency direction, leaf to top:

`agnes-message` → `agnes-provider`, `agnes-tool`, `agnes-history`, `agnes-skill` → `agnes-turn` → `agnes-agent` → `agnes-workflow` → `agnes-workflow-preset` → `agnes-cli`

- **`agnes-message`**: provider-agnostic `Message`, `ContentBlock`, `Context`, `Prompt`, `ToolSpec`, and IDs. Uses a compact string type; never depends on a provider crate.
- **`agnes-provider`**: object-safe `Provider` trait (`complete` plus streaming `complete_stream` over SSE), `CompletionRequest` (borrows model override, system blocks, history view, tools, token budget, optional schema), `ProviderCapabilities`, `MockProvider`, and `ProviderBackend` for runtime selection. Anthropic and OpenAI-compatible backends share `http.rs` and `sse.rs`.
- **`agnes-tool`**: `Tool` trait and `ToolRegistry` (validates names once at construction). File tools resolve every path through `Workspace`, which canonicalizes roots and rejects `..`/symlink escapes — a path policy, not a sandbox. Tools declare `is_read_only` / `requires_approval` and can return a `ToolPreview` (text or diff). `Bash` runs under `bash -c` with a process-group kill, 120 s default timeout, and 30 KB output cap.
- **`agnes-history`**: append-only `History`; `Context` is a borrowed read-only view for providers; `mark`/`truncate` support turn rollback.
- **`agnes-turn`**: `TurnEngine` runs the tool-use loop. Each request carries the model override, system blocks (≥2000 bytes marked cacheable), tools, token budget, and schema. It emits `AgentEvent`s to a `TurnObserver`, gates mutating tools through an `Approver`, enforces a stall timeout, and on failure truncates history back to the turn start while reporting accumulated `Usage`.
- **`agnes-agent`**: `Agent` = provider + `AgentSpec` + persistent `History` (used by the CLI REPL). `AgentSpec` is a reusable one-shot configuration that runs with a fresh history (used by workflows). Structured output generates a JSON Schema with `schemars` and allows one repair turn.
- **`agnes-workflow`**: `WorkflowContext` runs isolated subagents against an `AgentSpec` with limits, bounded `pipeline` fan-out, cancellation, retry/backoff, stats, and events. `agent` goes through the `SubagentRunner` seam (`AgentSpecRunner` is the default). A failed attempt is retried only if no non-read-only tool started, since a retry reruns the turn. Also holds the author surface — `Workflow`/`ErasedWorkflow`, `WorkflowRegistry` — and the write-only `RunLog` (`run.json` + `events.jsonl`, timestamped with `jiff`).
- **`agnes-workflow-preset`**: the repository's preset workflows and the explicit `register_all(&mut WorkflowRegistry)` entry point. Ships `review-files`; add new presets here.
- **`agnes-cli`**: composition root. `main.rs` assembles provider, tools, approver, observer, agent, and workflow registry; `workflows.rs` holds `WorkflowRunner` and the main-agent `Workflow` tool (registered only with `--workflows`); `config.rs` holds layered settings; `provider.rs` maps environment to a backend; `approver.rs` implements permission modes; `observer.rs` forwards events to a rendering task through an unbounded channel (with an explicit flush barrier).

### Turn semantics worth knowing

- A failed turn rolls history back to the turn start; tool side effects are not undone.
- Tool failures are returned to the model as `tool_result` text and the turn continues.
- `AgentEvent` is the observer contract (also the `stream-json` payload); observers run inline on the turn task and must be cheap — forward to a channel, don't do terminal/file/network I/O.
- There is no provider fallback: the configured backend either answers or the turn fails.

### CLI configuration

Precedence: **CLI flags > environment > nearest `.agnes/config.toml` (searched upward) > defaults**. `.env` is loaded at startup via `dotenvy` and is gitignored.

- Provider selection: `AGNES_PROVIDER=mock|anthropic|openai`. With no provider and no Anthropic credentials the CLI uses `MockProvider`.
- Anthropic: `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_MODEL`, `ANTHROPIC_CUSTOM_HEADERS`.
- OpenAI-compatible: `OPENAI_API_KEY` (optional, for local servers), `OPENAI_BASE_URL` (default `https://api.openai.com/v1`), `OPENAI_MODEL` (required unless `AGNES_MODEL` is set), `OPENAI_CUSTOM_HEADERS`.
- Permission modes: `plan`/`read-only` deny mutating tools; `workspace-write` auto-allows `Write`/`Edit` and asks for the rest; `danger` allows everything. Headless runs (`--print` or non-TTY stdin) cannot prompt, so other mutating tools require `--allow-tool NAME` or `danger`.
- Output formats: `text` (default), `json` (one turn-result object), `stream-json` (one NDJSON event per line).
- Workflows: `agnes workflow list [--json]` and `agnes workflow run NAME [--args JSON | --args-file FILE] [--json]`. Run logs go to `--run-dir` / `AGNES_RUN_DIR` (default `.agnes/runs`, gitignored). The main agent's `Workflow` tool is off unless `--workflows` (or `workflows = true` in the project file) is set, and each run needs one tool approval.

## Design document

`docs/agent-cli-and-workflow-review.md` is the frozen v1 design and decision log. v1 = S1 (turn seams) + S2 (CLI harness) + S3-light (workflows), all implemented: `Workflow` trait/registry, `agnes workflow list/run`, the main-agent `Workflow` tool, and write-only run logs. Read it before changing public interfaces or adding features outside the current stage.

`docs/backend-agent-kernel.md` is the backend-embedding requirement and event-sourced kernel contract: `EventLog` as the durable source of truth, materialized `History`, extensible `HistoryPolicy`, request context, timeouts/cancellation, budgets, and retry classification. J1a/J1b/K1 are planned but not yet implemented; the current code still uses the in-memory `History` and `truncate` rollback. Read it before changing `Tool`, `TurnEngine`, `History`, or `ProviderError` signatures.
