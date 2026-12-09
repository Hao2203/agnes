# Agnes 动态工作流设计（Rust 版）

> 状态：草案，供评审
> 目标：用原生 Rust 编写工作流，替代 Claude Code 动态工作流中的 JavaScript 脚本层
> 相关代码：`crates/agnes-agent`、`crates/agnes-turn`、`crates/agnes-provider`、`crates/agnes-tool`

---

## 0. TL;DR

可以完全不用 JS，用原生 Rust 编排。但需要先接受三个事实：

1. **Rust 不是脚本运行时。** 工作流是编译进二进制的代码，"会话内即时写一段工作流并执行"会退化为"修改工作流 crate → `cargo build` → 重启/重新加载"。
2. **原生 Rust 工作流不受脚本沙箱约束。** 它是可信应用代码，必须按代码评审处理；真正的沙箱边界在**子代理可用的工具**上，而不在工作流代码上。
3. **运行时必须与作者面解耦。** 只要运行时只依赖 `WorkflowCtx`（`agent` / `pipeline` / `phase` / `args`），未来就可以在不改运行时的情况下接入 Rhai、编译加载或声明式配置等其它作者面。

建议方案：**v1 用原生 Rust 作为唯一作者面**，先交付"子代理 + 有界并发 + 事件 + 可恢复运行"，再补脚本化替代方案。

---

## 1. 现状与差距

| 能力 | 现状 | 位置 |
| --- | --- | --- |
| Provider 抽象 | `async_trait`、`Send + Sync`、Anthropic/Mock、结构化输出 | `crates/agnes-provider/src/provider.rs:87` |
| 单代理循环 | 请求 → 工具 → 回灌 → 最终回答，带迭代上限 | `crates/agnes-turn/src/lib.rs:141` |
| 结构化输出 | `run_turn_as` + schemars + 一次修复 | `crates/agnes-agent/src/lib.rs:215` |
| 工具 | `Arc<dyn Tool>`、registry；只有 `Read` | `crates/agnes-tool/src/tool.rs:13` |
| Skills | SKILL.md 发现、目录注入、`Skill` 工具 | `crates/agnes-agent/src/skill_tool.rs` |
| 历史 | 内存 `Vec<Message>`，无序列化 | `crates/agnes-history/src/lib.rs:10` |
| 并发 | 工具调用串行；没有扇出原语；`Agent::run_turn(&mut self)` 把历史绑在长生命周期对象上，无法为每个子代理独立复用 | `crates/agnes-turn/src/lib.rs:192` |
| 用量 | `CompletionResponse.usage` 有，但 `TurnResult` 丢弃 | `crates/agnes-turn/src/lib.rs:44` |
| 流式 | 无，整包响应 | `crates/agnes-provider/src/anthropic.rs:218` |
| 宿主 | 只跑一次硬编码 `"你好"` | `crates/agnes-cli/src/main.rs:37` |

结论：模型交互层够用；缺的是**编排运行时**。

---

## 2. 目标与非目标

### 2.1 目标

- 用 Rust 表达工作流的循环、分支、中间结果，中间结果不进入父代理上下文。
- 子代理：隔离历史、可指定模型/工具/系统提示、可要求 JSON Schema 输出。
- 有界并发扇出，结果顺序稳定，失败可表示而不炸掉整次运行。
- 运行可暂停/取消/重试；进程重启后可按已完成结果重放。
- 运行过程可观测：阶段、代理、工具调用、token 用量、耗时、状态。
- 工作流可注册为命令，可被父代理通过 `Workflow` 工具调用。
- 与现有 crate 分层兼容，不制造循环依赖。

### 2.2 非目标（v1）

- 不实现 JS 解释器。
- 不实现运行期动态加载任意 Rust 代码。
- 不实现 MCP、多租户、跨机器分布式调度。
- 不要求工作流代码本身可被沙箱隔离。
- 不实现 Cloud 端持久化。

---

## 3. 关键决策

### D1：作者面使用原生 Rust

工作流是一个实现 `Workflow` trait 的 Rust 类型，或一个被 `#[workflow]` 宏标注的异步函数。编排逻辑就是普通 Rust：`if`、`for`、`match`、`?`、`tokio::join!`。

代价：

- 新增/修改工作流需要重新编译。
- 模型不能在会话内凭空生成并立即执行工作流，只能编辑仓库中的工作流 crate。

收益：

- 类型安全的参数与输出；`schemars` 直接生成 JSON Schema。
- 编译期发现大部分编排错误。
- 没有解释器开销与脚本沙箱的复杂度。
- 工作流可以像普通代码一样单元测试、调试、审查。

### D2：运行时与作者面解耦

`agnes-workflow` 只暴露：

```text
WorkflowCtx::{agent, agent_as, pipeline, phase, log}
WorkflowMeta / WorkflowDescriptor / WorkflowRegistry
RunStore / WorkflowEvent / RunHandle / WorkflowLimits
```

原生 Rust、Rhai、编译加载都只是"调用这些原语的不同语法"。因此 D1 的取舍不会锁死未来。

### D3：信任模型

- **工作流代码是可信代码**：它可以调用 `std::fs`、`Command`、`SystemTime`，运行时不阻止；通过代码评审、clippy 规则和约定约束。
- **代理的工具才是权限边界**：子代理能读什么、写什么、跑什么，由 `AgentOpts` + 权限策略决定。
- **因此 v1 不把"模型生成的工作流"当作不可信输入执行**；模型生成的是待评审的 Rust 代码。

### D4：恢复采用"重放 + 结果缓存"

