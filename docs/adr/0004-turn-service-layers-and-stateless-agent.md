# turn 级 Service、Layer 与无状态 Agent

## Status

accepted（2026-12-15）。本 ADR 取代 `docs/backend-agent-kernel.md` 中关于 `AgentSpec`、`TurnObserver`、会话持有策略与摘要器的描述；该文档作为冻结的 J1/K1 决策日志保留，其余契约仍然有效。

## 决策

内核的公开组合面收敛为一个 turn 级接缝与一个类型擦除门面：

- **宿主拥有会话**：`TurnSession` 退化为数据（物化 `History`、`EventReaderHandle`、`EventWriterHandle`、`last_input_tokens`，显式 `!Sync`）。`HistoryPolicy`、`Summarizer`、上下文预算归 service 配置；session 只在 `resume` 时用一次策略重建读模型，`reload` 由引擎按 service 策略调用。宿主不能直接注入 `History`，外部历史必须先写事件再 `resume`。
- **无状态 Agent**：`Agent` 是 `Arc<dyn DynTurnService>` 的廉价 `Clone` 门面，只暴露 `run_turn`、`run_turn_to_completion`、`run_turn_as`。它不持有会话；每次调用通过 `TurnCall { session: &mut TurnSession, context, prompt, output_schema }` 借用宿主的会话，`&mut` 在进程内保证同一会话只有一个活跃 turn；跨进程协调由宿主负责。
- **单一 turn 级 Service 接缝**：`TurnService::run_turn(&self, TurnCall) -> Result<TurnStream, TurnError>`（显式生命周期，流不借用 service，future 声明 `Send`）。provider、工具与审批、策略、摘要器、预算与超时都是构造时注入的组件，不建按 provider 或按工具的第二套 Layer。
- **Layer 静态组合**：`Layer<S> { type Service: TurnService; fn layer(&self, inner: S) -> Self::Service }`；`AgentBuilder<S>::layer` 累积嵌套类型，`build()` 时一次擦除。后加的 layer 包住先加的，不提供运行期 `Vec<Box<dyn Layer>>`。
- **流是唯一事件面**：删除公共 `TurnObserver` 与 `AgentEvent::{Error, Result}`。`TurnStream` 产出 `TurnStreamEvent::{Event(AgentEvent), Finished(TurnResult)}`；成功以恰好一个 `Finished` 结束，致命失败以流末尾一个 `Err(TurnError)` 结束。引擎事件经容量 32 的有界 `mpsc` 送出，流适配器只在消费者 `poll_next` 时驱动引擎 future，不 spawn 驱动任务；消费者慢时队列满会反压引擎。调用期错误只来自 service/layer 的前置拒绝。
- **Layer 契约**：可改写、过滤或 tap 事件，但不得把事件攒到整轮结束才转发；重试层只能在任何 `ToolStarted` 出现之前重试；超时层必须包住流而不是只包 `run_turn` 的返回 future。
- **drop = 取消 + 只回滚读模型**：`TurnTxn` 在流被 drop 时同步恢复 turn 起点快照。`Drop` 不能 `await`，因此 drop 不写 `TurnAborted`；恢复逻辑把未闭合尾部当作中止。工具副作用不撤销。需要持久 `TurnAborted` 的宿主应通过 `Cancellation` 取消并把流消费到终态。
- **暂停不计时**：可暂停时钟在消费者一次 `Ready` 之后到下一次 `poll_next` 之间累加暂停时间。引擎自有计时器（`turn_timeout`、`stall_timeout`、`tool_timeout`）以及 turn 开始时快照的 `RequestContext` deadline 剩余预算都按活跃时间计算；provider/HTTP 传输层自带超时仍是墙钟。
- **工作流是独立门面**：`WorkflowContext` 持有 `Arc<dyn ProviderFactory>` 与 `Arc<dyn AgentFactory>`。`AgentFactory::build(SubagentConfig) -> Agent` 构造子代理；`SubagentConfig` 只覆盖 provider、三态 `SystemOverride`（`Inherit`/`Clear`/`Set`）、`stall_timeout`、`turn_timeout` 与 `max_output`，工具、审批策略、技能与历史策略始终继承基配置。`SubagentConfig::apply(&AgentConfig)` 供自定义 factory 在加 layer 前解析覆盖。每次尝试新建内存 session。流 tap 只记录是否见过任何 `ToolStarted`：一旦启动过任何工具（包括只读工具）就禁止自动重试，需要工具内部重试时由调用方包装该 `Tool`。`run_turn` 不建模为工作流特例。
- **CLI 迁移**：`main.rs` 用 `AgentConfig::builder()` + `Agent::builder(provider, config)` 组装，宿主持有 `TurnSession::in_memory()`；`observer.rs` 渲染流项并把 `Finished`/终态 `Err` 转为终态输出，`stream-json` 输出 `AgentEvent` 行加 `{"type":"finished",...}` 终态行（失败为 `{"type":"error",...}`）。TUI 消费流并映射为终态 UI 事件；取消时先发 `Cancellation` 再 drain 到终态。`WorkflowRunner` 持有 `Arc<dyn AgentFactory>`，CLI factory 用 `TapLayer` 把子代理事件转发给主渲染器（工作流子命令不转发）。

## 理由

`Agent<P>` + `AgentSpec` + `TurnSession` 内嵌把 provider、会话和配置绑在一起：宿主不能替换历史存储，无法按部署组装组件，也没有 turn 级中间件接缝，而 `AgentSpec::run_once*` 还会自建 session。OpenDAL 的 `raw::Service` + `Layer` + 类型擦除门面给出了合适形状，但本域只需要 turn 级一个接缝：provider、工具、策略是构造时组件，跨轮次行为由宿主通过 session 控制。

流作为唯一事件面让宿主（CLI、TUI、SDK 消费者）用同一种方式消费进度与终态；把引擎适配成按需驱动的流，则让取消与消费者停顿有明确语义：drop 即回滚读模型，暂停不会误触发超时。工作流保持组合门面的原因与 v1 相同：编排需要独立的重试、并发、超时和日志语义，不应污染单 turn 契约；而 `AgentFactory` 让测试与宿主可以替换子代理的组建方式。

## 后果

- 破坏性变更：删除 `Agent<P>`、`AgentSpec`、`TurnObserver`、`AgentEvent::{Error, Result}`、`AgentRun`/`StructuredAgentRun`、`AgentSpecRunner`/`SubagentRunner`/`EffectTracker`；`TurnSession::new` 改为两参、新增 `resume(reader, writer, policy)`、`reload` 接收策略；`AgentEvent::SessionStarted` 由宿主自行渲染。
- 公开异步 trait 仍用 RPITIT + `Send`，`async-trait` 只在私有对象安全适配层（`DynTurnService`）。
- `TurnSession` 显式 `!Sync`；流借用 session 与 context，同一 session 不能同时启动两个流。
- `TurnError::Incomplete` 是流未给出终态时的兜底错误。
- layer 的错误/超时若发生在流内，必须是流末尾的 `Err`，不得在 `run_turn` 调用期之后通过 side channel 报告。
- 工作流保守重试意味着只读工具启动后失败也不再自动重试；这是可验证的代价，换取不会重复工具工作。
- CLI `stream-json` 不再输出 `result`/`error` 的旧 `AgentEvent` 行；消费者应读取 `finished`/`error` 终态行。
- 宿主若在流开始后 drop，只能依赖读模型回滚；需要完整中止事实时应取消并 drain。
