# Agnes：后端 Agent 内核与事件溯源契约

> 状态：契约修订版；J1a、J1b、K1 已实施（2026-12-12），K2 待实施
> 架构准则：见根目录 `DESIGN.md`；实施计划见 `docs/plans/`。本文件是内核契约与决策日志。
> 日期：2026-12-11（同日审阅后修订：恢复/对账入口、预算触发输入、下游事件类型、审计元数据、K1 配置出口；随后按根目录 `DESIGN.md` 收敛摘要能力边界）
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
| 事实层 | `EventReader` / `EventWriter` / `Event` / `Seq` | 追加式记录全部事件，唯一事实来源；读写分离 | 会话级；宿主提供，默认内存 |
| 读模型 | `History` | 物化后的上下文来源，只保留能派生上下文的条目 | 内存；可快照、可恢复 |
| 策略 | `HistoryPolicy` | 无状态；流式读日志，输出新的 `History` 投影 | `Arc` 共享，可替换 |

核心事件 = 消息 + turn 标记；下游事件 = `DownstreamEvent { kind, payload }`。核心不解释压缩、不关心是否发生压缩，只校验**当前 turn 如何影响上下文**。

### 三条主线

1. **事实层可持久化**：`EventWriter` 一次写一条、`flush` 作为持久化边界；`EventReader` 提供增量流。默认 `InMemoryEventLog` 同时实现两者，宿主可分别实现 SQL/Redis/file。服务端每请求用 `TurnSession::resume` 从日志恢复（§10.1）。
2. **上下文可派生、可裁剪**：`History` 只是物化读模型；`HistoryPolicy` 决定保留、摘要、替代哪些事件，压缩状态以 `Downstream` 事件写回日志。恢复以日志为准，尾追加不得跨过缺口（§4.3）。
3. **运行时受控**：`RequestContext`（trace/deadline/cancellation/extensions）贯穿 Tool、ApprovalPolicy、Observer；turn 超时/取消、工具超时、工具结果上限、token 预算、错误分类与共享 HTTP 客户端。

### 不做

HTTP 服务框架、鉴权、限流、计费、租户模型、RAG/向量库、SQL/HTTP 安全策略、沙箱、MCP。内核**不处理单租户还是多租户**；这些是宿主职责，本文件只定义内核与宿主的边界（见 §9）。

### 版本计划

| 阶段 | 目标 | 是否破坏 API |
| --- | --- | --- |
| **J1a** | `EventReader`/`EventWriter` + 核心事件 + 物化 `History` + `TurnSession::resume` + 默认 raw 策略 + `TurnAborted` 回滚 + Agent/引擎集成 | 是（0.2） |
| **J1b** | `Downstream` 事件 + 投影校验 + 预算触发 + 假压缩策略端到端 | 增量 |
| **K1** | `RequestContext`、Tool/ApprovalPolicy/Observer 签名、授权令牌、超时/取消、结果上限、预算、错误分类、共享 client、工作流/CLI 取消 | 是（0.2） |
| **K2** | 反应式 `ContextOverflow` 压缩、`RetryingProvider`、prompt 缓存、tracing、工具筛选 | 增量 |
| **K3** | 并行工具、动态工具、压测与基准 | 增量 |

---

## 1. 需求与边界

### 1.1 典型请求形态

```
HTTP 请求
  → 鉴权：得到 tenant / user / session
  → 选定或创建该会话的事件存储（读端 + 写端）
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
| 长分析会话 | 历史持久化、上下文压缩 | `EventReader`/`EventWriter` + `HistoryPolicy` |
| 成本控制 | turn 级 token 预算、超时 | K1 |

**客服**

| 环节 | 需要的能力 | 内核支持 |
| --- | --- | --- |
| 多轮对话 | `Agent` + `TurnSession` | 已具备（J1 改造后） |
| 知识库检索 | 自定义 `SearchKnowledge` 工具 | `Tool`；RAG 本身不在本项目 |
| 工单/CRM 操作 | 自定义工具 + 审批策略 | `Tool` + `ApprovalPolicy` + 授权令牌 |
| 意图/字段抽取 | 结构化输出 + 修复轮 | `run_turn_as` |
| 会话恢复 | 持久化事件存储 + 策略物化 | 宿主实现读写端 |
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
| 把上下文传给工具、授权策略、观察者 | `agnes-tool` / `agnes-turn`（K1） |
| turn/工具超时、结果上限、token 预算 | `agnes-turn`（K1） |
| 错误分类（可重试/不可重试） | `agnes-provider`（K1） |
| 共享 HTTP 客户端 | `agnes-provider`（K1） |
| 工作流取消传播、CLI SIGINT 适配 | `agnes-workflow` / `agnes-cli`（K1） |

### 1.4 宿主负责

- HTTP/gRPC 入口、鉴权、租户解析、限流、计费。
- 会话串行化：同一会话同一时间只有一个活跃 turn（`EventWriter` 是单写者模型）。
- 持久化事件存储的实现、键设计、加密、保留策略。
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

## 3. 事实层：事件存储（读/写分离）

### 3.1 核心类型

```rust
/// 单调递增的事件序号，1-based，由写端分配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Seq(u64);

impl Seq {
    /// 日志开始之前的位置，用于 `stream_from(Seq::ZERO)`。
    pub const ZERO: Self = Self(0);
    /// 第一条事件的序号。
    pub const START: Self = Self(1);
    /// 原始序号值。
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for Seq {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredEvent {
    pub seq: Seq,
    /// store 接收事件时的时间戳（Unix 毫秒）。宿主实现负责填写；
    /// 默认内存实现取 `SystemTime::now()`。用于审计与保留策略。
    pub recorded_at_millis: i64,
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
    ///
    /// `category` 是尽力而为的类型化原因；崩溃导致事件未写出时缺失。
    /// 恢复只依赖“区间已中止”这一边界，不依赖它。
    /// `reason` 是细节摘要，可能包含 provider 错误文本；宿主写入前可脱敏。
    TurnAborted {
        turn_start: Seq,
        category: Option<AbortCategory>,
        reason: Option<Text>,
    },
    /// 下游事件：内核不解释 kind/payload。
    Downstream(DownstreamEvent),
}

/// turn 中止原因的分类；best-effort，崩溃时可能缺失。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AbortCategory {
    Cancelled,
    DeadlineExceeded,
    BudgetExceeded,
    TooManyIterations,
    Provider,
    Internal,
}

/// 下游事件的信封。`kind` 由写入方命名（建议带版本）；
/// 内核只负责持久化与回放，不解释 `payload`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownstreamEvent {
    pub kind: Text,
    pub payload: Value,
}
```

- 核心事件只表达“发生了什么消息/哪个 turn 开始或结束”，不表达“为什么压缩”“压缩成什么”。
- `TurnAborted.category` 只做 best-effort 分类；恢复/物化只依赖 `TurnAborted` 或未完成尾部这一边界，不依赖 `category`。崩溃时事件可能完全没写出，`category` 缺失是正常的。
- `Downstream` 的 `kind` 由策略或引擎命名（建议带版本，如 `compact.summary@v1`、`kernel.usage@v1`），`payload` 由写入方定义。内核只负责持久化与回放；未知 `kind` 必须被忽略。
- 核心事件 serde 在核内；下游 payload 的版本/信封由写入方（策略或引擎）负责。**不要**把内核事件格式当成跨服务协议；但它是持久化格式，见 §3.7。

### 3.2 trait：读与写分离

公开异步接口使用 `async fn` / RPITIT，并声明 `Send`；需要运行时多态时，用私有的对象安全适配 trait + 公开句柄承载（见 `DESIGN.md` §16.1）。内核不定义合并的 `EventLog` trait。

```rust
pub trait EventReader: Send + Sync {
    /// 正向流：只产出 seq > after 的事件，按 Seq 升序。
    fn stream_from(&self, after: Seq)
        -> impl Future<Output = Result<EventStream, EventLogError>> + Send;

    /// 反向流：产出 seq < before 的事件（before 为 None 则从最新开始），按 Seq 降序。
    fn stream_reverse(&self, before: Option<Seq>)
        -> impl Future<Output = Result<EventStream, EventLogError>> + Send;

    /// 当前最新 Seq；空日志返回 Seq::ZERO。
    fn latest_seq(&self) -> impl Future<Output = Result<Seq, EventLogError>> + Send;
}

pub trait EventWriter: Send + Sync {
    /// 追加一个事件，返回 store 分配的 Seq。
    fn append(&self, event: Event)
        -> impl Future<Output = Result<Seq, EventLogError>> + Send;

    /// 持久化边界：调用返回后，appended 事件应当已经落盘。
    fn flush(&self) -> impl Future<Output = Result<(), EventLogError>> + Send;
}

pub type EventStream =
    Pin<Box<dyn Stream<Item = Result<StoredEvent, EventLogError>> + Send>>;