不序列化 Rust 调用栈。恢复时从头重新执行工作流函数，已完成的子代理调用按调用序号和 key 命中缓存。Rust 控制流在相同输入下是确定的，因此能精确回到中断点。

### D5：错误语义

- 顺序调用：`ctx.agent(...).await?` 失败即中止整个工作流。
- 扇出调用：`ctx.pipeline(...)` 返回 `Vec<Result<T, AgentCallError>>`，单项失败不影响其它项；作者自行 `filter_map(Result::ok)`。
- 这对应 JS 版的 `null` 占位语义，但错误信息不会丢。

---

## 4. 术语

| 术语 | 含义 |
| --- | --- |
| 工作流（workflow） | 一段编排代码，注册后可按名称调用 |
| 运行（run） | 工作流的一次执行，拥有 `RunId` 与运行目录 |
| 子代理调用（agent call） | 工作流中一次 `ctx.agent*`，对应一个隔离的代理会话 |
| 阶段（phase） | 运行内的分组，用于进度展示与统计 |
| 调用序号（seq） | 运行内单调递增的 `u64`，用于重放 |
| 调用 key | 由 prompt、schema、选项、模型算出的哈希，用于判断缓存是否仍有效 |

---

## 5. 总体架构

```text
┌─────────────────────────────────────────────────────────────┐
│ 宿主（CLI / TUI / 父代理的 Workflow 工具）                    │
│   commands: agnes workflow run/resume/list/show             │
└──────────────────────────┬──────────────────────────────────┘
                           │ start / resume / cancel
┌──────────────────────────▼──────────────────────────────────┐
│ agnes-workflow                                               │
│  WorkflowRegistry ── WorkflowDescriptor ── ErasedWorkflow    │
│  WorkflowRuntime ── WorkflowCtx ── Scheduler(Limits)         │
│  RunStore(JSONL) ── Events(broadcast) ── RunControl          │
└──────────────────────────┬──────────────────────────────────┘
                           │ AgentSpec / run_once
┌──────────────────────────▼──────────────────────────────────┐
│ agnes-agent                                                  │
│  AgentSpec / AgentProfile / run_once(schema)                 │
└──────────────────────────┬──────────────────────────────────┘
                           │ TurnEngine (cancel, usage)
┌──────────────────────────▼──────────────────────────────────┐
│ agnes-turn / agnes-provider / agnes-tool / agnes-skill       │
└─────────────────────────────────────────────────────────────┘
```

依赖方向：`workflow → agent → turn → provider/tool`，无环。`agnes-workflows`（具体工作流 crate）只依赖 `agnes-workflow`。

---

## 6. 作者 API（草案）

### 6.1 最小示例

```rust
use agnes_workflow::{workflow, AgentOpts, WorkflowContext, WorkflowError};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Args {
    /// 要审计的目录
    root: String,
}

#[derive(serde::Serialize)]
struct Report {
    files: usize,
    findings: Vec<String>,
}

#[workflow(
    name = "audit-routes",
    description = "Audit every route handler for missing auth checks"
)]
async fn audit_routes(
    ctx: WorkflowContext,
    args: Args,
) -> Result<Report, WorkflowError> {
    let listing = ctx
        .agent_as::<Vec<String>>(
            format!("List every route file under {}.", args.root),
            AgentOpts::new().label("list-files"),
        )
        .await?;
    let file_count = listing.len();

    let review = ctx.phase("Review");
    let audits = review
        .pipeline(listing, |ctx, file| async move {
            ctx.agent_as::<Vec<String>>(
                format!("Audit {file} for missing authentication checks."),
                AgentOpts::new().label(file),
            )
            .await
        })
        .await;

    let findings: Vec<String> = audits
        .into_iter()
        .filter_map(Result::ok)
        .flatten()
        .collect();

    Ok(Report {
        files: file_count,
        findings,
    })
}
```

> 注：上面的 `files` 计数占位仅用于展示结构，实际应从 `listing` 计算。

### 6.2 Workflow trait

宏是语法糖；核心 trait 保持手写可用：

```rust
#[async_trait::async_trait]
pub trait Workflow: Send + Sync + 'static {
    type Args: serde::de::DeserializeOwned + schemars::JsonSchema + Send;
    type Output: serde::Serialize + Send;

    fn meta(&self) -> &'static WorkflowMeta;
    async fn run(
        &self,
        ctx: WorkflowContext,
        args: Self::Args,
    ) -> Result<Self::Output, WorkflowError>;
}
```

类型擦除由 blanket impl 完成：

```rust
#[async_trait::async_trait]
pub trait ErasedWorkflow: Send + Sync {
    fn meta(&self) -> &'static WorkflowMeta;
    fn args_schema(&self) -> serde_json::Value;
    async fn run_erased(
        &self,
        ctx: WorkflowContext,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, WorkflowError>;
}

#[async_trait::async_trait]
impl<W> ErasedWorkflow for W
where
    W: Workflow,
{
    fn meta(&self) -> &'static WorkflowMeta {
        // 显式写出 trait，避免与外层 `ErasedWorkflow::meta` 递归。
        Workflow::meta(self)
    }

    fn args_schema(&self) -> serde_json::Value {
        agnes_workflow::schema_for::<W::Args>()
    }

    async fn run_erased(
        &self,
        ctx: WorkflowContext,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, WorkflowError> {
        let args = serde_json::from_value(args)?;
        let output = Workflow::run(self, ctx, args).await?;
        Ok(serde_json::to_value(output)?)
    }
}
```

`WorkflowMeta`：

```rust
pub struct WorkflowMeta {
    pub name: &'static str,
    pub description: &'static str,
    pub version: u32,
    /// 仅供 UI 预展示；实际调用由 phase() 产生。
    pub phases: &'static [&'static str],
}
```

