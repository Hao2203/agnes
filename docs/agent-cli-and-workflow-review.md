# Agnes：Agent CLI 与工作流设计评审（决策版）

> 状态：v1 范围已冻结；S1 + S2 + S3-light 已实施（2026-12-11 核对）
> 架构准则：见根目录 `DESIGN.md`；本文件是决策日志，保留 Q1–Q32 与当时的取舍。
> 日期：2026-12-10（§1 为设计时快照，不代表 HEAD）
> 决策来源：本轮设计评审与逐项确认（Q1–Q32）
> 范围：`agnes-*` 全部 crate，以及 HEAD 中的 `docs/workflow-design.md`
> 目标：用本项目实现 agent CLI，v1 支持「手动编写工作流」；「agent 编写自动化工作流」放 v2
> 后续：后端服务嵌入需求与事件溯源内核契约见 `docs/backend-agent-kernel.md`；本文 v1 决策保持不变
> J1a（事件日志 + 物化 History + TurnSession + Agent/引擎集成）已于 2026-12-12 实施，见 `docs/plans/J1a.md`

---

## 0. 执行摘要

### v1 要交付

- **可用的 agent CLI**：行式流式 REPL、`--print`/JSON 非交互、读写代码、权限审批、项目配置。
- **手写工作流的完整闭环**：`Workflow` trait、显式 registry、`agnes workflow list/run`、主代理的 `Workflow` 工具、只写不读的运行日志。
- **多后端基础**：Anthropic Messages、OpenAI-compatible（Chat Completions）、Mock；请求级模型；能力声明；prompt caching。

### v1 明确不做

agent 在会话内编写并执行工作流、会话持久化/resume、RunStore/replay、全屏 TUI、模型 fallback、Bedrock/Vertex、`AgentProfile`、`Task` 工具、自定义宏、MCP、hooks。

### 三条最关键的架构修正

1. **运行时与作者面之间加 `SubagentRunner`**：`WorkflowContext` 不再直接绑定 `AgentSpec` + `ProviderFactory`，为 v2 的可解释作者面留出替换点。
2. **工作流作者面用普通 trait + 显式注册**：不引入 `#[workflow]` 宏，也不引入 `register_workflows!`；宏以后只作为语法糖。
3. **重放键从全局 `seq` 改为显式调用 key**（v1.1）：`seq` 在并发、取消、预算拒绝下会漂移，不能作为重放主键。

---

## 1. 现状快照

> 以下是 2026-12-10 设计时的快照，不代表 HEAD。HEAD 已实现 S1–S3-light：工具为 6 个，已有流式 `AgentEvent`/`TurnObserver`、请求级模型、能力声明与 prompt caching。当前内核尚未实现 `docs/backend-agent-kernel.md` 的 J1/K1。以代码与 `CLAUDE.md` 为准。

### 1.1 已具备

| 能力 | 位置 | 说明 |
| --- | --- | --- |
| Provider 抽象 | `crates/agnes-provider/src/provider.rs:137` | `async_trait`、`Send + Sync`、Anthropic/Mock、SSE 流式 |
| 单轮工具循环 | `crates/agnes-turn/src/lib.rs` | 请求 → 工具 → 回灌 → 最终回答，迭代上限 |
| 结构化输出 | `crates/agnes-agent/src/lib.rs`、`spec.rs` | schemars 生成 schema，一次修复 |
| 无状态子代理 | `crates/agnes-agent/src/spec.rs:174` | `run_once` / `run_once_as`，每次空历史 |
| 工作流运行时 | `crates/agnes-workflow/src/context.rs` | `agent` / `agent_as` / 有序 `pipeline`、并发信号量、取消、重试、事件、统计 |
| 限额 | `crates/agnes-workflow/src/limits.rs` | agent 数、pipeline 项数、token、超时、停滞 |
| Skills | `crates/agnes-skill`、`agnes-agent/src/skill_tool.rs` | SKILL.md 发现、目录注入、`Skill` 工具 |
| 工具 | `crates/agnes-tool` | 设计时只有 `Read`；HEAD 为 6 个，registry 构造期校验 |