```

- 默认 `InMemoryEventLog` 同时实现两个 trait；`TurnSession` 持有 `EventReaderHandle` 与 `EventWriterHandle`。
- 句柄是公开类型，内部持有私有的对象安全适配 trait（`DynEventReader` / `DynEventWriter`）；公开签名不出现 `#[async_trait]` 或私有 trait。
- **read-your-writes**：注入同一 `TurnSession` 的读端必须能观察到写端已成功追加的序号；`latest_seq` 单调不减。跨进程或延迟副本不一致由宿主负责。
- `latest_seq` 空日志返回 `Seq::ZERO`，使 `turn_start = latest_seq + 1` 无需分支。

### 3.3 写入语义

- **一次一个事件**：`append` 只接受一个 `Event`，返回分配的 `Seq`。没有批量接口。
- **可见性**：写端 `append` 返回后，配对的读端必须立即可见（read-your-writes）；`flush` 不改变可见性，只保证持久化。
- **时间戳**：store 在 `append` 时分配 `recorded_at_millis`；同一 store 内单调不减即可，不要求与 `Seq` 同源。
- **持久化强度由实现决定**：`append` 可以同步落盘（更安全、更慢），也可以只写内存并由 `flush` 落盘。宿主若需要 turn 中途崩溃不丢事件，应让 `append` 自身持久化；即便如此，未完成的 turn 在恢复时仍按 aborted 处理（§6.4）。
- **持久化边界**：引擎只在 turn 成功/失败边界调用 `flush`。崩溃可能丢失未 flush 的事件；该 turn 按未完成处理。
- **单写者**：一个会话对应一对读/写端；同一时刻只有一个引擎在写。宿主负责串行化同一会话的并发请求；store 可以用内部锁或 CAS 实现，但内核不提供会话锁。
- **`&self` + 内部可变性**：引擎持写端，策略只持读端。默认 `InMemoryEventLog` 用 `std::sync::Mutex<Vec<StoredEvent>>` 同时实现两者，`agnes-history` 不引入 tokio。

### 3.4 读取语义

- `stream_from(after)` 用于增量物化：从上次 `materialized_through` 之后读。
- `stream_reverse(before)` 用于定位策略自己最新的压缩记录：先找到最后一条 `Downstream`，再从其 `through + 1` 正向读，避免重启时全量重放。
- 调用方按预算提前停止（`take_while` / `take`）；接口不提供分页，流本身就是增量。
- 流是**快照式**的：开始流式读取时看到的前缀不会被后续 `append` 改变；引擎在等待策略时不会写日志，因此一次物化看到的是一致的。
- `latest_seq` 给校验提供上界；它不与流构成事务，只作为“当前已知的最新”。
- **读端没有写方法**：策略只拿 `&EventReaderHandle`，在类型上无法写日志；它要追加的下游事件只能通过 `Projection.appended` 交给引擎。

### 3.5 默认实现与会话边界

```rust
// InMemoryEventLog 同时实现 EventReader + EventWriter。
pub struct InMemoryEventLog { /* Mutex<Vec<StoredEvent>> */ }

impl InMemoryEventLog {
    pub fn new() -> Self;
    pub fn events(&self) -> Vec<StoredEvent>; // 测试/审计用快照
}
```

- `flush` 为 no-op（数据已在内存）。
- 一个会话对应一对读/写端；内核**不**在事件里写 session/tenant ID。宿主要关联会话，就在构造/查找读写端时按 session key 做，不改变事件形状。
- 默认场景下，`TurnSession::in_memory()` 用同一个 `Arc<InMemoryEventLog>` 同时充当读端和写端，天然满足 read-your-writes。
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

读端与写端共享同一个错误类型；宿主把底层读写错误映射进来。K1 只对 store 错误分类，不自动重试；宿主决定是整轮重试还是让请求失败。

### 3.7 序列化与版本

- `Event`、`Seq`、`StoredEvent` 派生 serde；`Message` / `ContentBlock` / `Text` 已有 serde。
- `History` **不**派生 serde，也不承诺落库格式；持久化的是事件日志，不是物化结果。
- `Downstream` 的 `payload` 是 `serde_json::Value`；写入方自己负责版本字段与向后兼容。未知 `kind` 必须被忽略，这样策略切换和新 kind 不会破坏旧会话。
- `Event` 是**持久化 schema**，也是稳定契约；底层存储格式（JSONL/文件/表结构）不是协议，宿主不得把它当作跨服务协议。
- 新增变体是兼容的，修改/删除变体需要版本迁移。内核升级时要么保留读旧格式的路径，要么在宿主侧迁移；不要把旧的 0.x 日志当作可跨版本读取的格式。
- `TurnAborted.category` 是 best-effort；事件未写出时缺失，恢复把未完成尾部推断为中止。
- 宿主若把事件转发到外部系统，自己在信封里加版本/来源。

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
- `entries()` 暴露 provenance；`materialized_through()` 是最后**连续**并入的事件 Seq；`summarized_through()` 是策略的提示（最后一条摘要覆盖到哪里），内核不解释。
- `materialized_through` 只能推进到与当前值连续的事件；存在缺口时保持原值，由策略补齐（见 §4.3）。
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
- `History::clone()` 是 O(n)；长会话/大工具结果每 turn 复制一次。当前接受这个成本；K3 压测时再评估 Arc/持久化结构。
- 读模型不跨进程共享；持久化由读/写端承担。

### 4.3 尾追加与缺口

引擎对自己产生的事件做尾追加，但**不得跨过缺口**推进 `materialized_through`：

- 追加的 `Seq` 正好是 `materialized_through + 1` 时，尾追加并推进。新会话由 `TurnSession::new` 把 `materialized_through` 初始化为 `Some(Seq::ZERO)`，所以第一条事件（`START`）是连续的。
- 否则（`materialized_through` 为 `None` 但 History 非空、或日志中存在未物化区间），只把消息留在 history，**不**推进 `materialized_through`；下一次 `materialize` 必须从缺口起点重建。
- `History` 不得声称自己表示了未从日志物化的事件。恢复的会话必须先经过 `TurnSession::resume`（§10.1），再接受 `run`。

---

## 5. 策略层：HistoryPolicy

### 5.1 trait 与类型

