# Agnes：后端 Agent 内核与事件溯源契约

> 状态：定稿，待实施（J1a → J1b → K1）
> 日期：2026-12-11
> 前置文档：`docs/agent-cli-and-workflow-review.md`（v1 CLI/工作流决策，已冻结）
> 需求：后端服务嵌入 agent 工具库，对外提供**数据分析**与**客服**能力；工具需能调用后端 API、访问数据库
> 范围：`agnes-*` 内核 crate；`agnes-cli` 只做签名与生命周期适配，不新增服务端入口

---

## 0. 执行摘要

### 结论

内核可以作为嵌入式 agent 工具库使用：provider 抽象、单轮工具循环、工具注册、审批、事件流、结构化输出、工作流都已具备。数据分析和客服的领域能力通过自定义 `Tool` 接入，不需要改内核。

作为后端库，当前缺少的不是“更多工具”，而是**会话事实来源**与**运行时护栏**。本文件把这两件事定义成内核契约，并给出分阶段落地方案。

### 三层模型

| 层 | 类型 | 职责 | 生命周期 |
| --- | --- | --- | --- |
| 事实层 | `EventLog` / `Event` / `Seq` | 追加式记录全部事件，唯一事实来源 | 会话级；宿主提供，默认内存 |
| 读模型 | `History` | 物化后的上下文来源，只保留能派生上下文的条目 | 内存；可快照、可恢复 |
| 策略 | `HistoryPolicy` | 无状态；流式读日志，输出新的 `History` 投影 | `Arc` 共享，可替换 |

核心事件 = 消息 + turn 标记；下游事件 = `Downstream { kind, payload }`。核心不解释压缩、不关心是否发生压缩，只校验**当前 turn 如何影响上下文**。

### 三条主线

1. **事实层可持久化**：`EventLog` 一次写一条、`flush` 作为持久化边界、Stream 读取。默认 `InMemoryEventLog`，宿主可实现 SQL/Redis/file。
2. **上下文可派生、可裁剪**：`History` 只是物化读模型；`HistoryPolicy` 决定保留、摘要、替代哪些事件，压缩状态以 `Downstream` 事件写回日志。
3. **运行时受控**：`RequestContext`（trace/deadline/cancellation/extensions）贯穿 Tool、Approver、Observer；turn 超时/取消、工具超时、工具结果上限、token 预算、错误分类与共享 HTTP 客户端。

### 不做

HTTP 服务框架、鉴权、限流、计费、租户模型、RAG/向量库、SQL/HTTP 安全策略、沙箱、MCP。内核**不处理单租户还是多租户**；这些是宿主职责，本文件只定义内核与宿主的边界（见 §9）。

### 版本计划

| 阶段 | 目标 | 是否破坏 API |
| --- | --- | --- |
| **J1a** | `EventLog` + 核心事件 + 物化 `History` + 默认 raw 策略 + `TurnAborted` 回滚 + Agent/引擎集成 | 是（0.2） |
| **J1b** | `Downstream` 事件 + 投影校验 + 预算触发 + 假压缩策略端到端 | 增量 |
| **K1** | `RequestContext`、Tool/Approver/Observer 签名、超时/取消、结果上限、预算、错误分类、共享 client、工作流/CLI 取消 | 是（0.2） |
| **K2** | 反应式 `ContextOverflow` 压缩、`RetryingProvider`、prompt 缓存、tracing、工具筛选 | 增量 |
| **K3** | 并行工具、动态工具、压测与基准 | 增量 |

---

## 1. 需求与边界

### 1.1 典型请求形态

```
HTTP 请求
  → 鉴权：得到 tenant / user / session
  → 选定或创建该会话的 EventLog
  → 载入/物化 History（策略从日志流式读取）
  → 组装本次可用工具（租户绑定的 DB 池、API 客户端、知识库检索）
  → 驱动 agent turn（流式事件推给 SSE/WebSocket）
  → 持久化事件、usage、审计记录
  → 返回最终答案或结构化结果
```

两个关键事实：

- **工具是共享代码，资源是请求级的**。`QueryDatabase` 的实现可以全局只有一份，但连接池、只读账号、行级过滤必须按租户解析。
- **模型输出不可信，工具输出也不可信**。用户消息、数据库行、API 响应都会进入模型上下文；内核不做提示注入防护，宿主与工具作者负责。

### 1.2 场景对照

**数据分析**

| 环节 | 需要的能力 | 内核支持 |
| --- | --- | --- |
| 生成/执行 SQL | 自定义 `QueryDatabase` 工具、请求级只读连接 | `Tool` + `RequestContext.extensions` |
| 多步分析 | 单 agent 工具循环，或固定 `Workflow` 流水线 | 已具备 |
| 结果整形 | 结构化输出（表格/图表数据/结论） | `run_turn_as` |
| 大结果控制 | 工具结果上限、分页、行数限制 | K1 引擎级上限 + 工具内部策略 |
| 长分析会话 | 历史持久化、上下文压缩 | `EventLog` + `HistoryPolicy` |
| 成本控制 | turn 级 token 预算、超时 | K1 |

**客服**

| 环节 | 需要的能力 | 内核支持 |
| --- | --- | --- |
| 多轮对话 | `Agent` + `TurnSession` | 已具备（J1 改造后） |
| 知识库检索 | 自定义 `SearchKnowledge` 工具 | `Tool`；RAG 本身不在本项目 |
| 工单/CRM 操作 | 自定义工具 + 审批策略 | `Tool` + `Approver` + 上下文 |
| 意图/字段抽取 | 结构化输出 + 修复轮 | `run_turn_as` |
| 会话恢复 | 持久化 `EventLog` + 策略物化 | 宿主实现 EventLog |
| 长会话上下文 | 压缩/摘要 | `HistoryPolicy` |
| 租户隔离 | 上下文 + 工具内策略 | 内核只提供机制；隔离由宿主/工具保证 |
| PII 与审计 | 事件脱敏、审计日志 | 事件可 serde；脱敏是宿主职责 |

### 1.3 内核负责

