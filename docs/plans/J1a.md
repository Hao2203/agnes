# J1a 实施计划：事件溯源与恢复

> 依据：`DESIGN.md` 的「事实层与读模型」「Turn 生命周期」「上下文策略与摘要能力」「Agent 模型」准则
> 状态：已实施（2026-12-12）。实施偏差见文末「实施记录」。
> 目标版本：0.2
> 不做：`Summarizer` 实现、压缩检查点、下游事件的生产者、预算触发、`RequestContext`（K1）

## 0. 目标

把会话从"内存里的 `History` + `truncate` 回滚"迁移到"事件日志 + 物化读模型"：

- 事件存储成为唯一事实来源：`EventWriter` 追加、`EventReader` 读取；默认 `InMemoryEventLog` 同时实现两者，宿主可持久化。
- `History` 变成带 provenance 的读模型，引擎只做连续的尾追加；有缺口时由策略重建。
- `TurnSession` 封装"日志 + 读模型 + 策略"，`resume`/`reload` 不接收 provider。
- `HistoryPolicy` 拆成 `restore`（纯日志重放）与 `materialize`（turn 内物化）。
- 失败 turn 用恢复后的快照回滚，不再 `truncate(len)`。
- `TurnAborted` 让物化器跳过未完成区间。

完成后 `Agent`/`AgentSpec`/CLI 的行为与今天一致，只是底层换了事实来源。

## 1. 交付物

| # | 交付物 | crate |
| --- | --- | --- |
| 1 | `Seq` / `StoredEvent` / `Event` / `DownstreamEvent` / `AbortCategory` / `EventLogError` | `agnes-history` |
| 2 | `EventReader` / `EventWriter` trait + 私有 dyn 适配 + 公开句柄 + `InMemoryEventLog` + 契约测试 | `agnes-history` |
| 3 | `History` 读模型：`HistoryEntry` / `EntrySource` / `materialized_through` | `agnes-history` |
| 4 | `HistoryPolicy`（`restore`/`materialize`）、`RestoreRequest`、`PolicyCapabilities`、`Summarizer` trait 声明 | `agnes-turn` |
| 5 | `RawHistoryPolicy` | `agnes-turn` |
| 6 | `TurnSession`：`new`/`in_memory`/`in_memory_with_policy`/`resume`/`reload` | `agnes-turn` |
| 7 | `TurnEngine::run`/`run_with_schema` 改为 `&mut TurnSession`；append/flush/尾追加/abort | `agnes-turn` |
| 8 | `TurnError::{Store, Context}` | `agnes-turn` |
| 9 | `Agent` 持有 `TurnSession`；`AgentSpec`/`AgentBuilder` 接线 | `agnes-agent` |
| 10 | 工作流/CLI 编译与行为适配 | `agnes-workflow` / `agnes-cli` |
| 11 | 测试与文档更新 | 全部 |

## 2. 目标 API

### 2.1 `agnes-history`

```rust
pub struct Seq(u64);
impl Seq {
    pub const ZERO: Self;
    pub const START: Self; // 1
    pub const fn get(self) -> u64;
}
impl From<u64> for Seq;

pub struct StoredEvent {
    pub seq: Seq,
    pub recorded_at_millis: i64,
    pub event: Event,
}

pub enum Event {
    TurnStarted,
    UserMessage(Message),
    AssistantMessage(Message),
    ToolResult(Message),
    TurnFinished { turn_start: Seq },
    TurnAborted { turn_start: Seq, category: Option<AbortCategory>, reason: Option<Text> },
    Downstream(DownstreamEvent),
}

#[non_exhaustive]
pub enum AbortCategory {
    Cancelled,
    DeadlineExceeded,
    BudgetExceeded,
    TooManyIterations,
    Provider,
    Internal,
}

pub struct DownstreamEvent {
    pub kind: Text,
    pub payload: serde_json::Value,
}

pub trait EventReader: Send + Sync {
    fn stream_from(&self, after: Seq)
        -> impl Future<Output = Result<EventStream, EventLogError>> + Send;
    fn stream_reverse(&self, before: Option<Seq>)
        -> impl Future<Output = Result<EventStream, EventLogError>> + Send;
    fn latest_seq(&self) -> impl Future<Output = Result<Seq, EventLogError>> + Send;
}

pub trait EventWriter: Send + Sync {
    fn append(&self, event: Event)
        -> impl Future<Output = Result<Seq, EventLogError>> + Send;
    fn flush(&self) -> impl Future<Output = Result<(), EventLogError>> + Send;
}

// 私有对象安全适配（DynEventReader / DynEventWriter）+ 公开句柄
// （EventReaderHandle / EventWriterHandle）；async-trait 只出现在私有层。

pub type EventStream =
    Pin<Box<dyn Stream<Item = Result<StoredEvent, EventLogError>> + Send>>;
```

