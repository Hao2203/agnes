# Claude Code / Claude Agent SDK 会话与压缩机制调研

> 调研日期：2026-12-11
> 目的：为 Agnes 的 J1a（EventLog / 物化 History / 恢复）与 J1b（下游事件 / 压缩检查点 / 投影校验）提供一手依据
> 范围：Claude Code CLI 与 Claude Agent SDK（TypeScript / Python）的**公开契约**；不猜测闭源内部实现

## 摘要

- Claude Code 把会话写成**本地 JSONL transcript**（`~/.claude/projects/<project>/<session-id>.jsonl`），由 Claude Code 子进程写入；SDK 是包装层，可选地把同一批 entries 镜像到宿主实现的 `SessionStore`。官方明确说 transcript 条目格式是内部格式、随版本变化，不能当作稳定协议。[文档明确]
- `resume` 是“加载指定 session 的 transcript，然后继续新 turn”，不是重放上一轮模型请求；`fork` 复制 transcript 到新 session ID，原 session 不变。恢复内容包括消息、工具调用与结果、模型、权限模式、active goal 等；MCP/插件/目录/设置/工具访问等启动参数不恢复。[文档明确]
- `SDKMessage` 把“对话事实”和“运行时元数据”放在同一条流里；工具调用与结果用 `tool_use_id` 配对。usage 分三层：单条 assistant message、单 turn 的 `usage`（仅主循环）、以及跨 turn/整棵树的 `modelUsage` / `total_cost_usd`；resume/fork 会恢复 transcript 里保存的累计值。[文档明确 + 公开类型声明]
- 公开契约里**没有** `Seq` / `EventLog` 抽象；顺序由 transcript 行序和 `parentUuid` 链表达。Claude Code 还有 `result_index`，但那是 result 的投递序号，不是会话事件序号。[公开类型声明]
- 压缩是**主动式**的：接近 auto-compact window 时自动压缩，或 `/compact` 手动触发。transcript 里留下 `compact_boundary`（`trigger`、`pre_tokens`、`post_tokens?`、`duration_ms?`、可选的 preserved segment），原始条目仍保留；`getSessionMessages` 默认返回压缩后的链，`store.load` 才能拿全量原始条目。resume 使用**最后一次压缩的 summary** + 未压缩的消息 + 之后的新消息。[文档明确 + 公开类型声明]
- Hooks：`PreCompact` 可阻止压缩，stdout 会成为摘要指令；`PostCompact`（仅 TS）不可阻止；`SessionStart` 的 `source=compact` 可在压缩后重新注入上下文。[文档明确 + 公开类型声明]
- 公开文档里**没有** Claude Code 的 microcompaction 机制；也没有通用的 per-request deadline。相邻的公开能力是 Anthropic API 的 server-side context editing / `compact_20260112`，以及 SDK 的 hook/MCP/session-store 级超时。[文档明确 / 未证实]
- 对 Agnes 的总体建议：**采纳机制，强化契约**。采纳追加式事实 + 物化读模型、恢复只读、检查点写回、工具配对校验；强化为显式 `Seq`、显式 checkpoint payload（策略版本、用量、superseded）、latest-only 恢复、`TurnAborted` 回滚、typed error、token 预算与 `RequestContext.deadline`。不要采纳 Claude Code 的 JSONL 行格式。

---

## 1. 调研范围与方法

### 1.1 调研问题

围绕三组问题：

- **A（J1a）**：会话如何持久化；`resume` / `fork` / `sessionId` 的语义；流式暴露的消息类型；工具调用与结果如何配对；usage/cost 如何统计；中断/失败/崩溃的 turn 如何表示；是否存在序号或事件日志抽象。
- **B（J1b）**：自动压缩与 `/compact` 的触发、保留策略、摘要存放与后续使用；compact boundary 形状；摘要元数据；PreCompact/PostCompact/SessionStart hooks；上下文超限的响应式压缩与 microcompaction；resume 与压缩如何对账。
- **C（K1，简要）**：权限模式与 `canUseTool`；取消（AbortController / `interrupt()`）；预算与超时。

### 1.2 来源与证据分级

只使用一手来源：

- 官方文档最终地址为 `code.claude.com/docs/...`。调研时 `docs.claude.com` 先 301 到 `platform.claude.com`，再 307 到 `code.claude.com`；下文统一给最终地址，并在需要时注明 `.md` 原始 Markdown 端点。
- npm 官方包 `@anthropic-ai/claude-agent-sdk` 的类型声明 `sdk.d.ts`（通过 unpkg 读取，属于官方发布物）。
- 官方 Python SDK 源码 `anthropics/claude-agent-sdk-python` 的 `src/claude_agent_sdk/types.py`。
- 官方 `anthropics/claude-code` 仓库的 `CHANGELOG.md`。

证据标签：

- `[文档明确]`：官方文档有直接陈述。
- `[公开类型声明]`：官方 SDK 的 `.d.ts` / Python dataclass / TypedDict 中有类型或字段注释。
- `[官方源码]`：官方仓库源码（非类型声明）中的实现或注释。
- `[未证实]`：没有官方来源，或只有 changelog/社区线索，不能当作契约。

### 1.3 做不到的事

- Claude Code 本体闭源。压缩算法、摘要 prompt 的完整内容、检查点选择策略、崩溃恢复的精确实现都不可见；本文只描述公开契约。
- transcript 的逐行 schema 是内部格式，官方明确不承诺稳定。本文不把任何 JSONL 字段形状当作 Agnes 的落库契约。
- 官方没有公开压缩的幂等键、检查点损坏检测、失败重试的精确语义；这些只能标为“无公开契约”。
- 官方文档里没有 Claude Code 的 microcompaction 说明；任何“Claude Code 内部用了 microcompact”的说法都只能标为未证实。
- 公开类型声明包含大量实验/alpha 字段（例如 `SessionStore` 的部分能力），其稳定性低于普通文档字段；引用时会注明。

---

## 2. 逐条发现

### A. 会话事实与持久化（J1a）

#### A1. 会话如何持久化：JSONL transcript、位置、写入方

**结论**

1. Claude Code 默认把会话保存为 **JSONL transcript**，路径是 `~/.claude/projects/<project>/<session-id>.jsonl`；`<project>` 是工作目录绝对路径把非字母数字字符替换成 `-` 的结果。设置 `CLAUDE_CONFIG_DIR` 可改根目录；`CLAUDE_CODE_PROJECT_DIR_NAME` 可指定 project 目录名。
2. 每行是一个 JSON object：一条 message、一次 tool use/result、一条发给模型的请求记录，或一条 metadata entry。官方明确说**条目格式是内部格式，随版本变化**，直接解析随时可能坏。
3. 写入方是 **Claude Code 子进程**，不是 Python/TS SDK 包装层。SDK 的 `SessionStore` 是“镜像”：子进程先写本地，SDK 再把同一批 entries 转给 `append()`。恢复时若 store 有内容，SDK 把 entries 写成临时 JSONL，再让子进程用它现有的 resume 代码加载。
4. 可以关闭持久化：TS 的 `persistSession: false`；Python 用 `CLAUDE_CODE_SKIP_PROMPT_HISTORY`；CLI 用 `--no-session-persistence`。`persistSession: false` 不能和 `sessionStore` 同用，因为镜像依赖本地写入。
5. retention 由 `cleanupPeriodDays` 等设置管理；SDK 不会删除外置 store，保留策略由 adapter 负责。

**证据强度**

- 路径、JSONL 行含义、格式内部性、写入方与镜像、关闭持久化：`[文档明确]`
- `SessionStore.append/load` 的调用时机：`[文档明确]` + `[公开类型声明]`

**来源**

- https://code.claude.com/docs/en/sessions （Where transcripts are stored）
- https://code.claude.com/docs/en/agent-sdk/sessions （Capture the session ID / Resume across hosts）
- https://code.claude.com/docs/en/agent-sdk/session-storage
- `@anthropic-ai/claude-agent-sdk` `sdk.d.ts`：`persistSession`、`sessionStore`

**关键原文**

> “By default, Claude Code stores transcripts as JSONL at `~/.claude/projects/<project>/<session-id>.jsonl`, where `<project>` is your working directory path with non-alphanumeric characters replaced by `-`.”

中文转述：默认以 JSONL 存在 `~/.claude/projects/<project>/<session-id>.jsonl`，project 名由工作目录路径转换而来。

> “Each line is a JSON object: a message, a tool use or result, a record of a request Claude Code sent the model, or a metadata entry. The entry format is internal to Claude Code and changes between versions, so scripts that parse these files directly can break on any release.”

中文转述：每行是一个 JSON 对象，可能是消息、工具调用/结果、请求记录或元数据；条目格式是内部格式，版本间会变，直接解析的脚本随时可能坏。

> “The Claude Code subprocess always writes each batch of transcript entries to local disk first, and the SDK then forwards the same batch to your store's `append()`, so the store is a mirror of the local transcript rather than a replacement for it.”

中文转述：Claude Code 子进程总是先写本地磁盘，SDK 再把同一批 entries 转给 store 的 `append()`；store 是本地 transcript 的镜像，不是替代。

> “`load` | Yes | Before the subprocess spawns when `resume` is set or `continue: true` resolves the newest store session...”

中文转述：`load` 在子进程启动前调用；`resume` 指定 session ID，或 `continue: true` 解析到最新 store session 时使用。

**对 Agnes 的直接含义**

- 可以采纳“追加式 transcript + 恢复时重放”的总体模型；**不要**采纳 JSONL 行格式或 project 目录编码。
- Claude Code 的 transcript 是内部实现，Agnes 的 `Event` 是持久化 schema（`docs/backend-agent-kernel.md` §3.7），这是 Agnes 更强的地方：宿主可以依赖 `Seq` 与 `Event` 变体，而不是依赖某个 CLI 版本的内部行格式。
- “子进程写、SDK 镜像”对应 Agnes 的“引擎写 `EventLog`、宿主实现持久化”；Agnes 的 `flush` 是持久化边界，比 Claude Code 的“本地先写、镜像 best-effort”更明确。

#### A2. `resume` / `forkSession` / `sessionId` 的语义

**结论**

1. **continue**：找当前目录最近的一个 session，继续写；**resume**：用指定 session ID 加载并继续；二者都是“追加到已有会话”。**fork**：复制原会话历史到一个**新 session ID**，原会话不变，两个 session 可分别 resume。
2. `resume` 恢复的是**对话历史**：messages、tool calls、tool results；如果会话被压缩过，继续时使用**最后一次压缩的 summary**、该压缩保留的未摘要消息、以及之后的所有消息。还恢复：模型、权限模式（按 resume 路径有差异）、active goal、session-scoped scheduled tasks；后台工作只以“未完成”的 note 形式出现。**不恢复**：MCP 配置、插件、`--add-dir`、`--settings`、fallback model、`--tools` / `--allowedTools` / `--disallowedTools` 等启动参数。
3. `resume` 本身是**加载 transcript**，不是重跑上一轮模型请求。官方把 resume 描述为“loads the conversation history”；store-backed resume 在子进程启动前把 entries 物化成临时 JSONL，子进程再用现有 resume 代码加载。模型调用发生在新 prompt 的 turn 中。
4. `forkSession()` 不是字节复制：它读取源 entries，**重写每个 `sessionId` 字段并 remap message UUIDs**，同时保留 `parentUuid` 链，写到新 key。fork 不复制 file checkpoints / undo history。
5. `sessionId` 允许调用方指定 UUID；不能与 `continue`/`resume` 同用，除非同时 `forkSession`（表示给 fork 指定新 ID）。`resumeSessionAt` 可按 message UUID 截断恢复；`resumeDropsTurn` 用于校验被丢弃的区间确实属于指定 turn，否则拒绝 resume。
6. `forkSession` 与 `resume` 的区别：resume 继续原 session ID 并向 transcript 追加；fork 产生新 session ID，复制历史并分叉，原 session 的 ID 和历史不变。

**证据强度**

- continue/resume/fork 定义、恢复内容、不恢复的 flags、fork 语义：`[文档明确]`
- `forkSession()` 的 UUID remap / `parentUuid` 保留、`resumeSessionAt` / `resumeDropsTurn`：`[公开类型声明]`
- “resume 不重跑模型”：文档明确把 resume 描述为加载历史；没有一句话直接说“不会重跑模型”，但公开契约没有模型重放的语义。综合标为 `[文档明确 + 公开类型声明]`

**来源**