| 能力 | 落点 |
| --- | --- |
| 事件日志契约、核心事件、Seq、默认内存实现 | `agnes-history`（J1a） |
| 物化 `History`、turn 标记回滚 | `agnes-history` + `agnes-turn`（J1a） |
| 上下文策略缝、投影校验、默认 raw 策略 | `agnes-turn`（J1a/J1b） |
| 请求上下文、取消、截止时间 | `agnes-runtime`（K1） |
| 把上下文传给工具、审批器、观察者 | `agnes-tool` / `agnes-turn`（K1） |
| turn/工具超时、结果上限、token 预算 | `agnes-turn`（K1） |
| 错误分类（可重试/不可重试） | `agnes-provider`（K1） |
| 共享 HTTP 客户端 | `agnes-provider`（K1） |
| 工作流取消传播、CLI SIGINT 适配 | `agnes-workflow` / `agnes-cli`（K1） |

### 1.4 宿主负责

- HTTP/gRPC 入口、鉴权、租户解析、限流、计费。
- 会话串行化：同一会话同一时间只有一个活跃 turn（内核的 `EventLog` 是单写者模型）。
- 持久化 `EventLog` 的实现、键设计、加密、保留策略。
- 数据库连接池、只读账号、行级安全、statement timeout、SQL 白名单。
- 后端 API 的域名 allowlist、凭据管理、SSRF 防护、幂等键。
- RAG/向量库、工单系统、CRM 集成。
- PII 脱敏、审计留存、合规。
- 决定是否重试整个 turn；K2 之前内核不重试 provider 请求。

---

## 2. 为什么是事件溯源

旧的 `History` 是 `Vec<Message>`，turn 失败用 `truncate(start)` 回滚。它带来三个问题：

1. **压缩与回滚冲突**：如果压缩在 turn 中途删掉旧消息，`start` 失效；如果只允许 turn 边界压缩，单 turn 工具循环仍可能撑爆上下文。
2. **持久化格式耦合**：让 `History` 派生 serde 会把一种内部形状变成落库契约；换压缩策略就要迁移数据。
3. **压缩不可扩展**：内核若内置“删最老 N 轮”，就没法换成分层摘要、工具结果清理、按 token 预算裁剪等策略；内核还会被迫理解压缩。

事件溯源把三者拆开：

- **日志是事实**：全部事件（含失败 turn 的起始标记、压缩记录）追加写入；失败 turn 用 `TurnAborted` 标记，物化时跳过整个区间。
- **History 是派生**：内存里只保留当前策略裁剪过的、能派生上下文的条目；回滚用 turn 起点快照，不依赖下标。
- **策略是可替换的下游代码**：压缩怎么发生、什么时候发生、摘要怎么写，内核都不理解；它只校验策略交回来的投影没有丢事件、没有破坏当前 turn。

---

## 3. 事实层：EventLog

### 3.1 核心类型

```rust
/// 单调递增的事件序号，1-based，由 EventLog 分配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Seq(u64);

impl Seq {
    /// 日志开始之前的位置，用于 `stream_from(Seq::ZERO)`。
    pub const ZERO: Self = Self(0);
    /// 第一条事件的序号。
    pub const START: Self = Self(1);
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredEvent {
    pub seq: Seq,
    pub event: Event,
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// 一个 turn 开始；本事件的 Seq 即 turn 起点。
    TurnStarted,
    /// 用户消息（本轮 prompt 或更早的对话）。
    UserMessage(Message),
    /// 模型回复，可能包含 tool_use。
    AssistantMessage(Message),
    /// 工具结果，按引擎现有形状合并为一条 user 消息。
    ToolResult(Message),
    /// turn 正常结束。
    TurnFinished { turn_start: Seq },
    /// turn 失败或被取消；物化时跳过 turn_start..本事件。
    TurnAborted { turn_start: Seq },
    /// 下游事件：内核不解释 kind/payload。
    Downstream { kind: Text, payload: Value },
}
```

- 核心事件只表达“发生了什么消息/哪个 turn 开始或结束”，不表达“为什么压缩”“压缩成什么”。
- `Downstream` 的 `kind` 由策略命名（建议带版本，如 `compact.summary@v1`），`payload` 由策略定义。内核只负责持久化与回放。
- 核心事件 serde 在核内；下游 payload 的版本/信封由宿主负责。**不要**把内核事件格式当成跨服务协议。

### 3.2 trait

```rust
#[async_trait]
pub trait EventLog: Send + Sync {
    /// 追加一个事件，返回 store 分配的 Seq。
    async fn append(&self, event: Event) -> Result<Seq, EventLogError>;

    /// 持久化边界：调用返回后，appended 事件应当已经落盘。
    async fn flush(&self) -> Result<(), EventLogError>;

    /// 正向流：只产出 seq > after 的事件，按 Seq 升序。
    fn stream_from<'a>(&'a self, after: Seq)
        -> BoxStream<'a, Result<StoredEvent, EventLogError>>;

    /// 反向流：产出 seq < before 的事件（before 为 None 则从最新开始），按 Seq 降序。
    fn stream_reverse<'a>(&'a self, before: Option<Seq>)
        -> BoxStream<'a, Result<StoredEvent, EventLogError>>;

    /// 当前最新 Seq；空日志返回 None。
    async fn latest_seq(&self) -> Result<Option<Seq>, EventLogError>;
}
```

### 3.3 写入语义

- **一次一个事件**：`append` 只接受一个 `Event`，返回分配的 `Seq`。没有批量接口。
- **可见性**：`append` 返回后，同一 store 实例的读者立即可见；`flush` 不改变可见性，只保证持久化。
- **持久化边界**：引擎只在 turn 成功/失败边界调用 `flush`。崩溃可能丢失未 flush 的事件；该 turn 按未完成处理。
- **单写者**：一个 `EventLog` 实例对应一个会话；同一时刻只有一个引擎在写。宿主负责串行化同一会话的并发请求；store 可以用内部锁或 CAS 实现，但内核不提供会话锁。
- **`&self` + 内部可变性**：引擎写、策略读共享同一个 `Arc<dyn EventLog>`。默认 `InMemoryEventLog` 用 `std::sync::Mutex<Vec<StoredEvent>>`，`agnes-history` 不引入 tokio。

### 3.4 读取语义