### 1.2 尚未具备

- 工作流定义/注册/参数 schema/运行记录：crate 内没有 `Workflow` trait、registry、`RunId`、`RunStore`。
- 交互式 CLI、权限、hooks、MCP、核心写工具。
- turn 层的流式回调与工具生命周期事件。
- prompt caching、请求级模型、能力声明、上下文估算。

> HEAD 已完成前两项与 turn 层事件、请求级模型、能力声明、prompt caching；上下文估算仍未实现。

---

## 2. v1 范围冻结

### 2.1 三个交付阶段

| 阶段 | 内容 | 退出标准 |
| --- | --- | --- |
| **S1 turn 开缝** | `TurnObserver`、流式增量、工具生命周期事件、`AgentEvent` schema、`TurnError` 携带 usage、事务式 turn | 能流式跑完一轮；失败 turn 回滚历史；成本可记账 |
| **S2 CLI harness** | 行式 REPL + `--print`、6 个核心工具、`Approver`、路径 jail、Bash 策略、项目配置、内存会话、prompt caching、OpenAI-compatible 适配器 | 能真实读写代码、执行命令并经审批；`--output-format stream-json` 可用 |
| **S3-light 工作流** | `Workflow` trait、`ErasedWorkflow`、registry、`register_all`、`agnes workflow list/run`、`Workflow` 工具、只写运行日志、`SubagentRunner` 缝 | 手写工作流可经 CLI 与主代理运行；运行日志落盘；不做 replay |

S1 是 S2 与 S3-light 的共同前置；S3-light 的 trait/registry 部分可在 S1 后与 S2 并行。

### 2.2 v1 边界

> **v1 = S1 + S2 + S3-light**
> 包含手写工作流的作者面与运行入口，不包含 agent 编写、持久化重放、会话恢复。

| 版本 | 内容 |
| --- | --- |
| **v1** | 上述三个阶段 |
| **v1.1** | RunStore + 显式 key 重放 + `runs/show/cancel`；`SessionStore` + resume/fork；`/compact`；`AgentProfile` + `Task`；hooks；MCP；tracing；USD 预算 |
| **v2** | agent 在会话内编写并执行工作流（JSON DSL 或嵌入式 JS，未定）；沙箱；Bedrock/Vertex；plugins/marketplace |

---

## 3. 决策记录

### 3.1 范围与里程碑

| 编号 | 决策 | 结论 |
| --- | --- | --- |
| Q1 | 主线 | CLI-first；S1 为共同前置；第一个可用里程碑 = S1 + S2 |
| Q2 | agent 编写工作流 | v1 不做；手写 Rust 工作流是 v1 唯一作者面；agent 编写推 v2 |
| Q7 | v1 终点 | CLI + 最小进程内 Workflow 能力；**Q29 上调为：作者面 + CLI + Workflow 工具** |
| Q29 | 手写工作流入口 | `Workflow` trait/描述符/registry + CLI `list/run` + 主代理 `Workflow` 工具；前台；无 replay/resume |
| Q30 | 注册方式 | 独立 `agnes-workflow-preset` crate + **显式 `register_all(&mut registry)`**；不使用宏 |
| Q31 | 运行记录 | v1 写 `run.json` + `events.jsonl`（只写不读）；replay/resume 放 v1.1 |
| Q32 | 作者面宏 | **v1 仅 trait，手写 `impl`**；`#[workflow]` 宏 v1.1 作为语法糖 |
| Q10 | 会话持久化 | v1 不做；仅内存会话；`--resume`/`SessionStore`/fork 放 v1.1 |

### 3.2 CLI 与集成面