- https://code.claude.com/docs/en/agent-sdk/sessions
- https://code.claude.com/docs/en/sessions （What a resumed session restores / Flags to pass again）
- https://code.claude.com/docs/en/agent-sdk/session-storage （Resume from the store / forkSession is not a byte copy）
- `sdk.d.ts`：`Options.resume`、`Options.forkSession`、`Options.sessionId`、`Options.resumeSessionAt`、`Options.resumeDropsTurn`、`forkSession()`
- Python `types.py`：`ClaudeAgentOptions.resume` / `fork_session` / `session_id` / `resume_session_at` / `resume_drops_turn`

**关键原文**

> “**Continue** and **resume** both pick up an existing session and add to it. The difference is how they find that session... **Fork** is different: it creates a new session that starts with a copy of the original's history. The original stays unchanged.”

中文转述：continue 与 resume 都是接上已有会话并追加，区别在于如何找到会话；fork 创建一个以原历史副本开头的新会话，原会话不变。

> “When Claude Code loads a conversation from its transcript, the resumed session restores the conversation along with the state saved in it: Conversation history: the messages, tool calls, and results. If the session was compacted, Claude continues with the last compaction's summary, the messages that compaction left unsummarized, and every message since.”

中文转述：resume 恢复对话历史（消息、工具调用、结果）；若压缩过，则使用最后一次压缩的 summary、该压缩未摘要的消息、以及之后的所有消息。

> “For any other `claude --continue` or `claude --resume`, pass flags such as these again, because Claude Code doesn't restore them: MCP servers... Plugins... Directories... Extra settings... Fallback models... Tool access...”

中文转述：resume/continue 不会恢复 MCP、插件、附加目录、额外设置、fallback model、工具访问等启动参数，需要重新传。

> “`forkSession({ sessionStore })` reads the source entries, rewrites every `sessionId` field and remaps message UUIDs, then appends the transformed entries under a new key.”

中文转述：`forkSession` 读取源 entries，重写每个 `sessionId`、remap message UUID，再把变换后的 entries 写到新 key。

> “Session ID to resume. Loads the conversation history from the specified session.”（Python `ClaudeAgentOptions.resume` 注释）

中文转述：resume 的语义是“加载指定 session 的对话历史”。

**对 Agnes 的直接含义**

- `TurnSession::resume` 与 Claude Code 的 resume 在“纯加载、不调用 provider、不摘要”上一致；Agnes 的 DESIGN §3.5 / §5.3 更严格，应保持。
- Claude Code 的 resume 会恢复模型/权限模式等“运行时配置”，Agnes 的 `RequestContext` 与 `AgentSpec` 是请求级配置，不应从事件日志恢复；这属于宿主策略。Agnes 不需要在事件里写 session ID（`backend-agent-kernel.md` §3.5），resume 由宿主按 session key 找到对应 `EventLog`。
- `fork` 不是 J1a/J1b 的内核职责。若需要，宿主可以复制 `EventLog` 的前缀或新建日志并重放；内核不应为 fork 引入第二套历史语义。`resumeSessionAt` 的“按 message UUID 截断”在 Agnes 里对应“按 `Seq` 取前缀”，但 Agnes 的读模型还要求连续前缀与 turn 边界，不能简单按消息数截断（DESIGN §5.4）。
- Claude Code 的 `forkSession` 必须 remap UUID，是因为 transcript 用 UUID/parentUuid 组链；Agnes 用 `Seq`，fork 复制时只需重编号或保留原 `Seq` 前缀，不需要 UUID remap。这是 Agnes 线性日志的一个优势。

#### A3. 持久化/流式暴露的消息类型：哪些是事实，哪些是元数据

**结论**

1. TypeScript 的 `SDKMessage` 是一个很大的 union，核心变体包括：`SDKAssistantMessage`、`SDKUserMessage`、`SDKUserMessageReplay`、`SDKResultMessage`、`SDKSystemMessage`（`subtype: init`）、`SDKPartialAssistantMessage`（`stream_event`）、`SDKCompactBoundaryMessage`、`SDKStatusMessage`、`SDKAPIRetryMessage`、`SDKControlRequestProgressMessage`、`SDKModelRefusalFallbackMessage` / `SDKModelRefusalNoFallbackMessage`、`SDKLocalCommandOutputMessage`、`SDKHookStartedMessage` / `SDKHookProgressMessage` / `SDKHookResponseMessage`、`SDKPluginInstallMessage`、`SDKToolProgressMessage`、`SDKAuthStatusMessage`、各种 `SDKTask*Message`、`SDKBackgroundTasksChangedMessage`、`SDKThinkingTokensMessage`、`SDKSessionStateChangedMessage`、`SDKWorkerShuttingDownMessage`、`SDKCommandsChangedMessage`、`SDKNotificationMessage`、`SDKFilesPersistedEvent`、`SDKToolUseSummaryMessage`、`SDKMemoryRecallMessage`、`SDKRateLimitEvent`、`SDKElicitationCompleteMessage`、`SDKPermissionDeniedMessage`、`SDKPromptSuggestionMessage`、`SDKMirrorErrorMessage`、`SDKInformationalMessage`、`SDKConversationResetMessage`、`SDKSessionWritesLostMessage`。
2. **对话事实**（进入模型上下文、决定对话内容）主要是：user message、assistant message（含 text / thinking / tool_use 等 content block）、作为 user message 出现的 tool_result、以及 `result`（turn 结果与 usage）。`compact_boundary` 是会话状态转换标记，既是流中的生命周期事件，也是 transcript 中的事实性标记。
3. **运行时/可观测元数据**：`system init`（session 元数据：model、permissionMode、tools、mcp_servers、slash_commands、skills、plugins 等）、status、task/hook/plugin/tool progress、rate limit、模型拒绝回退、local command output、worker shutting down、session state changed、mirror error、informational、prompt suggestion 等。它们不应被当成对话消息进入模型上下文。
4. 流式模式下 assistant message 可能**每个 content block 一条**，多条共享同一个 `message.id`；`stop_reason` 可能为 null，最终 stop reason 与总 usage 在 result message 上。Python 的 `AssistantMessage` 带有 `content`、`model`、`usage`、`message_id`、`stop_reason`、`session_id`、`uuid` 等字段。
5. Python 的 `Message` union 是 `UserMessage | AssistantMessage | SystemMessage | ResultMessage | StreamEvent | RateLimitEvent | ConversationResetMessage`；`SystemMessage` 用 `subtype` + `data` 承载各子类型；`compact_boundary` 在 Python 里是 `SystemMessage` 的一个 subtype。

**证据强度**

- union 完整成员、assistant 每 block 一条、init 字段、compact boundary 类型：`[公开类型声明]`
- “五类核心消息”与 message lifecycle：`[文档明确]`

**来源**

- https://code.claude.com/docs/en/agent-sdk/agent-loop （Message types）
- https://code.claude.com/docs/en/agent-sdk/typescript （SDKMessage / SDKSystemMessage / SDKResultMessage / SDKCompactBoundaryMessage）
- https://code.claude.com/docs/en/agent-sdk/python （Message union / message types）
- `sdk.d.ts`：`SDKMessage` union（`export declare type SDKMessage = ...`）、`SDKAssistantMessage`、`SDKSystemMessage`、`SDKCompactBoundaryMessage`
- Python `types.py`：`Message`、`UserMessage`、`AssistantMessage`、`SystemMessage`、`ResultMessage`、`StreamEvent`

**关键原文**

> “`SystemMessage`: session lifecycle events. The `subtype` field distinguishes them: `"init"`: session metadata for the run... `"compact_boundary"`: fires after compaction... `"informational"`: plain-text status banners from the loop... `"worker_shutting_down"`: the host is exiting or Remote Control disconnected”

中文转述：`SystemMessage` 是会话生命周期事件，`subtype` 区分：init 是本次运行的 session 元数据；compact_boundary 在压缩后触发；informational 是状态横幅；worker_shutting_down 表示宿主退出或连接断开。

> “`AssistantMessage`: emitted for each content block in Claude's responses, including the final text-only one. Each carries a single content block, such as text or a tool call, and the messages from one response share a message ID.”

中文转述：assistant message 按 content block 逐条发出（包括最后的纯文本）；每条只带一个 block；同一次响应的多条共享 message ID。

> “`UserMessage`: emitted after each tool execution with the tool result content sent back to Claude. Also emitted for any user inputs you stream mid-loop.”

中文转述：user message 在每次工具执行后发出，携带回给模型的 tool result；流式中途输入的用户消息也用这个类型。

> “`SDKMessage = SDKAssistantMessage | SDKUserMessage | SDKUserMessageReplay | SDKResultMessage | SDKSystemMessage | SDKPartialAssistantMessage | SDKCompactBoundaryMessage | SDKStatusMessage | SDKAPIRetryMessage | ...`”（`sdk.d.ts`）

中文转述：SDKMessage 是一个包含对话消息、结果、系统生命周期、流式部分消息、压缩边界、状态、重试、任务、hooks、限流等大量变体的 union。

**对 Agnes 的直接含义**

- Claude Code 把“事实”和“实时可观测事件”放在同一个 `SDKMessage` 流里；Agnes 已经把它们拆成 `EventLog::Event`（事实）与 `AgentEvent`（观察者契约），见 `backend-agent-kernel.md` §10.3 与 DESIGN §14。这是 Agnes 更清晰的边界，应保持。
- `system init` 里的 model / permissionMode / tools / mcp_servers 等是“本次运行的配置快照”，不是会话事实。Agnes 的 `AgentSpec` / `RequestContext` 承担这些，不应写进 `Event`。
- `compact_boundary` 在 Agnes 中对应“下游事件 + 观察者事件”：事实是 `kernel.compaction@v1` 下游事件；实时可见性是 `AgentEvent::CompactionStarted/Finished`（J1b 计划新增）。不要把摘要文本塞进观察者事件（DESIGN §14）。
- `SDKUserMessageReplay` / `SDKSessionWritesLost` / `SDKMirrorErrorMessage` 这类“传输/镜像层”消息，Agnes 不需要对应到 `Event`；它们属于宿主存储层或观察者的运维事件。

#### A4. 工具调用与结果的表示和配对；usage / cost 如何统计

**结论**

1. **工具配对**：assistant 的 `ToolUseBlock` 有 `id`、`name`、`input`；user 侧的 `ToolResultBlock` 有 `tool_use_id`、`content`、`is_error`。`UserMessage.parent_tool_use_id` 表示“这条 user message 是某个 tool_use 的结果响应”。工具结果以 **user role 消息**回到模型。`tool_use_result` 是结构化完整输出（不是发给模型的字符串内容），MCP/动态工具形状不同。
2. **usage 分层**：
   - 单条 assistant message 的 `usage`（Python `AssistantMessage.usage`；TS 在 `message.message.usage`）：用于 per-step 统计；并行工具调用可能多条共享同一个 `message.id`，必须按 ID 去重；per-step `output_tokens` 是**占位值**，真实输出 token 在 result message。
   - `result.usage`：只覆盖**主 agent loop**，不含 subagent / sidechain / 辅助调用；streaming input 模式下是**每 turn** 的。
   - `result.modelUsage` / `model_usage`：覆盖 query pipeline 的所有模型调用，包括主循环、subagent、sidechain、compaction、Workflow agents；streaming input 下是**累计值**。
   - `total_cost_usd`：客户端估算，不是权威账单；resume/fork 会从 transcript 恢复累计值；`/clear` 重置；streaming input 下读最新 result，不要对多个 result 求和。
   - `maxBudgetUsd` 只计**本次 query() call 自己的花费**，不从 resumed session 恢复的总额计入；`/clear` 后重新开始。
3. 压缩调用的 usage 计入 `modelUsage`（官方明确 compaction 是 internal calls 之一），但 `result.usage` 不含它。摘要请求本身是一次独立的模型请求，会重复 system prompt、tools、被摘要历史，并以摘要指令结尾。
4. 成本是 client-side estimate，基于构建时打包的 price table（或 `modelPricing` 设置）；pricing 变化、未知模型、客户端无法建模的计费规则都会导致偏差。不要用它做账单或财务决策。

**证据强度**

- 工具配对字段：`[公开类型声明]`
- usage 分层、per-step 占位、resume 恢复累计值、`maxBudgetUsd` 范围、估算性质：`[文档明确]`
- compaction 计入 `modelUsage`：`[文档明确]`（cost-tracking + `sdk.d.ts` 注释）

**来源**

- https://code.claude.com/docs/en/agent-sdk/cost-tracking
- https://code.claude.com/docs/en/agent-sdk/agent-loop （Tool execution / Handle the result）
- https://code.claude.com/docs/en/agent-sdk/python （Content blocks / ResultMessage.usage / ModelUsage）
- `sdk.d.ts`：`SDKAssistantMessage`、`SDKUserMessage`、`SDKResultMessage`、`ModelUsage`
- Python `types.py`：`ToolUseBlock`、`ToolResultBlock`、`ResultMessage`、`ModelUsage`

