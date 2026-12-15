# 上下文投影通用性：请求前物化与当前 turn opt-in 改写

## Status

accepted（2026-12-15）。本 ADR 修订 `DESIGN.md` §5.2、§5.3、§7.1–§7.4 中关于“当前 turn 内容逐字相等”“局部压缩不属于 v1”“触发条件只由引擎统一判断”的条款；`docs/backend-agent-kernel.md` 与 `docs/agent-cli-and-workflow-review.md` 作为冻结文档保留不改写，冲突处以本 ADR、ADR 0004 与 `DESIGN.md` 为准。

## 决策

在不引入管线、阶段协议或具体压缩机制的前提下，为 `HistoryPolicy` 补齐两个通用接缝：

- **每个 provider 请求前都可物化**：`Trigger` 增加 `BeforeRequest`，`MaterializeRequest` 增加 turn 内从 0 开始的 `request_index`。首次请求使用 `TurnStart`/索引 0；每批工具结果写入后、下一次 provider 请求前必然调用一次 `materialize`：有预算压力时为 `BudgetPressure`，否则为 `BeforeRequest`；不会再发出下一次请求时不调用。策略在物化机会内自行决定触发条件，引擎仍统一判断预算压力并给出触发标签。
- **无变化的结果是类型化的**：`HistoryPolicy::materialize` 返回 `MaterializeOutcome::{Unchanged, Projection(Projection)}`。`Unchanged` 表示未改变读模型且未产生用量；引擎不写日志、不改读模型、不发射用量或压缩事件，照常发请求。`Projection` 走现有的校验、追加、事件与用量记账路径。策略在 `BeforeRequest` 下主动摘要的用量与其它触发相同，计入 turn 并受预算、截止时间与取消约束。
- **当前 turn 改写显式 opt-in**：`HistoryPolicy::rewrites_current_turn()` 默认返回 `false`，`RawHistoryPolicy` 与 `SummaryHistoryPolicy` 保持当前 turn 逐字保留。返回 `true` 的策略可替换或丢弃当前 turn 中除当前 prompt 外的条目，但必须满足：当前 prompt 作为原核心事件保留且逐字不变；当前 turn 的校验基线从事件日志的 `turn_start..=latest` 读取，而不是从已被改写的读模型推导；未保留的当前 turn 原始 Event seq 必须被 `superseded` 区间覆盖，保留条目不得落入 `superseded`；工具调用与结果配对、请求形状仍合法。替换消息通过追加事实或下游事实写入并由策略自有 `restore` 恢复。
- **来源与检查点语义**：核心 `Event(seq)` 与 `Appended(index)` 仍各自唯一；单个下游检查点事件可展开为多条有序投影条目，以支持一次检查点原子替换多条消息。策略写出的最新有效检查点必须自包含恢复所需的完整替换结果；一个 turn 内多次改写不能依赖更早检查点。恢复只认最新有效检查点，未完成或已中止 turn 内的检查点不参与恢复；最新检查点不可用时全量重放，绝不退回更旧检查点。`summarized_through` 仍只表示前缀覆盖，当前 turn 局部替换由 `superseded` 区间表达。
- **策略能力与状态边界**：策略可持有配置与可由日志重建的缓存，但不得持有会话级可变字段或跨会话可变的会话状态；日志与检查点是唯一事实来源。策略对模型的所有调用只能通过宿主注入的受控摘要能力（如摘要器句柄），不得直接持有 provider；模型调用受 turn 截止时间与取消约束，用量计入触发它的 turn。`restore` 不得调用模型、写日志或产生用量。

## 理由

`HistoryPolicy` 的 `restore + materialize` 已经能够表达任意单个读模型投影，但原先只在 `TurnStart` 与预算压力时物化，且当前 turn 必须逐字保留：前者把“何时压缩”限制在引擎预置的触发集合内，无法表达按轮次、observation 年龄或成本 gate 的策略；后者排除了当前 turn 内旧工具结果或中间消息的压缩。把“提供物化机会”和“是否以及如何投影”分开，让引擎保留预算判断、校验、追加与记账等机制，而策略在只读模型条目范围内决定语义。类型化的 `Unchanged` 与日志基线的当前 turn 校验把关键不变量从口头约定提升为可校验契约；显式 opt-in 让默认策略继续享有最严格的保护。

## 后果

- 默认 `RawHistoryPolicy` 与 `SummaryHistoryPolicy` 的投影行为、事件流与恢复语义不变；已压缩会话在后续请求前返回 `Unchanged`，不会重复发射压缩事件。
- `validate_projection` 需要接收策略的当前 turn 改写权限，并从日志读取当前 turn 事件作为校验基线；同一个下游检查点的多条有序条目不再被视为重复来源。既有校验测试与 `MaterializeRequest` 构造字面量需要更新。
- `HistoryPolicy`、`HistoryPolicyHandle`/`DynHistoryPolicy` 需要转发 `rewrites_current_turn` 能力；`Trigger` 新变体需要同步 `serde` 序列化、`trigger_name` 与检查点触发文档。
- 策略不得绕过受控摘要能力直接持有 provider；外部状态只能作为可从日志重建的缓存，不能成为会话事实来源。
- 响应式 `Trigger::Overflow` 重试、system 提示/工具定义改写、宿主请求级扩展、`ProjectionPipeline`/`ProjectionStage` 与具体压缩机制实现仍不在本决策范围内。