- `EventStream` 用 `futures_util::stream::Stream`；公开 trait 用 RPITIT + `Send`，`async-trait` 只允许出现在私有对象安全适配层（见 `DESIGN.md` §16.1）。
- `append` 由写端分配 `Seq`；`InMemoryEventLog` 用 `std::sync::Mutex` 保护 `Vec<StoredEvent>`，在锁内克隆快照后立即释放，不跨 `.await` 持锁；`agnes-history` 因此不依赖 tokio。
- `flush` 在 `InMemoryEventLog` 是 no-op。
- `Event` 只含 provider 无关类型；`DownstreamEvent` 的 payload 是 `serde_json::Value`。
- `EventLogError`：`thiserror`，至少 `Unavailable`/`Encoding`/`Backend` 之类的非穷尽错误；读写端共享，turn 层再映射。
- **read-your-writes**：注入同一 `TurnSession` 的读端必须能观察到写端已 append 的 `Seq`；`latest_seq` 单调不减。

### 2.2 `agnes-history` 读模型

```rust
pub struct HistoryEntry {
    pub source: EntrySource,
    pub message: Message,
}

pub enum EntrySource {
    Event(Seq),
    Downstream(Seq),
    Summary { compaction: Seq },
}

pub struct History {
    entries: Vec<HistoryEntry>,
    materialized_through: Option<Seq>,
}

impl History {
    pub fn from_entries(entries: Vec<HistoryEntry>, materialized_through: Option<Seq>) -> Self;
    pub fn context(&self) -> Context<'_>;
    pub fn messages(&self) -> &[Message];
    pub fn entries(&self) -> &[HistoryEntry];
    pub fn materialized_through(&self) -> Option<Seq>;
    pub fn summarized_through(&self) -> Option<Seq>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub(crate) fn push_entry(&mut self, entry: HistoryEntry);
    pub(crate) fn set_materialized_through(&mut self, seq: Seq);
}
```

- 删除 `Marker`、`context_from`、`truncate`、`push`/`push_user_text`/`push_assistant_text` 的公开用法；测试改用 `from_entries` 或 `#[cfg(test)]` 构造器。
- `messages()` 从 entries 派生；`context()` 仍返回 `Context<'_>`。
- `History::clone()` 仍用于 turn 快照。
- `summarized_through` 在 J1a 固定为 `None`；J1b 由 `kernel.compaction@v1` 填充。

### 2.3 `agnes-turn` 策略与能力

```rust
pub struct RestoreRequest<'a> {
    pub turn_start: Seq,
    pub through: Option<Seq>,
    pub trace_id: &'a str,
}

pub struct PolicyCapabilities<'a> {
    pub summarizer: Option<&'a SummarizerHandle>,
    pub trace_id: &'a str,
}

pub trait Summarizer: Send + Sync {
    fn summarize(&self, request: SummarizeRequest<'_>)
        -> impl Future<Output = Result<Summary, SummarizeError>> + Send;
}

// J1a 只声明类型，不提供实现；J1b 实现 ProviderSummarizer。
pub struct SummarizeRequest<'a> {
    pub messages: &'a [Message],
    pub model: &'a str,
    pub max_output_tokens: u32,
    pub idempotency_key: &'a str,
}

pub struct Summary {
    pub text: Text,
    pub model: Text,
    pub usage: Usage,
}

pub enum SummarizeError { /* J1b 填充 */ }

pub trait HistoryPolicy: Send + Sync {
    fn restore(&self, reader: &EventReaderHandle, request: RestoreRequest<'_>)
        -> impl Future<Output = Result<Projection, ContextError>> + Send;

    fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send;
}

pub struct Projection {
    pub entries: Vec<ProjectedEntry>,
    pub superseded: Vec<SeqRange>,
    pub appended: Vec<DownstreamEvent>,
    pub summarized_through: Option<Seq>,
    pub materialized_through: Seq,
    pub usage: Usage,
}

pub struct ProjectedEntry {
    pub source: ProjectedSource,
    pub message: Message,
}

pub enum ProjectedSource {
    Event(Seq),
    Downstream(Seq),
    Appended(usize),
}

pub struct SeqRange { pub start: Seq, pub end: Seq }
```