**关键原文**

> “`tool_use_id` ... `is_error`”（`ToolResultBlock` 字段）

> “`parent_tool_use_id`: Tool use ID if this message is a tool result response”（`UserMessage` 字段注释，Python）

中文转述：工具结果通过 `tool_use_id` 关联到 assistant 的 tool_use；user message 的 `parent_tool_use_id` 标明它是某次工具调用的结果。

> “`usage`: covers only that turn, and within it only the main agent loop, not any subagents it ran. `total_cost_usd` and `modelUsage`, or `model_usage` in Python: carry the running total for the whole call so far, plus any spend restored when the call resumed a session.”

中文转述：`usage` 只覆盖该 turn 的主循环；`total_cost_usd` 与 `modelUsage` 是整个 call 至今的累计值，并包含 resume 恢复的既往花费。

> “`modelUsage`: Per-model totals for every model call made through the query pipeline during this query() call — main loop, Task subagents, sidechains, and internal calls such as compaction and Workflow agents.”

中文转述：`modelUsage` 是 query pipeline 中所有模型调用的按模型总计，包括主循环、subagent、sidechain、compaction 和 Workflow agents。

> “The deduplicated per-step values are accurate for input and cache tokens. Per-step `output_tokens` is a placeholder, so read output tokens from the result message.”

中文转述：去重后的 per-step 值对 input/cache token 是准确的；per-step `output_tokens` 只是占位，输出 token 要从 result message 读。

> “`maxBudgetUsd` ... Counts only the call's own spend; totals restored from a resumed session don't count.”

中文转述：`maxBudgetUsd` 只计本次 call 的花费；resume 恢复的既往总额不计入。

> “`total_cost_usd` and `costUSD` fields are client-side estimates, not authoritative billing data.”

中文转述：`total_cost_usd` / `costUSD` 是客户端估算，不是权威账单数据。

**对 Agnes 的直接含义**

- Agnes 已有 `kernel.usage@v1` 下游事件、`TurnResult.usage`、`Projection.usage`。Claude Code 的分层验证了 Agnes 的设计：**每次 provider 响应记录用量，turn 汇总；摘要调用单独计用量并计入 turn**（DESIGN §7.2、backend §6.1）。
- Claude Code 的 `modelUsage` 包含 compaction，而 `result.usage` 不包含；Agnes 用 `Projection.usage` 把摘要用量显式带回 turn，比 Claude Code 更可审计。
- Agnes 目前用 token 预算（`TurnBudget.max_total_tokens`），USD 预算在 §13.10 未决；Claude Code 的 USD 预算是 client-side estimate、会 overshoot、resume 不计入，这些语义可作为将来 USD 预算的参考，但不应现在引入 price table。
- 工具配对校验（J1b 规则 6）与 Claude Code 的 `tool_use_id`/`tool_result` 模型一致；Agnes 可以要求“每个 assistant tool_use 后紧跟一个 user 消息，tool_result 集合与 id 完全匹配”。

#### A5. 中断/失败/崩溃的 turn 如何表示；恢复后如何处理未完成 turn

**结论**

1. **turn 结果**：`SDKResultMessage` = `SDKResultSuccess | SDKResultError`。subtype 有 `success`、`error_max_turns`、`error_max_budget_usd`、`error_during_execution`、`error_max_structured_output_retries`。所有 subtype 都带 `total_cost_usd`、`usage`、`num_turns`、`session_id`；`result` 字段只有 success 有。
2. **错误标志**：`is_error` 布尔；`stop_reason`（`end_turn` / `max_tokens` / `refusal` 等）；`errors: string[]`；`api_error_status`；`permission_denials`；`terminal_reason` 是更细的终止原因，公开值包括 `aborted_streaming`、`aborted_tools`、`max_turns`、`budget_exhausted`、`prompt_too_long`、`model_error`、`api_error`、`malformed_tool_use_exhausted`、`stop_hook_prevented`、`hook_stopped`、`tool_deferred`、`completed` 等。
3. **中断**：`interrupt()` 停止当前 query 执行并把控制权还给调用方；被中断的 turn 仍会产生 `ResultMessage`，`terminal_reason` 为 `aborted_streaming` 或 `aborted_tools`。`interrupt()` 只支持 streaming input 模式。中断不会清空 message buffer；已产生的消息（包括该 turn 的 ResultMessage）仍要 drain。`Esc` 会取消正在运行的工具调用，Claude 等待下一条指令。
4. **崩溃**：进程崩溃时发出一个最终的 `error_during_execution` result，`usage` / `total_cost_usd` / `modelUsage` 可能被清零，`stop_reason` 为 null，进程随后退出。
5. **恢复未完成 turn**：公开文档没有给出“恢复时如何修复/丢弃未完成 turn”的契约。只有 changelog 的 bug fix 能证明这是已知的恢复边界（例如“killed in the middle of a response 后 resumed conversation 丢消息”“mid-response API timeout 后从 partial response 继续”）。具体行为不能当作稳定契约。[未证实]

**证据强度**

- result subtype、is_error、terminal_reason、interrupt、crash：`[文档明确]` + `[公开类型声明]`
- 未完成 turn 的恢复语义：`[未证实]`（无公开契约；仅有 changelog 线索）

**来源**

- https://code.claude.com/docs/en/agent-sdk/agent-loop （Handle the result）
- https://code.claude.com/docs/en/agent-sdk/python （ResultMessage / Example - Using interrupts）
- https://code.claude.com/docs/en/how-claude-code-works （Interrupt and steer）
- `sdk.d.ts`：`SDKResultSuccess` / `SDKResultError` / `TerminalReason` / `interrupt()`
- https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md

**关键原文**

> “The `subtype` field ... `success` ... `error_max_turns` ... `error_max_budget_usd` ... `error_during_execution` ... `error_max_structured_output_retries`”

中文转述：result 的 subtype 表示正常完成、超轮数、超预算、执行错误、结构化输出重试耗尽；`result` 字段只在 success 上存在。

> “All result subtypes carry `total_cost_usd`, `usage`, `num_turns`, and `session_id` so you can track cost and resume even after errors.”

中文转述：所有 result subtype 都带成本、用量、轮数、session ID，错误后也能计费与 resume。

> “`terminal_reason` ... `'aborted_streaming' | 'aborted_tools' | ... | 'max_turns' | ... | 'budget_exhausted' | ... | 'prompt_too_long' | ...`”（`sdk.d.ts`）

中文转述：`terminal_reason` 枚举区分“流式阶段被中断”“工具阶段被中断”“超轮数”“预算耗尽”“prompt 过长”等终止原因。

> “After a session crash, the final result is an `error_during_execution` whose cost fields may be zeroed and whose `stop_reason` is `null`, and the process exits after emitting it.”

中文转述：崩溃后最终 result 是 `error_during_execution`，成本字段可能被清零，`stop_reason` 为 null，发出后进程退出。

> “`interrupt()` — Interrupts the query. Only available in streaming input mode.”

中文转述：`interrupt()` 中断当前 query，只在 streaming input 模式可用。

> “`interrupt()` sends a stop signal but does not clear the message buffer. Messages already produced by the interrupted task, including its `ResultMessage`, remain in the stream.”

中文转述：`interrupt()` 只发停止信号，不清空消息缓冲；被中断任务已产生的消息（包括 ResultMessage）仍在流里。

> changelog（2.1.340）：“Fixed messages sometimes missing from a resumed conversation after Claude Code was killed in the middle of a response.”

中文转述：修复了 Claude Code 在响应中途被杀后、resume 会话有时丢消息的问题。这说明“中途崩溃 + resume”是恢复边界，但不是稳定契约。[官方 CHANGELOG]

> changelog（2.1.328）：“Fixed mid-response API timeouts failing the turn: non-interactive sessions and subagents now continue from the partial response...”

中文转述：修复了响应中途 API 超时导致 turn 失败的问题；非交互会话和 subagent 现在从 partial response 继续。这同样说明“未完成响应”的处理是实现细节，不是公开契约。[官方 CHANGELOG]

**对 Agnes 的直接含义**

- Agnes 的 `TurnAborted { turn_start, reason }` + 物化器跳过整个未完成区间，比 Claude Code 的“result subtype + terminal_reason”更明确、更适合对账。应保留并强化：崩溃丢失未 flush 事件时，该 turn 在恢复后按中止处理（DESIGN §5.4）。
- Claude Code 的 `terminal_reason` 可以作为 Agnes `TurnError` / `TurnAborted.reason` 的分类参考，但 Agnes 不应把 provider/CLI 的字符串枚举直接写进核心事件；`reason` 是 best-effort、可脱敏、可为空。
- Claude Code 的中断不会回滚已产生的消息；Agnes 的中断必须回滚**读模型**到 turn 起点快照，但**不撤销工具副作用**（DESIGN §11）。这是 Agnes 更严格的地方。
- “恢复后如何处理未完成 turn”是 Agnes 必须自己定义的地方：J1a 已定义为“非当前 turn 且没有 TurnFinished 的区间按 aborted 丢弃”；这是正确的方向，Claude Code 没有可照抄的公开契约。

#### A6. 是否存在序号/顺序契约或事件日志抽象

**结论**

1. 公开 SDK **没有** `Seq`、`EventLog`、`event_id` 之类的会话事件序号/日志抽象。顺序由 transcript 的**行序**和 `parentUuid` 链表达；`getSessionMessages()` 会解析 JSONL、按 `parentUuid` 建链、按时间顺序返回 user/assistant 消息。
2. `SessionMessage` 的公开字段是 `type`（user/assistant/system）、`uuid`、`session_id`、`message`、`parent_tool_use_id`、`parent_agent_id`。`uuid` 是消息/条目标识，不是全序序号。
3. `result_index` 是 result 在本次 run 中的**投递序号**（从 0 开始），不是会话事件序号；文档明确说“a gap in a stream-json sequence means a result was lost”，但它只用于 result 流。
4. `flow` 的顺序契约是“transcript 行序 + parentUuid 链 + chronological messages”，不是“单调递增的事件序号 + 连续前缀”。`forkSession` 需要 remap UUID 并保留 parentUuid 链，正说明其顺序模型是 UUID DAG，而不是线性序号。

**证据强度**

- 无公开 Seq/EventLog、`parentUuid` 组链、`SessionMessage` 字段、`result_index`：`[公开类型声明]`
- transcript 行序与 chronological 返回：`[文档明确]`

**来源**

- `sdk.d.ts`：`getSessionMessages()` 注释、`SessionMessage`、`SDKResultSuccess.result_index`、`forkSession()`
- https://code.claude.com/docs/en/agent-sdk/typescript （getSessionMessages / SessionMessage）
- https://code.claude.com/docs/en/agent-sdk/session-storage （getSessionMessages returns the post-compaction chain）

**关键原文**

> “Parses the transcript, builds the conversation chain via `parentUuid` links, and returns user/assistant messages in chronological order.”

中文转述：`getSessionMessages` 解析 transcript，按 `parentUuid` 链建立对话链，并按时间顺序返回 user/assistant 消息。

> “`SessionMessage = { type: 'user' | 'assistant' | 'system'; uuid: string; session_id: string; message: unknown; parent_tool_use_id: string | null; parent_agent_id: string | null; }`”

中文转述：公开的 SessionMessage 只有 type、uuid、session_id、message、parent_tool_use_id、parent_agent_id，没有全局事件序号。

> “`result_index`: Delivery sequence of this result within the run: how many results the run numbered before this one, starting at 0, in the order the process writes them... Distinct from `num_turns`, which counts model round-trips within one turn.”

中文转述：`result_index` 是本次 run 内 result 的投递序号，从 0 开始；它不是 turn 数，也不是会话事件序号。

**对 Agnes 的直接含义**

- 这是 Agnes 与 Claude Code 最大的结构性差异：Agnes 选择 `Seq` 单调递增 + `materialized_through` 连续前缀（DESIGN §5.1/5.2；J1a §2.1/§2.2），Claude Code 选择 UUID DAG + 行序。Agnes 的模型更适合“按序号增量读取、按前缀物化、崩溃后对账”，也避免 fork 时的 UUID remap。
- Claude Code 的 `parentUuid` 链支持“从任意消息分叉”；Agnes 的线性 `Seq` 不支持任意 DAG 分叉，但 J1a 不需要 fork。若将来要 fork，宿主可以在复制日志时保留前缀 `Seq`，或由宿主维护分支映射；不要为了 fork 把内核改成 UUID DAG。
- `result_index` 只用于 result 流丢失检测；Agnes 的 `Seq` 覆盖所有事件，语义更强。不要把它和 `Seq` 混为一谈。