| 编号 | 决策 | 结论 |
| --- | --- | --- |
| Q4 | 交互形态 | 行式流式 REPL + `--print`/JSON；不做全屏 TUI |
| Q21 | 输出契约 | 稳定 `AgentEvent` NDJSON schema；`--output-format text\|json\|stream-json` |
| Q22 | 配置来源 | 环境变量 + CLI 参数 + 可选 `.agnes/config.toml`；不做 user/local 分层 |
| Q23 | 上下文压缩 | v1 用最近一次 `usage.input_tokens` 估算，接近上限告警、超限报错；`/compact` 放 v1.1 |
| Q16 | 失败 turn | 事务式回滚历史到 turn 开始；工具副作用不回滚但明确报告 |

### 3.3 工具与权限

| 编号 | 决策 | 结论 |
| --- | --- | --- |
| Q8 | 默认权限 | `workspace-write`：工作区内编辑自动允许，`Bash` 与工作区外访问需审批；`--permission-mode plan\|read-only\|workspace-write\|danger` |
| Q17 | 审批抽象 | `Approver` trait，执行工具前调用，返回 `Allow / AllowForSession / Deny`；静态策略先过滤；交互 CLI 是一个实现，分类器/决策模型以后实现同一 trait |
| Q9 | 核心工具 | `Read` / `Write` / `Edit` / `Bash` / `Glob` / `Grep` |
| Q18 | Bash 边界 | 仅 Unix；`bash -c`（无则 `sh -c`）；显式 cwd、继承环境、无 stdin；120s 超时；杀进程组；输出合并截断 30KB；每次审批；无静态黑名单 |
| Q19 | 路径边界 | canonicalize 后校验；拒绝 `..` 与 symlink 逃逸；`--add-dir` 追加根；读写默认 jail |
| Q27 | 工具输出/预览 | 输出仍为 `Text`；`Tool` 增加 `is_read_only` / `requires_approval` / `preview() -> Option<ToolPreview>`（Text/Diff） |
| Q6 | 重试与副作用 | 首个非只读工具执行后禁用自动重试，错误上抛；改写 `max_attempts` 语义 |
| Q5 | 工作流工具权限 | 工作流只能经子代理使用工具，不提供 `ctx.tool` |

### 3.4 Provider

| 编号 | 决策 | 结论 |
| --- | --- | --- |
| Q3 | 抽象范围 | 多后端抽象 + 请求级 model + 能力声明；fallback 部分按 Q13 推迟 |
| Q11 | 后端清单 | Anthropic Messages + OpenAI-compatible（Chat Completions）+ Mock；Bedrock/Vertex 推迟 |
| Q12 | model 位置 | 放进 `CompletionRequest`；provider 只持凭证与端点 |
| Q13 | fallback | **v1 不做** FallbackChain |
| Q14 | 能力差异 | 声明能力（tools / streaming / structured output / prompt cache / thinking），按需校验 |
| Q24 | 不支持时 | tools/streaming 缺失 → 报错；结构化输出无原生 schema → prompt + 解析（复用修复），标记 degraded；缓存按后端；thinking 缺失则忽略 |
| Q15 | prompt caching | 进 v1；Anthropic 显式断点，OpenAI-compatible 自动/无；`CompletionRequest.system` 改为 block 列表 |
| Q26 | OpenAI 适配面 | 仅 Chat Completions：tools/tool_calls、SSE delta、`response_format.json_schema`（能力允许时）、缓存自动/无、reasoning 忽略或透传 |

### 3.5 工作流

| 编号 | 决策 | 结论 |
| --- | --- | --- |
| Q20 | v1 Workflow 工具 | 进程内 `WorkflowRegistry`；入参 `{name, args}` 按 schemars 校验；前台执行返回输出 + stats；运行前一次审批；子代理继承宿主权限；默认隐藏，`--workflows` 显式开启 |
| Q25 | AgentProfile | v1 不做；v1.1 出现 `Task`/子代理类型时，用 `.agnes/agents.toml` |
| Q28 | 重放键（v1.1） | 显式调用 key（label + prompt/schema/tools hash + model + 同名序号），作者可 `AgentOpts::key()` 覆盖；`run.json` + `events.jsonl` + `calls/<key-hash>.json`；源码哈希不一致默认拒绝 resume |