注册（`#[workflow]` 宏会生成一个同名单元结构体并实现 `Workflow`）：

```rust
let mut registry = WorkflowRegistry::new();
registry.register(AuditRoutes);
registry.register(MigrateComponents);
// 或 macro: register_workflows!(AuditRoutes, MigrateComponents);
```

### 6.3 WorkflowContext

`WorkflowContext` 是 `Clone` 的运行句柄，内部 `Arc<CtxInner>`，因此可以安全地 move 进 `async move` 并发任务。

```rust
#[derive(Clone)]
pub struct WorkflowContext { /* Arc<CtxInner> */ }

impl WorkflowContext {
    pub fn run_id(&self) -> &RunId;
    pub fn args_json(&self) -> &serde_json::Value;

    /// 返回一个带阶段标签的新上下文；并发分支各用各的克隆。
    pub fn phase(&self, title: impl Into<String>) -> Self;
    pub fn log(&self, message: impl Into<String>);

    /// 文本输出。
    pub async fn agent(
        &self,
        prompt: impl Into<String>,
        opts: AgentOpts,
    ) -> Result<String, AgentCallError>;

    /// JSON Schema 约束的结构化输出。
    pub async fn agent_as<T>(
        &self,
        prompt: impl Into<String>,
        opts: AgentOpts,
    ) -> Result<T, AgentCallError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static;

    /// 同构扇出：有界并发、保持输入顺序、单项失败不中止。
    pub async fn pipeline<I, T, F, Fut>(
        &self,
        items: Vec<I>,
        f: F,
    ) -> Vec<Result<T, AgentCallError>>
    where
        I: Send + 'static,
        T: Send + 'static,
        F: Fn(WorkflowContext, I) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<T, AgentCallError>> + Send + 'static;

    /// 显式覆盖本次扇出的并发度。
    pub async fn pipeline_with<I, T, F, Fut>(
        &self,
        concurrency: usize,
        items: Vec<I>,
        f: F,
    ) -> Vec<Result<T, AgentCallError>>
    where
        I: Send + 'static,
        T: Send + 'static,
        F: Fn(WorkflowContext, I) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<T, AgentCallError>> + Send + 'static;
}
```

异构并发直接用 Rust 自带的组合器，不需要额外 API：

```rust
let (plan, threats) = tokio::join!(
    ctx.agent_as::<Plan>("Draft an implementation plan.", AgentOpts::new()),
    ctx.agent_as::<Threats>("Red-team the design.", AgentOpts::new()),
);
```

### 6.4 AgentOpts

```rust
#[derive(Clone, Debug, Default)]
pub struct AgentOpts {
    label: Option<String>,
    profile: Option<String>,     // 命名代理配置，见 6.4.1
    model: Option<ModelId>,
    system: Option<Prompt>,
    tools: ToolSelection,        // 默认 Inherit
    skills: SkillSelection,      // 默认 Inherit
    max_output: Option<u32>,
    max_iterations: Option<usize>,
    structured_retries: Option<u32>,
    timeout: Option<Duration>,
    permission: Option<PermissionMode>,
}

impl AgentOpts {
    pub fn new() -> Self;
    pub fn label(self, label: impl Into<String>) -> Self;
    pub fn profile(self, name: impl Into<String>) -> Self;
    pub fn model(self, model: ModelId) -> Self;
    pub fn system(self, prompt: Prompt) -> Self;
    pub fn tools(self, tools: ToolSelection) -> Self;
    pub fn max_output(self, tokens: u32) -> Self;
    pub fn permission(self, mode: PermissionMode) -> Self;
}

pub enum ToolSelection {
    Inherit,
    Only(Vec<&'static str>),
    None,
}
```

默认值：继承运行时的基础工具集；基础工具集默认只读（`Read`/`Glob`/`Grep`），写工具与 `Bash` 需显式加入并通过权限检查。

#### 6.4.1 AgentProfile（可选，v1.5）

把常用的"系统提示 + 工具集 + 模型"抽成命名配置，工作流按名字引用：

```rust
pub struct AgentProfile {
    pub name: &'static str,
    pub system: &'static str,
    pub tools: ToolSelection,
    pub model: Option<ModelId>,
    pub max_output: u32,
}
```

工作流里：`AgentOpts::new().profile("reviewer")`。对应 Claude Code 的 subagent 类型。v1 可以先用 Rust 常量，后续再考虑 TOML。

### 6.5 阶段与日志

- `ctx.phase("Review")` 返回一个阶段标签被追加的克隆；之后该上下文发起的调用都归属这个阶段。
- 阶段是展示与统计维度，不改变执行语义。
- `ctx.log("...")` 写入事件流；在 CLI 下同时输出到 stderr。
- `WorkflowMeta.phases` 只用于运行前的静态展示，运行时不做强校验（Rust 的类型系统已经承担了结构检查）。

### 6.6 完整示例：扇出 + 归并 + 排序

```rust
#[workflow(name = "review-changed-files", description = "Review every changed file and rank findings")]
async fn review_changed_files(
    ctx: WorkflowContext,
    args: ReviewArgs,
) -> Result<ReviewReport, WorkflowError> {
    let files = ctx
        .agent_as::<Vec<String>>(
            "List the files changed in this branch relative to main.",
            AgentOpts::new().label("list-changed"),
        )
        .await?;

    let review = ctx.phase("Per-file review");
    let per_file = review
        .pipeline(files, |ctx, file| async move {
            ctx.agent_as::<Vec<Finding>>(
                format!("Review {file} for correctness issues. Return concise findings."),
                AgentOpts::new().label(file),
            )
            .await
        })
        .await;

    let all: Vec<Finding> = per_file.into_iter().filter_map(Result::ok).flatten().collect();

    let ranked = ctx
        .agent_as::<ReviewReport>(
            format!(
                "Merge, de-duplicate, and rank these findings:\n{}",
                serde_json::to_string(&all)?
            ),
            AgentOpts::new().label("merge").tools(ToolSelection::None),
        )
        .await?;

    Ok(ranked)
}
```