---

### B. 压缩与下游状态（J1b）

#### B7. 自动压缩/`/compact` 的触发、保留策略、摘要存放与后续使用

**结论**

1. **触发**：Claude Code 在会话接近 **auto-compact window** 时自动压缩。默认情况下，未设置窗口时“当对话达到模型上下文限制”时压缩；例外包括：Sonnet 4.6 / Opus 4.6 无 extended context 在 200K 边界压缩；原生 1M 模型（Fable、Sonnet 5+、Haiku 5.5、Opus 4.7+）默认在约 **400K** 附近压缩（`auto` 在 400K 窗口时约 367K 触发）。可通过 `/autocompact`、`autoCompactWindow`、`--autocompact`、`CLAUDE_CODE_AUTO_COMPACT_WINDOW` 调整；还有 idle compaction。
2. **手动触发**：`/compact [instructions]` 替换历史为摘要；`/compact focus on ...` 指定重点；`/rewind` 的 “Summarize from here / up to here” 可做局部摘要。
3. **保留策略**：压缩把“较早的历史”替换为 summary，保留最近的交流与关键决策。官方“What survives compaction”列出：system prompt/output style 仍生效；项目根 CLAUDE.md 与 unscoped rules 从磁盘重载；auto memory 重载；skill descriptions 重建；git status 快照重新读取；plan mode 的 plan 从磁盘重载；path-scoped rules / nested CLAUDE.md 按需重载；Claude 读/改过的文件最多恢复最近修改的 5 个（给文本或路径）；invoked skill bodies 在 per-skill/total token 限制内加回；后台命令/subagent 继续运行并提醒；hooks 之前加的 context 会被一起摘要；匹配 `compact` 的 SessionStart hooks 会运行并把输出加回。
4. **摘要存放**：压缩后 transcript 里出现 `compact_boundary`，并有一条替代旧历史的 summary（具体行形状未公开）。`getSessionMessages` 默认返回的是**压缩后的链**；`store.load(key)` 才能拿全量原始 entries。原始压缩前条目仍然保留。
5. **后续请求如何使用摘要**：resume 时“continues with the last compaction's summary, the messages that compaction left unsummarized, and every message since.” 压缩后的下一次请求使用新的、更短的历史；摘要请求本身是单独的模型请求，重复 system prompt、tools、被摘要历史，并以摘要指令结尾。

**证据强度**

- 触发条件、`/compact`、保留策略、摘要请求、resume 使用最后 summary：`[文档明确]`
- compact boundary 在流中的存在、summary 进入 transcript、`getSessionMessages` 返回压缩后链：`[文档明确]` + `[公开类型声明]`
- summary 的具体 JSONL 行形状：`[未证实]`

**来源**

- https://code.claude.com/docs/en/agent-sdk/agent-loop （Automatic compaction）
- https://code.claude.com/docs/en/model-config （Context window and auto-compaction / Default auto-compact thresholds）
- https://code.claude.com/docs/en/context-window （What survives compaction）
- https://code.claude.com/docs/en/sessions （What a resumed session restores）
- https://code.claude.com/docs/en/prompt-caching#compacting-the-conversation
- https://code.claude.com/docs/en/agent-sdk/session-storage （getSessionMessages returns the post-compaction chain）

**关键原文**

> “When the conversation approaches the auto-compact window, the SDK automatically compacts it, summarizing older history to free space and keeping your most recent exchanges and key decisions intact.”

中文转述：对话接近 auto-compact window 时，SDK 自动压缩，摘要较早历史以释放空间，保留最近交流与关键决策。

> “On `auto` at 400K, compaction runs at about 367K tokens.”

中文转述：在 1M 原生模型上，`auto` 窗口为 400K 时，压缩大约在 367K token 触发。

> “If the session was compacted, Claude continues with the last compaction's summary, the messages that compaction left unsummarized, and every message since.”

中文转述：压缩过的会话 resume 时，从最后一次压缩的 summary、该压缩未摘要的消息、以及之后的所有消息继续。

> “To produce the summary, Claude Code sends a separate request. The request repeats your conversation's system prompt, tools, and the history being summarized. It ends with a summarization instruction.”

中文转述：生成摘要时 Claude Code 发一个独立请求，重复 system prompt、tools 与被摘要历史，以摘要指令结尾。

> “`getSessionMessages({ sessionStore })` returns the linked message chain the agent would see on resume. After auto-compaction, earlier turns are replaced by a summary, so a session whose store holds 503 raw entries may return 18 messages from `getSessionMessages`. For the full raw history, including pre-compaction turns and metadata entries, call `store.load(key)` directly.”

中文转述：`getSessionMessages` 返回 agent 在 resume 时会看到的链；压缩后早期 turn 被 summary 替代，503 条原始 entries 可能只返回 18 条消息；要原始全量（含压缩前 turn 与 metadata），直接 `store.load(key)`。

**对 Agnes 的直接含义**

- Claude Code 的“主动阈值触发 + 保留最近 + 摘要替代旧前缀”与 Agnes J1b 的 `Trigger::BudgetPressure` / `TurnStart` + `SummaryHistoryPolicy` 方向一致。但 Claude Code 的阈值是模型相关的绝对 token 数（400K/367K），Agnes 不应硬编码这些数字；J1b 用 `context_budget` + `last_input_tokens`，更符合“不引入 tokenizer”的约束（backend §5.2）。
- Claude Code 的“summary 替代旧历史、原始条目保留”正是 DESIGN §7.3 的“压缩前的原始事件永远保留；摘要是读模型替代，不是删除事实”。Agnes 应在 `kernel.compaction@v1` 里显式记录 `superseded` 区间，而 Claude Code 的 compact boundary 只有 preserved segment，没有公开的 superseded 区间。
- Claude Code 的 `getSessionMessages` 返回压缩后链、`store.load` 拿原始全量，说明“读模型 vs 事实”可以同时存在；Agnes 的 `History`（读模型）与 `EventLog`（事实）是同一思路，且 Agnes 用 `EntrySource`/`Seq` 让 provenance 更明确。
- Claude Code 允许“局部压缩”（preserved segment / `/rewind` summarize from/to），Agnes J1b 目前是前缀替代。若将来要支持局部压缩，需要 `Projection` 能表达“保留中间段、替代前后段”，并扩展校验规则；这超出 J1b，先记录为未决。

#### B8. transcript 中是否有 compact boundary 标记；形状是什么

**结论**

1. 有。TypeScript 的 `SDKCompactBoundaryMessage` 是独立类型；Python 里是 `SystemMessage` 的 `subtype: "compact_boundary"`。
2. 形状（TS 公开类型）：
   - `type: 'system'`
   - `subtype: 'compact_boundary'`
   - `compact_metadata.trigger: 'manual' | 'auto'`
   - `compact_metadata.pre_tokens: number`
   - `compact_metadata.post_tokens?: number`
   - `compact_metadata.duration_ms?: number`
   - `compact_metadata.preserved_segment?: { head_uuid, anchor_uuid, tail_uuid }`
   - `compact_metadata.preserved_messages?: { anchor_uuid, uuids: string[] }`
   - `uuid: UUID`
   - `session_id: string`
3. `preserved_segment` / `preserved_messages` 用于“suffix-preserving”或“prefix-preserving partial compact”：加载器把保留段按 anchor_uuid 拼回，使 resume 包含保留内容；当压缩摘要了全部内容（没有 messagesToKeep）时，这两个字段不设置。`preserved_messages` 优先于 `preserved_segment`。
4. 这个 boundary 是“流中的 system 消息”，也是 transcript 中的记录；`getSessionMessages` 默认不返回 system 消息，只有 `includeSystemMessages: true` 才返回（例如 compact boundaries）。

**证据强度**

- 类型与字段：`[公开类型声明]`
- “压缩后发出 compact_boundary”“Python 是 SystemMessage”：`[文档明确]`

**来源**

- `sdk.d.ts`：`SDKCompactBoundaryMessage`
- https://code.claude.com/docs/en/agent-sdk/agent-loop （Automatic compaction）
- https://code.claude.com/docs/en/agent-sdk/typescript （getSessionMessages `includeSystemMessages`）

**关键原文**

> “The SDK emits a message with `type: "system"` and `subtype: "compact_boundary"` in the stream when this happens. In Python this is a `SystemMessage`, and in TypeScript it is a separate `SDKCompactBoundaryMessage` type.”

中文转述：压缩发生时，SDK 在流中发出 `type: "system"` / `subtype: "compact_boundary"` 的消息；Python 里是 `SystemMessage`，TS 里是独立的 `SDKCompactBoundaryMessage` 类型。

> “`compact_metadata: { trigger: 'manual' | 'auto'; pre_tokens: number; post_tokens?: number; duration_ms?: number; preserved_segment?: { head_uuid; anchor_uuid; tail_uuid }; preserved_messages?: { anchor_uuid; uuids: UUID[] }; }`”

中文转述：compact boundary 的 metadata 包含触发方式、压缩前 token 数、可选的压缩后 token 数/耗时，以及可选的“保留段/保留消息”锚点信息。

**对 Agnes 的直接含义**

- Agnes 的 `kernel.compaction@v1` 应至少包含与 Claude Code 对齐的字段：`trigger`（TurnStart / BudgetPressure / Overflow / Manual）、`pre_tokens`、`post_tokens`、`duration_ms`、`preserved` 区间；此外还要有 Claude Code boundary **没有**的字段：`policy` / `policy_version`、`model`、`usage`、`superseded: SeqRange[]`、`idempotency_key`。这些是 DESIGN §7.3 的要求。
- Claude Code 的 `preserved_segment` / `preserved_messages` 用 UUID 表达“保留段”；Agnes 用 `SeqRange` + `Projection.entries` 表达，不应引入 UUID。
- `compact_boundary` 是 system message，不进入模型上下文；Agnes 的 `Downstream` 事件也不进入 `History`，除非策略明确把它转成摘要消息。两者边界一致。

#### B9. 摘要附带的元数据：模型、用量、token 数、是否计入会话用量、幂等性

**结论**

1. **boundary 自带**：`trigger`、`pre_tokens`、`post_tokens?`、`duration_ms?`、preserved segment。**没有**公开的 `model` 字段、没有 per-compaction `usage` 字段、没有 `policy_version`、没有 `idempotency_key`。
2. **模型**：公开文档没有在 compact boundary 上暴露摘要模型。changelog 有一条“Changed skills that Claude runs with a `model` setting... to leave subagents, forks, compaction and `/recap` on the session's model”（2.1.329），说明默认情况下 compaction 使用 session 的模型；但这是 changelog 行为说明，不是 boundary schema。[官方 CHANGELOG]
3. **用量**：`result.modelUsage` 包含 compaction 等 internal calls（官方明确）；`result.usage` 只含主循环，不含 compaction。`total_cost_usd` 也覆盖 compaction 的花费。因此“压缩用量是否计入会话用量”的答案是：**计入 `modelUsage` / `total_cost_usd`，不计入 `result.usage`**。
4. **幂等性**：公开契约没有压缩的幂等键、重试去重、或“同一压缩可复用”的协议。`SessionStore` 的 `entry.uuid` 去重只针对**镜像写入**的重试，不是压缩本身。任何“压缩幂等”的说法都是 [未证实]。
5. **摘要输出上限**：changelog 提到“compaction failing when a summary kept running past the output limit: after three cut-off replies, the last try now asks for a shorter summary”（2.1.332），说明摘要请求有输出上限与重试策略，但具体上限/次数不是公开契约。[官方 CHANGELOG]

**证据强度**

- boundary 字段、`modelUsage` 含 compaction、`usage` 不含：`[公开类型声明]` + `[文档明确]`
- 摘要默认使用 session model：`[官方 CHANGELOG]`
- 幂等键/去重协议：`[未证实]`

**来源**

- `sdk.d.ts`：`SDKCompactBoundaryMessage`、`SDKResultSuccess.modelUsage` 注释
- https://code.claude.com/docs/en/agent-sdk/cost-tracking
- https://code.claude.com/docs/en/prompt-caching#compacting-the-conversation
- https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md （2.1.329 / 2.1.332）

**关键原文**

> “`modelUsage`: Per-model totals for every model call made through the query pipeline during this query() call — main loop, Task subagents, sidechains, and internal calls such as compaction and Workflow agents.”

中文转述：`modelUsage` 包含 compaction 等内部调用；`usage` 只含主循环。

