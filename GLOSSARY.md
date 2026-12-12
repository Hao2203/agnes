# Agnes 领域术语

Agnes 是一个嵌入式 Rust agent 库。本术语表固定内核与宿主边界上的概念，避免“日志、快照、检查点”等词混用。

## 语言

**事件**（Event）：
会话事实的最小单位，追加写入日志，带单调递增的 `Seq`。
_Avoid_: 消息、记录

**核心事件**（core event）：
描述会话事实的事件：turn 开始/结束/中止、用户消息、助手消息、工具结果。
_Avoid_: 系统事件、业务事件

**下游事件**（downstream event）：
承载扩展状态的事件（压缩检查点、用量、审计元数据）；内核只持久化与回放，不解释 payload。
_Avoid_: 扩展事件、元数据事件

**事件读端**（EventReader）：
按序号增量读取事件的接口；策略与恢复只依赖它。
_Avoid_: EventLog、读取器

**事件写端**（EventWriter）：
追加事件与刷新持久化边界的接口；只有引擎使用。
_Avoid_: EventLog、写入器

**读模型**（read model）：
从日志物化出的、供 provider 使用的消息视图；它不包含日志里没有的事实。
_Avoid_: 历史缓存、上下文快照

**物化**（materialize）：
在 turn 内把事件投影成读模型的过程；可以保留、摘要或替换。
_Avoid_: 重建、加载

**恢复**（restore）：
从日志纯读重建读模型；不调用 provider、不摘要、不写日志、不产生用量。
_Avoid_: 重放、重新加载

**会话恢复**（resume）：
加载一个已有会话并准备好下一次 turn；内部调用 `restore`，不重跑上一轮。
_Avoid_: 继续、重启

**投影**（Projection）：
策略返回给引擎的新读模型候选；带来源、覆盖区间和要追加的下游事件，校验通过后才替换 History。
_Avoid_: 结果、视图

**压缩检查点**（compaction checkpoint）：
记录一次“某段历史被摘要替代”的下游事件；标准信封为 `kernel.compaction@v1`。
_Avoid_: 快照、summary 文件

**物化快照**（materialized snapshot）：
可选的读模型缓存（K2）；不能替代日志事实。
_Avoid_: 检查点、持久化历史

**superseded**：
压缩检查点中声明被替代的 `Seq` 区间列表；引擎据此校验账本。
_Avoid_: 覆盖范围、删除区间

**用量**（usage）：
provider 返回的 token 计数；作为下游事实写入日志，恢复不产生用量。
_Avoid_: 成本、计费

**工具访问级别**（ToolAccess）：
工具声明的副作用级别，只读或变更；决定默认授权与重试安全，不决定审批策略。
_Avoid_: 权限、审批标志

**授权策略**（ApprovalPolicy）：
宿主对一次工具调用作出允许或拒绝决策的策略；只接收工具名、访问级别、输入和预览。
_Avoid_: Approver、权限模式

**授权令牌**（AuthorizedCall）：
注册表在策略允许后签发的、绑定某个工具与输入的不可克隆凭证；执行工具只能消费它。
_Avoid_: 包装器、批准结果

**默认拒绝写**（DenyWrites）：
未配置授权策略时的默认行为：放行只读工具，拒绝变更工具。
_Avoid_: 安全模式、只读模式
