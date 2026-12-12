# J1b 实施计划：下游事件、预算触发与压缩策略

> 依据：`DESIGN.md` §3.5/§6/§7、`docs/backend-agent-kernel.md` §5、§7、§11.2
> 状态：已实施（2026-12-12）
> 目标版本：0.2（增量，保持 J1a 行为兼容）
> 不做：`Trigger::Overflow` / provider 上下文超长重试（K2）、精确 tokenizer、CLI 新开关、跨检查点增量扫描优化

## 0. 目标

把 J1a 预留的"下游事件生产者、预算触发、摘要能力、压缩策略"接通：

1. 引擎在每次 provider 响应后写 `kernel.usage@v1`，并维护 `last_input_tokens`。
2. 引擎在 turn 开始与预算压力点调用 `materialize`，并把 `Projection.appended` 写成 `Event::Downstream`。
3. 新增 `ProviderSummarizer`（把 `Provider` 适配为 `Summarizer`）。
4. 新增 `SummaryHistoryPolicy`：按预算调用摘要、追加 `kernel.compaction@v1`、声明 `superseded`；`restore` 只读最新已提交检查点，不重新摘要。
5. 投影校验放开 materialize 的 `appended`，补齐 `Appended` 索引规则；`restore` 仍执行规则 8。

## 1. 关键决策

- **默认策略不变**：`AgentSpec` 仍默认 `RawHistoryPolicy`；`SummaryHistoryPolicy` 由宿主显式注入。CLI 不新增开关。
- **usage 下游事件**由引擎生产（J1a 明确把"下游事件生产者"留给 J1b）；payload 为 `{input_tokens, output_tokens, model}`。摘要产生的 usage 也写一条，model 取本次 turn 的模型。
- **预算**：`context_budget` 优先；否则 `context_window.saturating_sub(max_output_tokens)` 作为隐含预算。`last_input_tokens >= budget` 视为压力。无预算配置时不触发 `BudgetPressure`。
- **压缩粒度**：v1 只做"前缀替代 + 尾部保留"。`SummaryHistoryPolicy` 在需要压缩时把"当前 turn 之前的全部已物化条目"替换为一条摘要，保留当前 turn。
- **检查点可见性**：只有位于**已提交 turn**（有 `TurnFinished`）内的 `kernel.compaction@v1` 才能作为恢复基线；aborted/未完成 turn 内的检查点一律忽略。
- **检查点读取**：J1b 用单次正向重放同时完成 turn 过滤与"最新已提交检查点"选择；`stream_reverse` 的增量优化留到后续（不改变语义）。
- **摘要消息**：`role = User`，文本前缀 `[conversation summary]\n`（kernel §5.5）。
- **摘要失败**：`SummarizeError::Overflow` 时策略丢弃最旧一半消息重试一次，仍失败则返回 `ContextError::Policy`；其他错误不重试，直接失败（不静默降级）。
- **turn usage**：`TurnResult.usage` / `TurnError.usage()` 计入 `Projection.usage`（摘要用量计入触发它的 turn）。

## 2. 目标 API

### 2.1 下游载荷（`agnes-turn/src/downstream.rs`）

```rust
pub const USAGE_KIND: &str = "kernel.usage@v1";
pub const COMPACTION_KIND: &str = "kernel.compaction@v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsagePayload {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub model: Text,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionCheckpoint {
    pub version: u32,                 // 1
    pub policy: Text,                 // "summary@v1"
    pub superseded: Vec<SeqRange>,
    pub summarized_through: Seq,
    pub messages: Vec<Message>,       // v1 为一条摘要消息
    pub model: Text,
    pub usage: Usage,
    pub trigger: Text,                // "turn_start" / "budget_pressure"
    pub idempotency_key: Text,
}
```

`SeqRange`、`Trigger` 增加 `Serialize`/`Deserialize`。

### 2.2 `TurnSession`

```rust
impl TurnSession {
    pub fn last_input_tokens(&self) -> Option<u64>;
    pub(crate) fn record_usage(&mut self, usage: Usage);
    pub(crate) async fn materialize(&mut self, request: MaterializeRequest<'_>)
        -> Result<Materialized, ContextError>;
}

pub(crate) struct Materialized {
    pub usage: Usage,
    pub superseded: Vec<SeqRange>,
    pub summarized_through: Option<Seq>,
    pub appended: usize,
}
```

- `materialize`：校验（允许 `appended`）→ 依次 append `Projection.appended` → 把 `Appended(i)` 解析为 `Downstream(seq)` → 推进水位 → 替换 history。
- `resume`/`reload`：反向扫描最新 `kernel.usage@v1` 初始化 `last_input_tokens`；读取失败不阻塞恢复（视为 `None`）。