- J1a 的 `SummarizeError` 可以先是一个空 `#[non_exhaustive]` 枚举 + `Display`，J1b 填变体；或者直接定义完整变体，J1b 只加实现。推荐后者，避免二次破坏。
- `HistoryPolicy` / `Summarizer` 是公开的 RPITIT trait；`TurnSession` / `AgentSpec` 持有 `HistoryPolicyHandle`，`PolicyCapabilities` 持有 `SummarizerHandle`。私有 `DynHistoryPolicy` / `DynSummarizer` 负责对象安全适配，`async-trait` 只出现在私有层。
- 策略只拿 `&EventReaderHandle`，**在类型上无法写日志**；要追加的下游事件只能通过 `Projection.appended` 交给引擎。
- `PolicyCapabilities.summarizer` 在 J1a 恒为 `None`；`RawHistoryPolicy` 不读它。
- `Projection.appended` 在 J1a 恒为空；校验规则只要求"类型正确 + 为空"（J1b 放开）。
- `Trigger`/`MaterializeRequest` 保持现有字段；J1a 的 `Trigger` 为 `TurnStart`、`BudgetPressure`（`BudgetPressure` 暂无调用者）。

### 2.4 `TurnSession`

```rust
pub struct TurnSession {
    history: History,
    reader: EventReaderHandle,
    writer: EventWriterHandle,
    policy: HistoryPolicyHandle,
}

impl TurnSession {
    pub fn new(
        reader: EventReaderHandle,
        writer: EventWriterHandle,
        policy: HistoryPolicyHandle,
    ) -> Self;
    pub fn in_memory() -> Self;
    pub fn in_memory_with_policy(policy: HistoryPolicyHandle) -> Self;
    pub async fn resume(
        reader: EventReaderHandle,
        writer: EventWriterHandle,
        policy: HistoryPolicyHandle,
    ) -> Result<Self, ContextError>;
    pub async fn reload(&mut self) -> Result<(), ContextError>;

    pub fn history(&self) -> &History;
    pub fn reader(&self) -> &EventReaderHandle;
    pub fn writer(&self) -> &EventWriterHandle;
    pub fn into_history(self) -> History;
}
```

- `new` 要求日志为空（`latest_seq == ZERO`）；否则应使用 `resume`。文档注释写明。
- `reader` / `writer` 必须来自同一事件存储或同步副本，满足 read-your-writes；`in_memory()` 用同一个 `Arc<InMemoryEventLog>` 充当两者。
- `resume`：构造 `RestoreRequest { turn_start: latest_seq + 1, through: None, trace_id: "" }`，调用 `policy.restore`，校验规则 1–6/8，替换 history。
- `reload`：同 `resume`，但失败时保持原 history 不变；成功后替换。
- J1a 不引入 `RequestContext`，`trace_id` 用空串；K1 再加。

### 2.5 `TurnEngine`

```rust
impl TurnEngine {
    pub async fn run<P>(
        &self,
        provider: &P,
        tools: &ToolRegistry,
        session: &mut TurnSession,
        system: Option<&Prompt>,
        prompt: &Prompt,
    ) -> Result<TurnResult, TurnError>
    where P: Provider + ?Sized;

    pub async fn run_with_schema<P>(/* 同上 + output_schema */) -> Result<TurnResult, TurnError>;
}
```

内部流程（J1a）：

```
if latest_seq > materialized_through { session.reload()?; }
snapshot = history.clone()
turn_start = append(TurnStarted)
append(UserMessage(prompt))
materialize(TurnStart, { summarizer: None }) -> validate -> append(appended) -> history = projection
loop { provider request; append(AssistantMessage); tools; append(ToolResult) }
append(TurnFinished { turn_start }); flush
```