> changelog（2.1.329）：“Changed skills that Claude runs with a `model` setting, other than `context: fork` skills, to leave subagents, forks, compaction and `/recap` on the session's model.”

中文转述：带 `model` 设置的 skill 不再改变 subagent、fork、compaction、`/recap` 的模型；它们留在 session 的模型上。说明 compaction 默认使用 session model。[官方 CHANGELOG]

> changelog（2.1.332）：“Fixed compaction failing when a summary kept running past the output limit: after three cut-off replies, the last try now asks for a shorter summary.”

中文转述：修复摘要超过输出上限导致压缩失败的问题；被截断三次后，最后一次要求更短的摘要。说明摘要请求有输出上限和有限重试，但具体策略不是公开契约。[官方 CHANGELOG]

**对 Agnes 的直接含义**

- Agnes 的 `Summary`（J1a 声明）包含 `text`、`model`、`usage`；`Projection.usage` 计入 turn。这正是 Claude Code 缺少的显式元数据。J1b 的 `kernel.compaction@v1` 应把 `model`、`usage`、`policy`/`policy_version` 写进 payload，而不是只写 token 数。
- 幂等键：DESIGN §7.3 要求“摘要能力接收幂等键；崩溃导致检查点未持久化时，恢复看不到它并重新摘要；幂等键让宿主可以复用上一次结果”。Claude Code 无公开对应物，Agnes 应自行定义，不能从 Claude Code 抄。
- 摘要输出上限/重试：Claude Code 有实现但无公开契约；Agnes 的 `SummarizeError::Overflow` 应作为显式错误，由策略决定裁剪旧消息后重试，次数有界（J1b 测试已列）。

#### B10. Hooks（PreCompact / PostCompact / SessionStart）的角色与 payload

**结论**

1. **PreCompact**：在压缩前触发；input 有 `hook_event_name: 'PreCompact'`、`trigger: 'manual' | 'auto'`、`custom_instructions: string | null`，以及 common fields（`session_id`、`transcript_path`、`cwd`、`prompt_id` 等）。exit code 2 **可以阻止压缩**；plain stdout 会成为**压缩摘要的指令**。callback 超时时默认“log and continue”，可用 `onFailure: "block"` 让超时也阻止压缩。
2. **PostCompact**：在压缩完成后触发；input 有 `trigger`、`compact_summary: string`；**不能阻止**压缩（exit 2 只显示 stderr）。仅 TypeScript SDK 可作为 callback hook；Python 只能通过 settings 的 shell command hook。
3. **SessionStart**：`source` 可以是 `startup | resume | clear | compact | fork`；`source=compact` 表示“压缩导致的 session start”。input 还可带 `model`、`session_title`、`seconds_since_last_response`、`context_tokens`、`prompt_cache_likely_expired`、`estimated_cache_write_usd` 等 resume/fork 相关字段。SessionStart **不能阻止** session；plain stdout 会作为 context 注入；`additionalContext` 放在对话开头。压缩后再次触发 SessionStart（source=compact），可用于重新注入关键上下文。
4. 这些 hooks 是**宿主侧策略点**，不是内核事实。它们不改写事件日志，也不参与读模型物化；它们可以在压缩前后做归档、注入、审计、阻断。

**证据强度**

- PreCompact/PostCompact/SessionStart 的 input 字段、source 取值：`[公开类型声明]`
- exit code 2 行为、stdout 语义、SessionStart 注入、超时策略：`[文档明确]`
- PostCompact 仅 TS、SessionStart 仅 TS callback：`[文档明确]`

**来源**

- `sdk.d.ts`：`PreCompactHookInput`、`PostCompactHookInput`、`SessionStartHookInput`
- https://code.claude.com/docs/en/hooks
- https://code.claude.com/docs/en/agent-sdk/hooks
- https://code.claude.com/docs/en/hooks-guide#re-inject-context-after-compaction

**关键原文**

> “`PreCompactHookInput = BaseHookInput & { hook_event_name: 'PreCompact'; trigger: 'manual' | 'auto'; custom_instructions: string | null; }`”

中文转述：PreCompact 输入包含触发方式（手动/自动）与自定义摘要指令（可为 null）。

> “`PostCompactHookInput = BaseHookInput & { hook_event_name: 'PostCompact'; trigger: 'manual' | 'auto'; compact_summary: string; }`”

中文转述：PostCompact 输入包含触发方式与压缩生成的摘要文本。

> “`SessionStartHookInput = BaseHookInput & { hook_event_name: 'SessionStart'; source: 'startup' | 'resume' | 'clear' | 'compact' | 'fork'; ... }`”

中文转述：SessionStart 的 source 区分启动、resume、clear、compact、fork。

> “`PreCompact` | Yes | Blocks compaction”

中文转述：PreCompact 的 exit code 2 会阻止压缩。

> “**`PreCompact`**: your stdout becomes instructions for the compaction summary”

中文转述：PreCompact 的 stdout 会成为压缩摘要的指令。

> “`PostCompact` | No | Shows stderr to user only”

中文转述：PostCompact 不能阻止压缩，exit 2 只显示 stderr。

> “`SessionStart` hooks run again on resume with `source` set to `"resume"`, or `"fork"` if you added `--fork-session`, so they can refresh their context.”

中文转述：SessionStart 在 resume/fork 时再次运行，source 分别设为 resume/fork，用于刷新上下文。

**对 Agnes 的直接含义**

- Agnes 没有 Claude Code 的 hooks 机制；对应物是 `HistoryPolicy`（策略）+ `PolicyCapabilities`（摘要能力）+ `TurnObserver`（事件）+ 宿主自己的命令层。
- PreCompact 的“可阻止压缩 + stdout 作为摘要指令”对应 Agnes 的“策略可以返回未压缩投影，或通过 `SummarizeRequest` 给摘要能力传 instructions”。Agnes 的摘要能力接口目前只有 messages/model/max_output/idempotency_key；若要支持“指令”，需要扩展 `SummarizeRequest`（这是 J1b 的接口决策）。
- PostCompact 的 `compact_summary` 对应 Agnes 的 `kernel.compaction@v1` payload + `AgentEvent::CompactionFinished`。Agnes 明确“摘要文本不放进观察者事件；需要文本的宿主读日志”（DESIGN §14），这比 Claude Code 把 summary 放进 hook input 更严格。
- SessionStart(source=compact) 的“重新注入上下文”对应 Agnes 的“宿主在恢复/压缩后重建 system prompt / 注入提醒”。Agnes 的恢复路径不得产生副作用（DESIGN §3.5），所以这种注入应由宿主在 `resume` 之后、`run` 之前完成，而不是内核在 restore 里做。
- 压缩前后 hooks 的失败策略（log/continue vs block）对应 Agnes 的策略错误处理：`ContextError::Policy` → `TurnError::Context`，内核不静默降级（DESIGN §7.2）。

#### B11. 上下文超限的响应式压缩、microcompaction 之类的公开机制

**结论**

1. Claude Code 的公开文档主要描述**主动式** auto-compaction（接近 auto-compact window 时触发）。没有公开“provider 返回 context overflow 后自动压缩并重试一次”的响应式接口；`terminal_reason` 有 `prompt_too_long`，说明超限是一个终止原因，但没有公开的自动恢复协议。
2. 有一个公开的“延迟到 API 拒绝后再压缩”的开关：对未知模型/gateway，设置 `CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT=1` 可以让 Claude Code **只在 API 拒绝并返回可识别的 too-long error 后**才压缩。这是一种反应式回退，但不是通用的 overflow 压缩 API。
3. 自动压缩有“thrashing”保护：如果单个文件/工具输出太大，压缩后立即又满，Claude Code 在几次尝试后停止自动压缩并报错，而不是无限循环。
4. **microcompaction**：在官方 Claude Code 文档、Agent SDK 文档、`sdk.d.ts`、Python `types.py` 中都没有找到公开机制或类型。任何“Claude Code 使用 microcompaction”的说法都是 [未证实]。不要把它写进 Agnes 的契约依据。
5. **相邻的公开 API 机制**（不是 Claude Code 的 SDK 行为，而是 Anthropic API 的 context management）：
   - `clear_tool_uses_20250919`：server-side，超过阈值后按时间顺序清除最老的 tool results，用 placeholder 文本替代；客户端保留完整未修改历史。
   - `clear_thinking_20251015`：server-side，清除较早的 thinking blocks。
   - `compact_20260112`：server-side compaction；官方推荐优先于 SDK compaction。
   - SDK `compaction_control`：client-side，TS/Ruby `tool_runner` 使用，已 deprecated；Python 在 v1.0 移除。摘要包在 `<summary></summary>` 中，SDK 用摘要替换整个消息历史。
6. 这些 API 级机制与 Claude Code 的 auto-compact 不是同一层：前者是请求级 `context_management` 编辑，后者是 agent harness 的会话压缩。Agnes 的 J1b 应聚焦于后者（会话检查点），不要把 API 的 `clear_tool_uses` 误当成 Claude Code 的公开行为。

**证据强度**

- 主动式 auto-compaction、thrashing、`CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT`：`[文档明确]`
- microcompaction 不存在于公开资料：`[未证实]`（负面结论）
- context editing / `compact_20260112` / SDK compaction：`[文档明确]`

**来源**

- https://code.claude.com/docs/en/how-claude-code-works （When context fills up）
- https://code.claude.com/docs/en/model-config （Correct the window for a gateway or custom model ID）
- https://code.claude.com/docs/en/context-window
- https://platform.claude.com/docs/en/build-with-claude/context-editing
- `sdk.d.ts` / Python `types.py`（无 microcompaction 符号）

**关键原文**

> “If a single file or tool output is so large that context refills immediately after each summary, Claude Code stops auto-compacting after a few attempts and shows an error instead of looping.”

中文转述：如果单个文件或工具输出太大，摘要后上下文立刻又满，Claude Code 在几次尝试后停止自动压缩并报错，而不是循环。

> “For a model ID Claude Code doesn't recognize, set `CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT=1` to have Claude Code compact only after the API rejects the conversation with a too-long error Claude Code recognizes.”

中文转述：对未识别模型，可让 Claude Code 只在 API 以可识别的 too-long 错误拒绝后才压缩。这是反应式回退，不是通用 overflow API。

> “The `clear_tool_uses_20250919` strategy clears tool results when conversation context grows beyond your configured threshold... The API replaces each cleared result with placeholder text indicating to Claude that it was removed.”

中文转述：`clear_tool_uses_20250919` 在上下文超过阈值时清除工具结果，并用 placeholder 文本替代。

> “Context editing is applied server-side before the prompt reaches Claude. Your client application maintains the full, unmodified conversation history.”

中文转述：context editing 在服务端、prompt 到达 Claude 之前应用；客户端保留完整未修改的历史。

> “Unlike server-side context editing strategies that clear content, compaction instructs Claude to summarize the conversation history, then replaces the full history with that summary.”

中文转述：compaction 与 clear 不同，它让 Claude 摘要历史，然后用摘要替换整个历史。

**对 Agnes 的直接含义**

- Agnes 的 J1b 只做“摘要检查点 + 预算触发”，不做响应式 `Overflow`（`Trigger::Overflow` 是 K2）。Claude Code 的公开资料支持这个分期：主动压缩是主路径，响应式超限主要是终止原因/有限回退。
- `clear_tool_uses` 这类“清除工具结果”的策略非常适合 Agnes 的 `HistoryPolicy` 缝：它可以不调用 `Summarizer`，直接替换旧 tool_result，并写 `Downstream` 记录。但它不在 J1b 范围；应作为后续策略示例，不要现在塞进内核。
- microcompaction 没有公开依据，Agnes 不应把它写进设计文档当作“Claude Code 已有能力”。如果未来要做，按 Agnes 自己的 `HistoryPolicy` 命名（例如 `ClearToolResultsPolicy`），不要借用未证实的术语。

#### B12. resume 与 compaction 如何对账：从最新检查点恢复还是重新摘要；检查点不可用时怎么办

**结论**