- `stream_from(after)` 用于增量物化：从上次 `materialized_through` 之后读。
- `stream_reverse(before)` 用于定位策略自己最新的压缩记录：先找到最后一条 `Downstream`，再从其 `through + 1` 正向读，避免重启时全量重放。
- 调用方按预算提前停止（`take_while` / `take`）；traits 不提供分页，流本身就是增量。
- 流是**快照式**的：开始流式读取时看到的前缀不会被后续 `append` 改变；引擎在等待策略时不会写日志，因此一次物化看到的是一致的。
- `latest_seq` 给校验提供上界；它不与流构成事务，只作为“当前已知的最新”。

### 3.5 默认实现与会话边界

```rust
pub struct InMemoryEventLog { /* Mutex<Vec<StoredEvent>> */ }

impl InMemoryEventLog {
    pub fn new() -> Self;
    pub fn events(&self) -> Vec<StoredEvent>; // 测试/审计用快照
}
```

- `flush` 为 no-op（数据已在内存）。
- 一个 `EventLog` 实例就是一个会话；内核**不**在事件里写 session/tenant ID。宿主要关联会话，就在构造/查找 `EventLog` 时按 session key 做，不改变事件形状。
- 进程重启后，内存日志丢失；这是本阶段的明确限制。持久化实现由宿主提供，K2 可附一个参考实现。

### 3.6 错误

```rust
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum EventLogError {
    #[error("event log unavailable: {message}")]
    Unavailable { message: Text },
    #[error("event encoding failed: {message}")]
    Encoding { message: Text },
    #[error("event log backend failed: {message}")]
    Backend { message: Text },
}
```

K1 只对 store 错误分类，不自动重试；宿主决定是整轮重试还是让请求失败。

### 3.7 序列化与版本

- `Event`、`Seq`、`StoredEvent` 派生 serde；`Message` / `ContentBlock` / `Text` 已有 serde。
- `History` **不**派生 serde，也不承诺落库格式；持久化的是事件日志，不是物化结果。
- `Downstream` 的 `payload` 是 `serde_json::Value`；策略自己负责版本字段与向后兼容。宿主若把事件转发到外部系统，自己在信封里加版本/来源。

---

## 4. 读模型：History

### 4.1 形状

```rust
pub struct History {
    entries: Vec<HistoryEntry>,
    messages: Vec<Message>,              // provider 视图缓存
    materialized_through: Option<Seq>,
    summarized_through: Option<Seq>,
}

pub struct HistoryEntry {
    pub source: EntrySource,
    pub message: Message,
}

#[non_exhaustive]
pub enum EntrySource {
    /// 核心消息事件。
    Event(Seq),
    /// 下游事件派生出的消息，例如压缩摘要。
    Downstream(Seq),
}
```

- `messages()` / `context()` 与今天一致：provider 只看到连续的 `Message`。
- `entries()` 暴露 provenance；`materialized_through()` 是最后并入的事件 Seq；`summarized_through()` 是策略的提示（最后一条摘要覆盖到哪里），内核不解释。
- `History` 的**消息顺序**与 provenance 的 Seq 顺序不一定一致：压缩摘要是后追加的事件（Seq 较大），但消息位置在保留的尾部之前。校验只要求 `Event` 条目之间 Seq 严格递增，`Downstream` 条目不参与该顺序。
- 旧的 `Marker` / `truncate` / `push_user_text` / `push_assistant_text` 被替换；失败回滚用 turn 起点快照（见 §6）。`messages()`、`context()`、`len()`、`is_empty()` 保留。

### 4.2 构造与替换

```rust
impl History {
    pub fn new() -> Self;
    /// 由引擎/策略构造：消息缓存从 entries 派生。
    pub fn from_entries(
        entries: Vec<HistoryEntry>,
        materialized_through: Option<Seq>,
        summarized_through: Option<Seq>,
    ) -> Self;

    pub fn messages(&self) -> &[Message];
    pub fn context(&self) -> Context<'_>;
    pub fn entries(&self) -> &[HistoryEntry];
    pub fn materialized_through(&self) -> Option<Seq>;
    pub fn summarized_through(&self) -> Option<Seq>;
}
```

- 引擎只有在**校验通过**后才用策略的 `Projection` 替换当前 `History`。
- 失败时用 turn 起点的 `History::clone()` 恢复；这比按消息数截断正确，因为压缩可能重排了旧条目。
- 读模型不跨进程共享；持久化由 `EventLog` 承担。

---

## 5. 策略层：HistoryPolicy

### 5.1 trait 与类型

```rust
#[async_trait]
pub trait HistoryPolicy: Send + Sync {
    /// 物化/裁剪上下文。允许调用 provider 生成摘要。
    async fn materialize(
        &self,
        history: &History,
        log: &dyn EventLog,
        request: MaterializeRequest<'_>,
        provider: &dyn Provider,
    ) -> Result<Projection, ContextError>;
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// turn 开始，第一次 provider 请求之前。
    TurnStart,
    /// 请求边界检测到上下文预算压力。
    BudgetPressure,
}

pub struct MaterializeRequest<'a> {
    pub trigger: Trigger,
    /// 当前 turn 的起点 Seq；用于区分“当前未完成 turn”和“崩溃遗留的 aborted turn”。
    pub turn_start: Seq,
    pub model: &'a str,
    pub max_output_tokens: u32,
    pub context_budget: Option<u64>,
}

pub struct Projection {
    /// 完整的新读模型，按消息顺序排列。
    pub entries: Vec<ProjectedEntry>,
    /// 被摘要/裁剪替代的事件区间；引擎检查账本自洽。
    pub superseded: Vec<SeqRange>,
    /// 策略希望追加的下游事件；引擎按索引解析为 Seq。
    pub appended: Vec<Event>,
    /// 最后一条摘要覆盖到的 Seq（提示）。
    pub summarized_through: Option<Seq>,
    /// 本次策略调用中 provider 摘要请求的用量。
    pub usage: Usage,
}

pub struct ProjectedEntry {
    pub source: ProjectedSource,
    pub message: Message,
}

#[non_exhaustive]
pub enum ProjectedSource {
    Event(Seq),
    Downstream(Seq),
    /// 索引 `Projection::appended`；引擎追加后解析为 `Downstream(Seq)`。
    Appended(usize),
}

pub struct SeqRange {
    pub start: Seq,
    pub end: Seq, // inclusive
}
```

