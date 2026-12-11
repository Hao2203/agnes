# 问题跟踪：本地 Markdown

本仓库的 issue 和规格文档以 Markdown 文件形式存放在 `.scratch/` 下。

## 约定

- 每个功能一个目录：`.scratch/<feature-slug>/`
- 规格文档为 `.scratch/<feature-slug>/spec.md`
- 实现类 issue 每个工单一文件，位于 `.scratch/<feature-slug>/issues/<NN>-<slug>.md`，从 `01` 开始编号，不要合并成单个工单文件
- 分诊状态记录在每个 issue 文件靠顶部的 `Status:` 行
- 评论和对话历史追加到文件底部 `## Comments` 标题下

## 当技能要求“发布到问题跟踪器”时

在 `.scratch/<feature-slug>/` 下新建文件（需要时创建目录）。

## 当技能要求“获取相关工单”时

读取所给路径的文件。用户通常会直接传路径或工单编号。

## Wayfinding 操作

供 `/wayfinder` 使用。**地图**是一个文件，每个工单对应一个**子**文件。

- **地图**：`.scratch/<effort>/map.md`（记录 Notes / Decisions-so-far / Fog 正文）。
- **子工单**：`.scratch/<effort>/issues/NN-<slug>.md`，从 `01` 编号，正文写问题。`Type:` 行记录工单类型（`research`/`prototype`/`grilling`/`task`）；`Status:` 行记录 `claimed`/`resolved`。
- **阻塞**：靠顶部写 `Blocked by: NN, NN`。当所列文件全部为 `resolved` 时工单解除阻塞。
- **前沿**：扫描 `.scratch/<effort>/issues/`，找出打开、未阻塞且未被认领的文件；编号最小者优先。
- **认领**：在做任何工作前设置 `Status: claimed` 并保存。
- **解决**：在 `## Answer` 标题下追加答案，设置 `Status: resolved`，然后把上下文指针（要点 + 链接）追加到 `map.md` 的 Decisions-so-far。