1. resume 使用**最后一次压缩的 summary**，加上该压缩保留的未摘要消息、以及之后的所有消息；不会重新摘要已经压缩过的旧前缀。[文档明确]
2. `getSessionMessages` 返回的是“agent 在 resume 时会看到的链”，即压缩后的读模型；原始全量必须用 `store.load(key)` 拿。这说明 resume 的对账单位是“最新 summary + 尾部”，不是“全量重放 + 重新摘要”。[文档明确]
3. `forkSession` 在压缩边界上的行为有公开说明：用 summary 的 id 作为 `upToMessageId`，fork 会排除该 summary 之后保留的消息；用 `compact_boundary` 的 id，fork 在该 boundary 之前结束；用 rewind 在压缩后写的 boundary id，fork 会保留该 boundary 和它保留的消息。这说明 compact boundary 是 fork/resume 的锚点。[公开类型声明]
4. **检查点不可用时怎么办**：公开文档没有给出“最新 compact boundary/summary 损坏、缺失、策略版本未知”时的行为。没有公开的“回退到更旧检查点”或“全量重放”的契约。[未证实]
5. 也没有公开的“压缩检查点版本/策略版本”字段；`compact_metadata` 只有 trigger/pre/post/duration/preserved。因此无法从公开契约判断“策略切换后旧 summary 是否仍可用”。[未证实]

**证据强度**

- 使用最后 summary、getSessionMessages 后压缩链、fork 在边界上的行为：`[文档明确]` + `[公开类型声明]`
- 检查点损坏/缺失/版本未知的处理：`[未证实]`

**来源**

- https://code.claude.com/docs/en/sessions （What a resumed session restores）
- https://code.claude.com/docs/en/agent-sdk/session-storage （getSessionMessages returns the post-compaction chain）
- `sdk.d.ts`：`ForkSessionOptions.upToMessageId` 注释、`SDKCompactBoundaryMessage`
- https://code.claude.com/docs/en/agent-sdk/sessions

**关键原文**

> “If the session was compacted, Claude continues with the last compaction's summary, the messages that compaction left unsummarized, and every message since.”

中文转述：resume 从最后一次压缩的 summary、该压缩未摘要的消息、以及之后的所有消息继续。

> “With a compaction summary's id, the fork leaves out the messages kept after that summary. With the id of a `compact_boundary` message that a compaction wrote, or of a queued prompt or other non-message entry stored between that boundary and its summary, the fork ends before the boundary, and has no messages if none came before it. With the id of a boundary written by rewinding behind a compaction, the fork keeps that boundary and the messages it kept.”

中文转述：用 summary 的 id fork，会排除 summary 之后保留的消息；用 compact_boundary 的 id fork，会在 boundary 之前结束；用 rewind 写的 boundary id fork，会保留该 boundary 及其保留的消息。

> “For the full raw history, including pre-compaction turns and metadata entries, call `store.load(key)` directly.”

中文转述：要压缩前 turn 与 metadata 的全量原始历史，直接 `store.load(key)`。

**对 Agnes 的直接含义**

- DESIGN §5.3 已经给出了比 Claude Code 更明确的规则：**恢复只使用最新的压缩检查点；最新检查点不可用时全量重放，绝不退回更旧的检查点。** Claude Code 没有公开这条规则，Agnes 应保留自己的更强契约。
- Agnes 的 checkpoint 需要 `policy` / `policy_version`，因为 DESIGN §7.3 要求“策略版本未知时全量重放”。Claude Code 的 compact boundary 没有这个字段，不能照抄。
- `getSessionMessages` 的“读模型 = 压缩后链”与 Agnes 的 `History` 一致；但 Agnes 还要求 `materialized_through` 连续前缀、`EntrySource` provenance、`superseded` 记账。Claude Code 没有这些公开概念，Agnes 的校验更强。
- 如果将来要实现 fork，Agnes 可以按 `Seq` 取前缀复制日志；不需要 Claude Code 的 UUID remap。但要注意：Agnes 的恢复必须从最新检查点开始，fork 复制的前缀里如果包含旧检查点，读模型要能正确解释。

---

### C. 与 J1b 相交的运行时护栏（K1，简要）

#### C13. 权限：permission modes、`canUseTool`、审批流、无头模式

**结论**

1. 权限评估是一个固定顺序：**hooks → deny rules → ask rules → permission mode → allow rules → `canUseTool` callback**。hook 可以 deny，但 hook 的 allow 不会跳过 deny/ask 规则；deny rule 在 `bypassPermissions` 下仍然生效。
2. 模式：`default`、`dontAsk`、`acceptEdits`、`bypassPermissions`、`plan`、`auto`。`default` 下没有 callback 就 deny；`dontAsk` 把“本来要提示”的调用直接 deny，不调用 callback；`acceptEdits` 自动批准工作目录内的文件编辑和常见文件系统命令；`bypassPermissions` 批准一切（少数 critical-path 操作例外），只应在隔离环境使用；`plan` 下文件编辑仍会到 callback/classifier；`auto` 用模型分类器审批。
3. `canUseTool(toolName, input, { signal, suggestions })` 返回 `{ behavior: "allow", updatedInput, updatedPermissions? }` 或 `{ behavior: "deny", message }`。callback 可以**无限期 pending**；如果用户可能长时间不响应，官方建议用 `PreToolUse` hook 的 `defer` 决策，让进程退出、之后从持久化 session 恢复。
4. 无头模式：`claude -p` / SDK 没有交互式提示；`default` 下需要批准且没有 allow rule/hook/callback 的调用会被 deny；`dontAsk` 明确“不提示、未预批准就 deny”；`bypassPermissions` 用于 CI/容器，但 Linux/macOS 上以 root/sudo 运行会被拒绝启动。`--permission-prompt-tool` / `permissionPrompts: 'none'` 等是更高层的控制。
5. `ResultMessage.permission_denials` 公开了被拒绝的调用；`terminal_reason` 有 `stop_hook_prevented`、`hook_stopped` 等与权限/hook 相关的终止原因。

**证据强度**

- 六步评估、模式行为、`canUseTool` 签名、无头行为：`[文档明确]` + `[公开类型声明]`
- `permission_denials` / `terminal_reason`：`[公开类型声明]`

**来源**

- https://code.claude.com/docs/en/agent-sdk/permissions
- https://code.claude.com/docs/en/agent-sdk/user-input
- https://code.claude.com/docs/en/agent-sdk/agent-loop （Permission mode）
- `sdk.d.ts`：`CanUseTool`、`PermissionResult`、`SDKResultSuccess.permission_denials`、`TerminalReason`

**关键原文**

> “When Claude requests a tool, Claude Code checks the call at these steps... **1. Hooks** ... **2. Deny rules** ... **3. Ask rules** ... **4. Permission mode** ... **5. Allow rules** ... **6. canUseTool callback**”

中文转述：工具请求按 hooks、deny、ask、mode、allow、canUseTool 六步评估。

> “In `default` mode, Claude Code denies any tool call needing approval unless you approve it through an allow rule, hook, `canUseTool` callback, or permission prompt tool.”

中文转述：default 模式下，需要批准的工具调用只有在 allow rule、hook、canUseTool 或提示工具批准时才执行，否则 deny。

> “The callback can stay pending indefinitely. Execution remains paused until your callback returns.”

中文转述：canUseTool 可以无限期挂起；在它返回前执行暂停。

> “`dontAsk`: Never prompts... Every call that would otherwise prompt is denied...”

中文转述：dontAsk 从不提示；本来要提示的调用一律 deny。

> “`bypassPermissions`: Runs tool calls without asking for approval... Use only in isolated environments where the agent's actions can't affect systems you care about.”

中文转述：bypassPermissions 不经审批直接执行；只应在隔离环境使用。

**对 Agnes 的直接含义**

- Agnes 已有 `Approver` 与权限模式（CLI 的 `plan/read-only/workspace-write/danger`）。Claude Code 的六步顺序可以作为 K1 的参考，但 Agnes 的 `Tool::requires_approval` + `Approver` 更简洁；不需要引入 hooks/deny/ask/allow 四层规则。
- `canUseTool` 的“无限期 pending”在 Agnes 里必须受 turn deadline/cancellation 约束（DESIGN §11；backend §8.3）。Claude Code 依赖用户/宿主自己处理超时；Agnes 明确“审批等待受 turn 截止时间和取消约束”。
- 无头模式：Agnes 的 CLI 已经规定“`--print` 或非 TTY stdin 无法提示，需要 `--allow-tool` 或 danger”。这与 Claude Code 的 `dontAsk`/`default` 行为一致，方向正确。
- `permission_denials` 对应 Agnes 的 `AgentEvent` / 工具结果错误；Agnes 不需要把 denials 放进核心事件，除非宿主需要审计（由 observer 或 host 旁路记录）。

#### C14. 取消：AbortController / `interrupt()` 的语义；在途工具和已写状态如何处理

**结论**

1. TS 通过 `Options.abortController` 取消；调用 `abort()` 后 `for await` 会抛 `AbortError`（`Operation aborted` / `Claude Code process aborted by user`）。
2. `Query.interrupt()` 只支持 streaming input 模式；它停止当前 query，把控制权还给调用方。被中断的 turn 仍产生 `ResultMessage`，`terminal_reason` 为 `aborted_streaming` 或 `aborted_tools`。`interrupt()` 返回 receipt，列出仍然会在之后运行的 queued user messages（`still_queued`），可选用 `cancel_queued: true` 取消它们。
3. 中断不清空 message buffer；已经产生的消息（包括 ResultMessage）仍在流里，必须 drain。`Esc` 会取消正在运行的工具调用；如果用户有 queued messages，Claude Code 会接着发。
4. 工具副作用：公开文档没有承诺“已写状态回滚”。文件编辑的撤销由独立的 file checkpointing 负责，且明确“forked sessions start without undo history”。Claude Code 的 session resume 也不恢复文件系统，只恢复对话。
5. 崩溃/中断后的未完成 turn：公开契约没有说明如何标记；changelog 的 bug fix 说明这是实现细节。[未证实]

**证据强度**

- AbortController/interrupt/terminal_reason/buffer/Esc：`[文档明确]` + `[公开类型声明]`
- 已写状态不回滚：`[文档明确]`（file checkpointing 是独立机制；resume 只恢复对话）
- 未完成 turn 的标记：`[未证实]`

**来源**

- https://code.claude.com/docs/en/agent-sdk/typescript （Options.abortController / Query.interrupt）
- https://code.claude.com/docs/en/agent-sdk/troubleshooting#operation-aborted
- https://code.claude.com/docs/en/agent-sdk/python#example-using-interrupts
- https://code.claude.com/docs/en/how-claude-code-works （Interrupt and steer）
- https://code.claude.com/docs/en/agent-sdk/sessions （Sessions persist the conversation, not the filesystem）
- `sdk.d.ts`：`interrupt()`、`SDKControlInterruptResponse`、`TerminalReason`

**关键原文**

> “`interrupt()` — Interrupts the query. Only available in streaming input mode.”

中文转述：`interrupt()` 中断 query，只在 streaming input 模式可用。

> “On CLIs advertising the `interrupt_receipt_v1` capability ... the resolved value is the interrupt receipt — `still_queued` uuids of async user messages that WILL still run unless cancelled first.”

中文转述：支持 receipt 的 CLI 会返回中断回执，列出仍会运行的 queued user messages。

> “`interrupt()` sends a stop signal but does not clear the message buffer. Messages already produced by the interrupted task, including its `ResultMessage`, remain in the stream.”

中文转述：中断只发停止信号，不清空 buffer；已产生的消息（包括 ResultMessage）仍在流里。

> “Press `Esc` to stop Claude immediately. The running tool call is canceled and Claude waits for your next instruction.”

中文转述：按 Esc 立即停止 Claude，正在运行的工具调用被取消，Claude 等待下一条指令。

> “Sessions persist the **conversation**, not the filesystem. To snapshot and revert file changes the agent made, use file checkpointing.”

中文转述：session 持久化的是对话，不是文件系统；要回滚文件修改，用独立的 file checkpointing。

**对 Agnes 的直接含义**

- Agnes 的 `Cancellation`（K1）应传播到 provider、工具、审批、摘要；这和 Claude Code 的 AbortController 方向一致。
- Claude Code 的“中断仍产生 ResultMessage、buffer 要 drain”是传输层细节；Agnes 的 `TurnError::Cancelled { usage }` + `TurnAborted` 更适合对账。Agnes 不需要“drain buffer”的概念，但需要保证观察者收到取消事件、history 回滚到快照、usage 保留。
- 工具副作用不回滚是两家一致的语义；Agnes 的 `TurnAborted` 只回滚读模型，不撤销副作用（DESIGN §5.4/§11）。区别是 Agnes 显式写 abort 事件，Claude Code 只给 result/terminal_reason。
- `terminal_reason: aborted_streaming | aborted_tools` 可以作为 Agnes 错误分类的参考：区分“还在流式阶段”与“已经在工具阶段”被中断。Agnes 的 `TurnError::Cancelled` 目前不区分阶段；如果需要更细的审计，可以在 `TurnAborted.reason` 里写字符串，但不要把它变成核心事件字段。