- **策略无状态**：压缩历史、摘要位置、覆盖范围都以 `Downstream` 事件存在日志里；策略实例可被多个会话共享。
- `AgentSpec` 持有 `Arc<dyn HistoryPolicy>`；默认 `RawHistoryPolicy` 只物化、不压缩、不调用 provider。
- 策略从 `history` 增量物化，也可从 `log` 重建；`materialized_through` 之后的缺口由策略流式补齐。
- `Projection::appended` 在**校验通过前不会写入日志**；非法投影不会留下下游事件。
- K1 会给 `materialize` 增加 `context: &RequestContext`（破坏性变更，允许）。

### 5.2 调用时机

| 时机 | Trigger | 说明 |
| --- | --- | --- |
| turn 开始，第一条 provider 请求前 | `TurnStart` | 压缩历史、恢复缺失事件 |
| 工具循环中，下一次请求前估算超预算 | `BudgetPressure` | 允许压缩当前 turn 已产生的工具结果 |
| provider 返回上下文超长（K2） | `Overflow`（K2 新增） | 反应式压缩后重试一次 |

- 不是每个请求都调用策略。引擎对自己产生的新事件做**尾追加**（消息 + provenance），只在上述边界调用策略。
- 引擎在等待策略时不会写日志，因此策略看到的是稳定前缀。
- 如果预算压力下策略无法再压缩，引擎照常发请求；provider 可能返回 `ContextOverflow`（K2 处理）。

### 5.3 默认策略

`RawHistoryPolicy`：

- 原样返回 `history` 的条目；
- 若 `materialized_through` 之后还有事件（重启/缺口），按 turn 区间流式读取并追加；
- `appended` 为空，`superseded` 为空，`usage` 为默认值；
- 不调用 provider。

### 5.4 恢复与流式读取

```
after = materialized_through.unwrap_or(Seq::ZERO)
buffer = []
for event in log.stream_from(after):
    TurnStarted               -> buffer = [start = seq]
    User/Assistant/ToolResult -> buffer.push(message)
    Downstream                -> 策略按自己的 payload 生成摘要消息
    TurnFinished(start)       -> commit buffer
    TurnAborted(start)        -> drop buffer
EOF:
    open buffer 保留 iff start == request.turn_start
    否则视为 aborted（崩溃/未完成）
```

- 一个 turn 的事件在内存里最多缓冲一轮；不会把整个日志载入。
- aborted turn 内的 `Downstream` 也一起丢弃；下次物化自动修正。
- 策略可用 `stream_reverse` 先找自己最后一条压缩记录，从其 `through + 1` 开始正向读，避免重启时全量重放。
- 没有终止标记的 turn 视为 aborted；唯一例外是 `request.turn_start` 指向的当前 turn。

### 5.5 压缩策略的约束

内核不规定策略怎么压缩，但投影必须满足 §7 的校验。对实现者的建议：

1. **在模型请求边界压缩**（turn 开始、预算压力、反应式超长），不要在工具执行中途改历史。
2. 以**完整 turn 段**或**完整工具配对**为单位替代；不要留下孤立的 `tool_result`。
3. **最新 prompt 不可替代**，必须逐字保留。
4. 摘要消息建议用 `role = User` 且带明确前缀（如 `[conversation summary]`），避免某些后端对首条消息角色的限制。
5. 摘要请求是一次独立的 provider 调用；其 `Usage` 通过 `Projection.usage` 计入 turn。
6. 原始 transcript 永远留在日志里；摘要只是读模型的替代，不是删除事实。

### 5.6 失败与回退

- 摘要 provider 调用失败时，由策略决定：返回未压缩投影，或返回 `ContextError::Policy` 让 turn 失败。内核不静默降级。
- 策略返回非法投影 → `ContextError::InvalidProjection`，turn 失败，当前 `History` 保持 turn 起点快照。
- 流式读取失败 → `ContextError::Store` / `TurnError::Store`。

---

## 6. Turn 生命周期

### 6.1 成功

```
snapshot = history.clone()
turn_start = append(TurnStarted)
append(UserMessage(prompt))                 -> history.tail
materialize(Trigger::TurnStart)             -> validate -> append(appended) -> history = projection
loop:
    provider request(history.context())
    append(AssistantMessage)                -> history.tail
    if final 且非截断:
        append(TurnFinished { turn_start }); flush; return
    execute tools
    append(ToolResult(msg))                 -> history.tail
    if budget pressure:
        materialize(Trigger::BudgetPressure) -> validate -> append -> history = projection
```

- 尾追加同步推进 `materialized_through`。
- `flush` 只在 turn 成功/失败边界调用。
- 纯文本 + `MaxTokens` 是失败 turn；结构化输出 + `MaxTokens` 是成功 turn，由 `TurnResult::parse` 报截断。

### 6.2 失败

```
best-effort append(TurnAborted { turn_start })
best-effort flush
history = snapshot            // 不是 truncate(len)
emit Error + usage
return 原错误（store 失败则 TurnError::Store）
```

- 用快照而非按消息数截断：mid-turn 压缩可能重排旧条目，`truncate` 回滚不正确。
- 已 append 的事件留在日志；`TurnAborted` 让物化器跳过整个区间。abort 标记写不进去也没关系：未终止 turn 按 aborted 处理。
- 失败后尽量把恢复的 `History` 的 `materialized_through` 推进到 `TurnAborted` 的 Seq；否则下一次物化会重放并丢弃该区间（正确，但多一次扫描）。
- 工具副作用不撤销（现有语义）。

### 6.3 存储失败

- `append` / `flush` / `stream` 失败 → `TurnError::Store` / `ContextError::Store`。
- turn 失败、`History` 回滚；日志中可能留下部分事件，物化器按未完成 turn 处理。
- `TurnFinished` 写入或 flush 失败时，turn 不宣称成功，返回 `Store`；宿主按“存储不可用”处理（重载/对账）。
- 内核不做 store 重试；K2 之后宿主可基于 typed error 决定。

### 6.4 可见性与崩溃

- `append` 立即可见，`flush` 才保证持久化。
- 崩溃丢未 flush 事件：该 turn 没有 `TurnFinished`，恢复时按 aborted 处理。
- 如果 store 自行持久化了未 flush 的事件，恢复时看到的就是实际写入的内容；日志是事实，读模型据此重建。

---

## 7. 校验与信任边界