- 每次 append 后，如果 Seq 连续，推进 `materialized_through`；否则留给策略。
- 失败：`best-effort append(TurnAborted)` + `best-effort flush`，`history = snapshot`，返回原错误；store 错误映射为 `TurnError::Store`。
- `TurnError` 新增 `Store { source: EventLogError }`、`Context { source: ContextError }`；`usage()` 对它们返回 `Usage::default()`。
- 删除 `history.truncate(start)` 的失败回滚。
- 如果 append/flush 失败，turn 失败；`TurnFinished` flush 失败按 DESIGN §3.4 处理。

### 2.6 `agnes-agent`

```rust
pub struct Agent<P> {
    provider: P,
    spec: AgentSpec,
    session: TurnSession,
}

impl<P: Provider> Agent<P> {
    pub async fn run_turn(&mut self, prompt: Prompt) -> Result<TurnResult, TurnError>;
    pub fn history(&self) -> &History;      // session.history()
    pub fn session(&self) -> &TurnSession;
}

impl AgentSpec {
    // 新增
    pub fn with_history_policy(&self, policy: HistoryPolicyHandle) -> Self;
    // 内部
    pub(crate) async fn run_with_session<P>(&self, provider: &P, session: &mut TurnSession, prompt: Prompt)
        -> Result<TurnResult, TurnError>;
}

impl<P: Provider> AgentBuilder<P> {
    pub fn with_event_store(self, reader: EventReaderHandle, writer: EventWriterHandle) -> Self; // 仅空日志
    pub fn with_history_policy(self, policy: HistoryPolicyHandle) -> Self;
    pub fn with_session(self, session: TurnSession) -> Self;
    // 删除 with_history
}
```

- `AgentSpec` 增加 `history_policy: HistoryPolicyHandle`，默认 `RawHistoryPolicy`。
- `AgentSpec::run_once`：`let mut session = TurnSession::in_memory_with_policy(self.history_policy.clone());` 运行后 `AgentRun { result, history: session.into_history() }`。
- `AgentBuilder::build`：优先 `with_session`；否则用 `with_event_store`/内存读写端 + `with_history_policy`/默认策略构造 `TurnSession::new`。传入非空日志时 `build` 无法异步恢复，文档要求宿用 `with_session(TurnSession::resume(...))`。
- `Agent` 的结构化输出路径用同一个 session；修复轮不新建历史。

## 3. 任务顺序

按依赖顺序执行；每步先写测试再改实现（仓库已有 TDD 习惯）。

### 3.1 `agnes-history`：事件类型与日志

文件：`crates/agnes-history/src/lib.rs`（或拆 `event.rs` / `log.rs`）。

- 加依赖：`async-trait`、`futures-util`、`serde`、`serde_json`、`thiserror`；dev 加 `tokio`（`rt`、`macros`）。
- 实现 `Seq`、`StoredEvent`、`Event`、`DownstreamEvent`、`AbortCategory`、`EventLogError`。
- 实现 `EventReader` / `EventWriter` + 私有 `DynEventReader` / `DynEventWriter` + 公开句柄 + `InMemoryEventLog`（`Arc<Mutex<Vec<StoredEvent>>>`；`stream_from` 返回快照，避免持锁跨 await）。
- 测试：
  - `append` 从 `START`=1 递增；`latest_seq`。
  - `stream_from(ZERO)` 正序；`stream_from(seq)` 只返回之后；反向构造顺序不影响读取顺序（store 保证）。
  - 空日志 `latest_seq == ZERO`；`stream_from(ZERO)` 为空。
  - 并发 append 不丢事件（多任务或 join）。
  - read-your-writes：写端 append 后配对读端立即可见；读端没有写方法。

### 3.2 `agnes-history`：`History` 读模型

文件：`crates/agnes-history/src/lib.rs`。

- 引入 `HistoryEntry`/`EntrySource`，内部改为 `Vec<HistoryEntry>` + `materialized_through`。
- 保留 `context()`/`messages()`/`len()`/`is_empty()`/`Clone`；新增 `entries()`/`materialized_through()`/`summarized_through()`/`from_entries`。
- 删除 `Marker`/`context_from`/`truncate`/公开 `push*`；测试改用 `from_entries`。
- 测试：provenance 保序；`materialized_through` 读写；空历史；clone 独立。