---

## 4. 设计问题与修正

| 问题 | 现象 | 决策 | 落点 |
| --- | --- | --- | --- |
| 作者面未解耦 | `WorkflowContext` 直接持有 `AgentSpec` + `ProviderFactory`（`context.rs:114`） | 引入 `SubagentRunner` trait | S1/S3-light |
| 缺工作流对象 | 无 `Workflow` trait、registry、参数 schema | trait + `ErasedWorkflow` + `WorkflowRegistry` + `register_all` | S3-light |
| 流式被丢弃 | `TurnEngine::complete` 丢弃 `Delta`（`lib.rs:267`、`:297`） | `TurnObserver` + `AgentEvent` | S1 |
| 重试重复副作用 | 失败整轮重跑（`context.rs:377`） | 首个非只读工具后禁用自动重试 | S1/S2 |
| `seq` 重放漂移 | `AtomicU64` 分配（`context.rs:498`），并发/取消/预算会改变编号 | 显式调用 key | v1.1 |
| usage 失真 | `TurnError` 无 usage；失败/超时 token 丢失 | `TurnError` 携带 usage；每次请求记账 | S1 |
| 预算非硬上限 | 只在准入与拿槽后检查（`context.rs:540`） | 在途 turn 可被中止；预算检查下沉到每次请求 | S1 |
| model 绑在 provider | `ProviderFactory::for_model` 只能重建 provider | model 进 `CompletionRequest` | S2 |
| system 是 `&str` | 无法表达 `cache_control`（`provider.rs:17`） | 改为 block 列表 | S2 |
| 权限缺失 | 无审批、无路径 jail、无 Bash 策略 | `Approver` + jail + Bash 策略 | S2 |
| Tool 元数据缺失 | 只有 name/description/schema/call（`tool.rs:13`） | 加只读、审批、预览 | S1/S2 |
| 事件模型太薄 | 无 `RunId`、无 run/phase 生命周期（`event.rs:22`） | `AgentEvent` + `run.json`/`events.jsonl` | S1/S3-light |
| 失败 turn 留半截历史 | 先压用户消息再执行（`lib.rs:197`） | 事务式回滚 | S1 |

---

## 5. 关键接口草案

> 草案用于固定契约，不追求最终签名；`async_trait` 与 `schemars::schema_for!` 是库自带宏，不新增自定义 proc-macro。

### 5.1 TurnObserver 与 AgentEvent

> 勘误（2026-12-11）：实施时没有采用下面的拆分回调，而是统一的
> `TurnObserver::on_event(&AgentEvent)`（见 `crates/agnes-turn/src/observer.rs`）。
> `AgentEvent` 的实际变体以该文件为准。本节保留为评审时的草案。

```rust
pub trait TurnObserver: Send + Sync {
    fn on_delta(&self, text: &str) {}
    fn on_tool_start(&self, call: &ToolCall) {}
    fn on_tool_end(&self, record: &ToolCallRecord) {}
    fn on_usage(&self, usage: Usage) {}
}
```

```rust
#[non_exhaustive]
pub enum AgentEvent {
    SessionStarted { session_id: String, model: String },
    AssistantDelta { text: String },
    ToolStarted { id: String, name: String, input: Value },
    ApprovalRequested { id: String, preview: Option<ToolPreview> },
    ToolFinished { id: String, output: String, is_error: bool },
    Usage { input_tokens: u32, output_tokens: u32 },
    TurnFinished { stop_reason: StopReason },
    Error { message: String },
    Result { text: String },
}
```

`--output-format stream-json` 时逐行输出以上事件；REPL 用同一套事件做渲染。