### 2.3 引擎

```rust
impl TurnEngine {
    pub fn with_context_budget(self, budget: Option<u64>) -> Self;
    pub fn with_context_window(self, window: Option<u64>) -> Self;
}
```

- 每次 provider 响应后：`session.record_usage(usage)`；append `kernel.usage@v1`；emit `AgentEvent::Usage`。
- turn 开始与预算压力物化时传入 `last_input_tokens`、`context_budget`、`context_window`。
- 工具循环底部，若存在预算压力，调用 `materialize(BudgetPressure)`；`Projection.usage` 计入 turn usage 并写 usage 下游事件。
- 当 `superseded` 非空或 `appended > 0` 时 emit `AgentEvent::CompactionStarted` / `CompactionFinished`。
- `AgentSpec`/`AgentSpecBuilder` 增加 `context_budget` / `context_window` 与 setter，透传到引擎。

### 2.4 摘要能力（`agnes-turn/src/summarizer.rs`）

```rust
pub struct ProviderSummarizer<P: Provider + ?Sized> { /* Arc<P> */ }

impl<P: Provider + ?Sized> ProviderSummarizer<P> {
    pub fn new(provider: Arc<P>) -> Self;
}

impl<P: Provider + ?Sized + 'static> Summarizer for ProviderSummarizer<P> { ... }
```

- 固定 system 提示："Summarize the conversation for later context. Be concise and factual."
- `CompletionRequest`：`model = Some(req.model)`，`messages = Context::new(req.messages)`，无工具、无 schema，`max_tokens = req.max_output_tokens`。
- 文本取所有 `ContentBlock::Text` 拼接；`Summary.model = req.model`；`usage` 来自响应。
- `ProviderError` → `SummarizeError::Failed`；`ModelId` 解析失败 → `SummarizeError::Failed`。

### 2.5 压缩策略（`agnes-turn/src/summary.rs`）

```rust
pub struct SummaryHistoryPolicy { /* 无状态 */ }
```

- `restore`：正向重放；维护每个 turn 的缓冲；`TurnFinished` 提交时记录该 turn 内最新的合法检查点；EOF 后取**最新已提交检查点**作为基线（其 `messages` 用 `Downstream(checkpoint_seq)` 作来源），再拼接 `summarized_through` 之后的条目；没有检查点则等价 raw。未知 kind/version 忽略。
- `materialize`：
  - 无预算或 `last_input_tokens < budget` 且 `trigger == TurnStart` → 返回 raw 投影（`appended`/`usage` 为空）。
  - 需要压缩且存在当前 turn 之前的条目 → 摘要这些消息；`superseded = [START, last_prior_seq]`；`summarized_through = last_prior_seq`；条目 = 摘要（`Appended(0)`）+ `last_prior_seq` 之后的条目；`appended = [compaction]`；`usage = summary.usage`。
  - 没有可压缩条目 → no-op raw。
- 幂等键：`format!("{COMPACTION_KIND}:{last_prior_seq}:{model}")`。

### 2.6 校验

```rust
pub(crate) fn validate_projection(
    projection: &Projection,
    latest_seq: Seq,
    current: Option<&CurrentTurn<'_>>,
    appended_allowed: bool,
) -> Result<(), ContextError>;
```

## 3. 任务顺序（TDD）

1. `agnes-turn`：下游载荷、`SeqRange`/`Trigger` serde、校验放开 `appended` + `Appended` 索引规则。
2. `TurnSession`：`record_usage`/`last_input_tokens`、materialize 写 appended/解析来源/返回 `Materialized`。
3. 引擎：usage 下游事件、预算配置、预算压力物化、`Compaction*` 事件、turn usage 计入。
4. `agnes-agent`：`context_budget`/`context_window` 与 setter 透传。
5. `ProviderSummarizer` + tests。
6. `SummaryHistoryPolicy` restore/materialize + tests。
7. 端到端测试：压缩→恢复不重摘要→策略切回 raw 展开原文→aborted 检查点忽略。
8. 更新文档状态、CLAUDE.md、ledger；跑全部门禁。

## 4. 测试清单