### 3.3 `agnes-turn`：策略类型与 `RawHistoryPolicy`

文件：`crates/agnes-turn/src/policy.rs`（新）、`crates/agnes-turn/src/lib.rs`。

- 定义 `RestoreRequest`、`PolicyCapabilities`、`Summarizer`/`SummarizeRequest`/`Summary`/`SummarizeError`、`HistoryPolicy`、`Projection`/`ProjectedEntry`/`ProjectedSource`/`SeqRange`、`Trigger`、`MaterializeRequest`、`ContextError`。
- 实现 `RawHistoryPolicy`：
  - `restore`：从 `Seq::ZERO` 或 `materialized_through` 之后流式读取，按 turn 边界物化；忽略 `Downstream`；未完成/aborted turn 跳过。
  - `materialize`：以 `history` 为已物化前缀，从缺口重建；`appended` 为空；`materialized_through` 取最后读取的 Seq 或 history 当前值。
- 校验函数（J1a 子集）：
  - 来源唯一、Event Seq 递增、superseded 边界、保留的当前 turn 消息逐字相等、工具配对、`appended.is_empty()`（J1b 放开）。
- 测试：空日志、单 turn、多 turn、aborted turn、缺口重建、未知 Downstream 忽略。

### 3.4 `agnes-turn`：`TurnSession`

文件：`crates/agnes-turn/src/session.rs`（新）。

- 实现 `new`/`in_memory`/`in_memory_with_policy`/`resume`/`reload`/accessors。
- `resume` 的 `turn_start = latest_seq + 1`（空日志 `START`）；`through = None`。
- 测试：恢复 = 全量重放；空日志恢复为空；`reload` 失败保持原 history（用一个会失败的读端或策略）。

### 3.5 `agnes-turn`：引擎迁移

文件：`crates/agnes-turn/src/lib.rs`。

- `run`/`run_with_schema` 参数 `&mut History` → `&mut TurnSession`。
- 内部 `run_inner` 改为通过 session 读写：`session.reader()`、`session.writer()`、`session.history_mut()`（crate 私有）。
- 每次对话事件 append；尾追加连续时推进 `materialized_through`。
- 失败：`TurnAborted` best-effort + 快照回滚；删除 `truncate`。
- `TurnError` 增加 `Store`/`Context`，更新 `usage()`、`Display`、测试匹配。
- 在 `TurnStart` 调用 `policy.materialize`，构造 `MaterializeRequest`（`model: provider.model().as_str()`、`max_output_tokens`、`turn_start`）。
- 测试：现有 turn 测试迁移到 `TurnSession::in_memory`；新增事件序列断言（TurnStarted…TurnFinished、TurnAborted）。

### 3.6 `agnes-agent`：Agent/AgentSpec/Builder

文件：`crates/agnes-agent/src/lib.rs`、`crates/agnes-agent/src/spec.rs`。

- `Agent` 字段 `history` → `session: TurnSession`；`run_turn` 调 `spec.run_with_session`。
- `AgentSpec` 增加 `history_policy: HistoryPolicyHandle`；`run_once`/`run_once_as`/`run_once_with_schema` 用 `TurnSession::in_memory_with_policy`。
- `run_with_history`/`run_as_with_history` 改为接收 `&mut TurnSession`（命名改为 `run_with_session`，保持 `pub(crate)`）。
- `AgentBuilder` 删除 `history` 字段和 `with_history`；新增 `event_store`（reader/writer 句柄对）/`history_policy`/`session` 字段与 setter；`build` 组装 session。
- 测试：现有 Agent 测试改用默认 session；新增"两次 turn 共享 session"、"resume 后继续"。

### 3.7 工作流与 CLI

- `agnes-workflow`：`AgentSpecRunner` 继续用 `AgentSpec::run_once`；如内部直接构造 `History`，改为 `TurnSession::in_memory_with_policy`。`SubagentRunner` 签名暂不加 `RequestContext`（K1）。
- `agnes-cli`：`main.rs` 若用 `AgentBuilder::with_history` 则删除；默认 session 即可。REPL 的 `Agent` 跨 turn 保持同一 session。
- `agnes-cli` 的 `observer.rs` 不变；`Approver` 在 J1a 保持不变。K1 将改为 `ApprovalPolicy` + `ToolRegistry::authorize` / `AuthorizedCall`（见内核契约 §8.2）。