### 6.7 完整示例：修复直到通过

```rust
#[workflow(name = "fix-typescript", description = "Fix TS errors until the check passes")]
async fn fix_typescript(
    ctx: WorkflowContext,
    args: FixArgs,
) -> Result<FixReport, WorkflowError> {
    let mut previous: Option<String> = None;
    let mut stale = 0_u32;

    for round in 0..args.max_rounds {
        let check = ctx
            .agent_as::<CheckResult>(
                "Run `tsc --noEmit` and return the errors.",
                AgentOpts::new()
                    .label(format!("typecheck-{round}"))
                    .tools(ToolSelection::Only(vec!["Bash", "Read"])),
            )
            .await?;

        if check.errors.is_empty() {
            return Ok(FixReport { rounds: round + 1, passed: true });
        }

        if previous.as_deref() == Some(check.errors.as_str()) {
            stale += 1;
            if stale >= 2 {
                break;
            }
        } else {
            stale = 0;
        }
        previous = Some(check.errors.clone());

        let _ = ctx
            .agent(
                format!("Fix these TypeScript errors, then stop:\n{}", check.errors),
                AgentOpts::new()
                    .label(format!("fix-{round}"))
                    .tools(ToolSelection::Only(vec!["Read", "Write", "Edit", "Bash"])),
            )
            .await?;
    }

    Ok(FixReport { rounds: args.max_rounds, passed: false })
}
```

普通 Rust 控制流就是工作流语言；`?`、循环、提前返回都不需要解释器。

---

## 7. 运行时设计

### 7.1 一次 agent 调用的生命周期

```text
agent_*()
  1. 检查取消/暂停状态
  2. 构造调用 key，分配 seq
  3. 查询 RunStore：命中且 key 一致 → 直接返回
  4. 获取全局并发许可（Semaphore）
  5. 解析 AgentOpts / profile → AgentSpec
  6. 新建空 History，跑结构化输出循环（最多 N 次）
  7. 成功/失败后写 RunStore、发事件、更新统计
  8. 释放许可，返回结果或错误
```

### 7.2 并发与限流

```rust
pub struct WorkflowLimits {
    pub max_concurrent_agents: usize,   // 默认 min(16, cpu*4)
    pub max_agents_per_run: u64,        // 默认 1000
    pub max_items_per_fanout: usize,    // 默认 4096
    pub max_attempts_per_agent: u32,    // 默认 6（含首次）
    pub structured_retries: u32,        // 默认 5
    pub agent_timeout: Duration,        // 默认 30min
    pub max_total_tokens: Option<u64>,  // 可选硬上限
}
```

> 注：以上数值是长期设计目标，不是 M1 的默认值。M1 当前实现为并发 4、无 run 级 agent/token 上限、`max_attempts` 3、`agent_timeout` 与 `stall_timeout` 均为 `None`，详见本节末尾的 M1 状态说明。

- `pipeline` 用 `futures::stream::iter(items).map(...).buffered(limit)`：**保持顺序**且有界并发，不要求 `tokio::spawn`。
- 同时用一个全局 `Arc<Semaphore>`（`max_concurrent_agents`）兜住 `tokio::join!` 或多阶段并行的情况。
- 超过 `max_items_per_fanout` 在启动前报错，而不是静默截断。
- 超过 `max_agents_per_run` 时返回 `LimitError::TooManyAgents`。

#### 7.2.1 关于 future 的 `'static`

`'static` 不是异步代码的普遍要求，只在跨任务边界时为真：

| 用法 | 需要 `'static`？ | 原因 |
| --- | --- | --- |
| `tokio::join!` / `futures::join!` | 否 | 同一任务内轮询，借用不逃逸 |
| `FuturesUnordered` / `stream::buffered` | 否 | 借用 futures 由同一任务轮询 |
| `tokio::spawn` / `JoinSet::spawn` | 是 | 任务可能在调用栈返回后继续运行 |
| `Box<dyn Future + Send>`（不写生命周期） | 是 | 默认 trait object 生命周期为 `'static` |
| `BoxFuture<'a, T>` | 否（`'a` 有效即可） | 显式生命周期 |

因此：

- 只做前台 `run().await` 时，`pipeline` 用 `buffered`，**不需要** `'static`；
- 一旦要 `start()` 返回 `RunHandle`、支持暂停/恢复/后台执行，运行必须 `spawn`，future 就需要 `'static + Send`；
- 当前 `TurnEngine::run` 借用 `&mut History` **并不妨碍**把它放进一个拥有这些值的 `async move` 块再 `spawn`：借用发生在块内部，块本身是 `'static`。真正缺的是"每个子代理拥有自己的 Agent/History/provider 句柄"的构造方式，而不是一个 `'static` 标注。

本设计选择拥有型状态，是因为 `RunHandle` 与后台执行是目标能力；如果 v1 只做前台运行，可以保留借用并省掉 `'static` 约束。

### 7.3 取消、暂停、重试、停滞

`RunControl`：

```rust
pub struct RunControl {
    cancel: CancellationToken,
    paused: AtomicBool,
    notify: Notify,
}
```