### 5.2 Approver

```rust
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: ApprovalRequest<'_>) -> Approval;
}

pub enum Approval {
    Allow,
    AllowForSession,
    Deny(Text),
}

pub struct ApprovalRequest<'a> {
    pub tool: &'a str,
    pub input: &'a Value,
    pub read_only: bool,
    pub workspace: &'a Path,
    pub preview: Option<ToolPreview>,
}
```

静态策略（路径 jail、只读、Bash 命令策略）先于 `Approver` 执行；`AllowForSession` 按「工具 + 规范化命令前缀 / 路径 glob」缓存。分类器、决策模型以后实现同一 trait。

### 5.3 Tool

> K1 目标签名以 `docs/backend-agent-kernel.md` §8.2 为准（`call/preview` 带 `&RequestContext`，`name/description -> &str`）。本节是 v1 评审草案。

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn input_schema(&self) -> Value;
    fn is_read_only(&self) -> bool;
    fn requires_approval(&self) -> bool;
    fn preview(&self, _input: &Value) -> Option<ToolPreview> { None }
    async fn call(&self, input: Value) -> Result<Text, ToolError>;
}
```

`ToolPreview` 只保留 `Text` 与 `Diff` 两种；结构化多模态输出放 v1.1。

### 5.4 Provider 请求与能力

```rust
pub struct CompletionRequest<'a> {
    pub model: Option<&'a ModelId>,      // 请求级模型
    pub system: &'a [SystemBlock],       // 支持 cache_control
    pub messages: Context<'a>,
    pub tools: &'a [ToolSpec],
    pub max_tokens: u32,
    pub output_schema: Option<&'a Value>,
    pub extensions: &'a ExtensionMap,    // provider 专有字段透传
}

#[non_exhaustive]
pub enum Capability {
    Tools,
    Streaming,
    StructuredOutput,
    PromptCache,
    Thinking,
}
```

`Provider` 增加能力查询；不支持的硬能力返回明确错误，结构化输出可降级为 prompt + 解析并在结果中标记 degraded。

### 5.5 Workflow（无宏）

```rust
pub struct WorkflowMeta {
    pub name: &'static str,
    pub description: &'static str,
    pub version: u32,
    pub phases: &'static [&'static str],
}

#[async_trait]
pub trait Workflow: Send + Sync + 'static {
    type Args: DeserializeOwned + JsonSchema + Send;
    type Output: Serialize + Send;

    const META: WorkflowMeta;

    async fn run(
        &self,
        ctx: WorkflowContext,
        args: Self::Args,
    ) -> Result<Self::Output, WorkflowError>;
}
```

```rust
#[async_trait]
impl<W: Workflow> ErasedWorkflow for W {
    fn meta(&self) -> &'static WorkflowMeta { &W::META }

    fn args_schema(&self) -> Value {
        serde_json::to_value(schemars::schema_for!(W::Args)).unwrap()
    }

    async fn run_erased(&self, ctx: WorkflowContext, args: Value) -> Result<Value, WorkflowError> {
        let args = serde_json::from_value(args)?;
        Ok(serde_json::to_value(W::run(self, ctx, args).await?)?)
    }
}
```

作者侧：

```rust
struct AuditRoutes;

#[async_trait]
impl Workflow for AuditRoutes {
    type Args = AuditArgs;
    type Output = AuditReport;

    const META: WorkflowMeta = WorkflowMeta {
        name: "audit-routes",
        description: "Audit every route handler for missing auth checks",
        version: 1,
        phases: &["Review"],
    };

