# CLAUDE.md

本文件为 Claude Code 在本仓库中处理代码时提供指引。

## 命令

`anthropic` 和 `openai` provider 特性**默认关闭**，完整检查请使用 `--all-features`：

- 构建：`cargo build --workspace --all-features`
- 格式化：`cargo fmt --all`
- Lint（CI 门禁）：`cargo clippy --workspace --all-targets --all-features -- -D warnings`
- 运行全部测试：`cargo test --workspace --all-features`
- 单个测试：`cargo test -p agnes-turn streams_deltas -- --nocapture`
- 文档（CI 门禁）：`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features`
- 运行 CLI：`cargo run -p agnes-cli -- <args>`（二进制名为 `agnes`）
- 离线冒烟测试：`cargo run -q -p agnes-cli -- --provider mock --print "hi"`

CI（`.github/workflows/ci.yml`）会执行 fmt 检查、带 `-D warnings` 的 clippy、完整测试套件，以及将警告视为错误的 rustdoc。工作区 lint 配置位于根 `Cargo.toml`；`clippy.toml` 设置 `max-fn-params-bools = 0`，因此公共 API 使用枚举或独立方法，而不是 `bool` 参数。

## 版本控制：jj

本仓库是 git 仓库，但提交使用 **jj**（`.jj/`）。`@` 是工作副本提交，`@-` 是其父提交。

- 用 `jj status` / `jj log` 查看状态。
- 只提交属于本次改动的路径：`jj commit -m "..." <paths>`。这些路径之外的改动会留在新的工作副本提交中。
- 不要使用 `git commit`/`checkout`/`reset`；它们会绕过 jj 的工作副本模型。把无关的脏文件（例如误删的文档）排除在提交之外。

## 架构

依赖方向，从叶子到顶层：

`agnes-message` → `agnes-runtime`、`agnes-provider`、`agnes-tool`、`agnes-history`、`agnes-skill` → `agnes-turn` → `agnes-agent` → `agnes-workflow` → `agnes-workflow-preset` → `agnes-cli`