- **取消**：每次 agent 调用 `tokio::select!` 监听 `cancel.cancelled()`；工具调用同理。取消后 `pipeline` 的未完成项返回 `Err(Cancelled)`。
- **暂停**：在获取并发许可前 `wait_if_paused()`；已在执行的调用继续完成。暂停只阻止新调用。
- **重试**：区分三类失败——
  - provider 瞬时错误（超时、5xx）：退避后重试；
  - 结构化输出不合法：带校正提示重试；
  - 停滞（超过 `agent_timeout` 无响应）：**从头重跑一个新会话**，最多 `max_attempts` 次。
- 每次重试发 `AgentRetry` 事件，报告中记录 `attempts`。
- 停滞已按"输出空闲超时"实现：`Provider::complete_stream` 把响应拆成 `StreamEvent`，`TurnEngine::with_stall_timeout` 对相邻事件的间隔计时，收到任意事件（文本增量、工具参数分片、keep-alive）即重置；间隔超过阈值返回 `TurnError::Stalled`。不覆盖 `complete_stream` 的后端只有一个 `Finished` 事件，因此该阈值退化为单次往返的墙钟上限。

### 7.4 结构化输出

优先复用现有能力：

- `agent_as::<T>` 用 `schemars` 生成 schema，经 `agnes-agent::schema::sanitize` 后以 Anthropic `output_config` 发送（`crates/agnes-provider/src/anthropic.rs:158`）。
- 每次尝试把上一次的校验错误作为校正提示追加到**同一个子代理历史**中；超过 `structured_retries` 返回 `AgentCallError::InvalidOutput { attempts, message }`。
- 启动前做廉价的自相矛盾检查（例如 `required` 中的键被 `additionalProperties: false` 排除），直接报错，不浪费一次模型调用。
- `agent()` 不发送 schema，返回纯文本。

### 7.5 子代理隔离

每个 `ctx.agent*` 都创建：

- 全新的 `History`（父工作流的历史、父代理的对话都不进入）；
- 由 `AgentSpec` 决定的 system prompt（profile / 工作流指定 / 继承）+ skill 目录；
- 工具集快照（按 `ToolSelection` 过滤后的 registry）；
- 独立的模型与 token 预算；
- 只把**最终文本/JSON + usage** 返回给工作流；中间工具调用只写入运行记录。

这与 JS 版"中间结果留在脚本变量、不进入父上下文"一致。

### 7.6 事件与报告

```rust
#[non_exhaustive]
pub enum WorkflowEvent {
    RunStarted { run_id: RunId, name: String, args_hash: String },
    PhaseStarted { run_id: RunId, phase: Vec<String>, title: String },
    AgentStarted { run_id: RunId, seq: u64, label: String, phase: Vec<String> },
    AgentRetry { run_id: RunId, seq: u64, attempt: u32, reason: RetryReason },
    AgentFinished { run_id: RunId, seq: u64, status: AgentStatus, usage: Usage, duration: Duration },
    RunFinished { run_id: RunId, status: RunStatus, stats: RunStats },
}
```

- `broadcast::Sender<WorkflowEvent>` 供 UI 订阅；同时逐行写 `events.jsonl`。
- `RunReport` 包含：最终输出、每阶段统计、每个 agent 的 label/seq/状态/usage/attempts/耗时、总 usage、是否被截断。
- 父代理的 `Workflow` 工具只把 `RunReport` 的最终输出渲染成文本，中间事件不进入模型上下文。

---

## 8. 持久化与恢复

### 8.1 RunStore 布局

```text
<runs-root>/<project-slug>/<run-id>/
  run.json           # name, version, source_hash, args, started_at, status, output
  events.jsonl
  calls/
    000001-<key-hash>.json
    000002-<key-hash>.json
```

`calls/*.json`：

```json
{
  "seq": 1,
  "key": {
    "prompt_sha256": "...",
    "schema_sha256": "...",
    "opts_sha256": "...",
    "model": "claude-opus-5-5"
  },
  "status": "completed",
  "output": { "kind": "json", "value": ["src/routes/a.ts"] },
  "usage": { "input_tokens": 1200, "output_tokens": 180 },
  "attempts": 1,
  "duration_ms": 4210
}
```

默认根目录：`~/.agnes/projects/...`，可用 `AGNES_RUNS_DIR` 覆盖。文件权限 `0600`。

### 8.2 调用 key

```text
key = sha256(
    model || system_prompt || prompt ||
    schema_json(canonical) || tools_spec_hash || max_output
)
```

`seq` 在每次 `agent*` 调用时由 `AtomicU64` 分配，从 1 开始，**与并发无关**（分配发生在真正发起调用前，顺序由调用方代码决定）。

### 8.3 重放算法

恢复时重新执行工作流函数：

1. 第 `n` 次 `agent*` 调用得到 `seq = n`。
2. 读取 `calls/00000n-*.json`：
   - 不存在 → 正常执行，写入。
   - 存在且 key 一致且状态为 `completed` → 直接返回缓存输出，不调用模型。
   - 存在但 key 不一致 → 执行新调用，覆盖该记录，并**删除所有 `seq > n` 的记录**（后续可能因结果不同而改变）。
   - 状态为 `failed` / `cancelled` → 重新执行。
3. 运行结束写 `run.json`。

因为编排是普通 Rust，只要缓存结果一致，控制流就会走相同分支，从而精确停在中断点之后。若工作流对缓存结果做了 `if` 分支，重放仍然正确，因为返回值完全相同。

### 8.4 源码变更与失效