```rust
pub trait HistoryPolicy: Send + Sync {
    /// 纯日志重放：不摘要、不追加事件。用于会话恢复与尾追加对账。
    fn restore(
        &self,
        reader: &EventReaderHandle,
        request: RestoreRequest<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send;

    /// turn 内物化：可以保留、摘要或替换，通过能力接口生成摘要。
    fn materialize(
        &self,
        history: &History,
        reader: &EventReaderHandle,
        request: MaterializeRequest<'_>,
        capabilities: PolicyCapabilities<'_>,
    ) -> impl Future<Output = Result<Projection, ContextError>> + Send;
}

pub struct PolicyCapabilities<'a> {
    /// 摘要能力；由宿主注入，`TurnSession::with_summarizer` 提供。
    pub summarizer: Option<&'a SummarizerHandle>,
    pub trace_id: &'a str,
}

pub trait Summarizer: Send + Sync {
    fn summarize(&self, request: SummarizeRequest<'_>)
        -> impl Future<Output = Result<Summary, SummarizeError>> + Send;
}

pub struct SummarizeRequest<'a> {
    pub messages: &'a [Message],
    pub model: &'a str,
    pub max_output_tokens: u32,
    /// 策略生成的稳定幂等键；宿主实现负责缓存/复用。
    pub idempotency_key: &'a str,
}

pub struct Summary {
    pub text: Text,
    pub model: Text,
    pub usage: Usage,
}

/// 恢复请求：没有 model、没有 provider，恢复不产生摘要。
pub struct RestoreRequest<'a> {
    /// 恢复后的下一条 turn 起点；空日志为 `Seq::START`。
    pub turn_start: Seq,
    /// 物化到哪个 Seq；`None` 表示 `latest_seq`。
    pub through: Option<Seq>,
    pub trace_id: &'a str,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// turn 开始，第一次 provider 请求之前。
    TurnStart,
    /// 请求边界检测到上下文预算压力。
    BudgetPressure,
    /// provider 返回上下文超长（K2）。
    Overflow,
}

pub struct MaterializeRequest<'a> {
    pub trigger: Trigger,
    /// 当前 turn 的起点 Seq；用于区分“当前未完成 turn”和“崩溃遗留的 aborted turn”。
    pub turn_start: Seq,
    pub model: &'a str,
    pub max_output_tokens: u32,
    /// 上下文预算（输入 token）；由宿主/引擎配置。
    pub context_budget: Option<u64>,
    /// 最近一次 provider 响应报告的 input tokens；预算触发的默认依据。
    pub last_input_tokens: Option<u64>,
    /// 模型上下文窗口；宿主可传入，引擎也可在 K1 后维护模型表。
    pub context_window: Option<u64>,
}

pub struct Projection {
    /// 完整的新读模型，按消息顺序排列。
    pub entries: Vec<ProjectedEntry>,
    /// 被摘要/裁剪替代的事件区间；引擎检查账本自洽。
    pub superseded: Vec<SeqRange>,
    /// 策略希望追加的下游事件；引擎校验后写成 `Event::Downstream`。
    /// 类型上不允许注入核心事件。
    pub appended: Vec<DownstreamEvent>,
    /// 最后一条摘要覆盖到的 Seq（提示）。
    pub summarized_through: Option<Seq>,
    /// 策略声明“已处理到”的事件 Seq，通常是从日志读取到的最后一条。
    /// 引擎会校验它并据此推进 `History::materialized_through`。
    pub materialized_through: Seq,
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

- 策略拿不到 `Provider`：`PolicyCapabilities` 只暴露 `SummarizerHandle`（以及 K1 的 cancellation/deadline/trace）；摘要的实现（provider、工作流、外部服务）由宿主注入。完整类型与落地细节见根目录 `DESIGN.md` §3.5。摘要结果以 `kernel.compaction@v1` 下游事件写回日志；恢复只认最新检查点，不重新摘要（`DESIGN.md` §3.5）。
- 策略只拿 `&EventReaderHandle`，**在类型上无法写日志**。它要追加的下游事件只能通过 `Projection.appended` 交给引擎；非法投影不会留下下游事件。
- `HistoryPolicy` / `Summarizer` 是公开的 RPITIT trait；`TurnSession` 与 `AgentSpec` 持有 `HistoryPolicyHandle`，`PolicyCapabilities` 持有 `SummarizerHandle`。私有 `DynHistoryPolicy` / `DynSummarizer` 负责对象安全适配，`async-trait` 只出现在那里。
- **策略无状态**：压缩历史、摘要位置、覆盖范围都以 `Downstream` 事件存在日志里；策略实例可被多个会话共享。
- `AgentSpec` 持有 `HistoryPolicyHandle`；默认 `RawHistoryPolicy` 只物化、不压缩、不需要摘要能力。
- 策略从 `history` 增量物化，也可从 `reader` 重建；`materialized_through` 之后的缺口由策略流式补齐。重建时以日志为准，history 只提供已物化前缀，按 `Event(Seq)` 去重（§4.3）。
- `Projection::appended` 在**校验通过前不会写入日志**；非法投影不会留下下游事件。`appended` 只能是 `DownstreamEvent`，引擎不会替策略写核心事件。
- `Projection.materialized_through` 是策略声明“已处理到”的 Seq；引擎校验它不小于所有保留条目的 Seq、不大于 `latest_seq`。写入 `appended` 后，引擎再把新 Seq 并入，更新 History。策略不能靠“丢弃事件”把 `materialized_through` 推过未处理的区间。
- `restore` 的投影必须 `appended.is_empty()`、`usage` 为 0；恢复路径不写入。
- K1 的取消与截止时间通过 `PolicyCapabilities` 传入 `materialize`，不再新增 `context` 参数。

### 5.2 调用时机

| 时机 | Trigger | 说明 |
| --- | --- | --- |
| 会话恢复（`TurnSession::resume`） | `restore` 方法 | 只读日志重建读模型；不要求最后一条是 user，不摘要、不写日志 |
| turn 开始，第一条 provider 请求前 | `TurnStart` | 压缩历史、恢复缺失事件 |
| 工具循环中，下一次请求前估算超预算 | `BudgetPressure` | 允许压缩当前 turn 已产生的工具结果 |
| provider 返回上下文超长（K2） | `Overflow`（K2 新增） | 反应式压缩后重试一次 |

- 不是每个请求都调用策略。引擎对自己产生的新事件做**尾追加**（消息 + provenance），只在上述边界调用策略。
- `restore` 应只读日志，不调用摘要能力；需要摘要的压缩策略把它留到随后的 `TurnStart`。这样恢复阶段没有未记账的 usage。
- `BudgetPressure` 的默认判定（J1b）：`context_budget` 已设置且 `last_input_tokens >= context_budget` 时触发；若只给了 `context_window`，用 `context_window - max_output_tokens` 作为隐含预算。`last_input_tokens` 来自最近一次 provider 响应，不引入 tokenizer；精确估算留到 K2/§13。引擎维护这个值：`TurnStart` 取上一 turn 最后一次响应，`BudgetPressure` 取本 turn 最近一次响应。策略仍可自行判断，但引擎只在上述条件成立时调用它。
- 引擎在等待策略时不会写日志，因此策略看到的是稳定前缀。
- 如果预算压力下策略无法再压缩，引擎照常发请求；provider 可能返回 `ContextOverflow`（K2 处理）。

### 5.3 默认策略

`RawHistoryPolicy`：

- 以 `materialized_through` 为界：history 的条目是已物化前缀；
- 若 `materialized_through` 为 `None` 或之后还有事件（重启/缺口），从缺口起点按 turn 区间流式读取并重建；重建结果里已有的 `Event(Seq)` 不再重复追加（以日志为准，按 Seq 去重）；
- 未知 `Downstream` kind 忽略；
- `appended` 为空，`superseded` 为空，`usage` 为默认值；
- `restore` 与 `materialize` 共用同一套重放逻辑；都不调用摘要能力。

### 5.4 恢复与流式读取

```
after = materialized_through.unwrap_or(Seq::ZERO)
buffer = []
for event in reader.stream_from(after):
    TurnStarted               -> 若已有 open buffer，前一个 turn 视为 aborted 并丢弃；buffer = [start = seq]
    User/Assistant/ToolResult -> buffer.push(message)
    Downstream                -> 认识的 kind 按 payload 生成消息；未知 kind 忽略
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
- 重建（`after = materialized_through.unwrap_or(ZERO)`）时，结果以日志为唯一来源；history 只作为已物化前缀的缓存。按 `Event(Seq)` 去重，避免当前 turn 的 `TurnStarted`/`UserMessage` 被重复计入。
- 投影的 `Projection.materialized_through` 取本次读取到的最后一条事件 Seq；没有缺口时取 history 的当前值。`restore` 读完后取 `latest_seq`。

### 5.5 压缩策略的约束

内核不规定策略怎么压缩，但投影必须满足 §7 的校验。对实现者的建议：

1. **在模型请求边界压缩**（turn 开始、预算压力、反应式超长），不要在工具执行中途改历史。
2. 以**完整 turn 段**或**完整工具配对**为单位替代；不要留下孤立的 `tool_result`。
3. **最新 prompt 不可替代**，必须逐字保留。
4. 摘要消息建议用 `role = User` 且带明确前缀（如 `[conversation summary]`），避免某些后端对首条消息角色的限制。
5. 摘要请求是一次独立的 `Summarizer::summarize` 调用（实现可以是 provider、工作流或外部服务）；其 `Usage` 通过 `Projection.usage` 计入 turn。
6. 压缩前的事件原文永远留在日志里；摘要只是读模型的替代，不是删除事实。注意引擎的工具结果上限（§8.4）截断发生在写日志之前，日志存的是模型实际看到的内容；全量工具输出需要工具或宿主旁路保存。

### 5.6 失败与回退

- 摘要能力调用失败时，由策略决定：返回未压缩投影，或返回 `ContextError::Policy` 让 turn 失败。内核不静默降级。
- 策略返回非法投影 → `ContextError::InvalidProjection`，turn 失败，当前 `History` 保持 turn 起点快照。
- 流式读取失败 → `ContextError::Store` / `TurnError::Store`。

### 5.7 策略切换与未知下游事件

- 未知的 `Downstream.kind` 必须忽略；新策略不得假设旧策略的 `payload` 格式。
- 策略实例可替换，但同一会话建议固定策略。若从压缩策略切到 `RawHistoryPolicy`，raw 不认识旧摘要，会按日志重新展开被替代的原始事件；这是“上下文变长”而不是数据损坏，但宿主应知道这一语义。
- 需要跨策略兼容时，把策略标识/版本写进 `kind`（如 `kernel.compaction@v1`），并保持 payload 向后兼容。
- `kernel.compaction@v1` 是默认策略与跨策略恢复的标准信封；自定义策略可以用自己的 `kind`，但失去跨策略互操作。换回默认策略时不认识旧 `kind`，按未知下游事件忽略并全量重放。

---

## 6. Turn 生命周期

### 6.1 成功

`run` 开始前，session 必须已经恢复（`TurnSession::resume`，§10.1）。如果 `latest_seq > materialized_through`（日志里有未物化事件，例如宿主用 `TurnSession::new` 接了一个非空日志），引擎先调用一次 `reload()`（即 `restore`）再取 snapshot；恢复失败则返回 `TurnError::Context`，不写任何 turn 事件。

```
snapshot = history.clone()                  // 恢复之后取
turn_start = append(TurnStarted)
append(UserMessage(prompt))                 -> history.tail（仅在连续时推进 materialized_through）
materialize(TurnStart, capabilities)         -> validate -> append(appended) -> history = projection
loop:
    provider request(history.context())
    append(AssistantMessage)                -> history.tail
    append(kernel.usage@v1 Downstream)       -> 每次 provider 返回后（含摘要调用）
    if final 且非截断:
        append(TurnFinished { turn_start }); flush; return
    execute tools
    append(ToolResult(msg))                 -> history.tail
    if budget pressure:
        materialize(BudgetPressure, capabilities) -> validate -> append -> history = projection
```

