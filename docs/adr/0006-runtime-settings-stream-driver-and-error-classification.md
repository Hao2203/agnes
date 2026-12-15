# 运行期设置、流驱动与错误自分类（架构审查收敛）

## Status

accepted（2026-12-15）。本 ADR 记录 2026-12-15 架构审查中候选 2–7 的收敛决策，补充 ADR 0004 中 `Agent` 方法面、工作流超时所有权与结构化编排的实现细节，并说明默认历史策略共享扫描不改变 ADR 0005 的投影契约。冻结文档 `docs/backend-agent-kernel.md`、`docs/agent-cli-and-workflow-review.md` 与 `docs/plans/` 不改写，冲突处以本 ADR、ADR 0004、ADR 0005 与 `DESIGN.md` 为准。

## 决策

- **运行期设置成为一个校验值**：`agnes-turn` 的 `TurnSettings`（私有字段、`Clone`、`TurnSettingsBuilder` + 可失败 `build()`，校验 `max_output > 0`）承载输出预算、迭代上限、stall/turn/tool 超时、工具结果上限、`TurnBudget`、`HistoryPolicyHandle`、可选 `SummarizerHandle`、上下文预算与窗口。`TurnEngine::new(settings)` 直接消费它，去掉构造后的运行期 `with_*` 设置器（模型覆盖 `with_model` 保留）。`AgentConfig` 组合宿主字段与 `TurnSettings`，保留原有 builder 方法名与 getter；`SubagentConfig::apply` 只按白名单经可失败设置覆盖 stall/turn 超时与 `max_output`。
- **流终态语义集中驱动**：`agnes-turn::stream` 提供公开 `drive_turn(&mut TurnStream, on_event)` 与 `drain_turn`，经 `agnes_agent`/`raw` 转出。驱动转发每个 `AgentEvent` 给回调，成功返回唯一 `Finished(TurnResult)`，失败返回流末尾 `TurnError`，流无终态结束时返回 `TurnError::Incomplete`。取消仍由宿主发 `Cancellation` 并把流继续驱动到终态；驱动 future 可在轮询间重建，流持有状态。`Agent`、工作流捕获和 CLI 轮次循环均改用它，不再各自实现终态循环。
- **CLI 转录归约不下沉**：`agnes-cli` 内部的纯 `transcript` 模块统一归约助手增量、工具行、失败/提示行、usage 与无增量时的终态正文回退，持有条目、流式文本标志与最新 input_tokens；文本 adapter 只输出归约结果并保持 stdout/stderr 字节不变，TUI `App` 只保留输入、审批、退出、滚动状态并渲染归约条目；`stream-json` 的原始事件与终态行编码不变。归约器不进入 core crate，也不接触 ratatui 或 I/O。
- **结构化 turn 与错误自分类归 Agent**：`agnes-agent` 提供 `StructuredTurn<T> { value, usage }`、`Agent::run_turn_to_completion_observed` 与 `Agent::run_turn_as_observed`，由 Agent 统一完成 schema、首次 turn、同会话一次修复轮与两轮 usage 合并；非 observed 方法委托并忽略事件。`TurnError::is_retryable()`（仅 `Stalled` 与可重试 `Provider` 为真）、`AgentError::is_retryable()`/`usage()` 与 `AgentError::Output` 携带累计 usage 实现自分类；工作流 `AgentCallError` 的 `usage()`/`is_retryable()` 委托给这些类型，不再解包 `AgentError::Turn` 或匹配内部错误形状。`AgentError::Output` 从元组变体改为带 `source` 与 `usage` 的结构变体。
- **超时单一所有权**：工作流 `agent_timeout` 只由外层墙钟 `tokio::time::timeout` 拥有，不再写入子代理 `RequestContext` 的 deadline；请求上下文只携带 run 的 `Cancellation`。删除引擎 `DeadlineExceeded` 与工作流超时的归并对账。引擎 `turn_timeout` 继续按活跃时间独立计时，其 `TurnError::DeadlineExceeded` 原样上报且不可重试；`agent_timeout` 是卡死保护，超时报告可重试的 `AgentCallError::Timeout`。
- **默认策略共享内部日志扫描**：`agnes-turn::scan` 内部模块统一有效 turn 提交/中止、未闭合尾部、`through` 截断、`last_seq` 与已提交下游事实的扫描，`RawHistoryPolicy` 与 `SummaryHistoryPolicy` 共用；预算压力公式与 `Trigger::as_str()` 也集中一处。不新增公共策略 API 或 `ProjectionPipeline`，ADR 0005 的检查点解析、有效性与投影语义保持不变。

## 理由

同一运行期旋钮此前在 builder、config、service 与 engine 多层重复声明；流终态规则、结构化修复轮和错误重试分类也存在多份实现，容易产生细微差异。把设置、流终态、结构化编排和错误分类各自收拢到一个模块/类型，既减少面对新旋钮或新错误形状时的同步点，也让宿主和 workflow 都能复用经过测试的契约。超时双重所有权会让同一次尝试的截止由活跃时间 deadline 与墙钟 timer 竞态决定，需要事后对账；明确 `turn_timeout`（引擎活跃时间）与 `agent_timeout`（工作流墙钟卡死保护）各自语义后，错误可直接自分类。

## 后果

- 破坏性迁移：`TurnEngine::new` 接收 `TurnSettings`，构造后的运行期 `with_*` 设置器移除（`with_model` 保留）；`AgentConfigBuilder` 原有运行期方法名与 getter 保留，`AgentConfig::settings()` 暴露 `TurnSettings`。`AgentError::Output` 改为结构变体并携带 `usage`；新增 `StructuredTurn<T>` 与 observed 方法。`TurnError` 新增 `is_retryable()`，`AgentError`/`AgentCallError` 新增 `usage()`/`is_retryable()`。`raw` 模块新增 `drive_turn`/`drain_turn` 转出。
- 工作流中 `agent_timeout` 超时仍为可重试 `AgentCallError::Timeout`，但子代理请求上下文不再带 deadline；若配置了 `turn_timeout`，其到期以 `TurnError::DeadlineExceeded`（结构化调用嵌套在 `AgentError::Turn`）原样出现且不自动重试。
- CLI 文本输出、`stream-json` 输出与 TUI 可见行为保持不变；转录归约与 `drive_turn` 可脱离 PTY/终端测试。
- 默认历史策略的公开行为与日志事实不变，仅实现共享内部扫描与压力判断；后续新增默认策略应复用该内部扫描。