- **`agnes-message`**：与 provider 无关的 `Message`、`ContentBlock`、`Context`、`Prompt`、`ToolSpec` 和 ID。使用紧凑的字符串类型；绝不依赖 provider crate。
- **`agnes-runtime`**：请求级 `RequestContext`（trace id、绝对 deadline、`Cancellation`、类型化 `Extensions`）。同一份 context 贯穿工具、审批策略、观察者与上下文策略；`Extensions` 不序列化、不写日志（可能持有凭据）。
- **`agnes-provider`**：对象安全的 `Provider` trait（`complete` 以及基于 SSE 的流式 `complete_stream`）、`CompletionRequest`（借用模型覆盖、system 块、历史视图、工具、token 预算、可选 schema）、`ProviderCapabilities`、`MockProvider`，以及用于运行时选择的 `ProviderBackend`。Anthropic 与 OpenAI 兼容后端共用 `http.rs` 和 `sse.rs`。
- **`agnes-tool`**：`Tool` trait 与 `ToolRegistry`（构造时一次性校验名称）。执行只能经 `ToolRegistry::authorize`：它调用 `ApprovalPolicy::decide`（`RequestContext` + 工具名、描述、`ToolAccess`、输入、可选 `ToolPreview`），成功后返回不可 Clone 的 `AuthorizedCall`；默认策略 `DenyWrites` 放行只读、拒绝变更。文件工具的所有路径都经 `Workspace` 解析，后者规范化根目录并拒绝 `..`/符号链接逃逸——这是路径策略，不是沙箱。工具声明 `access() -> ToolAccess`，并可返回 `ToolPreview`（文本或 diff）。`Bash` 在 `bash -c` 下运行，支持进程组终止、默认 120 秒超时和 30 KB 输出上限。
- **`agnes-history`**：事件溯源的事实层与读模型。`Event`/`StoredEvent`/`Seq` 是只追加事实；`EventReader`/`EventWriter` 是分离的 RPITIT 接口（私有 `Dyn*` 适配 + 公开句柄），默认 `InMemoryEventLog`。`History` 是由事件物化的 provider 视图，`HistoryEntry`/`EntrySource` 保留来源；`Context` 是借用只读视图。
- **`agnes-turn`**：`TurnSession` 绑定事件日志、物化 `History` 与 `HistoryPolicy`；`TurnEngine` 运行工具使用循环，按 `TurnStarted`/`UserMessage`/`AssistantMessage`/`ToolResult`/`TurnFinished`/`TurnAborted` 追加事实，失败时回滚读模型到快照。每个请求携带模型覆盖、system 块（≥2000 字节标记为可缓存）、工具、token 预算和 schema。它向 `TurnObserver` 发送 `AgentEvent`，通过 `ApprovalPolicy` 管控工具执行，并报告累计的 `Usage`。每个请求携带 `RequestContext`：有效截止时间取 context deadline 与 turn timeout 的较早者，取消经 `tokio::select!` 中止并回滚，工具调用有独立超时和 64 KiB 结果上限（按字符边界截断并标注），`TurnBudget` 限制 token 与工具调用次数，分别以 `TurnError::{DeadlineExceeded, Cancelled, BudgetExceeded}` 失败。`RawHistoryPolicy` 全量重放有效 turn；`SummaryHistoryPolicy` 在预算压力下把当前 turn 之前的条目摘要为一条消息，并追加 `kernel.compaction@v1` 检查点；恢复只读最新已提交检查点，不重新摘要。引擎在每次 provider 响应后写 `kernel.usage@v1` 并维护 `last_input_tokens`，摘要与响应 usage 一并计入 turn。
- **`agnes-agent`**：`Agent` = provider + `AgentSpec` + 持久 `TurnSession`（供 CLI REPL 使用）；`session()` 暴露事件日志与物化历史。`AgentSpec` 是可复用的一次性配置，使用全新内存 session 运行（供工作流使用），持有 `HistoryPolicyHandle`、`ToolRegistry` 及其 `ApprovalPolicy`，并可选携带 `SummarizerHandle`、`context_budget`、`context_window` 与 turn/tool 超时、结果上限、`TurnBudget`。`run_turn_with_context` / `run_once_with_context` 接收宿主 `RequestContext`。结构化输出用 `schemars` 生成 JSON Schema，并允许一次修复轮（两轮 usage 合并）。
- **`agnes-workflow`**：`WorkflowContext` 依据 `AgentSpec` 运行隔离子代理，支持限制、有界 `pipeline` 扇出、取消、重试/退避、统计和事件。`agent` 经由 `SubagentRunner` 接缝（默认 `AgentSpecRunner`），每次尝试把 run 的 `Cancellation` 与 `agent_timeout` 作为 `RequestContext` 传给子代理；重试分类复用 `ProviderError::is_retryable()`。仅当没有非只读工具启动过才会重试失败的尝试，因为重试会重新运行该轮。这里还包含作者接口——`Workflow`/`ErasedWorkflow`、`WorkflowRegistry`——以及只写的 `RunLog`（`run.json` + `events.jsonl`，用 `jiff` 打时间戳）。
- **`agnes-workflow-preset`**：本仓库的预设工作流，以及显式的 `register_all(&mut WorkflowRegistry)` 入口。内置 `review-files`；新预设加在这里。
- **`agnes-cli`**：组合根。`main.rs` 组装 provider、工具、审批策略、观察者、agent 和工作流注册表；`workflows.rs` 持有 `WorkflowRunner` 和主 agent 的 `Workflow` 工具（仅在 `--workflows` 时注册）；`config.rs` 持有分层配置；`provider.rs` 把环境映射到后端；`policy.rs` 的 `CliApprovalPolicy` 按 `ToolAccess` 实现权限模式，经 `Prompter` 询问（终端 UI 或 stdin）并在提示中显示工具描述与访问级别；`observer.rs` 把事件转发给渲染任务或 TUI。交互式 text 会话默认使用 `tui.rs` 的 ratatui 全屏界面（转录区、输入行、状态栏）：turn 事件经 channel 送达终端线程，审批以居中模态框等待 `[y]` 本次 / `[s]` 本会话 / `[n]` 拒绝，Esc 取消当前 turn（`Cancellation`），空闲时第一次 Ctrl-C 提示、第二次退出。`keys.rs` 的行 REPL 保留给 `--output-format json/stream-json`：在 turn 内临时切换终端按键模式，审批提示通过共享 stdin gate 暂停按键读取并临时恢复行编辑；`--print`/stdin 一次性运行把取消当作错误退出。