- 尾追加只在**连续**时推进 `materialized_through`（§4.3）；无消息事件（`TurnStarted`、`kernel.usage@v1`）也计入连续性，但它们不产生 `HistoryEntry`。存在缺口时留给策略。
- `flush` 只在 turn 成功/失败边界调用；`append` 是否同步落盘由 store 决定（§3.3）。
- 纯文本 + `MaxTokens` 是失败 turn；结构化输出 + `MaxTokens` 是成功 turn，由 `TurnResult::parse` 报截断。
- `kernel.usage@v1` 的 payload 建议为 `{ "input_tokens": u64, "output_tokens": u64, "model": string }`；内核不解释它，但宿主可以据此从日志重建成本。策略回放时必须忽略这个未知 kind（除非它自己认识）。

### 6.2 失败

```
best-effort append(TurnAborted { turn_start, reason })
best-effort flush
history = snapshot            // 不是 truncate(len)；snapshot 在恢复之后取
emit Error + usage
return 原错误（store 失败则 TurnError::Store）
```

- 用快照而非按消息数截断：mid-turn 压缩可能重排旧条目，`truncate` 回滚不正确。
- 已 append 的事件留在日志；`TurnAborted` 让物化器跳过整个区间。abort 标记写不进去也没关系：未终止 turn 按 aborted 处理。`reason` 是最佳努力，可为空或脱敏。
- 失败后尽量把恢复的 `History` 的 `materialized_through` 推进到 `TurnAborted` 的 Seq（仅当连续）；否则下一次物化会重放并丢弃该区间（正确，但多一次扫描）。
- 如果失败发生在恢复阶段（还没有 `TurnStarted`），不写 abort 事件；session 保持未物化，下一次 `run` 或 `resume` 重新恢复。
- 工具副作用不撤销（现有语义）。

### 6.3 存储失败

- `append` / `flush` / `stream` 失败 → `TurnError::Store` / `ContextError::Store`。
- turn 失败、`History` 回滚；日志中可能留下部分事件，物化器按未完成 turn 处理。
- `TurnFinished` 写入或 flush 失败时，turn 不宣称成功，返回 `Store`。此时 store 的实际状态未知：`TurnFinished` 可能已经持久化。宿主必须用 `TurnSession::resume`/`reload`（§10.1）重新物化并对账，**不能**直接把同一个请求重试为新一轮；否则日志会出现重复的 `TurnStarted`/`UserMessage`。宿主侧应用幂等键去重客户端重试（§9）。
- 内核不提供“这个 turn 是否已提交”的查询；`latest_seq` + 恢复后的 `History` 是唯一可用的对账依据。需要更强保证时，宿主在存储层用请求 id / turn 键做幂等。
- 内核不做 store 重试；K2 之后宿主可基于 typed error 决定。

### 6.4 可见性与崩溃

- `append` 立即可见，`flush` 才保证持久化。
- 崩溃丢未 flush 事件：该 turn 没有 `TurnFinished`，恢复时按 aborted 处理。
- 如果 store 自行持久化了未 flush 的事件，恢复时看到的就是实际写入的内容；日志是事实，读模型据此重建。

### 6.5 结构化输出的修复轮

`Agent::run_turn_as` / `AgentSpec::run_once_as` 在最终文本不是合法 JSON（`InvalidJson`）时会追加一个修复 prompt，再跑一次 turn；`Refused` / `Truncated` 不修复。事件意义上这是**两个 turn**：第一个 turn 成功（`TurnFinished`），第二个 turn 是新的 `TurnStarted`；两者都留在日志里。

- 修复轮必须使用同一个 `TurnSession`，不能新建历史；否则修复 prompt 看不到上一次的无效输出。
- `StructuredTurn` 现在累计修复轮与首次轮的 usage（J1a 已实现），避免第一轮 token 丢失。
- 预算检查按每个 turn 独立执行；如果第一个 turn 已超预算，不开始修复轮。

---

## 7. 校验与信任边界

引擎在替换 `History` **之前**校验 `Projection`（`Appended` 事件尚未写入；失败不会留下下游事件）：

1. **来源唯一**：每个 `Seq` 最多出现一次；`Appended(usize)` 索引有效且不重复。`appended` 的类型是 `DownstreamEvent`，引擎只写成 `Event::Downstream`；策略无法借投影注入核心事件。
2. **事件顺序**：`Event` 条目的 Seq 严格递增；`Downstream` 条目不参与该顺序（摘要天然后写前放）。
3. **覆盖记账**：`superseded` 区间有序、不重叠、`start <= end`、上界不超过 `latest_seq`；保留的 `Event(Seq)` 不得落在任何被替代区间内。`Projection.materialized_through` 不小于所有保留的 `Event` 条目 Seq，且不超过 `latest_seq`；`appended` 的 Seq 在写入后由引擎并入；空日志时必须是 `Seq::ZERO`。内核不逐条回读验证旧区间确实存在——信任策略。
4. **最新 prompt**：当前 turn 的 `UserMessage` 必须逐字保留，不能被替代或改写。
5. **当前 turn 内容相等**：当前 turn 内仍保留的 `Event(Seq)`，其消息必须与引擎内存中的事件逐字相等。旧事件只做结构校验，不比对内容。
6. **工具配对**：对投影后的消息序列，每个 assistant `tool_use` 后必须紧跟一个 user 消息，`tool_result` 集合与 id 完全匹配；不得有孤儿 `tool_result`；工具结果消息只能出现在这种位置。
7. **形状**（仅当投影用于下一次 provider 请求时）：非空、最后是 user/工具结果消息、角色顺序符合 provider 约束（与现状一致）。`restore` 的恢复投影只做 1–6，不要求最后一条是 user。
8. **恢复不写入**：`restore` 的投影 `appended` 必须为空、`usage` 为 0；违反即 `ContextError::InvalidProjection`。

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

### 8.2 Tool / 授权 / Observer

```rust
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAccess {
    ReadOnly,
    Mutating,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;              // 原为 &'static str
    fn description(&self) -> &str;       // 原为 &'static str
    fn input_schema(&self) -> Value;
    fn access(&self) -> ToolAccess { ToolAccess::Mutating }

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

pub struct ApprovalRequest<'a> {
    pub tool: &'a str,
    pub access: ToolAccess,
    pub input: &'a Value,
    pub preview: Option<&'a ToolPreview>,
}

#[async_trait]
pub trait ApprovalPolicy: Send + Sync {
    async fn decide(
        &self,
        context: &RequestContext,
        request: ApprovalRequest<'_>,
    ) -> Approval;
}

// 默认策略：只读放行、变更拒绝；AllowAll / DenyAll 由宿主显式选择。
pub struct DenyWrites;
pub struct AllowAll;
pub struct DenyAll;

/// 审批通过的凭证；只能由 ToolRegistry::authorize 构造，不实现 Clone。
#[must_use = "an authorized call that is dropped never runs"]
pub struct AuthorizedCall { /* private: Arc<dyn Tool> + Value */ }

impl AuthorizedCall {
    pub async fn call(self, context: &RequestContext) -> Result<Text, ToolError>;
}

#[non_exhaustive]
#[derive(Debug, Error)]
pub enum AuthorizeError {
    #[error("unknown tool `{name}`")]
    UnknownTool { name: ToolName },
    #[error("permission denied: {reason}")]
    Denied { reason: Text },
}

impl ToolRegistry {
    pub fn new<T>(tools: impl IntoIterator<Item = T>) -> Result<Self, RegistryError>
        where T: Tool + 'static; // 使用 DenyWrites
    pub fn with_policy<T>(tools, policy: Arc<dyn ApprovalPolicy>) -> Result<Self, RegistryError>
        where T: Tool + 'static;

    pub async fn authorize(
        &self,
        name: &ToolName,
        input: &Value,
        context: &RequestContext,
    ) -> Result<AuthorizedCall, AuthorizeError>;

    pub fn access(&self, name: &ToolName) -> Option<ToolAccess>;
    pub fn contains(&self, name: &ToolName) -> bool;
    pub fn specs(&self) -> &[ToolSpec];
}

pub trait TurnObserver: Send + Sync {
    fn on_event(&self, context: &RequestContext, event: &AgentEvent);
}
```