### 3.8 文档与门禁

- 更新 `CLAUDE.md` 的 Design document 段落指向 `DESIGN.md` / `docs/plans/J1a.md`。
- 两份决策日志头部加"目标设计见 DESIGN.md"。
- 跑全部门禁（§6）。

## 4. 文件级改动

| crate | 文件 | 改动 |
| --- | --- | --- |
| `agnes-history` | `Cargo.toml` | 加 `async-trait`/`futures-util`/`serde`/`serde_json`/`thiserror`；dev `tokio` |
| `agnes-history` | `src/lib.rs` 或 `src/event.rs` | `Seq`/`StoredEvent`/`Event`/`DownstreamEvent`/`AbortCategory`/`EventLogError`/`EventReader`/`EventWriter` + 句柄/`InMemoryEventLog` |
| `agnes-history` | `src/lib.rs` | `HistoryEntry`/`EntrySource`/`History` 重构 |
| `agnes-turn` | `Cargo.toml` | 加 `async-trait` 到正式依赖（若尚未） |
| `agnes-turn` | `src/policy.rs`（新） | 策略/投影/能力类型 + `RawHistoryPolicy` + 校验 |
| `agnes-turn` | `src/session.rs`（新） | `TurnSession` |
| `agnes-turn` | `src/lib.rs` | 引擎签名与 append/flush/abort/快照；`TurnError` |
| `agnes-agent` | `src/lib.rs` | `Agent` 持 session；`AgentBuilder` 新 setter，删 `with_history` |
| `agnes-agent` | `src/spec.rs` | `history_policy`；`run_once*` 用 session；内部 run helper |
| `agnes-workflow` | `src/context.rs` / `src/runner.rs` | 适配 `AgentSpec::run_once`；如直接构造 History 则改 session |
| `agnes-cli` | `src/main.rs` | 去掉 `with_history`；默认 session；REPL 保持 session |
| 文档 | `DESIGN.md` / `docs/plans/J1a.md` / 两份旧文档 | 链接与状态 |

## 5. 测试清单

| 测试 | 断言 |
| --- | --- |
| 读写端契约 | append 递增；stream 正序/增量；flush 幂等；空日志；读端无写方法 |
| read-your-writes | 写端 append 后配对读端立即可见；`latest_seq` 单调不减 |
| 并发 append | 无丢失、Seq 唯一 |
| `History` provenance | 条目来源正确；clone 独立 |
| `RawHistoryPolicy::restore` | 全量重放；aborted 区间跳过；未知 downstream 忽略 |
| `RawHistoryPolicy::materialize` | 缺口重建；不重复当前 turn 事件；`appended` 为空 |
| `TurnSession::resume` | 空/非空日志；`turn_start` 正确；恢复失败不写日志 |
| `TurnSession::reload` | 失败保持原 history；成功后刷新 |
| 引擎成功 | TurnStarted…TurnFinished；`turn_start` 匹配；Seq 连续 |
| 引擎失败 | TurnAborted；history 回快照；工具副作用不撤销 |
| provider 失败 | `TurnError::Provider` + usage；abort 事件 |
| store 失败 | `TurnError::Store`；快照回滚 |
| 尾追加缺口 | 不推进 `materialized_through`；下次 `reload` 重建 |
| `Agent` 跨 turn | 同一 session；第二次请求看到第一次历史 |
| `AgentSpec::run_once` | 每次新 session；不泄漏 |
| 结构化修复轮 | 两个 turn；usage 相加；同一 session |
| CLI smoke | `--provider mock --print "hi"` 仍工作 |
| 文档门禁 | `cargo doc` 无警告 |