- `agnes-workflows` 的 `build.rs` 对 `src/` 计算哈希，通过 `env!("AGNES_WORKFLOW_SOURCE_HASH")` 注入。
- `run.json` 记录该哈希与 `WorkflowMeta.version`。
- 恢复时：
  - 哈希一致 → 正常重放。
  - 哈希不一致 → 默认拒绝恢复并提示；`--allow-source-change` 时按 8.3 的 key 校验逐条复用，遇到第一处不匹配就失效后续记录。
- 作者修改编排语义时应递增 `version`，便于 UI 与审计区分。

### 8.5 确定性约束

原生 Rust 无法像 JS 沙箱那样禁用时间/随机数，因此采用"约定 + 静态检查"：

- 工作流代码**不得**读取时钟、随机数、环境变量、文件系统或网络；所有输入通过 `Args` 和子代理结果获得。
- `WorkflowContext` 不暴露 `now()`、`rand()`、`fs`、`env`；需要时间戳时用 `ctx.started_at()`（运行开始时记录并写入 `run.json`）。
- 在 `agnes-workflows` crate 启用 Clippy：

```toml
# 该 crate 的 lib.rs 顶部
#![deny(clippy::disallowed_methods)]
```

```toml
# clippy.toml（工作区级，通过 crate 级 lint 只在工作流 crate 生效）
disallowed-methods = [
  "std::time::SystemTime::now",
  "std::time::Instant::now",
  "std::env::var",
  "std::env::vars",
  "std::fs::read",
  "std::fs::read_to_string",
  "std::fs::write",
  "std::process::Command::new",
]
```

- 工作流 crates 的 PR 需要按"确定性编排"评审；任何副作用都应交给子代理的工具。

> 这是 Rust 方案相对 JS 方案最实质的弱化：确定性从"运行时强制"降为"评审 + lint 保证"。接受这一点是选择原生 Rust 的前提。

---

## 9. 安全与权限

### 9.1 工作流级审批

- 启动前展示：名称、描述、版本、参数、是否首次运行。
- 运行模式沿用宿主：自动 / 手动 / 绕过。
- 父代理通过 `Workflow` 工具发起时，走同一套工具权限判定。
- 后台运行必须实现权限门禁后才允许；v1 可以先只支持前台运行。

### 9.2 代理工具权限

```rust
#[non_exhaustive]
pub enum PermissionMode {
    Plan,              // 只读、不落盘
    ReadOnly,
    WorkspaceWrite,    // 仅工作目录内写
    DangerFullAccess,
}
```

- 工具注册时用 `GuardedTool` 包装：对 `Read`/`Write`/`Edit` 做路径 jail，对 `Bash` 做命令 allow/deny 列表。
- `AgentOpts.permission` 只能**收紧**运行时的上限，不能放宽。
- 工作流本身是可信代码，不经过工具权限；它只能通过子代理产生副作用（约定）。

### 9.3 数据

- 运行目录包含 prompt 与模型输出，按敏感数据对待：`0600`，不自动上传。
- `Debug`/日志中不打印 API key（现有 `ApiKey`/`AnthropicProvider` 已处理）。

---

## 10. 成本与可观测性

- `TurnResult` 增加 `usage: Usage`（当前在 `agnes-turn/src/lib.rs:44` 被丢弃），由 `WorkflowContext` 聚合到运行级和阶段级。
- `RunStats { agents_started, agents_completed, agents_failed, input_tokens, output_tokens, duration }`。
- 达到 `max_total_tokens` 时停止启动新的 agent，返回 `LimitError::TokenBudget`。
- 运行中 agent 数超过阈值（例如 25）时发 `LargeRun` 事件；不做静默限制。
- 每个 agent 的耗时、attempts、usage 写入报告，供 `/workflows` 类视图展示。
- 为 `WorkflowContext` 和调度器加 `tracing` span（`run`、`phase`、`agent`、`provider.request`）。

---

## 11. 对现有 crate 的改动

| crate | 改动 | 原因 |
| --- | --- | --- |
| `agnes-provider` | `impl Provider for Arc<P>`；新增 `ProviderFactory::for_model()` | 并发共享 provider、按调用选模型 |
| `agnes-provider` | 已提供 `complete_stream`（默认包装 `complete`，Anthropic 走 SSE）；重试/退避在 `agnes-workflow` | 进度、停滞检测、成本 |
| `agnes-turn` | `TurnResult` 增加 `usage`；增加 `CancellationToken` 版 `run_with_cancel` | 统计与取消 |
| `agnes-turn` | 暴露接收**拥有型**状态的 `run_once(provider: Arc<dyn Provider>, tools: Arc<ToolRegistry>, history: History, ...)`；现有 `run_with_schema` 只需做所有权调整 | 子代理一次性执行；后台运行时 future 可 `spawn` |
| `agnes-agent` | 新增 `AgentSpec`、`AgentProfile`、`AgentBuilder::from_spec`、`run_once` | 工作流按规格起子代理 |
| `agnes-agent` | 结构化输出重试次数可配置（现在固定 1 次修复，`:225`） | 对齐多次校验 |
| `agnes-tool` | `ToolRegistry::filter(&[&str])`；`GuardedTool`；同 turn 内可选并发执行 | 工具集裁剪与权限 |
| `agnes-tool` | 新增 `Write`/`Edit`/`Bash`/`Glob`/`Grep`（可分阶段） | 让工作流真正能改代码 |
| `agnes-history` | 可选：`Serialize`/`Deserialize` | 会话持久化（工作流重放不依赖它） |
| `agnes-cli` | 新增 `workflow` 子命令 | 运行/恢复/查看 |
| 新 crate | `agnes-workflow`、`agnes-workflow-macros`、`agnes-workflows` | 运行时、宏、具体工作流 |