引擎在替换 `History` **之前**校验 `Projection`（`Appended` 事件尚未写入；失败不会留下下游事件）：

1. **来源唯一**：每个 `Seq` 最多出现一次；`Appended(usize)` 索引有效且不重复。
2. **事件顺序**：`Event` 条目的 Seq 严格递增；`Downstream` 条目不参与该顺序（摘要天然后写前放）。
3. **覆盖记账**：`superseded` 区间有序、不重叠、`start <= end`、上界不超过 `latest_seq`；保留的 `Event(Seq)` 不得落在任何被替代区间内。内核不逐条回读验证旧区间确实存在——信任策略。
4. **最新 prompt**：当前 turn 的 `UserMessage` 必须逐字保留，不能被替代或改写。
5. **当前 turn 内容相等**：当前 turn 内仍保留的 `Event(Seq)`，其消息必须与引擎内存中的事件逐字相等。旧事件只做结构校验，不比对内容。
6. **工具配对**：对投影后的消息序列，每个 assistant `tool_use` 后必须紧跟一个 user 消息，`tool_result` 集合与 id 完全匹配；不得有孤儿 `tool_result`；工具结果消息只能出现在这种位置。
7. **形状**：非空、最后是 user/工具结果消息、角色顺序符合 provider 约束（与现状一致）。

为什么没有 `read_range`：本契约选择“结构 + 信任”。内核不为了验证旧事件内容回读整个日志；这既避免 O(history) 校验，也承认策略是宿主/下游的可信代码。代价是：策略声明的旧事件内容与替代区间不被逐条核对。

**信任边界**：

- 策略能读到全部事件（含敏感数据），必须与宿主有同样的数据权限。
- 内核不验证旧事件内容、不验证摘要正确性、不解释 `payload`。
- 策略声明“替代了哪些 Seq”是断言；内核只检查账本自洽，不回读事实层。
- 当前 turn 与最新 prompt 是例外：它们在内存里，内核可以逐字比对。

### 错误类型

```rust
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ContextError {
    #[error("event log failed: {message}")]
    Store { message: Text },
    #[error("invalid context projection: {message}")]
    InvalidProjection { message: Text },
    #[error("context policy failed: {message}")]
    Policy { message: Text },
}
```

`TurnError` 增加：

```rust
Store   { message: Text, usage: Usage },
Context { message: Text, usage: Usage },
```

---

## 8. 运行时护栏（K1）

### 8.1 RequestContext

新叶子 crate `agnes-runtime`。**内核不处理租户**，所以不定义 tenant/subject/session 字段；宿主把身份、连接池、事务句柄等放进 `extensions`。

```rust
#[derive(Clone)]
pub struct RequestContext {
    trace_id: Option<Text>,
    deadline: Option<Instant>,
    cancellation: Cancellation,
    extensions: Extensions,
}

impl RequestContext {
    pub fn new() -> Self;
    pub fn with_trace_id(self, trace_id: impl Into<Text>) -> Self;
    pub fn with_deadline(self, deadline: Instant) -> Self;
    pub fn with_extension<T: Any + Send + Sync>(self, value: T) -> Self;

    pub fn trace_id(&self) -> Option<&Text>;
    pub fn deadline(&self) -> Option<Instant>;
    pub fn remaining(&self) -> Option<Duration>;
    pub fn cancellation(&self) -> &Cancellation;
    pub fn extension<T: Any + Send + Sync>(&self) -> Option<Arc<T>>;
}

#[derive(Clone)]
pub struct Cancellation { /* tokio::sync::watch::Sender<bool> */ }

impl Cancellation {
    pub fn new() -> Self;
    pub fn cancel(&self);
    pub fn is_cancelled(&self) -> bool;
    pub async fn cancelled(&self);
}
```

- `Clone` 共享同一个取消信号；`extensions` 用 `Arc<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>`，克隆共享资源。
- 默认 `RequestContext` 无 deadline、未取消、无扩展。
- `Extensions` 不序列化、不写日志，避免把凭据/句柄泄漏到审计。

### 8.2 Tool / Approver / Observer

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;              // 原为 &'static str
    fn description(&self) -> &str;       // 原为 &'static str
    fn input_schema(&self) -> Value;
    fn is_read_only(&self) -> bool { false }
    fn requires_approval(&self) -> bool { !self.is_read_only() }

    async fn preview(
        &self,
        context: &RequestContext,
        input: &Value,
    ) -> Option<ToolPreview> { None }

    async fn call(
        &self,
        context: &RequestContext,
        input: Value,
    ) -> Result<Text, ToolError>;
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(
        &self,
        context: &RequestContext,
        request: ApprovalRequest<'_>,
    ) -> Approval;
}

pub trait TurnObserver: Send + Sync {
    fn on_event(&self, context: &RequestContext, event: &AgentEvent);
}
```

- `name()/description() -> &str`：运行时生成的工具（OpenAPI、每表一工具、MCP 适配）不必 `Box::leak`；`ToolRegistry` 在构造时已复制名字/描述。
- 所有签名一次改完，不保留“忽略 context”的兼容层；默认实现会静默丢上下文，是多租户最危险的路径。
- 内置工具把参数改为 `_context` 即可，行为不变。
- `TurnObserver` 仍必须廉价：转发到 channel，不做终端/文件/网络 I/O。context 是引用，观察者需要什么就复制什么。

### 8.3 超时、取消与工具执行

| 场景 | 行为 | 错误 |
| --- | --- | --- |
| 请求超过 `deadline` 或 `turn_timeout` | 中止 turn，回滚历史 | `TurnError::DeadlineExceeded { usage }` |
| 取消信号触发 | 中止 turn，回滚历史 | `TurnError::Cancelled { usage }` |
| 单个工具超过 `tool_timeout` | 丢弃工具 future，返回 tool error，turn 继续 | `ToolError::Timeout { after_ms }` |
| provider 流无进展 | 中止 turn | `TurnError::Stalled`（已有） |

- turn 的生效截止时间取 `RequestContext.deadline` 与 `turn_timeout` 中更早者。
- provider 请求与 `stall_timeout` 取更早的截止。
- 取消/超时会 drop 正在执行的工具 future；**工具副作用不回滚**。
- 工具执行仍默认串行；并行在 K3。
- CLI 第一次 SIGINT 创建/触发 `Cancellation`，取消当前 turn 并回到 REPL；第二次退出。

`ToolError` 同时增加 `External { message }`、`Timeout { after_ms }`、`Cancelled`：

- `External` 用于上游 API 5xx、数据库连接失败等，避免自定义工具把外部失败塞进 `InvalidInput`。
- 三者都作为 `tool_result` 错误回给模型（`is_error = true`），不失败 turn；只有 turn 级取消/超时才失败 turn。

### 8.4 工具结果上限

```rust
impl TurnEngine {
    pub fn with_max_tool_result_bytes(self, limit: usize) -> Self; // 默认 64 KiB
}
```

- 在字符边界截断，追加 `\n\n[tool output truncated: N of M bytes omitted]`。
- 模型与宿主都看得到截断标志；`ToolCallRecord.truncated` 同步标记。
- 内置工具自己的上限（如 Bash 30 KB）保留；引擎上限是兜底。
- 工具内部仍应做分页/行数限制；引擎上限不是查询策略。

### 8.5 预算

```rust
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnBudget {
    pub max_total_tokens: Option<u64>, // input + output，按每次 provider 返回累加
    pub max_tool_calls: Option<usize>,
}
```

```rust
#[non_exhaustive]
pub enum BudgetLimit {
    Tokens,
    ToolCalls,
    Iterations,
}