#### C15. 预算与超时：`maxTurns`、`maxBudgetUsd`、usage 报告、逐请求超时/截止时间

**结论**

1. `maxTurns`：最大 agentic turn 数；官方明确“每次工具调用的 turn + 最后的纯文本 turn 都计数”。超限返回 `error_max_turns`，没有 final response。默认无限制。
2. `maxBudgetUsd`：客户端成本估算达到阈值时停止；返回 `error_max_budget_usd`。估算可能**超过**阈值（因为响应到达后才比较），需要留 headroom；只计本次 `query()` call 自己的花费，resume 恢复的总额不计入；`/clear` 重置。子 agent 的花费计入总预算；达到上限后新 subagent 失败并停止后台 subagent。
3. usage 报告：`result.usage` 是主循环、per-turn（streaming input）；`modelUsage` 是整棵树、累计；`total_cost_usd` 是累计估算；resume/fork 恢复 transcript 保存的累计值。所有 result subtype 都带这些字段。
4. **逐请求超时/截止时间**：公开 `Options` 没有通用的 per-request / per-turn deadline 参数。公开可见的超时是：
   - MCP server 的 per-tool `timeout`（毫秒，硬 wall-clock，低于 1000ms 忽略）；
   - hook 的 `timeout`（秒，不同事件有默认值）；
   - `SessionStore.load` 的 `loadTimeoutMs`；
   - `initializeTimeoutMs`；
   - 环境变量级的 stream first-byte / idle timeout（例如 `CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS`，见类型注释/changelog）。
5. 取消用 `AbortController`，不是 deadline；调用方要实现超时，通常是自己计时后 abort。

**证据强度**

- `maxTurns` / `maxBudgetUsd` / usage / 子 agent 预算：`[文档明确]`
- 无通用 per-request deadline、现有超时项：`[公开类型声明]` + `[文档明确]`
- 内部 stream timeout 的细节：`[公开类型声明]`（注释）+ `[官方 CHANGELOG]`

**来源**

- https://code.claude.com/docs/en/agent-sdk/agent-loop （Turns and budget / Budget headroom）
- https://code.claude.com/docs/en/agent-sdk/cost-tracking
- https://code.claude.com/docs/en/agent-sdk/typescript （Options.maxTurns / maxBudgetUsd / abortController）
- `sdk.d.ts`：`Options.maxTurns`、`Options.maxBudgetUsd`、`McpServerConfig.timeout`、`HookMatcher.timeout`、`loadTimeoutMs`、`initializeTimeoutMs`

**关键原文**

> “You can cap the loop with `max_turns` / `maxTurns`. Count each turn with tool calls, plus one for the final text-only response. Without that extra turn, the run ends with a `ResultMessage` of subtype `error_max_turns` and no final response.”

中文转述：`maxTurns` 计数包含每个带工具调用的 turn，再加最后一个纯文本 turn；没有这个额外 turn 就会以 `error_max_turns` 结束且没有最终回答。

> “Claude Code compares spend with the `max_budget_usd` / `maxBudgetUsd` cap after model responses arrive... Spend can therefore pass the cap by up to the cost of that one response, plus anything that subagents still running at that moment spend before they stop.”

中文转述：预算是在模型响应到达后比较的，所以实际花费可能超过上限（最多一个响应 + 仍在运行的 subagent 的花费）。

> “`maxBudgetUsd` ... Counts only the call's own spend; totals restored from a resumed session don't count.”

中文转述：`maxBudgetUsd` 只计本次 call 自己的花费；resume 恢复的总额不计入。

> “`total_cost_usd` and `modelUsage`, or `model_usage` in Python: carry the running total for the whole call so far, plus any spend restored when the call resumed a session.”

中文转述：`total_cost_usd` / `modelUsage` 是整个 call 的累计值，并包含 resume 恢复的既往花费。

**对 Agnes 的直接含义**

- Agnes 的 `TurnBudget { max_total_tokens, max_tool_calls }` 对应 Claude Code 的 token/轮数限制；`max_iterations` 对应 `maxTurns`。Claude Code 的 `maxTurns` 计数语义（工具 turn + 最后文本 turn）可以作为 Agnes `max_iterations` 的行为参考。
- Claude Code 的 `maxBudgetUsd` 是 client-side estimate、会 overshoot、resume 不计入；Agnes 目前不做 USD 预算（§13.10 未决），这是合理的。若将来做，必须明确“按 turn 的估算、允许 overshoot、resume 是否计入”的策略。
- Agnes 的 `RequestContext.deadline` 比 Claude Code 更强：Claude Code 没有公开的 per-request deadline，只有 AbortController + 各类组件超时。Agnes 应保留 `deadline`，并把它贯穿 provider/工具/审批/摘要（DESIGN §11）。
- Claude Code 的 hook timeout / MCP tool timeout / store load timeout 说明“超时是分层组件属性”；Agnes 的 `turn_timeout` / `tool_timeout` / `tool result cap` 是同一思路，但 Agnes 把它们统一到 turn 的生效截止时间，语义更清晰。

---

## 3. 对 Agnes 的含义：映射表

| Claude Code 机制 | Agnes 对应物（DESIGN.md 章节 / J1a-J1b 类型） | 采纳 / 存疑 / 不适用 | 理由 |
| --- | --- | --- | --- |
| JSONL transcript（`~/.claude/projects/...`） | `EventLog` / `StoredEvent` / `Seq`（DESIGN §5.1；J1a §2.1） | **采纳概念，不采纳格式** | Claude Code 明确说行格式是内部格式、随版本变化；Agnes 的 `Event` 是持久化 schema，宿主要能依赖它（backend §3.7）。 |
| SessionStore `append` / `load` 镜像 | `EventLog::append` / `stream_from` / `flush`（J1a §2.1） | **采纳原则** | 追加式、可增量读、宿主实现存储；Claude Code 的“本地先写、镜像 best-effort”不如 Agnes 的 `flush` 边界明确。 |
| resume by session ID | `TurnSession::resume`（J1a §2.4；DESIGN §5.3） | **采纳并加强** | 纯读日志、不调用 provider、不摘要；Agnes 明确“恢复不得产生副作用”。 |
| forkSession（复制到新 session ID） | 无内核对应物；宿主复制 `EventLog` 前缀或新建日志重放 | **不适用 / 延后** | fork 是会话管理功能，不是 J1a/J1b 内核职责；Agnes 用 `Seq` 前缀即可，不需要 UUID remap。 |
| sessionId / projectKey | 宿主按 session key 选择 `EventLog`（backend §3.5） | **采纳** | 内核不在事件里写 session/tenant ID；会话关联由宿主构造/查找日志时完成。 |
| `SDKMessage` 大 union（事实 + 元数据） | `Event`（事实）与 `AgentEvent`（观察者）分离（backend §10.3；DESIGN §14） | **采纳分离，不采纳 union** | Claude Code 把 init/status/task/hook/rate-limit 等和对话消息混在一条流；Agnes 的事实层与观察者契约应分开。 |
| user / assistant / tool_use / tool_result | `Event::{UserMessage, AssistantMessage, ToolResult}`（J1a §3.1） | **采纳** | 直接映射；tool_result 作为 user 消息回到模型，与现有 turn 语义一致。 |
| `tool_use_id` / `ToolResultBlock.is_error` | 投影校验规则 6：tool_use 与 tool_result 配对（J1b §11.2；backend §7） | **采纳并加强** | Claude Code 用 id 配对；Agnes 在校验阶段强制“每个 tool_use 后紧跟 user 消息，tool_result 集合与 id 完全匹配”。 |
| 每条 assistant message 的 `usage` | `kernel.usage@v1` 下游事件 + `TurnResult.usage`（J1a §6.1） | **采纳** | 每次 provider 响应记录用量；turn 汇总是各次响应之和（DESIGN §6）。 |
| `result.usage`（主循环）vs `modelUsage`（整树、含 compaction） | `TurnResult.usage` vs `Projection.usage` + 摘要 usage（J1b；DESIGN §7.2） | **采纳分层，但 Agnes 显式记摘要用量** | Claude Code 的 `usage` 不含 compaction，`modelUsage` 含；Agnes 用 `Projection.usage` 把摘要用量显式带回 turn，便于计费/审计。 |
| result subtype / `terminal_reason` | `TurnError` 变体 + `TurnAborted.reason` + `AgentEvent::Error`（J1a；K1 §8.6） | **采纳分类思想，强化为 typed error** | Claude Code 用字符串 subtype/terminal_reason；Agnes 用 `TurnError` 枚举，`reason` 只做 best-effort 摘要。 |
| 中断/失败 turn（result + terminal_reason） | `TurnAborted { turn_start, reason }` + 快照回滚（J1a §6.2；DESIGN §5.4） | **采纳并加强** | Claude Code 没有公开的读模型回滚契约；Agnes 明确“失败 turn 的读模型回到 turn 起点快照，工具副作用不回滚”。 |
| transcript 行序 + `parentUuid` 链 | `Seq` 单调递增 + `materialized_through` 连续前缀（DESIGN §5.1/5.2；J1a §2.1/§2.2） | **采纳更强线性契约** | Claude Code 没有公开 `Seq`/`EventLog`；Agnes 需要全序、增量读、前缀物化、崩溃对账。UUID DAG 不适合作为内核事实模型。 |
| auto-compact window（约 400K/367K） | `Trigger::BudgetPressure`（J1b；backend §5.2） | **采纳机制，不采纳阈值** | 400K/367K 是模型相关实现；Agnes 用 `context_budget` + `last_input_tokens`，不引入 tokenizer。 |
| `/compact [instructions]` | `Trigger::TurnStart` + 宿主命令 / 策略（J1b） | **采纳** | 压缩时机与指令是宿主策略；内核只提供机制与校验。 |
| compact boundary（trigger/pre/post/duration/preserved） | `Downstream` `kernel.compaction@v1` + `AgentEvent::CompactionStarted/Finished`（J1b；DESIGN §7.3/§14） | **采纳形状，补充关键字段** | 需要额外记录 `policy`/`policy_version`、`model`、`usage`、`superseded: SeqRange[]`、`idempotency_key`；Claude Code boundary 没有这些。 |
| summary 替代旧历史、原始条目保留 | `Projection.entries` + `superseded` + 原始 `Event` 永久保留（DESIGN §7.3；J1b） | **采纳** | 与 Agnes 的“事实不删除、读模型可替换”一致。 |
| resume 使用最后一次 summary，不重新摘要 | `HistoryPolicy::restore` 只读最新 `kernel.compaction@v1`，不调用 `Summarizer`（DESIGN §5.3；J1a） | **采纳并加强** | Claude Code 没有公开“检查点损坏/版本未知”的规则；Agnes 明确 latest-only，不可用则全量重放。 |
| PreCompact / PostCompact hooks | `HistoryPolicy` + `PolicyCapabilities` + 宿主命令；`Projection`/`Summarizer`（J1b） | **部分采纳** | hooks 是宿主策略点；Agnes 不引入 hook 框架。PreCompact 的“可阻止 + stdout 指令”映射为策略返回未压缩投影 / `SummarizeRequest` 指令；PostCompact 映射为下游事件 + 观察者事件。 |
| SessionStart(source=compact) 重新注入上下文 | 宿主在 resume/压缩后重建 system prompt / 注入提醒（DESIGN §3.5；CLI 组合根） | **部分采纳** | 恢复路径不得有副作用；注入应由宿主在 `resume` 之后、`run` 之前完成。 |
| microcompaction / context editing | 未来 `HistoryPolicy`（例如清除旧 tool_result）+ `Downstream`（J1b 之外） | **不适用 / 延后** | 没有官方 Claude Code microcompaction 依据；`clear_tool_uses` 是 API 级 server-side 能力，不是 SDK 会话行为。可作为后续策略示例，不进 J1b。 |
| 响应式 overflow 压缩 | `Trigger::Overflow`（K2；backend §5.2） | **延后** | Claude Code 公开资料以主动压缩为主；响应式主要是终止原因/有限回退。Agnes 已把 Overflow 放到 K2，分期合理。 |
| permission modes / `canUseTool` | `Approver` + 权限模式（K1；DESIGN §8） | **采纳核心，简化规则层** | Agnes 已有 `Tool::requires_approval` + `Approver`；不需要 hooks/deny/ask/allow 四层。审批等待受 deadline/cancellation 约束。 |
| AbortController / `interrupt()` | `Cancellation` + `TurnError::Cancelled` + `TurnAborted`（K1；DESIGN §11） | **采纳并加强** | Claude Code 的中断仍产生 result、buffer 要 drain；Agnes 用取消信号 + 读模型回滚 + usage 保留，语义更清晰。 |
| `maxTurns` | `max_iterations` / `TurnError::TooManyIterations`（K1 §8.5） | **采纳** | 语义一致；Agnes 默认 `None`，服务端显式配置。 |
| `maxBudgetUsd` | `TurnBudget.max_total_tokens`；USD 预算延后（K1 §8.5；backend §13.10） | **部分采纳** | Agnes 先做 token 预算；USD 需要 price table/汇率，Claude Code 也明确是 client-side estimate、会 overshoot。 |
| 通用 per-request deadline | `RequestContext.deadline`（K1；DESIGN §11） | **采纳并超出** | Claude Code 没有公开的 per-request deadline；Agnes 明确 turn 生效截止时间 = request deadline 与 turn timeout 中更早者。 |
| hook/MCP/store 级 timeout | `tool_timeout` / `turn_timeout` / `Summarizer` 受 deadline（K1） | **采纳分层思想** | 超时是组件属性；Agnes 统一到 turn 截止时间，组件上限只能更早。 |
| SessionStore 按 `entry.uuid` 去重 | 宿主在 EventLog / 幂等键层去重（backend §9） | **采纳原则** | 内核不提供会话锁/幂等；宿主用请求幂等键去重，flush 失败后先 resume 对账，不直接重跑。 |