| 测试 | 断言 |
| --- | --- |
| usage 下游 | 每次 provider 返回后一条；payload 字段正确；Seq 连续 |
| last_input_tokens | 跨 turn 保留；resume 后从日志恢复；摘要后不丢 |
| 预算触发 | 达到 budget 时调用 `BudgetPressure`；未达到不调用；只给 window 时用隐含预算 |
| appended 写入 | materialize 先写 Downstream 再替换 history；`Appended(i)` 解析为实际 Seq |
| appended 校验 | materialize 接受合法 appended；restore 拒绝非空 appended；索引越界/重复拒绝 |
| ProviderSummarizer | 文本拼接、model、usage、ProviderError 映射 |
| SummaryHistoryPolicy 压缩 | 摘要+尾部保留；superseded/summarized_through 正确；当前 prompt 仍在 |
| 恢复检查点 | 只读最新已提交检查点；不调用 summarizer；aborted turn 内检查点忽略；旧检查点不生效 |
| 策略切换 | raw 读旧摘要日志时展开原文 |
| 摘要失败 | 普通错误 → ContextError::Policy → TurnError::Context；Overflow 重试一次 |
| 摘要 usage | 计入 TurnResult/turn usage 并写 usage 下游事件 |
| mid-turn 压缩后失败 | history 回快照；恢复不采用 aborted 检查点 |
| 压缩事件 | CompactionStarted/Finished 在压缩时各一次 |

## 5. 验收

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
cargo run -q -p agnes-cli -- --provider mock --print "hi"
```

## 6. 风险

1. **事件序号变化**：J1a 测试断言每 turn 4 条事件；加入 usage 后变为 5 条，需要同步更新（行为变化符合 kernel §6.1）。
2. **压缩后 mid-turn 失败**：检查点位于 aborted turn，恢复必须忽略；用端到端测试锁定。
3. **摘要用量与事件一致性**：先校验投影，再写 appended；写入失败则 turn 失败、history 回快照，不留半截检查点（单条 append 原子）。
4. **预算判定无 tokenizer**：只比较最近一次 `input_tokens`；文档写明这是 J1b 的近似。
5. **策略仍无状态**：`SummaryHistoryPolicy` 不缓存任何会话数据，全部从日志与 history 派生。

## 7. 实施记录

任务 1–7 全部完成；对应测试见 §4 与各模块测试。实现偏差：

- **摘要注入点**：`PolicyCapabilities.summarizer` 需要由 session 提供，因此新增 `TurnSession::with_summarizer`；`AgentSpec` / `AgentSpecBuilder` / `AgentBuilder` 也提供 `with_summarizer`，一次性运行由 spec 注入新 session。
- **校验参数**：`validate_projection` 的 `appended_allowed: bool` 改为 `ProjectionMode::{Restore, Materialize}`，因为工作区 clippy 设置 `max-fn-params-bools = 0`。
- **共享摘要器**：`SummarizerHandle::new` 只接受 `Sized`，为 `Arc<T>` 增加透明 `Summarizer` 实现，宿主无需复制摘要器。
- **一次 turn 一次压缩**：只摘要当前 turn 之前的 `Event` 条目；历史中只剩旧摘要时返回 raw 投影，不做“摘要的摘要”（BudgetPressure 在同 turn 内不会再次压缩）。
- **检查点容错**：未知版本、未知 policy、非法 superseded 或消息数不为 1 的检查点被忽略，`restore` 回退 raw，而不是让恢复失败。
- **事件计数**：J1a 的 4 事件/turn 断言更新为 5（新增 `kernel.usage@v1`）；跨 turn 与修复轮测试同步更新。
- **History 水位**：`History` 新增 `summarized_through`（`set_summarized_through`），恢复与物化后如实暴露摘要覆盖到的序号，不再恒为 `None`。
- **usage 记错账**：写 `kernel.usage@v1` 失败时，`TurnError::Store.usage` 报告累计 turn usage，而不是单条事件对应的增量。

评审修复（同一轮）：

- **live 会话不再展开压缩**：`SummaryHistoryPolicy::materialize` 在无压力或没有可压缩条目时，从当前 `history` 返回投影，而不是调用 `RawHistoryPolicy` 重放原始日志；检查点与 `summarized_through` 得以保留（回归测试 `a_live_session_keeps_its_compaction_on_later_turns`、`a_quiet_turn_keeps_the_current_read_model_instead_of_expanding_it`）。
- **二次压缩保留旧摘要**：摘要输入现在包含当前 turn 之前的全部条目（含上一份摘要的 `Downstream` 消息），`superseded` 仍以最后一个 `Event` 序号为界；不会静默丢掉旧摘要（`a_second_compaction_folds_the_previous_summary_into_the_new_one`）。
- **规则 7**：`ProjectionMode::Materialize` 现在校验请求形状——非空、首尾为 user 消息；`Restore` 不做此检查（`validate_projection_rejects_a_materialized_request_ending_with_assistant`）。

门禁：`cargo fmt --all --check`、clippy `-D warnings`、`cargo test --workspace --all-features`、rustdoc `-D warnings`、CLI mock 冒烟全部通过。