impl TurnError {
    BudgetExceeded { limit: BudgetLimit, usage: Usage },
}
```

- 默认不设；服务端应显式配置。
- 超限失败并回滚历史；已消耗的 token 通过 `TurnError::usage()` 上报。
- `max_iterations` 默认仍是 `None`（与 Claude Code 一致）；服务端应显式设置。
- `context_budget` 是上下文治理的提示，传给 `MaterializeRequest`；它不直接失败 turn。

### 8.6 错误分类与重试

K1 只加分类：

```rust
impl ProviderError {
    pub fn is_retryable(&self) -> bool;
}
```

| 错误 | 可重试 |
| --- | --- |
| HTTP 408 / 409 / 425 / 429 / 500 / 502 / 503 / 504 | 是 |
| `Transport` | 是 |
| `Stream`（尚未收到任何 `Delta`/`Finished`） | 是（由包装层判断时机） |
| `MalformedResponse` / `InvalidBaseUrl` / `InvalidHeader` | 否 |

`ProviderError::Status` 增加 `retry_after: Option<Duration>`；只解析 `Retry-After` 的秒数形式，HTTP-date 暂不支持。

K2 的 `RetryingProvider` 只重试 `complete`/`complete_stream` 的建立阶段；流开始输出后不重试，避免重复文本。**整轮重试仍由宿主决定**：工具可能已经执行，重跑会重复副作用。

### 8.7 共享 HTTP 客户端

```rust
pub fn default_client() -> Result<reqwest::Client, ProviderError>;

impl AnthropicProvider {
    pub fn with_client(self, client: reqwest::Client) -> Self;
}
impl OpenAiProvider {
    pub fn with_client(self, client: reqwest::Client) -> Self;
}
```

- 宿主可全局构建一个 `Client`，所有 provider/租户共用连接池与 TLS 会话；也可按网络区域配置代理/超时。
- provider 仍只持端点与凭证；请求级模型语义不变。

### 8.8 工作流与 CLI

- `WorkflowContext::agent` 的取消继续用 watch/drop；K1 把 `RequestContext` 的取消信号接进去，subagent turn 可被整体取消。
- 工作流已有的重试规则保留：失败尝试只有在**没有启动任何非只读工具**时才允许重试（前置文档 Q6）。
- CLI 的 `--print` 一次性运行和 REPL 都使用默认上下文；REPL 第一次 Ctrl-C 取消当前 turn，第二次退出。
- CLI 不为每个请求新增事件；`AgentEvent` 的 NDJSON 契约不变。

---

## 9. 安全与宿主职责

内核提供的是**机制**，不是**策略**。

| 内核保证 | 内核不保证 |
| --- | --- |
| `requires_approval` 的工具在执行前询问 `Approver` | `Approver` 的决策是否正确；`AllowAll` 会放行一切 |
| 文件工具通过 `Workspace` 做路径包含检查 | 进程级沙箱；TOCTOU 竞态；Bash 可访问任意路径 |
| 工具结果有引擎级字节上限 | 上限内部的 SQL 注入、PII、提示注入 |
| turn 有截止时间与取消 | 工具内部资源一定被释放 |
| 失败 turn 的读模型回滚 | 工具副作用回滚 |
| 事件日志按顺序持久化（宿主实现） | 日志的加密、保留、访问控制 |
| 当前 turn 与最新 prompt 的投影校验 | 旧事件内容与摘要正确性 |

服务端硬性建议：

1. **不要注册** `Bash` / `Read` / `Write` / `Edit` / `Glob` / `Grep`。它们是为 CLI 设计的；服务端的内置工具策略由服务端自己决定。
2. DB 工具：只读账号、`SET LOCAL statement_timeout`、强制 `LIMIT`、禁止多语句、按租户列过滤。
3. HTTP 工具：目标域名 allowlist、禁止跟随重定向到内网、超时、响应体上限、幂等键。
4. 工具输出进入模型前不做安全过滤；提示注入防护靠系统提示词、工具设计与输出约束，不靠内核。
5. `Workspace` 文档已明确“是路径策略，不是沙箱”；不要把它当多租户隔离手段。
6. **事件日志含原始 prompt、工具输入与输出**，可能含 PII。宿主负责加密、保留期与访问控制；`TurnObserver` 在落外部审计前脱敏。
7. 一个会话同一时间只允许一个活跃 turn；宿主要么用进程内锁，要么用分布式租约。内核不提供会话锁。
8. 不要在工具已经执行副作用后自动重试整个 turn；只有在没有启动任何非只读工具时才安全。

---

## 10. 接口草案与会话

### 10.1 TurnSession

把“日志 + 读模型 + 策略”合成一个会话对象，避免引擎参数膨胀：

```rust
pub struct TurnSession {
    history: History,
    log: Arc<dyn EventLog>,
    policy: Arc<dyn HistoryPolicy>,
}

