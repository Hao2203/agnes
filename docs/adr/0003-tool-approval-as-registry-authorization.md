# 工具审批采用注册表授权令牌

## Status

accepted（2026-12-11）

## 决策

`Tool` 只声明副作用级别（`ToolAccess::{ReadOnly, Mutating}`），不再声明 `requires_approval`。审批策略 `ApprovalPolicy` 由 `ToolRegistry` 持有；`ToolRegistry::authorize` 负责预览和决策，通过后返回不可克隆的 `AuthorizedCall`。`TurnEngine` 只执行这个令牌，不再持有 `Approver`。

默认策略是 `DenyWrites`：只读工具放行，变更工具拒绝；`AllowAll` / `DenyAll` 必须显式选择。`ToolRegistry::get` 移除，读接口只剩 `access` / `contains` / `specs`，使“绕过授权直接执行”在注册表 API 上不可表达。

## 理由

审批目前是引擎的特殊分支：`AgentSpec` 要单独传 approver，子代理可能忘记传；审批等待和工具执行共用同一段超时，无法区分“人工审批慢”和“工具执行慢”。把授权下沉到注册表后，策略随工具集合走，子代理自动继承；授权令牌把“已批准的工具 + 输入”变成类型证明，而不是调用顺序约定。`authorize` 在 turn 截止/取消下等待，`AuthorizedCall::call` 只受 `tool_timeout` 约束，两类超时因此可以分别处理。

## 后果

- `AuthorizedCall` 拥有工具和输入，不实现 `Clone`，`call` 消费它；审批后不能替换输入。
- 审批策略只拿 `ApprovalRequest`（工具名、`access`、输入、预览），拿不到工具对象，不能自行执行。
- 策略的会话缓存由策略自己维护；多租户场景用 `RequestContext` 扩展区分租户/会话。
- 破坏性变更：`is_read_only` / `requires_approval`、`Approver`、`TurnEngine::with_approver`、`ToolRegistry::get`、`AgentSpec*::with_approver`。
- 没有选择 `GatedTool` 包装层：它更简单，但审批等待会落在 `Tool::call` 内，无法与 `tool_timeout` 分开。