**建议先做的三个底层修正**（可作为第一个 PR）：

1. `TurnResult` 带上 `usage`；
2. `impl<P: Provider + ?Sized> Provider for Arc<P>`；
3. 提供不借用 `&mut History` 的 `Agent::run_once` / `TurnEngine::run_once`，使 future 可 `'static`。

这三项不做，工作流的并发与统计会一直别扭。

---

## 12. 注册、命令与宿主集成

### 12.1 CLI

```text
agnes workflow list
agnes workflow run <name> --args args.json
agnes workflow run <name> --arg root=src/routes
agnes workflow resume <run-id>
agnes workflow runs
agnes workflow show <run-id>
agnes workflow cancel <run-id>
```

### 12.2 父代理工具

注册一个 `Workflow` 工具：

```json
{
  "name": "Workflow",
  "description": "Run a registered workflow by name.",
  "input_schema": {
    "type": "object",
    "properties": {
      "name": { "type": "string", "enum": ["audit-routes", "fix-typescript"] },
      "args": { "type": "object" }
    },
    "required": ["name"]
  }
}
```

v1 行为：工具调用等待运行结束，返回最终报告。父模型的这一轮会被阻塞，但宿主（TUI）可以持续渲染事件，会话本身仍可响应其它输入（如取消）。

后续若要真正后台化：

- 拆成 `WorkflowStart` / `WorkflowStatus` 两个工具；
- 或由宿主在运行结束时向会话注入一条通知。后者需要 turn 循环支持"运行中注入外部消息"，属于更大的改造，v1 不做。

### 12.3 作者流程（"Claude 写 Rust 工作流"）

1. 父代理（需要 `Read`/`Write`/`Edit`/`Bash`，目前尚未实现）在 `crates/agnes-workflows/src/` 新建模块。
2. 按 `#[workflow]` 模板实现，注册到 `register_workflows!`。
3. 运行 `cargo check` / `cargo test`。
4. 重新构建并启动 `agnes`，新工作流出现在 `agnes workflow list`。
5. 可选：随仓库提供一个 `workflow-authoring` skill，把本 API 摘要发给模型，减少写错。

**这是开发期流程，不是会话内动态执行。** 如果产品要求"用户说一句话，Claude 当场写一个工作流并立即运行"，原生 Rust 无法满足；此时应选附录 B 的 Rhai 或编译加载方案，但运行时设计可以保持不变。

---

## 13. 测试策略

- **单元测试**：工作流是普通 Rust 函数，用 `MockProvider` 脚本化响应，断言编排分支与扇出顺序。
- **编排测试**：提供 `WorkflowHarness`，按 prompt 前缀/标签返回预设结果，不依赖网络。
- **重放测试**：录制一个运行目录，清空 provider 调用，`resume` 后必须返回相同报告，且不产生新的模型请求。
- **确定性测试**：同一输入运行两次，断言 `seq` 序列与调用 key 完全一致。
- **并发测试**：`pipeline` 输入顺序与输出顺序一致；并发上限被遵守；取消后未完成项为 `Err(Cancelled)`。
- **限额测试**：超过 4096 项、1000 次调用、token 预算时返回明确错误。
- **权限测试**：写工具在 `ReadOnly` 下被拒绝；路径逃逸被拒绝。

---

## 14. 里程碑

| 阶段 | 内容 | 退出标准 |
| --- | --- | --- |
| M0 底层修正 | usage、`Arc<P>`、无状态 `run_once`、取消钩子 | 现有测试全绿；新 API 有测试 |
| M1 运行时核心 | `WorkflowContext`、`agent/agent_as`、`pipeline`、限流、事件、`MockProvider` 测试 | 能在测试中跑通扇出 + 归并 |
| M2 子代理规格 | `AgentSpec`/`AgentProfile`、结构化重试、工具裁剪、usage 聚合 | 一个真实审计工作流跑通 |
| M3 持久化与命令 | `RunStore`、重放、`agnes workflow` 子命令、`Workflow` 工具 | 中断后 `resume` 不重复已完成调用 |
| M4 生产化 | 权限门禁、Write/Edit/Bash/Glob/Grep、成本上限、进度视图 | 后台运行有权限边界 |
| M5 可选作者面 | Rhai 前端或编译加载；`workflow-authoring` skill | 不修改运行时即可接入 |

M1 的关键验收：**中间结果不进入父上下文，只返回最终报告**；并发扇出的结果顺序稳定；单项失败不炸整体。

### 14.1 实现进度（2026-12-09）