impl TurnSession {
    pub fn new(log: Arc<dyn EventLog>, policy: Arc<dyn HistoryPolicy>) -> Self;
    pub fn in_memory() -> Self;                    // RawHistoryPolicy + InMemoryEventLog
    pub fn in_memory_with_policy(policy: Arc<dyn HistoryPolicy>) -> Self;
    pub fn history(&self) -> &History;
    pub fn log(&self) -> &Arc<dyn EventLog>;
    pub fn into_history(self) -> History;
}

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

- `TurnEngine::run` 的 `&mut History` 参数被 `&mut TurnSession` 取代；旧签名不保留兼容层。
- `TurnSession` 在引擎内部拆分字段，同时拿到 `&mut history`、`&log`、`&policy`。
- `history` 只在一次 turn 内可变；跨 turn 由 `Agent` 持有 session。

### 10.2 Agent / AgentSpec

```rust
pub struct Agent<P> {
    provider: P,
    spec: AgentSpec,
    session: TurnSession,
}

impl<P: Provider> Agent<P> {
    pub fn new(provider: P) -> Self;                       // 内存日志 + raw 策略
    /// 在第一次 turn 之前替换事件日志；会重置 session。
    pub fn with_event_log(self, log: Arc<dyn EventLog>) -> Self;
    pub async fn run_turn(&mut self, prompt: Prompt) -> Result<TurnResult, TurnError>;
    pub fn history(&self) -> &History;
    pub fn session(&self) -> &TurnSession;
}

impl AgentSpec {
    pub fn with_history_policy(&self, policy: Arc<dyn HistoryPolicy>) -> Self;
    pub async fn run_once<P>(&self, provider: &P, prompt: Prompt) -> Result<AgentRun, TurnError>;
    pub async fn run_once_with_session<P>(
        &self,
        provider: &P,
        session: &mut TurnSession,
        prompt: Prompt,
    ) -> Result<TurnResult, TurnError>;
}
```

- `AgentSpec` 持有 `Arc<dyn HistoryPolicy>`；一次 `run_once` 使用新的 `TurnSession::in_memory_with_policy(...)`，不跨调用泄漏状态。
- 工作流 subagent 每次独立 session（独立日志），满足隔离。
- `AgentRun` / `StructuredAgentRun` 继续返回 `history`；需要事件日志的宿主用 `run_once_with_session`。

### 10.3 事件与观察者

- `AgentEvent` 仍是观察者契约与 `stream-json` 载荷，**不**把 `EventLog` 的事件直接暴露给终端消费者。
- J1 不新增 `AgentEvent` 变体；K1 的 `TurnObserver::on_event` 增加 `&RequestContext` 参数。
- 宿主若要做审计，读 `EventLog` 或实现一个 observer；两者职责不同：日志是事实，事件是实时流。

---

## 11. 分阶段实施

### 11.1 J1a：事件日志与物化历史

**改动**

| crate | 改动 |
| --- | --- |
| `agnes-history` | `Seq` / `Event` / `StoredEvent` / `EventLog` / `InMemoryEventLog` / `History` 物化模型 / `HistoryEntry` / `EntrySource` / `EventLogError` |
| `agnes-turn` | `TurnSession`；`HistoryPolicy` trait；`Trigger` / `MaterializeRequest` / `Projection` / `ProjectedSource` / `SeqRange` / `ContextError`；`RawHistoryPolicy`；引擎 append/stream/flush；`TurnAborted` + 快照；`TurnError::{Store, Context}`；`History` 替换与尾追加 |
| `agnes-agent` | `Agent` 持有 `TurnSession`；`AgentSpec` 默认 raw 策略；one-shot 新 session |
| `agnes-cli` | 内部适配 `History` 新 API；行为不变 |

**测试**

| 测试 | 断言 |
| --- | --- |
| append/stream | Seq 从 1 递增；正/反向顺序；`latest_seq` |
| 可见性/flush | append 后未 flush 可读；flush 成功 |
| 成功事件序列 | TurnStarted…TurnFinished；`turn_start` 匹配 |
| provider 失败 | TurnAborted；History 回快照；usage 保留 |
| 工具失败 | tool_result error；turn 继续；日志记录 |
| 恢复 | 新 History + raw policy 重放 = 原消息序列 |
| 增量 | `materialized_through` 推进；第二次无事件可读 |
| 未终止 turn | 非当前 turn 丢弃；当前 turn 保留 |
| aborted 区间 | 区间内消息与 Downstream 全部跳过 |
| store 注入失败 | `TurnError::Store`；快照恢复 |
| flush 边界 | 成功/失败各一次 |
| one-shot/Agent | 每次独立日志；Agent 跨 turn 保留 |

### 11.2 J1b：下游事件与投影校验

**改动**

| crate | 改动 |
| --- | --- |
| `agnes-turn` | 投影校验；`Trigger::BudgetPressure` 的触发逻辑；测试用 `SummarizePrefixPolicy`（追加 `Downstream`、声明 `superseded`） |
| `agnes-history` | 无结构变化；补充 `Downstream` 回放测试 |

**测试**

| 测试 | 断言 |
| --- | --- |
| 合法 raw 投影 | 接受 |
| 重复/乱序 Event Seq | 拒绝 |
| superseded 覆盖保留 Seq / 重叠 / 越界 | 拒绝 |
| 最新 prompt 缺失/改写/被替代 | 拒绝 |
| 工具配对破坏 | 拒绝（缺结果/孤儿/错 id） |
| 非法 Appended 索引 | 拒绝 |
| 当前 turn 内容不等 | 拒绝 |
| Downstream 摘要前放且 Seq 较大 | 接受 |
| 端到端压缩 | 日志有 summary；History = summary + tail；恢复一致 |
| mid-turn 压缩后失败 | TurnAborted；恢复跳过 summary |
| 摘要 usage | 计入 turn |
| 摘要 provider 失败 | `ContextError::Policy` → `TurnError::Context` |

### 11.3 K1：运行时护栏

**改动**