- `Tool::access` 取代 `is_read_only` / `requires_approval`：工具只声明副作用级别，是否需要审批完全由宿主策略决定。`ToolAccess` 标记 `#[non_exhaustive]`，为后续更细的级别留位。
- `ToolRegistry` 持有 `Arc<dyn ApprovalPolicy>`；`authorize` 是获得可执行工具的唯一入口。它先调用 `tool.preview`，构造带 `access` 的 `ApprovalRequest`，再调用 `policy.decide`。`Allow` / `AllowForSession` 返回 `AuthorizedCall`；`Deny` 返回 `AuthorizeError::Denied`。
- `new` / `from_shared` 默认装配 `DenyWrites`；`with_policy` / `from_shared_with_policy` 接收宿主策略。四条构造入口都不允许“无策略且无默认”的注册表。
- `AuthorizedCall` 拥有工具和本次输入，不实现 `Clone`，`call` 消费它；它证明“这个工具 + 这份输入”已被批准。`ToolRegistry::get` 被移除（读接口只剩 `access` / `contains` / `specs`），因此注册表不提供绕过授权的执行路径。
- 默认策略是 `DenyWrites`：只读放行，变更拒绝，并在原因里点名工具。`AllowAll` / `DenyAll` 必须显式选择。`AllowForSession` 仍只是提示；会话缓存由策略自己维护，可用 `RequestContext` 的扩展字段区分租户/会话。
- `preview` 在 `authorize` 内执行，属于授权成本；策略可以忽略它。`preview` 可以读文件，但不得产生副作用。
- `TurnEngine` 不再持有 `Approver`，也没有 `with_approver`：先 `authorize`（受 turn 截止/取消约束），再在 `tool_timeout` 下执行 `AuthorizedCall::call`。细节见 §8.3。
- `name()/description() -> &str`：运行时生成的工具（OpenAPI、每表一工具、MCP 适配）不必 `Box::leak`；`ToolRegistry` 在构造时已复制名字/描述。这个改动会波及所有 `Tool` impl（内置 6 个、`SkillTool`、测试），不只是把 `call/preview` 的参数改成 `_context`。
- 所有签名一次改完，不保留“忽略 context”的兼容层；默认实现会静默丢上下文，是多租户最危险的路径。
- 内置工具把参数改为 `_context` 即可，行为不变。
- `Tool` / `ApprovalPolicy` 暂时仍用 `#[async_trait]`；异步形态按 `DESIGN.md` §16.1 另行迁移，本次只改授权边界。
- `TurnObserver` 仍必须廉价：转发到 channel，不做终端/文件/网络 I/O。context 是引用，观察者需要什么就复制什么。
- K1 的 `TurnEngine::run` / `run_with_schema` 增加 `context: &RequestContext` 参数（§10.1）；`Agent` 的 `run_turn_with_context` / `run_once_with_context` 只是薄封装。`HistoryPolicy` 不再接收 provider；`PolicyCapabilities` 只带 `SummarizerHandle`，因此 `run<P: Provider + ?Sized>` 不需要为策略做强制转换。

### 8.3 超时、取消与工具执行

| 场景 | 行为 | 错误 |
| --- | --- | --- |
| 请求超过 `deadline` 或 `turn_timeout` | 中止 turn，回滚历史 | `TurnError::DeadlineExceeded { usage }` |
| 取消信号触发 | 中止 turn，回滚历史 | `TurnError::Cancelled { usage }` |
| 授权等待超过 turn 截止或被取消 | 中止 turn，不执行工具 | `TurnError::DeadlineExceeded` / `TurnError::Cancelled` |
| 单个工具执行超过 `tool_timeout` | 丢弃执行 future，返回 tool error，turn 继续 | `ToolError::Timeout { after_ms }` |
| provider 流无进展 | 中止 turn | `TurnError::Stalled`（已有） |

- turn 的生效截止时间取 `RequestContext.deadline` 与 `turn_timeout` 中更早者。
- provider 请求与 `stall_timeout` 取更早的截止。
- `ToolRegistry::authorize` 的等待（`preview` + `ApprovalPolicy::decide`）受同一个 turn 截止时间/取消约束：超时或取消中止 turn，不产生工具调用。`tool_timeout` 只包住 `AuthorizedCall::call`，因此人工审批耗时不会触发工具超时。
- 策略自身的内部超时应返回 `Approval::Deny(reason)`，作为工具结果返回模型，而不是 turn 级错误。
- `Summarizer::summarize` 调用（通过 `PolicyCapabilities` 注入）也受 turn 截止/取消约束；摘要超时/取消映射为 `ContextError::Policy`，再由引擎转成 `TurnError::Context`。
- `tool_timeout` 默认不设；工具自己的上限（如 Bash 120s）与引擎上限取更早者。
- 取消/超时会 drop 正在执行的工具 future；**工具副作用不回滚**。
- 工具执行仍默认串行；并行在 K3。
- CLI 在 turn 进行中按 Esc 触发 `Cancellation`，取消当前 turn 并回到 REPL；空闲时第一次 Ctrl-C 提示、第二次退出。

`ToolError` 同时增加 `External { message }`、`Timeout { after_ms }`、`Cancelled`：

- `External` 用于上游 API 5xx、数据库连接失败等，避免自定义工具把外部失败塞进 `InvalidInput`。
- `Timeout`/`External` 作为 `tool_result` 错误回给模型（`is_error = true`），不失败 turn；`Cancelled` 只用于工具**自己**决定放弃（例如工具内部有独立的取消源），同样作为 tool_result 返回。turn 级取消由引擎 drop future 并返回 `TurnError::Cancelled`，不会走到 `ToolError::Cancelled`。

### 8.4 工具结果上限

```rust
impl TurnEngine {
    pub fn with_max_tool_result_bytes(self, limit: usize) -> Self; // 默认 64 KiB
}
```

- 在字符边界截断，追加 `\n\n[tool output truncated: N of M bytes omitted]`。
- 模型与宿主都看得到截断标志；`ToolCallRecord.truncated` 同步标记。观察者通过 `ToolFinished.output` 里的标记文本看到截断；为了保持 `AgentEvent` NDJSON 契约不变，K1 不给事件加字段，需要结构化标志的宿主读 `TurnResult.tool_calls[].truncated`。
- 截断发生在**写日志之前**：`Event::ToolResult` 存的是模型实际看到的截断文本。全量输出必须由工具或宿主旁路保存；日志不是大结果的备份。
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
}

impl TurnError {
    BudgetExceeded { limit: BudgetLimit, usage: Usage },
}
```

- 默认不设；服务端应显式配置。
- 超限失败并回滚历史；已消耗的 token 通过 `TurnError::usage()` 上报。
- 轮数上限仍由 `max_iterations` / `TurnError::TooManyIterations` 表达，不并入 `BudgetExceeded`，避免两套语义。
- `max_tool_calls` 在每次工具调用**完成后**检查；超过时失败并回滚 turn（已执行的工具副作用不撤销）。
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
| HTTP 408 / 425 / 429 / 500 / 502 / 503 / 504 | 是 |
| `Transport` | 是 |
| `Stream`（尚未收到任何 `Delta`/`Finished`） | 是（错误本身不带时机，由包装层记录是否见过 delta） |
| `MalformedResponse` / `InvalidBaseUrl` / `InvalidHeader` | 否 |

409 默认不重试：它通常表示并发冲突，重试可能重复副作用；宿主确认幂等后可自行处理。

`ProviderError::Status` 增加 `retry_after: Option<Duration>`；只解析 `Retry-After` 的秒数形式，HTTP-date 暂不支持。

`is_retryable()` 只是单个错误的分类，不知道流是否已经输出。`RetryingProvider` 必须自己记录“是否见过 `Delta`”：见过就不再重试 `Stream`。工作流的 turn 级重试分类要把 `TurnError::DeadlineExceeded` / `Cancelled` / `BudgetExceeded` 一律视为不可重试。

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

- `WorkflowContext::agent` 的取消继续用 watch/drop；K1 把 `RequestContext` 的取消信号接进去，subagent turn 可被整体取消。`SubagentRequest` 保持可序列化，`RequestContext` 不可序列化，因此 `SubagentRunner::run` 增加 `context: &RequestContext` 参数（或由 `WorkflowContext` 持有并在 runner 内应用）；不要把 context 塞进 `SubagentRequest`。
- 摘要调用的 usage 通过 `Projection.usage` 计入 turn；引擎为每次摘要调用也发一个 `AgentEvent::Usage`，保证观察者/计费看到的总额与 `TurnResult.usage` 一致。
- 工作流已有的重试规则保留：失败尝试只有在**没有启动任何非只读工具**时才允许重试（前置文档 Q6）。
- CLI 的 `--print` 一次性运行和 REPL 都使用默认上下文；REPL 用 Esc 取消当前 turn，空闲时两次 Ctrl-C 退出。
- CLI 不为每个请求新增事件；`AgentEvent` 的 NDJSON 契约不变。

### 8.9 配置出口

K1 的新旋钮不能只挂在 `TurnEngine` 上：CLI 和工作流都经由 `AgentSpec` 构造引擎（`AgentSpec::engine` 是私有实现细节）。`AgentSpec` / `AgentSpecBuilder` 需要对应 setter：

```rust
impl AgentSpecBuilder {
    pub fn with_turn_timeout(self, timeout: Duration) -> Self;
    pub fn with_tool_timeout(self, timeout: Duration) -> Self;
    pub fn with_max_tool_result_bytes(self, limit: usize) -> Self;
    pub fn with_turn_budget(self, budget: TurnBudget) -> Self;
    pub fn with_context_budget(self, budget: u64) -> Self;
    pub fn with_history_policy(self, policy: HistoryPolicyHandle) -> Self;
    pub fn with_summarizer(self, summarizer: SummarizerHandle) -> Self;
    pub fn with_approval_policy(self, policy: Arc<dyn ApprovalPolicy>) -> Self;
}

