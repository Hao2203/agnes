# 内核持协议，宿主持实现

## Status

accepted

## 决策

内核只保留事件契约、turn 生命周期和投影校验；持久化、读取、历史还原、压缩和摘要生成由宿主注入。

- 事件读写拆成 `EventReader` / `EventWriter` 两个能力接口，不提供合并的 `EventLog` trait；同一会话的读写端必须满足 read-your-writes。
- `HistoryPolicy` 只接收 `EventReaderHandle`，在类型上无法写日志；它要追加的下游事件只能通过 `Projection.appended` 交给引擎。
- 需要运行时多态处使用私有的对象安全适配 trait + 公开句柄；公开异步接口用 RPITIT 并声明 `Send`，`async-trait` 只出现在私有适配层。
- `kernel.compaction@v1` 是默认策略与跨策略恢复的标准信封，不是内核强制 schema；自定义策略可用自己的下游 `kind`，但换回不认识它的策略时按未知下游事件忽略并全量重放。

## 理由

后端的存储、压缩策略和摘要来源会随宿主而变；把机制与实现分开，内核才能嵌入而不被某一种基础设施绑架。读写分离让“策略不能写日志”从约定变成类型约束；能力接口比完整 provider 更窄、更可测试。

## 后果

- 每个可替换接口都必须有契约测试；读写配对还必须通过 read-your-writes 测试。
- 读写端可以来自不同后端，但必须一致配对；延迟副本会让恢复看到旧前缀。
- 自定义检查点 `kind` 放弃跨策略互操作，换策略时全量重放。
- 存量 `Provider` / `Tool` / `ApprovalPolicy`（原 `Approver`）/ `SubagentRunner` / `Workflow` 的异步 trait 形态迁移单独安排，不与 J1a/J1b 混做。