| crate | 改动 |
| --- | --- |
| `agnes-runtime`（新） | `RequestContext` / `Cancellation` / `Extensions` |
| `agnes-tool` | `Tool::call/preview`、`Approver::approve` 加 context；`ToolError::{External, Timeout, Cancelled}`；`name/description -> &str` |
| `agnes-turn` | `TurnObserver::on_event` 加 context；`HistoryPolicy::materialize` 加 context；turn/tool timeout；取消；工具结果上限；`TurnBudget`；`TurnError::{DeadlineExceeded, Cancelled, BudgetExceeded}`；`ToolCallRecord.truncated` |
| `agnes-provider` | `ProviderError::is_retryable`；`Status.retry_after`；`default_client()`；`with_client()` |
| `agnes-agent` | context 透传；`run_turn_with_context` / `run_once_with_context`；re-export `RequestContext` |
| `agnes-workflow` | subagent 取消传播；重试分类去重 |
| `agnes-cli` | 适配新签名；SIGINT → `Cancellation` |

**测试**

| 测试 | 断言 |
| --- | --- |
| context 透传 | Tool/Approver/Observer/Policy 拿到同一 context |
| deadline | turn 中止；History 回滚 |
| cancellation | provider/工具中取消；中止 |
| 工具 timeout | 作为 tool_result 错误；turn 继续 |
| 64 KiB cap | 截断并标注 |
| 预算 | 可选；默认无限制 |
| retryable | 408/429/5xx/transport/stream 分类；retry_after |
| 共享 client | `with_client` 生效 |
| workflow/CLI | 取消传播；第一次 Ctrl-C 回 REPL |

### 11.4 K2 / K3

**K2**

- 反应式 `ContextOverflow` 压缩：provider 返回上下文超长后调用策略并重试一次。
- `RetryingProvider` + `RetryPolicy` + `Retry-After`；工作流分类去重。
- prompt 缓存断点（会话前缀）；可选 `tracing` feature。
- `ToolRegistry::select`；持久化 `EventLog` 参考实现（如 file/SQL）。
- 物化快照可选：把 `History` + `materialized_through` 作为缓存层，仍需从事件日志恢复。

**K3**

- `ToolExecution::Parallel` + 事件顺序语义 + 结果按请求顺序回填。
- 动态工具（OpenAPI/DB 元数据生成）示例。
- 压测：并发会话、长会话、大工具结果、取消风暴。
- 视需要做 MCP 适配器。

### 11.5 提交顺序与门禁

1. `事件溯源契约与 J1/K1 计划`（本文）
2. `EventLog 与物化 History（J1a）`
3. `下游事件、投影校验与压缩策略（J1b）`
4. `请求上下文、超时取消与预算（K1）`

每个提交跑：

```
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
```

---

## 12. 兼容与迁移

- 版本升到 0.2；不提供旧签名兼容层。
- `TurnEngine::run` 的 `&mut History` 改为 `&mut TurnSession`；`History` 的内部形状与 `push_*`/`truncate`/`Marker` 变化。CLI、Agent、工作流同步改。
- `Tool::name/description -> &str`、`Tool::call/preview`、`Approver::approve`、`TurnObserver::on_event`、`HistoryPolicy::materialize` 在 K1 一次性破坏。
- `AgentEvent` 的 NDJSON 契约不变；J1 不新增事件。
- `History` 不再是持久化格式；持久化契约是 `EventLog`。
- 前置文档 v1 的 Q1–Q32 决策不变；本文只影响内核路径，CLI 接入节奏不变。
- 前置文档 Q6（首个非只读工具后禁用整轮重试）继续有效。
- 前置文档 §5.2/§5.3 的 `Approver`/`Tool` 签名是 v1 评审版本；本文 §8.2 是 K1 目标契约，冲突处以本文为准。

---

## 13. 未决事项

1. 精确 token 估算：启发式 + usage 校准，还是引入 tokenizer。
2. 模型上下文窗口表由内核维护还是宿主传入（前置文档 Q4 未决）。
3. 是否在 K2 提供持久化 `EventLog` 参考实现，还是只留 trait。
4. 物化快照的落点与失效策略（事件日志仍是事实）。
5. 同一会话并发请求的宿主方案：进程内锁、分布式租约，还是队列。
6. 反应式 `ContextOverflow` 的重试次数与退避。
7. 并行工具执行时 `ToolStarted` / `ToolFinished` 的事件顺序契约（K3）。
8. prompt 缓存断点的启用阈值与最大数量。
9. provider 重试在“首个流事件之前”的判定边界。
10. USD 预算的汇率来源与更新频率。

---

## 附录 A：关键文件索引

| 主题 | 文件 |
| --- | --- |
| 事件日志、物化 History | `crates/agnes-history/src/lib.rs`（J1a 重写） |
| 策略、投影、校验、引擎 | `crates/agnes-turn/src/lib.rs`（J1a/J1b） |
| 事件观察者契约 | `crates/agnes-turn/src/observer.rs` |
| 请求上下文（K1） | `crates/agnes-runtime/src/lib.rs` |
| Tool / Approver | `crates/agnes-tool/src/tool.rs`、`approver.rs` |
| 工具注册与 spec | `crates/agnes-tool/src/registry.rs` |
| 内置工具 | `crates/agnes-tool/src/builtin/` |
| Agent / AgentSpec | `crates/agnes-agent/src/lib.rs`、`spec.rs` |
| Provider 请求与错误 | `crates/agnes-provider/src/provider.rs`、`error.rs` |
| HTTP 客户端 | `crates/agnes-provider/src/http.rs` |
| 工作流限额与重试分类 | `crates/agnes-workflow/src/limits.rs`、`runner.rs` |
| CLI 适配点 | `crates/agnes-cli/src/main.rs`、`provider.rs`、`approver.rs`、`observer.rs` |

## 附录 B：与 v1 决策的关系

- 本文不改变 `agent-cli-and-workflow-review.md` 的 v1 范围与 Q1–Q32 决策。
- 前置文档中列为 v1.1 的 `SessionStore`、`/compact`、`tracing`、USD 预算，因后端嵌入需求提前进入内核路径；`SessionStore` 的角色由 `EventLog` 承担，CLI 仍按 v1.1 节奏接入持久化。
- 前置文档 Q15（prompt caching 进 v1）只覆盖 system block；本文的会话前缀缓存属于 K2。
- 前置文档 §5.2（`Approver`）与 §5.3（`Tool`）的签名草案是 v1 评审版本；本文 §8.2 是 K1 目标契约，冲突处以本文为准。
- 本文此前的 Q33–Q53 讨论按主题并入各节；Q 编号不再作为稳定标识，后续以章节与小节为准。