impl AgentSpec {
    pub fn with_history_policy(&self, policy: HistoryPolicyHandle) -> Self;
    pub fn with_summarizer(&self, summarizer: SummarizerHandle) -> Self;
    // 其余旋钮同样提供 copy-with 方法；审批策略在注册表构造时固定，
    // 需要换策略时重新构建 AgentSpec。
}
```

每个 setter 在 `AgentSpec::engine()` 里转成对应的 `TurnEngine::with_*`。没有这些出口，服务端只能绕过 `AgentSpec` 直接建引擎，CLI/工作流的配置会分叉。

---

## 9. 安全与宿主职责

内核提供的是**机制**，不是**策略**。

| 内核保证 | 内核不保证 |
| --- | --- |
| 工具执行前必须经过 `ToolRegistry::authorize` 并取得 `AuthorizedCall` | `ApprovalPolicy` 的决策是否正确；`AllowAll` 会放行一切 |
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
6. **事件日志含原始 prompt、工具输入与输出，以及下游 payload**，可能含 PII/凭据。宿主负责加密、保留期与访问控制；`TurnObserver` 在落外部审计前脱敏，工具输入也要脱敏。
7. 一个会话同一时间只允许一个活跃 turn；宿主要么用进程内锁，要么用分布式租约。内核不提供会话锁。客户端重试要用请求幂等键去重；flush 失败后先 `resume`/对账（§6.3），不要直接重跑。
8. 不要在工具已经执行副作用后自动重试整个 turn；只有在没有启动任何非只读工具时才安全。
9. 工具结果上限截断后，日志里只有截断文本（§8.4）；需要完整输出的场景由工具写对象存储/日志，事件日志不承担大结果备份。
10. 事件日志现在带 `recorded_at_millis` 和可选的 `kernel.usage@v1`；但 `stop_reason`、失败细节等仍不在核心事件里，完整审计应由宿主旁路记录。

---

## 10. 接口草案与会话

### 10.1 TurnSession

把“日志 + 读模型 + 策略”合成一个会话对象，避免引擎参数膨胀：

```rust
pub struct TurnSession {
    history: History,
    reader: EventReaderHandle,
    writer: EventWriterHandle,
    policy: HistoryPolicyHandle,
}

impl TurnSession {
    /// 新建一个空会话；日志应为空，`materialized_through = Some(Seq::ZERO)`。
    /// reader/writer 必须是 read-your-writes 一致的配对。
    pub fn new(
        reader: EventReaderHandle,
        writer: EventWriterHandle,
        policy: HistoryPolicyHandle,
    ) -> Self;
    pub fn in_memory() -> Self;                    // RawHistoryPolicy + InMemoryEventLog
    pub fn in_memory_with_policy(policy: HistoryPolicyHandle) -> Self;

    /// 从已有日志恢复：先 `restore` 到 `latest_seq`，再返回可运行的 session。
    /// 服务端每个请求加载会话时用这个入口。恢复不摘要、不调用 provider。
    pub async fn resume(
        reader: EventReaderHandle,
        writer: EventWriterHandle,
        policy: HistoryPolicyHandle,
    ) -> Result<Self, ContextError>;

    /// 在 store 失败/对账后从零重新恢复；失败时保持原 History 不变。
    pub async fn reload(&mut self) -> Result<(), ContextError>;

    pub fn history(&self) -> &History;
    pub fn reader(&self) -> &EventReaderHandle;
    pub fn writer(&self) -> &EventWriterHandle;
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

    // K1：上面的两个方法增加 `context: &RequestContext` 参数。
    // 策略只通过 `PolicyCapabilities` 拿摘要能力，不需要把 `P` 收窄为 `Sized`。
}
```

- `TurnEngine::run` 的 `&mut History` 参数被 `&mut TurnSession` 取代；旧签名不保留兼容层。
- `resume` 内部构造 `RestoreRequest`（`turn_start` 取 `latest_seq + 1`，空日志取 `START`；`through = None` 表示到 `latest_seq`），调用策略的 `restore`，投影通过 §7 的规则 1–6 与 8；恢复阶段的失败返回 `ContextError`，不写 turn 事件。恢复不摘要、不调用 provider（§5.2）。
- `run` 只应在已恢复的 session 上调用；如果 `latest_seq > materialized_through`（含 `None` 或 `Some(ZERO)` 但日志非空），`run` 先调用一次 `reload`/恢复，否则返回 `TurnError::Context`。
- `TurnSession` 在引擎内部拆分字段，同时拿到 `&mut history`、`&reader`、`&writer`、`&policy`。
- `history` 只在一次 turn 内可变；跨 turn 由 `Agent` 持有 session。
- `resume`/`reload` 只使用 reader 与 policy；writer 只用于后续 turn 的 append/flush。读端与写端必须满足 §3.2 的 read-your-writes 契约。

### 10.2 Agent / AgentSpec

现有入口仍是 `AgentBuilder`，不在 `Agent` 上新增 `new`。`AgentBuilder` 增加：

```rust
impl<P: Provider> AgentBuilder<P> {
    /// 在 build 之前替换事件存储；读写端必须配对一致，日志必须为空（新会话）。
    /// 已有日志请用 `with_session(TurnSession::resume(...))`。
    pub fn with_event_store(self, reader: EventReaderHandle, writer: EventWriterHandle) -> Self;
    /// 使用这个策略；默认 RawHistoryPolicy。
    pub fn with_history_policy(self, policy: HistoryPolicyHandle) -> Self;
    /// 注入摘要能力；策略只通过 `PolicyCapabilities` 使用它，拿不到 provider。
    pub fn with_summarizer(self, summarizer: SummarizerHandle) -> Self;
    /// 直接注入已恢复的 session（优先级最高）。
    pub fn with_session(self, session: TurnSession) -> Self;
    /// 在 build 时把策略装进工具注册表；默认 DenyWrites。
    pub fn with_approval_policy(self, policy: Arc<dyn ApprovalPolicy>) -> Self;
}
```

```rust
pub struct Agent<P> {
    provider: P,
    spec: AgentSpec,
    session: TurnSession,
}

impl<P: Provider> Agent<P> {
    pub async fn run_turn(&mut self, prompt: Prompt) -> Result<TurnResult, TurnError>;
    pub async fn run_turn_with_context(
        &mut self,
        context: &RequestContext,
        prompt: Prompt,
    ) -> Result<TurnResult, TurnError>;
    pub fn history(&self) -> &History;
    pub fn session(&self) -> &TurnSession;
}