- **M0 已完成**：`TurnResult.usage`、`impl Provider for Arc<P>`、`History` 为唯一日志且 `Context` 是其视图、`AgentSpec` + 不借用历史的 `run_once`/`run_once_as`。
- **M1 已完成基础部分**：新 crate `agnes-workflow` 提供 `WorkflowContext`、`agent`/`agent_as`、有序 `pipeline`、全局并发信号量、run 级 agent 预算、pipeline 输入上限、`WorkflowEvent` 广播、`RunStats`。
- **M1 取消与预算**：`cancel()` 同时拒绝新调用、取消排队中的调用，并 drop 尚未完成的 turn（连带丢弃 provider 请求；工具副作用可能只完成一部分）；同一轮已经返回结果的 turn 会保留。`max_total_tokens` 在调用准入和拿到并发槽位后各检查一次，超限返回 `TokenBudgetExceeded`；在途调用仍可能把总量推过上限，失败/取消调用的 usage 不计入。
- **M1 重试与超时**：`max_attempts`（默认 3）只重试 transport、HTTP 429、HTTP 5xx 与 timeout；指数退避由 `retry_base_delay` 控制（上限 5s，另加按调用变化的抖动）且退避期间可被取消；`agent_timeout` 限制单次尝试的墙钟时间，超时返回 `AgentCallError::Timeout`。新增 `WorkflowEvent::AgentRetried` 与 `RunStats::retries`（只在退避完成后计数）。重试会从空历史重跑整个 turn，已执行工具的副作用可能重复。超时是挂起上界，不是基于流式进度的停滞检测。
- **M1 流式停滞检测**：`Provider::complete_stream` 返回 `StreamEvent` 流（`Delta`/`Progress`/`Finished`）；`AnthropicProvider` 用 SSE 增量解析文本、tool_use 参数与 usage。`WorkflowLimits::stall_timeout` 经 `AgentSpec::with_stall_timeout` 传入 `TurnEngine`，按事件间隔计时，超时映射为可重试的 `TurnError::Stalled`；不流式的 provider 仍走默认的单个 `Finished`。M1 至此完成，下一步进入 M2。
- **M2 部分完成**：`AgentSpec` 可按调用派生 system prompt；`ProviderFactory` 已接入 `AgentOpts::with_model`，但除 mock 外的具体后端工厂尚未实现；`AgentProfile`、工具裁剪、结构化重试次数配置未做。

---

## 15. 未决问题

1. **"会话内即写即跑"是否是硬需求？** 如果是，原生 Rust 只能作为"预编译工作流目录"，真正的动态层要选 Rhai 或编译加载。
2. `Workflow` 工具是否允许模型传递任意 `args`？需要参数 schema 与权限校验。
3. 工作流是否允许直接调用工具（`ctx.tool(...)`），还是只能通过子代理？v1 建议只走子代理，保持副作用与权限集中。
4. `AgentProfile` 用 Rust 常量还是 TOML？前者类型安全，后者可热改。
5. 二进制升级后 `resume` 的默认策略：拒绝、警告后重放、还是按 key 尽力复用？
6. 运行目录的保留策略与清理命令。
7. 是否需要在 M4 前就提供最小 `Write`/`Bash`，否则多数工作流只能"看"不能"改"。

---

## 附录 A：与 Claude Code JS 工作流语义对照

| JS 版 | Rust 版 | 说明 |
| --- | --- | --- |
| `export const meta = {...}` | `#[workflow(name, description, version)]` | 编译期常量 |
| `agent(prompt, {schema})` | `ctx.agent_as::<T>(prompt, opts)` | 泛型替代运行时 schema |
| `agent(prompt)` | `ctx.agent(prompt, opts)` | 文本输出 |
| `parallel(tasks)` | `tokio::join!` 或 `ctx.pipeline` | 异构用 join，同构用 pipeline |
| `pipeline(items, fn)` | `ctx.pipeline(items, fn)` | 有界并发、保持顺序 |
| `phase(title)` | `ctx.phase(title)` | 返回带阶段标签的克隆 |
| `log(msg)` | `ctx.log(msg)` | 事件 + stderr |
| `args` 全局变量 | 泛型 `Args` 参数 | 反序列化校验 |
| 失败返回 `null` | `Vec<Result<T, E>>` 中的 `Err` | 错误信息保留 |
| `MAX_STRUCTURED_OUTPUT_RETRIES` | `WorkflowLimits::structured_retries` | 默认 5 |
| 16 并发 / 1000 调用 / 4096 项 | `WorkflowLimits` | 可配置 |
| 禁止 `Date.now` / `Math.random` | clippy 规则 + 评审约定 | **强度弱于运行时禁止** |
| 运行结果缓存与重放 | `RunStore` + `seq/key` 重放 | 语义一致 |
| 脚本保存为命令 | 工作流即源文件，可注册为命令 | 无需额外保存 |

---

## 附录 B：备选作者面

### B1. 静态原生 Rust（本方案，推荐 v1）

- 优点：类型安全、零解释器、可测试、性能好、与现有 crate 无缝。
- 缺点：需要编译；无法会话内即时生成；无脚本沙箱。
- 适用：第一方工作流、随产品发布、需要严格审查。

### B2. Rhai / Rune 等嵌入式 Rust 风格脚本

- 优点：运行期可加载、可沙箱、可禁用时间/随机数；语法接近 Rust，满足"不用 JS"。
- 缺点：动态类型，类型安全弱；需要为 `WorkflowContext` 写绑定；错误在运行期暴露。
- 适用：要求 Claude 在会话内写并立即执行工作流。
- 与运行时关系：把 `agent_as` 的参数改为显式 JSON Schema（脚本里传 schema 对象），其余原语不变。

### B3. 编译加载（dylib / 子进程 IPC）

- 优点：真 Rust；运行期加载；可进程隔离。
- 缺点：编译耗时、ABI/版本管理、`unsafe`、跨平台麻烦；错误处理与取消需要 IPC 协议。
- 适用：确实需要"运行期 Rust 代码"且能接受工程复杂度。
- 建议：若做，优先"编译成子进程 + JSON-RPC 回调运行时"，而不是进程内 `dylib`。

### B4. 声明式 TOML + Rust 步骤函数

- 优点：易生成、易校验、无需写控制流。
- 缺点：循环/条件/动态扇出表达力不足，最终会演化成一种新脚本语言。
- 适用：固定流水线，不适合"动态工作流"。

**结论**：v1 选 B1；如果"模型会话内写工作流并立即运行"是产品硬需求，直接选 B2，且本设计中的运行时、存储、事件、权限全部可复用。