### 值得了解的轮次语义

- 轮次失败会把历史回滚到轮次起点；工具副作用不会撤销。
- 工具失败会以 `tool_result` 文本返回给模型，轮次继续。
- `AgentEvent` 是观察者契约（也是 `stream-json` 的载荷）；观察者在轮次任务上内联运行，必须廉价——只转发到 channel，不要做终端/文件/网络 I/O。
- 没有 provider 回退：配置的后端要么应答，要么该轮失败。

### CLI 配置

优先级：**CLI 参数 > 环境变量 > 最近的 `.agnes/config.toml`（向上查找）> 默认值**。`.env` 在启动时通过 `dotenvy` 加载，且已被 gitignore。

- Provider 选择：`AGNES_PROVIDER=mock|anthropic|openai`。没有 provider 且没有 Anthropic 凭据时，CLI 使用 `MockProvider`。
- Anthropic：`ANTHROPIC_API_KEY`、`ANTHROPIC_AUTH_TOKEN`、`ANTHROPIC_BASE_URL`、`ANTHROPIC_MODEL`、`ANTHROPIC_CUSTOM_HEADERS`。
- OpenAI 兼容：`OPENAI_API_KEY`（可选，用于本地服务器）、`OPENAI_BASE_URL`（默认 `https://api.openai.com/v1`）、`OPENAI_MODEL`（除非设置了 `AGNES_MODEL`，否则必填）、`OPENAI_CUSTOM_HEADERS`。
- 权限模式：`plan`/`read-only` 拒绝变更类工具；`workspace-write` 自动允许 `Write`/`Edit`，其余会询问；`danger` 允许一切。无头运行（`--print` 或非 TTY stdin）无法提示，因此其他变更类工具需要 `--allow-tool NAME` 或 `danger`。
- 输出格式：`text`（默认）、`json`（一个轮次结果对象）、`stream-json`（每行一个 NDJSON 事件）。交互式 text 会话进入全屏 TUI；其他格式沿用行式 REPL。
- 工作流：`agnes workflow list [--json]` 和 `agnes workflow run NAME [--args JSON | --args-file FILE] [--json]`。运行日志写入 `--run-dir` / `AGNES_RUN_DIR`（默认 `.agnes/runs`，已 gitignore）。主 agent 的 `Workflow` 工具默认关闭，除非设置 `--workflows`（或项目文件中的 `workflows = true`）；每次运行需要一次工具审批。

## 设计文档

`docs/agent-cli-and-workflow-review.md` 是冻结的 v1 设计与决策日志。v1 = S1（轮次接缝）+ S2（CLI 承载层）+ S3-light（工作流），均已实现：`Workflow` trait/注册表、`agnes workflow list/run`、主 agent 的 `Workflow` 工具，以及只写运行日志。修改公共接口或添加当前阶段之外的功能前，请先读它。

`docs/backend-agent-kernel.md` 是后端嵌入需求与事件溯源内核契约：`EventLog` 作为持久事实来源、物化 `History`、可扩展 `HistoryPolicy`、请求上下文、超时/取消、预算与重试分类。J1a、J1b、K1 已实施（2026-12-12）；内核已使用事件日志物化的 `History`，默认 `InMemoryEventLog`，turn 失败通过内存快照回滚读模型。修改 `Tool`、`TurnEngine`、`History` 或 `ProviderError` 签名前，请先读它。

`DESIGN.md` 是项目的架构设计准则：分层与依赖方向、事件溯源的事实/读模型拆分、`HistoryPolicy`/`Summarizer` 能力边界、工具与工作流规则、护栏，以及宿主/内核边界。它刻意不包含代码、API 签名、状态或实现步骤。上面两份文档是决策日志；当它们与 `DESIGN.md` 冲突时，以架构准则为准。实现计划位于 `docs/plans/`（先看 `J1a.md`）。修改 `HistoryPolicy`、`Summarizer`、`TurnSession` 或事实/读模型拆分前，请先读 `DESIGN.md`。

## Agent skills

### 问题跟踪

Issues 和规格文档以 Markdown 文件存放在 `.scratch/<feature>/` 下。见 `docs/agents/issue-tracker.md`。

### 领域文档

单上下文布局：根目录 `GLOSSARY.md` + `docs/adr/`。见 `docs/agents/domain.md`。