impl AgentSpec {
    pub fn with_history_policy(&self, policy: HistoryPolicyHandle) -> Self;
    pub fn with_summarizer(&self, summarizer: SummarizerHandle) -> Self;
    pub async fn run_once<P>(&self, provider: &P, prompt: Prompt) -> Result<AgentRun, TurnError>;
    pub async fn run_once_with_session<P>(
        &self,
        provider: &P,
        session: &mut TurnSession,
        prompt: Prompt,
    ) -> Result<TurnResult, TurnError>;
    pub async fn run_once_with_context<P>(
        &self,
        provider: &P,
        context: &RequestContext,
        prompt: Prompt,
    ) -> Result<AgentRun, TurnError>;
}
```

- `AgentSpec` 持有 `HistoryPolicyHandle`；一次 `run_once` 使用新的 `TurnSession::in_memory_with_policy(...)`，不跨调用泄漏状态。
- `AgentSpecBuilder` 也提供 `with_history_policy`、`with_summarizer` 和 §8.9 的 K1 旋钮；`AgentSpec` 的 copy-with 方法只用于已构建的 spec。
- `AgentSpecBuilder::with_approval_policy` 在 build 时把策略装进 `ToolRegistry`；`AgentSpec` / `AgentBuilder` 不再有 `with_approver`。策略随注册表固定，改变策略要重新构建注册表/spec；子代理复用已授权的注册表。
- `run_once_with_session` 使用 session 自带的策略；`AgentSpec` 的 policy 只用于 `run_once` 新建的 session。两者不一致时以 session 为准。
- `AgentBuilder::with_history` 被移除：新模型下 History 必须由日志派生。已有消息要么在构造时写成 `UserMessage`/`AssistantMessage` 事件，要么继续留在旧 API（0.2 不支持两者混用）。
- 工作流 subagent 每次独立 session（独立日志），满足隔离。
- `AgentRun` / `StructuredAgentRun` 继续返回 `history`；需要事件日志的宿主用 `run_once_with_session`。

### 10.3 事件与观察者

- `AgentEvent` 仍是观察者契约与 `stream-json` 载荷，**不**把事件存储的核心事件直接暴露给终端消费者。事实事件与观察者事件是两条契约：前者可持久化、可重放；后者是运行时通知，不作为恢复依据。
- J1 不新增 `AgentEvent` 变体；K1 的 `TurnObserver::on_event` 增加 `&RequestContext` 参数。
- 当前 `AgentEvent` 没有 `ApprovalRequested`。服务端审批按 §8.2 在 `ToolRegistry::authorize` 内以 `ApprovalPolicy` 同步完成；如果以后需要人工在环的异步审批，再增加事件与挂起/恢复协议，不在 K1 范围。
- 摘要调用的 usage 也发 `AgentEvent::Usage`（§8.8），宿主计费不需要读内核内部。
- 宿主若要做审计，读事件存储（`EventReader`）或实现一个 observer；两者职责不同：日志是事实，事件是实时流。

---

## 11. 分阶段实施

### 11.1 J1a：事件日志与物化历史

**改动**

| crate | 改动 |
| --- | --- |
| `agnes-history` | `Seq` / `Event` / `DownstreamEvent` / `StoredEvent`（含 `recorded_at_millis`）/ `EventReader` / `EventWriter` + 句柄 / `InMemoryEventLog` / `History` 物化模型 / `HistoryEntry` / `EntrySource` / `EventLogError` |
| `agnes-turn` | `TurnSession`（`resume`/`reload`）；`HistoryPolicy` / `Summarizer` trait + 句柄；`Trigger` / `MaterializeRequest` / `Projection` / `ProjectedSource` / `SeqRange` / `ContextError`；`RawHistoryPolicy`；引擎 append/stream/flush；`TurnAborted { category, reason }` + 快照；`TurnError::{Store, Context}`；`History` 替换与尾追加（§4.3） |
| `agnes-agent` | `Agent` 持有 `TurnSession`；`AgentSpec` 默认 raw 策略；one-shot 新 session |
| `agnes-cli` | 内部适配 `History` 新 API；行为不变 |

**测试**

| 测试 | 断言 |
| --- | --- |
| reader/writer 契约 | append 从 1 递增；正/反向顺序；`latest_seq`；读端没有写方法 |
| 可见性/flush | append 后未 flush 可读；flush 成功 |
| read-your-writes | 写端 append 后配对读端立即可见；`latest_seq` 单调不减 |
| 成功事件序列 | TurnStarted…TurnFinished；`turn_start` 匹配 |
| provider 失败 | TurnAborted；History 回快照；usage 保留 |
| 工具失败 | tool_result error；turn 继续；日志记录 |
| 恢复 | `TurnSession::resume` 后 History = 全量重放；`latest_seq > materialized_through` 时 `run` 先恢复，不丢日志 |
| 尾追加重建 | 有缺口时不推进 `materialized_through`；重建不重复当前 prompt |
| 恢复后失败 | snapshot 是恢复后的 History；失败回滚不丢旧会话 |
| restore 不摘要 | `restore` 期间 `Summarizer` 调用次数为 0；`resume`/`reload` 签名不带 provider |
| 恢复检查点 | 最新 `kernel.compaction@v1` 决定基线；旧检查点不生效；未知 `policy_version` 全量重放 |
| 时间戳 | `StoredEvent.recorded_at_millis` 单调不减 |
| abort 原因 | `TurnAborted.category` / `reason` 可为空；物化只依赖区间边界，不受影响 |
| usage 下游 | 每次 provider 返回后有 `kernel.usage@v1`；未知 kind 被 raw policy 忽略 |
| 增量 | `materialized_through` 推进；第二次无事件可读 |
| 未终止 turn | 非当前 turn 丢弃；当前 turn 保留 |
| aborted 区间 | 区间内消息与 Downstream 全部跳过 |
| store 注入失败 | `TurnError::Store`；快照恢复 |
| flush 边界 | 成功/失败各一次 |
| one-shot/Agent | 每次独立日志；Agent 跨 turn 保留 |
| 结构化修复轮 | 日志有两个 turn；`StructuredTurn` / 错误累计两轮 usage |

### 11.2 J1b：下游事件与投影校验

**改动**

| crate | 改动 |
| --- | --- |
| `agnes-turn` | 投影校验；`Trigger::BudgetPressure` 的触发逻辑；`Summarizer` + `ProviderSummarizer`；`SummaryHistoryPolicy`（调用摘要、追加 `kernel.compaction@v1`、声明 superseded）；`restore` 投影校验 |
| `agnes-history` | 无结构变化；补充 `Downstream` 回放测试 |

**测试**

| 测试 | 断言 |
| --- | --- |
| 合法 raw 投影 | 接受 |
| 重复/乱序 Event Seq | 拒绝 |
| superseded 覆盖保留 Seq / 重叠 / 越界 | 拒绝 |
| materialized_through 低于保留 Seq / 高于 latest_seq | 拒绝 |
| 最新 prompt 缺失/改写/被替代 | 拒绝 |
| 工具配对破坏 | 拒绝（缺结果/孤儿/错 id） |
| 非法 Appended 索引 | 拒绝 |
| 注入核心事件 | 类型系统保证：`appended` 只接受 `DownstreamEvent` |
| 未知 Downstream | raw policy 忽略，不报错 |
| 策略切换 | raw 接旧摘要日志时重新展开原文；消息序列仍是合法上下文 |
| 当前 turn 内容不等 | 拒绝 |
| Downstream 摘要前放且 Seq 较大 | 接受 |
| 端到端压缩 | 日志有 `kernel.compaction@v1`；History = summary + tail；恢复只读最新检查点，不重新摘要；`Projection.usage` 计入 turn |
| mid-turn 压缩后失败 | TurnAborted；恢复跳过 summary |
| 摘要 usage | 计入 turn |
| 摘要能力失败 | `ContextError::Policy` → `TurnError::Context` |
| 摘要溢出重试 | `SummarizeError::Overflow` 裁旧消息后重试，次数有界 |
| restore 写入 | `appended` 非空或 `usage` 非 0 的恢复投影被拒绝（规则 8） |

**实施状态**：已实施（2026-12-12）。实现偏差：

- 摘要句柄由 `TurnSession` 持有（`with_summarizer`），经 `PolicyCapabilities` 传给策略；`AgentSpec` / `AgentSpecBuilder` / `AgentBuilder` 同步提供 `with_summarizer`。
- `validate_projection` 用 `ProjectionMode::{Restore, Materialize}` 取代 bool 参数，以满足工作区 `max-fn-params-bools = 0`。
- `SummarizerHandle` 对 `Arc<T>` 透明实现 `Summarizer`，便于宿主共享同一个摘要器。
- `SummaryHistoryPolicy` 在一次 turn 内最多压缩一次：只摘要当前 turn 之前的 `Event` 条目；若历史中只剩旧摘要（没有更早的 `Event` 条目），返回 raw 投影而不做“摘要的摘要”。
- 检查点格式非法时 `restore` 忽略它并回退到 raw 历史，不使恢复失败。

### 11.3 K1：运行时护栏

**改动**

| crate | 改动 |
| --- | --- |
| `agnes-runtime`（新） | `RequestContext` / `Cancellation` / `Extensions` |
| `agnes-tool` | `Tool::call/preview`、`ApprovalPolicy::decide` 加 context；`Tool::access`；`ToolRegistry::authorize` + `AuthorizedCall` + `AuthorizeError`；移除 `ToolRegistry::get`；`ToolError::{External, Timeout, Cancelled}`；`name/description -> &str` |
| `agnes-turn` | `TurnObserver::on_event` 加 context；`HistoryPolicy::materialize` 加 context；turn/tool timeout；取消；工具结果上限；`TurnBudget`；`TurnError::{DeadlineExceeded, Cancelled, BudgetExceeded}`；`ToolCallRecord.truncated` |
| `agnes-provider` | `ProviderError::is_retryable`；`Status.retry_after`；`default_client()`；`with_client()` |
| `agnes-agent` | context 透传；`run_turn_with_context` / `run_once_with_context`；re-export `RequestContext`；`AgentSpecBuilder::with_approval_policy` 取代 `with_approver`；`AgentSpec` / `AgentSpecBuilder` 增加 §8.9 的旋钮 setter |
| `agnes-workflow` | subagent 取消传播（`SubagentRunner::run` 带 context）；重试分类去重 |
| `agnes-cli` | `CliApprover` → `CliApprovalPolicy`，装进 `ToolRegistry`；适配新签名；SIGINT → `Cancellation` |

**测试**

| 测试 | 断言 |
| --- | --- |
| context 透传 | Tool/ApprovalPolicy/Observer/Policy 拿到同一 context |
| deadline | turn 中止；History 回滚 |
| 授权令牌 | `authorize` 返回的 `AuthorizedCall` 不可 Clone；拒绝/未知工具不产生执行 |
| 默认策略 | `DenyWrites` 放行只读、拒绝变更；`AllowAll` 显式放行 |
| 审批/摘要超时 | `authorize` 等待受 deadline 约束；摘要取消 → `TurnError::Context` |
| cancellation | provider/工具中取消；中止 |
| 工具 timeout | 作为 tool_result 错误；turn 继续 |
| 64 KiB cap | 截断并标注；日志存截断文本 |
| 预算 | 可选；默认无限制；轮数仍走 `TooManyIterations` |
| retryable | 408/425/429/5xx/transport 分类；stream 见 delta 后不重试；retry_after |
| 配置出口 | 通过 `AgentSpecBuilder` 设置的 timeout/budget/cap 在引擎上生效 |
| 共享 client | `with_client` 生效 |
| workflow/CLI | 取消传播；Esc 回 REPL，两次 Ctrl-C 退出 |

**实施状态**：已实施（2026-12-12）。实现记录：

- `ApprovalRequest` 增加 `description` 与 `access`，审批提示可显示工具说明与访问级别；`Tool::is_read_only` / `requires_approval` 合并为 `Tool::access() -> ToolAccess`。
- `PolicyCapabilities` 按 §5.1 携带 `trace_id`、`cancellation` 与 `deadline`（而非本节表格的概述），`TurnSession::materialize` 与摘要等待同样受取消与截止约束。
- 工具结果默认上限 64 KiB，按字符边界截断，`ToolCallRecord.truncated` 标注；`TurnBudget` 可分别限制 token 与工具调用次数。
- 工作流 `SubagentRunner::run` 接收 `&RequestContext`；每次尝试共享 run 的 `Cancellation`，配置 `agent_timeout` 时设置对应 deadline；重试分类复用 `ProviderError::is_retryable()`。
- CLI 的 `CliApprovalPolicy` 装入 `ToolRegistry` 默认策略；REPL 在 turn 内临时关闭 canonical/echo/ISIG，Esc 通过 `Cancellation` 取消当前 turn 并回滚，首次 Ctrl-C 提示、第二次退出；审批提示通过共享的 stdin gate 暂停按键读取并临时恢复行编辑，避免按键线程吞掉用户回答；`--print`/stdin 一次性运行把取消当作错误。
- CLI 交互式 text 会话改用 ratatui 全屏 TUI（`tui.rs`，2026-12-14）：终端线程独占 raw mode / alternate screen，渲染转录区、输入行、状态栏并读取按键；turn 循环经 channel 接收 `Submit`/`Interrupt`/`Exit`，观察者与 `UiPrompter` 把事件送回终端线程。审批以居中模态框显示工具、访问级别、描述与参数，`[y]/[s]/[n]` 的答案经 oneshot 直接回到 `ApprovalPolicy::decide`，因此 turn 等待审批时提示必然可见；Esc 取消、空闲两次 Ctrl-C 退出与行式 REPL 一致。`--output-format json/stream-json` 仍使用 `keys.rs` 的行式路径。
- 取消是调用方主动请求，因此 `TurnError::Cancelled` 不产生 `AgentEvent::Error`，只追加 `TurnAborted { category: Cancelled }`；宿主自己已有取消提示，事件流不再重复。
- K2（反应式 `ContextOverflow` 压缩、`RetryingProvider`、prompt 缓存断点等）仍待实施。

### 11.4 K2 / K3

**K2**

- 反应式 `ContextOverflow` 压缩：provider 返回上下文超长后调用策略并重试一次。
- `RetryingProvider` + `RetryPolicy` + `Retry-After`；工作流分类去重。
- prompt 缓存断点（会话前缀）；可选 `tracing` feature。
- `ToolRegistry::select`；持久化读写端参考实现（如 file/SQL）。
- 物化快照可选：把 `History` + `materialized_through` 作为缓存层，仍需从事件日志恢复。

**K3**

- `ToolExecution::Parallel` + 事件顺序语义 + 结果按请求顺序回填。
- 动态工具（OpenAPI/DB 元数据生成）示例。
- 压测：并发会话、长会话、大工具结果、取消风暴。
- 视需要做 MCP 适配器。

### 11.5 提交顺序与门禁

1. `事件溯源契约与 J1/K1 计划（含 2026-12-11 审阅修订）`（本文）
2. `EventReader/EventWriter 与物化 History（J1a）`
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
- `Tool::name/description -> &str`、`Tool::call/preview`、`TurnObserver::on_event` 在 K1 一次性破坏；`HistoryPolicy::{restore, materialize}`、`Trigger`、`PolicyCapabilities`、`TurnSession::resume`/`reload` 在 0.2 破坏（见下）。
- 授权重设计：`Tool::is_read_only` / `requires_approval` 合并为 `Tool::access`；`Approver` 改为 `ApprovalPolicy`；`TurnEngine` 删除 `with_approver`，工具执行改为 `ToolRegistry::authorize` + `AuthorizedCall::call`；`ToolRegistry::get` 移除，新增 `authorize` / `access` / `contains`；`AgentSpec` / `AgentSpecBuilder` 的 `with_approver` 改为 `with_approval_policy`；注册表默认策略为 `DenyWrites`。
- `AgentEvent` 的 `non_exhaustive` 契约不变；J1b 新增 `CompactionStarted` / `CompactionFinished`，旧观察者无需改动。
- `History` 不再是持久化格式；持久化契约是 `EventReader`/`EventWriter` 与 `Event` schema。
- 事件读写分离：不再提供合并的 `EventLog` trait；`TurnSession` 接收读/写句柄对，宿主必须保证 read-your-writes。
- 0.2 的事件形状变化：`StoredEvent.recorded_at_millis`、`Event::Downstream(DownstreamEvent)`、`TurnAborted { category, reason }`、`Seq::get`。没有旧版本日志需要迁移（0.1 尚未实现事件日志）。
- `Projection.appended` 从 `Vec<Event>` 改为 `Vec<DownstreamEvent>`；`Projection` 增加 `materialized_through`；`MaterializeRequest` 增加 `last_input_tokens` / `context_window`。
- `TurnSession::resume` / `reload` 是新增入口，且不再接收 provider；`AgentBuilder` 增加 `with_event_store` / `with_history_policy` / `with_summarizer` / `with_session`，移除 `with_history`（History 必须由日志派生）。`AgentSpec` / `AgentSpecBuilder` 增加 `with_summarizer`；`HistoryPolicy` 不再接收 `&dyn Provider`，改为 `PolicyCapabilities`。
- 公开异步接口改用 RPITIT + `Send`，`async-trait` 只允许出现在私有对象安全适配层；存量 `Provider` / `Tool` / `ApprovalPolicy` / `SubagentRunner` / `Workflow` 按 `DESIGN.md` §16.1 逐步迁移，不与 J1a/J1b 混做。授权令牌重设计与异步形态迁移分开提交。
- 前置文档 v1 的 Q1–Q32 决策不变；本文只影响内核路径，CLI 接入节奏不变。
- 前置文档 Q6（首个非只读工具后禁用整轮重试）继续有效。
- 前置文档 §5.2/§5.3 的 `ApprovalPolicy`/`Tool` 签名是 v1 评审版本；本文 §8.2 是 K1 目标契约，冲突处以本文为准。

---

## 13. 未决事项

1. 精确 token 估算：J1b 先用最近一次 `usage.input_tokens` 与 `context_budget` 的简单比较；是否引入 tokenizer/校准留到 K2。
2. 模型上下文窗口表由内核维护还是宿主传入（前置文档 Q4 未决）；K1 之前由宿主填 `context_window`。
3. 是否在 K2 提供持久化读写端参考实现，还是只留 trait。
4. 物化快照的落点与失效策略（事件日志仍是事实）。
5. 同一会话并发请求的宿主方案：进程内锁、分布式租约，还是队列。
6. 反应式 `ContextOverflow` 的重试次数与退避。
7. 并行工具执行时 `ToolStarted` / `ToolFinished` 的事件顺序契约（K3）。
8. prompt 缓存断点的启用阈值与最大数量。
9. provider 重试在“首个流事件之前”的判定边界。
10. USD 预算的汇率来源与更新频率。

---

## 附录 A：关键文件索引

> 行号会随代码演进漂移；以符号名和文件为准。

| 主题 | 文件 |
| --- | --- |
| 事件日志、物化 History | `crates/agnes-history/src/lib.rs`（J1a 重写） |
| 策略、投影、校验、引擎 | `crates/agnes-turn/src/lib.rs`（J1a/J1b） |
| 事件观察者契约 | `crates/agnes-turn/src/observer.rs` |
| 请求上下文（K1） | `crates/agnes-runtime/src/lib.rs` |
| Tool / 授权 | `crates/agnes-tool/src/tool.rs`、`policy.rs`、`authorized.rs` |
| 工具注册与 spec | `crates/agnes-tool/src/registry.rs` |
| 内置工具 | `crates/agnes-tool/src/builtin/` |
| Agent / AgentSpec | `crates/agnes-agent/src/lib.rs`、`spec.rs` |
| Provider 请求与错误 | `crates/agnes-provider/src/provider.rs`、`error.rs` |
| HTTP 客户端 | `crates/agnes-provider/src/http.rs` |
| 工作流限额与重试分类 | `crates/agnes-workflow/src/limits.rs`、`runner.rs` |
| CLI 适配点 | `crates/agnes-cli/src/main.rs`、`provider.rs`、`policy.rs`、`observer.rs` |

## 附录 B：与 v1 决策的关系

- 本文不改变 `agent-cli-and-workflow-review.md` 的 v1 范围与 Q1–Q32 决策。
- 前置文档中列为 v1.1 的 `SessionStore`、`/compact`、`tracing`、USD 预算，因后端嵌入需求提前进入内核路径；`SessionStore` 的角色由 `EventReader`/`EventWriter` 承担，CLI 仍按 v1.1 节奏接入持久化。
- 前置文档 Q15（prompt caching 进 v1）只覆盖 system block；本文的会话前缀缓存属于 K2。
- 前置文档 §5.2（`ApprovalPolicy`，原 `Approver`）与 §5.3（`Tool`）的签名草案是 v1 评审版本；本文 §8.2 是 K1 目标契约，冲突处以本文为准。
- 本文此前的 Q33–Q53 讨论按主题并入各节；Q 编号不再作为稳定标识，后续以章节与小节为准。