---

## 4. 未解问题与需要人工决策的点

1. **J1a 是否需要 fork 语义？**
   Claude Code 的 fork 是公开能力，但 Agnes 的 J1a 没有 fork。建议内核不引入 fork；如果产品需要，由宿主复制 `EventLog` 前缀或新建日志重放。需要确认：fork 后的 `Seq` 是否重新编号？旧日志是否共享？这会影响 `EntrySource` 的语义。

2. **`kernel.compaction@v1` 的 payload schema。**
   建议至少包含：`policy`、`policy_version`、`trigger`、`pre_tokens`、`post_tokens`、`duration_ms`、`model`、`usage`、`summary`、`summarized_through`、`superseded: SeqRange[]`、`preserved`、`idempotency_key`。需要决定：`summary` 文本是否写入下游事件（DESIGN §14 说摘要文本不放进观察者事件，但日志可以）；`usage` 是否序列化为 provider 无关的 token 计数。

3. **恢复时“最新检查点损坏/策略版本未知”的检测方式。**
   DESIGN §5.3/§7.3 要求全量重放，但“损坏”如何判定？建议：`payload` 反序列化失败、`policy_version` 未知、`superseded` 与日志不一致、`summarized_through` 超出 `latest_seq` 都视为不可用。需要确认这些条件的优先级：是“忽略检查点、全量重放”，还是“返回 `ContextError` 让 turn 失败”。

4. **压缩幂等键的生成与复用。**
   Claude Code 没有公开幂等协议。Agnes 的 `SummarizeRequest.idempotency_key` 应由谁生成？建议由策略基于 `(session, turn/trigger, superseded range, policy_version)` 生成稳定 key，宿主存储实现负责缓存。需要决定：幂等结果复用是否跨进程/跨版本；缓存过期策略。

5. **压缩触发输入的精确性。**
   J1b 用 `last_input_tokens` + `context_budget`，不引入 tokenizer。Claude Code 用模型相关绝对阈值（400K/367K）。需要决定：`context_window` 由宿主传入还是内核维护模型表（backend §13.2）；`BudgetPressure` 是否只在 turn 边界检查，还是工具循环中也检查（J1b 计划是后者）。

6. **摘要指令（custom instructions）是否进入 J1b。**
   Claude Code 的 PreCompact stdout 会成为摘要指令，`/compact focus on ...` 也是指令。Agnes 的 `SummarizeRequest` 目前没有 instructions 字段。需要决定：J1b 是否扩展 `SummarizeRequest` 增加 `instructions: Option<Text>`；如果加，它是策略输入还是宿主输入。

7. **局部压缩是否要支持。**
   Claude Code 的 `preserved_segment` / `preserved_messages` 支持局部压缩。Agnes J1b 的 `Projection` 目前是“前缀替代 + 尾部保留”。需要决定：是否在 J1b 就支持“保留中间段”，还是只做前缀压缩、把局部压缩留到后续。局部压缩会显著增加校验复杂度（`superseded` 不连续、保留段 anchor）。

8. **`TurnAborted` 是否需要区分失败/取消/超时。**
   当前 `TurnAborted.reason: Option<Text>` 是 best-effort。Claude Code 有 `terminal_reason` 区分 `aborted_streaming`/`aborted_tools`/`max_turns`/`budget_exhausted`/`prompt_too_long`。Agnes 的 `TurnError` 已经区分 `Cancelled`/`DeadlineExceeded`/`BudgetExceeded`/`Provider`；需要决定是否在 `TurnAborted` 里增加 typed reason，还是保持 `reason` 文本、由 `TurnError` 承载类型。

9. **观察者事件与下游事件的双写边界。**
   J1b 计划新增 `AgentEvent::CompactionStarted/Finished`，同时写 `kernel.compaction@v1`。需要确认：`CompactionFinished` 是否携带 `usage`/`pre_tokens`/`post_tokens`，还是只携带 `compaction_seq` 让宿主读日志；DESIGN §14 说“摘要文本不放进事件；需要文本的宿主读日志”，这应作为约束。

10. **`ToolResult` 与 provider 的配对是否要覆盖并行工具。**
    Claude Code 支持并行工具调用，tool_result 以 user 消息回到模型。Agnes K3 才做并行工具；J1b 的校验规则 6 应按“assistant 的一个 tool_use 后紧跟一个 user 消息，集合与 id 完全匹配”实现。需要确认：并行工具结果的合并顺序是否影响校验；是否要求结果按 tool_use 顺序回填。

11. **USD 预算是否进入 K1/K2。**
    Claude Code 的 `maxBudgetUsd` 是 client-side estimate、会 overshoot、resume 不计入。Agnes 目前只做 token 预算。需要决定：是否引入 price table、汇率来源与更新频率（backend §13.10）；如果引入，是否允许 overshoot、是否把 resume 的累计值计入。

12. **是否需要在 CLI 暴露 resume/fork。**
    Claude Code 的 CLI 有 `--continue` / `--resume` / `--fork-session`；Agnes 的 CLI 目前没有。需要决定：CLI 的 resume 是否走 `TurnSession::resume` + 宿主 EventLog；fork 是否只作为宿主 API，不暴露给 CLI。这属于 CLI 组合根，不是内核。

---

## 5. 来源清单

### 官方文档（最终地址：`code.claude.com`）

1. https://code.claude.com/docs/en/agent-sdk/sessions — continue/resume/fork 语义、session ID、恢复内容、跨主机 resume、SessionStore 指引。
2. https://code.claude.com/docs/en/agent-sdk/session-storage — `SessionStore` 接口、append/load 调用时机、dual-write、fork 不是字节复制、getSessionMessages 返回压缩后链、subagent transcripts、retention。
3. https://code.claude.com/docs/en/agent-sdk/agent-loop — turn/message 生命周期、五类消息、工具执行、自动压缩、result subtype、budget headroom、session 连续性。
4. https://code.claude.com/docs/en/agent-sdk/cost-tracking — query/step/session 三层、usage vs modelUsage、resume 恢复累计值、maxBudgetUsd 范围、client-side estimate。
5. https://code.claude.com/docs/en/agent-sdk/permissions — 六步权限评估、permission modes、allow/deny rules、headless 行为。
6. https://code.claude.com/docs/en/agent-sdk/user-input — `canUseTool` 签名、allow/deny 响应、callback 可无限 pending、AskUserQuestion。
7. https://code.claude.com/docs/en/agent-sdk/typescript — `Options`（resume/forkSession/sessionId/maxTurns/maxBudgetUsd/abortController）、`interrupt()`、`getSessionMessages`、`SDKMessage`/`SDKResultMessage`/`SDKCompactBoundaryMessage` 引用。
8. https://code.claude.com/docs/en/agent-sdk/python — `ClaudeAgentOptions`、`Message` union、`ResultMessage`/`ModelUsage`、interrupt 示例与 buffer 行为。
9. https://code.claude.com/docs/en/agent-sdk/hooks — hook 事件表、PreCompact/PostCompact/SessionStart 可用性、hook timeout、Python/TS 差异。
10. https://code.claude.com/docs/en/sessions — transcript 位置、JSONL 行含义与内部性、resume 恢复内容、不恢复的 flags、fork/branch、retention。
11. https://code.claude.com/docs/en/context-window — 上下文构成、What survives compaction、auto-compact 触发、thrashing、局部摘要。
12. https://code.claude.com/docs/en/model-config — auto-compact window、默认阈值、400K/367K、`/autocompact`、`autoCompactWindow`、gateway 窗口修正。
13. https://code.claude.com/docs/en/hooks — PreCompact/PostCompact/SessionStart event 表、exit code 2 行为、stdout 语义、matcher。
14. https://code.claude.com/docs/en/hooks-guide#re-inject-context-after-compaction — SessionStart(source=compact) 重新注入上下文示例。
15. https://code.claude.com/docs/en/how-claude-code-works — agentic loop、JSONL 保存、resume/fork 概念、Esc 中断、context 管理。
16. https://code.claude.com/docs/en/prompt-caching#compacting-the-conversation — 压缩是单独的摘要请求、重复 system prompt/tools/history、压缩后 cache 重建。
17. https://code.claude.com/docs/en/agent-sdk/troubleshooting#operation-aborted — AbortController 的 AbortError 语义。
18. https://platform.claude.com/docs/en/build-with-claude/context-editing — server-side `clear_tool_uses_20250919` / `clear_thinking_20251015` / `compact_20260112`、client-side SDK compaction（deprecated）。

### 官方 SDK 类型/源码

19. `@anthropic-ai/claude-agent-sdk` `sdk.d.ts`：https://unpkg.com/@anthropic-ai/claude-agent-sdk/sdk.d.ts
    - `Options`（resume/forkSession/sessionId/resumeSessionAt/resumeDropsTurn/maxTurns/maxBudgetUsd/abortController/persistSession/sessionStore）
    - `SDKMessage` union、`SDKAssistantMessage`、`SDKUserMessage`、`SDKResultSuccess`/`SDKResultError`、`SDKSystemMessage`、`SDKCompactBoundaryMessage`
    - `TerminalReason`、`SDKControlInterruptResponse`、`interrupt()`
    - `getSessionMessages()`、`SessionMessage`、`forkSession()`、`SessionStore`
    - `PreCompactHookInput`、`PostCompactHookInput`、`SessionStartHookInput`
20. `anthropics/claude-agent-sdk-python` `src/claude_agent_sdk/types.py`：https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/types.py
    - `ClaudeAgentOptions`、`UserMessage`/`AssistantMessage`/`SystemMessage`/`ResultMessage`/`StreamEvent`
    - `ContentBlock`（`TextBlock`/`ThinkingBlock`/`ToolUseBlock`/`ToolResultBlock` 等）
    - `ModelUsage`、`SessionStore` 协议与注释
21. `anthropics/claude-agent-sdk-python` repository：https://github.com/anthropics/claude-agent-sdk-python
    - SessionStore 示例与 conformance suite（文档引用）。

### 官方 CHANGELOG

22. `anthropics/claude-code` `CHANGELOG.md`：https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md
    - 2.1.340：resume 会话在响应中途被杀后丢消息的修复。
    - 2.1.328：mid-response API timeout 从 partial response 继续；interrupt 在 MCP resource list 等待时的修复。
    - 2.1.341：`/compact`、auto-compact、`/rewind` 直接写 summary，不再先写 draft。
    - 2.1.334：Agent SDK PreCompact callback 阻止压缩时丢失 reason 的修复。
    - 2.1.333：auto-compact 在多数当前 1M 模型上改为 near 400K。
    - 2.1.329：compaction / fork / subagent 默认留在 session 的模型上。
    - 2.1.332：摘要超过输出上限时的“更短摘要”重试；重复 auto-compaction 失败后的 `prompt too long` 修复。
    - 2.1.336：automatic compaction 放弃时的提示；压缩前消息在 fullscreen 恢复时消失的修复。

### 证据使用说明

- 本文的“Claude Code 内部如何做”只写到公开类型/文档能支撑的粒度；没有把 changelog 的 bug fix 当作契约，只当作“这是实现边界”的线索。
- 所有 URL 在调研时均可访问（HTTP 200，跟随重定向后）。文档内容可能随版本变化；本文以 2026-12-11 的快照为准。
- 未引用博客、二手总结、论坛帖子；未使用社区逆向结论。