    async fn run(&self, ctx: WorkflowContext, args: AuditArgs)
        -> Result<AuditReport, WorkflowError> { /* ... */ }
}
```

注册侧（`agnes-workflow-preset/src/lib.rs`）：

```rust
pub fn register_all(registry: &mut WorkflowRegistry) {
    registry.register(AuditRoutes);
    registry.register(FixTypescript);
}
```

### 5.6 SubagentRunner

```rust
#[async_trait]
pub trait SubagentRunner: Send + Sync {
    async fn run(&self, request: SubagentRequest) -> Result<SubagentOutput, AgentCallError>;
}
```

`SubagentRequest` 是可序列化的调用描述（prompt、schema、tools、model、system、label、max_output…），`WorkflowContext` 只依赖它。原生 Rust、v2 的 DSL/JS 都调用同一原语。

---

## 6. 对照 Claude Agent SDK 的功能矩阵

| 能力 | Claude Agent SDK | Agnes v1 | 计划 |
| --- | --- | --- | --- |
| 交互式流式 REPL | 有 | ✅ | — |
| Headless JSON / NDJSON | 有 | ✅ | — |
| 会话持久化 / resume / fork | 有 | ❌ | v1.1 |
| 权限模式 / allow-deny / `canUseTool` | 有 | ✅ `Approver` | 分类器 v1.1 |
| 核心工具 Write/Edit/Bash/Glob/Grep | 有 | ✅ 6 个 | — |
| 工作流定义 / 运行 | Workflow 工具 | ✅ trait + registry + CLI + 工具 | — |
| RunStore / replay | — | ❌（只写日志） | v1.1 |
| Hooks | 有 | ❌ | v1.1 |
| MCP | 有 | ❌ | v1.1/v2 |
| 子代理 / `Task` / profile | 有 | ❌（仅工作流子调用） | v1.1 |
| Skills | 有 + plugins | ⚠️ 发现 + `Skill` 工具 | 插件 v2 |
| 结构化输出 | 有 | ✅ | — |
| Prompt caching | 有 | ✅ Anthropic 显式 | — |
| Thinking / effort | 有 | ⚠️ 透传/忽略 | v1.1 |
| 预算 / 成本 | token + USD | ✅ token；usage 精确记账 | USD v1.1 |
| 设置分层 + 项目记忆 | 有 | ⚠️ 仅项目配置 | v1.1 |
| 上下文压缩 | 有 | ⚠️ 估算 + 告警 | `/compact` v1.1 |
| 模型 fallback | 有 | ❌ | 推迟 |
| 沙箱 | 有 | ❌ | v2 |
| 多后端 | 部分 | ✅ Anthropic + OpenAI-compatible | Bedrock/Vertex v2 |
| 可观测性 tracing | — | ❌ | v1.1 |
| agent 编写工作流 | 动态 JS | ❌ | v2 |

---

## 7. 里程碑与验收

### S1：turn 开缝

- `TurnObserver` 与 `AgentEvent` schema 落定。
- `TurnEngine` 暴露 `Delta`，不再在 `complete()` 内吞掉。
- `TurnError` 携带已消耗 usage；每次 provider 返回即记账。
- 事务式 turn：失败时回滚历史到 turn 开始。
- `SubagentRunner` 接口定义。

**验收**：MockProvider 能流式跑完一轮；失败 turn 后 `history` 长度与 turn 前一致；失败前的 usage 可见。

### S2：CLI harness

- 行式 REPL、`--print`、`--output-format text|json|stream-json`。
- 6 个工具 + 路径 jail + Bash 策略 + `ToolPreview`。
- `Approver` trait + 交互式实现 + `--permission-mode`。
- `.agnes/config.toml` + 环境变量 + CLI 参数。
- 内存会话；token 估算与告警。
- `CompletionRequest` 加 model + system blocks；Anthropic prompt caching；OpenAI-compatible 适配器；能力声明。
- 失败 turn 回滚。

**验收**：用真实模型完成「读文件 → 生成 diff → 审批 → 写入 → 运行检查」；`--print --output-format stream-json` 可被脚本消费；未审批的 `Bash` 被拒绝。

### S3-light：工作流

- `Workflow` trait、`ErasedWorkflow`、`WorkflowRegistry`、`register_all`。
- `agnes workflow list/run`，args 走 schemars 校验。
- 主代理 `Workflow` 工具，默认隐藏，`--workflows` 开启；运行前一次审批。
- `run.json` + `events.jsonl`（只写不读）。
- 重试语义：首个非只读工具后不再自动重试。
- `SubagentRunner` 接入 `WorkflowContext`。

**验收**：仓库内至少一个手写工作流，既能 `agnes workflow run` 运行，也能被主代理通过 `Workflow` 工具调用；运行日志可查；中断后不提供 resume（明确报错）。

---

## 8. v1.1 与 v2 规划

### v1.1

- RunStore + 显式 key 重放 + `runs/show/cancel`。
- `SessionStore` + resume/fork。
- `/compact` 手动摘要。
- `AgentProfile`（`.agnes/agents.toml`）+ `Task` 工具。
- Hooks、MCP、tracing、USD 预算。
- `#[workflow]` 宏（纯语法糖，运行时不变）。
- 模型 fallback（若确有需求）。