## 6. 验收标准

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
cargo run -q -p agnes-cli -- --provider mock --print "hi"
```

全部通过；现有测试语义不变；新增测试覆盖 §5。

## 7. 风险与开放问题

1. **`History` 的公开构造**：删除 `push*` 会影响 `agnes-turn`/`agnes-agent` 测试与可能的宿主代码。J1a 是 0.2 破坏窗口，直接删；测试改用 `from_entries` 或 `#[cfg(test)]` 辅助。
2. **异步 trait 形态与 `Send`**：公开的 `EventReader` / `EventWriter` 用 RPITIT 并声明 `Send`；对象安全适配只在私有 `Dyn*` trait 里，`async-trait` 不进入公开 API。`InMemoryEventLog` 的 `stream_from` 返回快照流，避免持锁跨 await。
3. **`TurnSession::new` 接非空日志**：文档要求空日志；`run` 的 `latest_seq > materialized_through` 预检查兜底，但 `new` 不主动读取。若宿主误用，`run` 会 `reload`，行为正确但有额外扫描。
4. **aborted turn 的判定**：J1a 只按 `TurnFinished`/`TurnAborted` 与"当前 turn"区分；崩溃遗留的未完成 turn 按 aborted 处理。`TurnAborted.category` / `reason` 可为空，恢复只依赖区间边界。
5. **`Summarizer` 空枚举**：J1a 声明但无实现；如果 `SummarizeError` 是空枚举，`match` 不可达。J1b 填变体时是破坏性变更；0.2 内允许，但要在 J1a 的文档注明。
6. **`with_event_store` 非空日志**：`build` 不能 async 恢复；文档明确"仅空日志"，非空用 `with_session(TurnSession::resume(...))`。
7. **工作流子代理的事件日志**：J1a 让 `AgentSpec::run_once` 用独立内存 session；工作流 `RunLog` 仍独立，不做会话级持久化。若宿主需要子代理会话日志，J1b/K1 再扩展 `SubagentRunner`。

## 8. 建议提交拆分（jj）

1. `agnes-history`：事件类型 + `EventReader`/`EventWriter` + 私有适配/句柄 + `InMemoryEventLog` + 测试。
2. `agnes-history`：`History` provenance + test 重构。
3. `agnes-turn`：策略类型 + `RawHistoryPolicy` + 校验。
4. `agnes-turn`：`TurnSession`。
5. `agnes-turn`：引擎迁移 + `TurnError` + 测试。
6. `agnes-agent`：Agent/AgentSpec/Builder 迁移。
7. `agnes-workflow` / `agnes-cli`：编译与行为适配。
8. 文档：`DESIGN.md` 状态、`docs/plans/J1a.md`、旧文档头部、`CLAUDE.md`。

每步独立可编译、测试通过；最后一步不再改代码。

## 9. 实施记录（2026-12-12）

- `agnes-history`、`agnes-turn`、`agnes-agent`、`agnes-workflow`、`agnes-cli` 全部迁移完成；全工作区 `fmt`/`clippy -D warnings`/`test`/`rustdoc` 与 CLI smoke 通过。
- `AgentRun`/`StructuredAgentRun` 仍返回 `History`（由 `TurnSession::into_history` 得到），不暴露一次性 session；工作流与 CLI 行为不变。
- `TurnSession::append`/`materialize`/`replace_history` 为 `pub(crate)`，仅引擎使用；公开面保持 §2.4 的形状。
- `RawHistoryPolicy` 采用全量重放（O(n)），未做增量优化；aborted/未完成 turn 按 turn 边界丢弃，当前 turn 保留。
- 提交合并为一个实现提交（计划 §8 的拆分仅作建议；单文件跨阶段拆分无法在 jj 非交互模式下安全完成）。
- 评审修正（2026-12-12）：
  - `RestoreRequest.through` 现在生效，`RawHistoryPolicy::replay` 在 `through` 处停止。
  - `validate_projection` 补齐规则 1–6/8：跨来源 Seq 唯一、superseded 区间记账、当前 prompt 与当前 turn 内容逐字保留、工具 use/result 配对；`materialize` 传入当前 turn 的内存事件做 4/5 校验，`restore` 无当前 turn 时跳过 4/5。
  - `TurnFinished` 已写入后 flush 失败时不再追加无效的 `TurnAborted`；日志为准，下一次 `resume`/`reload` 对账。
  - 修复轮失败时把首轮 usage 并入 `TurnError`（新增 `TurnError::with_added_usage`）。
  - `EntrySource` 去掉 `Serialize`/`Deserialize`：内部标签 + 整数 newtype 的组合在 serde 下无法工作；J1a 不承诺 provenance 的落库格式，持久化需求出现时再设计（J1b/K2）。
  - store/recovery 早期失败现在也向观察者发 `AgentEvent::Error`；`AgentBuilder` 会把显式策略同步到预构建 spec。