### v2

- agent 在会话内编写并执行工作流：JSON DSL（推荐默认）或嵌入式 JS（表达力不足时）。
- 沙箱、Bedrock/Vertex、plugins/marketplace。

> 后端服务嵌入需求会把 `EventLog`、上下文压缩、`tracing`、USD 预算中的一部分提前到内核 J1/K1；`SessionStore` 的角色由 `EventLog` 承担。CLI 接入节奏不变。见 `docs/backend-agent-kernel.md`。

---

## 9. 未决事项

1. **v2 作者面**：JSON DSL 还是嵌入式 JS —— Q2 推迟，二者未决。
2. **fallback 设计**：若做，按「请求级、本 turn 粘性、下 turn 重试主模型」。
3. **`/compact` 的摘要策略与触发阈值**。
4. **模型上下文窗口表的来源与更新方式**（缺失时用保守值）。
5. **v1.1 `Task` 工具与 `AgentProfile` 的交互**。
6. **Workflow 运行前审批展示哪些预算项**。
7. **headless 退出码约定**（成功 / 运行错误 / 用法错误 / 权限拒绝 / SIGINT）。
8. **OpenAI Responses API 是否在 v1.1 支持**。

---

## 附录：关键文件索引

> 行号会随代码演进漂移；以符号名和文件为准。

| 主题 | 文件 |
| --- | --- |
| 消息模型 | `crates/agnes-message/src/` |
| Provider trait / 请求结构 | `crates/agnes-provider/src/provider.rs:15`、`:137` |
| Anthropic 后端与 SSE | `crates/agnes-provider/src/anthropic.rs` |
| 单轮循环 / 流消费 | `crates/agnes-turn/src/lib.rs:197`、`:267`、`:297` |
| Agent 规格与一次执行 | `crates/agnes-agent/src/spec.rs:54`、`:174` |
| 工作流运行时 | `crates/agnes-workflow/src/context.rs` |
| 调用选项 | `crates/agnes-workflow/src/context.rs:19` |
| 事件 | `crates/agnes-workflow/src/event.rs:22` |
| 限额 | `crates/agnes-workflow/src/limits.rs` |
| 工作流作者面 / registry | `crates/agnes-workflow/src/workflow.rs` |
| 子代理缝 `SubagentRunner` | `crates/agnes-workflow/src/runner.rs` |
| 运行日志 `run.json` / `events.jsonl` | `crates/agnes-workflow/src/run_log.rs` |
| 仓库自带工作流（`review-files`） | `crates/agnes-workflow-preset/src/lib.rs` |
| CLI 工作流运行器 / `Workflow` 工具 | `crates/agnes-cli/src/workflows.rs` |
| 工具 trait / registry | `crates/agnes-tool/src/tool.rs:13`、`registry.rs` |
| CLI 入口 | `crates/agnes-cli/src/main.rs:37` |
