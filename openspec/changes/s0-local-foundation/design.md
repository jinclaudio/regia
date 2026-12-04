# Design

## Context

仓库为空白项目，只有 PRODUCT.md（v0.6）。本机环境：Linux、Rust 1.96、Claude Code 2.1.335、codex-cli 0.169.0、hc 0.1.23。动机见 proposal.md。S0 只做本机；但协议、存储与 daemon 形态必须直接可用于 S1（远端 daemon 经 SSH stdio 连接、由 hc 托管）。

## Goals / Non-Goals

**Goals:**
- Core（协议、存储、Provider、daemon）完全不依赖 GPUI，可用 CLI 与集成测试单独驱动。
- 同一协议同时服务 Unix socket 与 stdio，S1 无需改协议。
- 两个真实 Provider 跑通统一契约，并用录制的事件做离线回放测试。
- 验证 GPUI 在 Linux 上的中文输入法与 gpui-kit 兼容性。

**Non-Goals:**
- Workspace / Project / Client 模型（S1）；S0 中 Thread 直接绑定一个本地目录。
- 编排、MCP 注入、Task（S2）；worktree 与 Diff（S3）；终端（S1）。
- Windows / macOS。

## Decisions

### D1 Cargo workspace 分层
```
crates/
  regia-protocol   # 协议类型：请求/响应/通知、统一事件、错误码；serde，无 IO
  regia-storage    # SQLite 事件存储、迁移、seq 分配
  regia-providers  # Provider trait、契约测试、claude_code、codex、fake
  regia-core       # 会话管理、回合状态机、事件总线、权限请求路由
  regia-daemon     # bin regiad：socket/stdio 服务、单实例、信号处理
  regia-client     # 异步客户端：连接、hello、订阅游标、重连
  regia-cli        # bin regia：调试 CLI（基于 regia-client）
  regia-desktop    # bin regia-desktop：GPUI 客户端（基于 regia-client）
```
依赖方向单向：desktop/cli → client → protocol；daemon → core → providers/storage → protocol。理由：Core 不依赖 GPUI（PRD 原则）；CLI 是测试与诊断的主要入口。替代方案"单 crate + feature"被否决，因为编译时间与边界都更差。

### D2 协议：JSON-RPC 2.0 按行分隔
与 hc、Codex App Server、MCP 一致，调试时可直接用 `socat` 或管道。方法命名 `noun.verb`（`thread.create`、`thread.send`、`turn.cancel`、`permission.respond`、`events.subscribe`、`events.page`）。错误 `data` 字段固定为 `{ "kind": "<snake_case>", "params": {...} }`。协议版本 `major.minor`，主版本不同即拒绝。
替代：gRPC / Cap'n Proto——跨 SSH stdio 与调试成本更高，否决。

S0 将超大事件限制并截断后持久化。事件分块传输及按引用读取完整内容延后至 S3 设计。

### D3 存储
rusqlite（bundled）+ WAL，单写线程（专用 OS 线程 + 通道），读用连接池。表：`threads`、`native_sessions`、`turns`、`events(host_seq PK, thread_id, thread_seq, kind, payload_json, native_ref)`、`native_events`、`commands(command_id PK, result_json)`、`permission_requests`、`meta`。seq 在写事务内分配；事件先提交再广播（tokio broadcast + 每客户端有界队列）。迁移用内嵌 SQL 文件 + `meta.schema_version`。

### D4 Provider 契约
`trait ProviderAdapter { capabilities(); start_session(); resume_session(); }`，会话对象提供 `send(turn_input)`、`cancel()`、`respond_permission()`、事件 `Stream`。附带 `fake` Adapter（脚本化）供 core 与 UI 测试。契约测试套件以宏/泛型函数复用于每个 Adapter；真实 CLI 测试标记 `#[ignore]`，通过 `cargo test -- --ignored` 或 `REGIA_LIVE=1` 运行；同时把真实输出录制为 fixtures 做离线解析测试。

### D5 Claude Code 接入
`claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages`，长驻进程多回合；权限请求通过 `--permission-prompt-tool` 指向 daemon 提供的 stdio MCP 工具（或 SDK 控制协议的 can_use_tool 请求，二选一，以 S0 第一周实测为准），权限模式默认沿用用户配置，不由我们覆盖。恢复用 `--resume <session_id>`。取消：优先控制协议的 interrupt；不支持时结束进程并在下回合 resume。

**实测结论（Claude Code 2.1.335，2026-12-03）**：选定 SDK 控制协议的 `can_use_tool`，启动参数加 `--permission-prompt-tool stdio` 即可（不需要 `--await-initialize`，也不需要自建 MCP server）。实测依据：
- 加 `--permission-prompt-tool stdio` 后，需要审批的工具调用在 stdout 上产生 `{"type":"control_request","request":{"subtype":"can_use_tool","tool_name":…,"input":{…},"permission_suggestions":[…]}}`，回应写回 stdin 的 `{"type":"control_response","response":{"subtype":"success","request_id":…,"response":{"behavior":"allow","updatedInput":…}}}`；`behavior:"deny"` 加 `message` 即拒绝。
- `Allow` 与 `AllowForSession` 语义不同，不得静默合并：`AllowForSession` 只有在请求自带**逐项校验通过且 `destination: "session"`** 的 `permission_suggestions` 时才把建议原样作为 `updatedPermissions` 回传。校验包括 `type` 枚举（`addRules`/`replaceRules`/`removeRules`/`setMode`/`addDirectories`/`removeDirectories`）、`mode` 枚举（`default`/`acceptEdits`/`plan`/`bypassPermissions`/`auto`/`dontAsk`）、`addRules` 的 `behavior` 与 `rules` 结构（每条规则的非空 `toolName`、字符串 `ruleContent`）以及 `destination`。任何一项不合法（无建议、任一项 `destination` 非 `session`、未知 mode、空/畸形 rules）时，`respond_permission(AllowForSession)` 返回 `Unsupported`（参数说明原因），审批保持待决，仍可用 `Allow`/`Deny` 回应；绝不透传畸形建议，也不降级成单次 `Allow`。
- 审批建议的形状是**封闭**的（2.1.335 协议定义）：`type` 只有 `addRules`/`replaceRules`/`removeRules`/`setMode`/`addDirectories`/`removeDirectories`；`destination` 只有 `userSettings`/`projectSettings`/`localSettings`/`session`/`cliArg`；`behavior` 只有 `allow`/`deny`/`ask`；`mode` 只有 `acceptEdits`/`auto`/`bypassPermissions`/`default`/`dontAsk`/`plan`。解析按 `deny_unknown_fields` 严格进行，**任一项越出该集合就让整个建议集变成 `Unsupported`**，不做部分相信。
- `--permission-prompt-tool` 是 MCP 工具名时要求外部 MCP server；`stdio` 是内建值，直接走 SDK 控制通道，省掉 daemon 侧 MCP 注入，故不再实现 `--permission-prompt-tool <mcp tool>` 方案。
- 审批可被 CLI **撤回**：中断一个正等待 `can_use_tool` 的回合时，CLI 会先发 `{"type":"control_cancel_request","request_id":<同一 id>}`，再发 `result`。撤回后该审批立即失效——即便在 `control_cancel_request` 与 `result` 之间提交 `Allow`，也不得返回 `Ok`，更不得写回批准（实测 CLI 已放弃该调用，文件不会出现）。协议现有 `PermissionDecision` 没有「撤回/过期」枚举，且不改 `regia-protocol`，因此**用 `PermissionResolved{Deny}` 表示撤回**：它是唯一不冒充用户批准的现有表示（不得用 `Allow`，也不得静默丢弃而不发事件）。随后对该 `request_id` 的 `respond_permission` 返回结构化错误 `AlreadyDecided`（审批已不在待决集中），不返回 `Ok`。
- 不传 `--permission-mode`：`system/init` 报告 `permissionMode: "default"`，用户自己的 `~/.claude/settings.json`（含 `permissions` 与 `PermissionRequest` hooks）继续生效。用户配置中的 `PermissionRequest` hook 会先裁决；它不裁决的 `ask` 才会变成 `can_use_tool`。
- 取消：stdin 写 `{"type":"control_request","request_id":…,"request":{"subtype":"interrupt"}}`，CLI 先回 `control_response`，随后以 `result/error_during_execution` 结束该回合，进程继续可用（实测同一进程后续回合正常）。回执本身只是「已收到」，不是终态；**终态一律由该回合实际到达的 `result` 决定**，中断请求绝不覆盖它：
  - 回执按 `request_id` 精确匹配；把 interrupt 原样回抄的**回显帧不是回执**，外来 `request_id` 一律不改变任何状态。
  - 回执已确认且 result **正向证明**中断（`is_error: true` + `subtype: error_during_execution` + `terminal_reason` 为 `aborted_streaming` 或 `aborted_tools`）→ `TurnEnd{Cancelled}`，`cancel` 返回 `Ok`。真机在中断收尾时正是这两个值（`interrupt.jsonl`）；**缺 `terminal_reason` 或取到其它值（`max_turns`/`api_error`/`blocking_limit` …）一律不算**——宁可报 `Failed`，也不能把普通失败伪装成用户取消。
  - 回执前到达自然 `result/success` 或普通错误（含 `error_max_turns`）→ 保留原终态 `Completed`/`Failed`，`cancel` 返回 `TurnNotRunning`（不返回 `Ok`）；此后迟到的回执只释放槽位、不改终态。
  - 收到 `error` 回执的 interrupt 允许**重发一次**；成功回执后不再重发（`begin_cancel` 幂等）。
  - 确认前进程退出按崩溃处理（`Error(agent_crashed)` + `TurnEnd{Failed}`），不伪装成取消；`cancel` 最多等 20 s。
- 槽位状态机（唯一出口）：`Idle | Running{turn,interrupt} | Unwinding{turn,outcome,interrupt}`。**只有「该回合 result 已提交」且「interrupt 回执已到（成功或明确错误）」同时成立才回到 `Idle`**；缺任一条就停在 `Unwinding`，下一回合 `send` 得到 `TurnInProgress{active}`。`Unwinding` 期间到达的迟到帧归属 `last_finished`，永不落到下一回合，也不产生第二个 `TurnEnd`（一个回合恰好一个 `TurnEnd` 是硬不变量）。

  | 当前状态 | 输入 | 新状态 | 附带动作 |
  |---|---|---|---|
  | `Idle` | `begin_turn(B)` | `Running(B, None)` | 登记回合 |
  | `Idle` 或 `Unwinding(A)` | `begin_turn(B)` | 不变 | `TurnInProgress{active}` |
  | `Running(A, None)` | `begin_cancel(A)` | `Running(A, Some(irq))` | 写 interrupt 帧 |
  | `Running(A, Some(irq))` | `begin_cancel(A)` 重复 | 不变 | 幂等（不重复写）；仅在 `error` 回执后允许重发一次 |
  | `Running(A, _)` | `result(A)` | `Idle` | 唯一的 `TurnEnd{原终态}`；回执 success + 结果正向证明中断 ⇒ `Cancelled` |
  | `Running(A, Some(irq))` | `result(A)` 无回执 | `Unwinding(A, outcome)` | `TurnEnd{原终态}`（绝不会是 `Cancelled`） |
  | `Unwinding(A)` | `control_response(irq)` 成功或错误 | `Idle` | 只释放槽位，不改终态 |
  | `Unwinding(A)` | 回执超时 | `Idle` | 会话级 `Error{interrupt_unacknowledged}` + 关闭进程 |
  | `Unwinding(A)` | 进程退出 | `Idle` | 会话级 `Error{agent_crashed}`，**不补发 `TurnEnd`** |
  | `Idle` / `Unwinding` | 迟到的 `result` | 不变 | 只作 `NativeEvent` 归属 A，不产生 `TurnEnd` |
  | `Idle`（A 已结束） | 迟到输出 | 不变 | 归属 A（`last_finished`），绝不归 B |
  | `任意` | 外来 `request_id` 的回执 / interrupt 回显 | 不变 | 忽略 |
  | `Running(A)` / `Unwinding(A)` | `control_cancel_request(request_id)` | 不变 | 该待决审批立即失效并 `PermissionResolved{Deny}`；此后 `respond` 返回结构化错误，绝不发 `Allow`、不写回批准 |
  | `任意` | 未知 `request_id` 的 `control_cancel_request` | 不变 | 忽略（不产生任何事件） |
  | `Running(A)` | 进程退出 | `Idle` | `Error(agent_crashed)` + 唯一 `TurnEnd{Failed}`，`cancel` 返回 `Crashed` |
- 回执超时：`awaiting_receipt()` 为真时驱动启动 10 s 截止（watch 通道 + `sleep_until`，不轮询）；超时发**会话级** `Error{interrupt_unacknowledged}`（`turn_id: None`）+ 该回合唯一 `TurnEnd{Failed}` 并回收进程。不猜「取消成功」。
- 进程退出的两种含义必须分开：回合仍在 `Running` 时退出 ⇒ `Error(agent_crashed)` + 该回合唯一 `TurnEnd{Failed}`；已在 `Unwinding`（`result` 已提交、`TurnEnd` 已发）时退出 ⇒ **不再补发 `TurnEnd`**，只发会话级 `Error{agent_crashed}`。「一个回合恰好一个 `TurnEnd`」是硬不变量，由表驱动测试覆盖每个 (状态, 输入) 组合。
- 骨架帧的严格消费（结构性地杜绝「半懂」状态）：只有**全部信息都已被其他统一事件完整承载**的帧才允许被消费，目前仅 `content_block_start`/`content_block_stop`/`message_stop`。消费前必须把**整个帧**（含外层 `stream_event` 包装的 `type`/`event`/`session_id`/`parent_tool_use_id`/`uuid`/`api_message_id`/`thinking_display`）严格反序列化进 `deny_unknown_fields` 的封闭结构体，嵌套字段也一律封闭（用具名结构体或空对象占位，不用 `serde_json::Value` 兜底）；任何未知字段或畸形都让整帧降级为 `Unmapped`（原始 JSON 原样保留），绝不半解析后丢信息。
- `message_start` 与 `message_delta` **永不**被消费：`message_start` 带逐消息 `ttft_ms` 与初始 usage，`message_delta` 带逐消息 usage 与 `stop_details`，这些都由 `NativeEvent` 原样保留（真实录制 `permission_allow.jsonl` 中 `ttft_ms` 966/804 均出现在 `NativeEvent` 里）。丢弃它们就是丢失原生数据。
- `assistant` / `user` 快照同样遵守「零产出即整帧保留」：快照只有**至少产出一个统一事件**时才允许被消费（原始帧作为该事件的 `native` 来源）。产出零个统一事件的快照（`content` 只有 `thinking` 块，或文本已由增量表达过的重复快照）整帧作为 `NativeEvent` 保留——它们仍携带统一事件没有表达的信息（真实录制 `permission_allow.jsonl:14` 的 `thinking_duration_ms` / `signature` / 逐消息 `usage` / `aborted`）。整帧丢弃就是静默丢数据。
- 统一收尾：任何 stdin 写失败都由泵任务**自行**触发收尾（`Error` + 当前回合唯一 `TurnEnd{Failed}` + 进程回收 + EOF），不依赖写回执是否还有人接收；调用方丢弃 future（例如审批答复入队后 drop）不会让回合挂住。stdout EOF/读错误走同一路径。
- 迟到的原生帧按**原生标识**归属，而不是「当前回合」：适配器不传 `--include-hook-events`，但用户 `PermissionRequest`/`Stop` 等 hook 仍可能让 `system/hook_started|hook_response` 出现在流里（将来也可能启用该开关）。因此按 `hook_id`、`api_message_id`/`message.id`、`tool_use.id` 登记「首次出现于哪个回合」，后续同 ID 的帧沿用首次归属；即便它晚于该回合 `result` 到达、甚至下一回合已开始，也归首次回合。**hook 帧只凭已登记 ID 归属**：只有 `hook_started` 能在进行中的回合首次登记（它宣告钩子此刻开始）；`hook_response` 及其它 hook 帧必须命中已登记的 `hook_id`，未登记说明对应的开始帧从未被看到，归属不明 → **会话级** `NativeEvent`（`turn_id: None`），绝不回落到当前活动回合（否则 A 的迟到 hook 输出会被算成 B 的输出）。
- 文件变更：只从**已确认成功**的原生工具结果（`user` 帧的 `tool_use_result`，`type` 为 `create`/`update`/`delete` 且带 `filePath`）生成 `FileChange{Add,Modify,Delete}`，且该结果的 `tool_use_id` 必须命中**本回合 `assistant` 快照观察到过、单独登记的 `tool_use`** 才生成；只送结果帧、没有对应调用时不生成。门禁只认 `assistant` 快照的登记：`can_use_tool` 审批帧里的 `tool_use_id` 只用于帧归属，不是「已观察到的调用」（审批可能先于快照、或来自别的来源）。来源原生帧随事件保留；失败、被拒绝（`is_error` 或字符串错误信息）不生成。
- 恢复：`--resume <session id>` 沿用上下文（实测「记住 4711」在 resume 后仍能答出）；原生 id 出现在每个回合的 `system/init.session_id`。

### D6 Codex 接入
`codex app-server`（stdio JSON-RPC）。类型**手写**（只覆盖用到的消息），不引入代码生成：schema 快照由 `codex app-server generate-json-schema` 产出、固定到 0.169.0 并提交在 `crates/regia-providers/schemas/codex-0.169.0/`，离线测试断言「我们解析/发送的每种消息都满足快照的必填键、真实录制样本都能被我们的类型解析、录制里出现的方法都在快照里」；live（`REGIA_LIVE=1`）才重新生成快照并逐文件比对（相对路径集合 + 内容），因此 CI 不需要 codex 也能发现 schema 漂移之外的契约破坏。审批请求（CommandExecutionRequestApproval、FileChangeRequestApproval、PermissionsRequestApproval）映射为 PermissionRequest。

**默认与显式覆盖（实测）**：`thread/start` 的 `cwd`/`model` 之外，`approvalPolicy` 与 `sandbox` 我们**默认不发送**，沿用用户 Codex 自身配置；只有 Adapter 被显式配置过（`CodexConfig.approval_policy` / `.sandbox`，含 live 审批用例）才写入。脚本捕获的默认 `thread/start` 确实不带这两个键，因此 D6 不再声称一定会显式发送。

**`turn/start` 错误分类（2026-12-04）**：0.169.0 的 `JSONRPCErrorError` schema 仅规定整数 `code`、字符串 `message` 和可选 `data`，没有业务错误枚举。实测无效 thread id 返回 `-32600`，空输入返回 `-32603`，因此不能单凭通用错误码判断新回合未启动。仅在未取得原生回合 ID 且错误消息精确为 `turn already in progress` 时，按明确拒绝处理，释放本地槽位并向 Core 返回 `turn_in_progress`，不提交终态。测试中该消息使用的 `-32000` 为脚本模拟值；其他错误仍按可能已接受处理。

**真实重复 `turn/start` 行为（2026-12-04）**：Codex 0.169.0 在活跃回合中收到第二个 `turn/start` 时，实测返回同一个原生回合 ID，而非保证返回 RPC 错误。第二条用户消息可能被并入原回合，起到隐式 steer 的作用；实测原生事件将第二条消息归入同一回合，最终回答也包含了第二条消息的独有标记。Regia 遇到已见过的原生回合 ID 时返回 `turn_in_progress` 并避免创建第二个 Regia 回合，但这不能撤销已被 Codex 并入的输入。精确错误消息路径作为兼容处理保留。

**回合与取消状态机（唯一提交者 = Pump）**：所有入站信息（RPC 响应、通知、服务端请求、写回执、写超时、stdout EOF、进程退出）只经**一条有序队列**进入 Pump；EOF 只能作为该队列的最后一条被处理，因此它之前的响应与通知一定先被消费。回合状态只有 `None`（无回合）/ `Running` / `Unwinding` 三种，取消是**按回合唯一的**中断事务（`CancelTx{waiters, rpc}`），首个 cancel 建立事务并写一次 `turn/interrupt`，并发/重试 cancel 只追加等待者：

| 状态 | 输入 | 新状态 | 动作 / 调用方结果 |
|---|---|---|---|
| `None` | `cancel(target)` | `None` | `TurnNotRunning{target}`（`target` 缺省则 `NoActiveTurn`） |
| `Running(A)` | `turn/start(A)` 回包（首个取消已待发） | `Running(A)` | 立即写 `turn/interrupt`（原生 id 此刻已知） |
| `Running(A)` | `cancel(A)` | `Unwinding(A)` | 建立事务；原生 id 已知则立刻写 interrupt，否则等 `turn/start` 回包 |
| `Unwinding(A)` | 再次 `cancel(A)`（含重试/并发） | `Unwinding(A)` | 只追加等待者，**绝不**写第二个 interrupt |
| `Unwinding(A)` | `turn/start` 回包拿到原生 id | `Unwinding(A)` | 补发这一次 interrupt；此前排队的 steer 返回 `TurnNotRunning` |
| `Unwinding(A)` | `turn/interrupt` 回 `Accepted` | `Unwinding(A)` | 只记 `rpc = Accepted`，不提交终态 |
| `Unwinding(A)` | `turn/interrupt` 回 `no active turn` | `Unwinding(A)` | 记 `NotRunning`：不是错误，等终态裁决 |
| `Unwinding(A)` | `turn/interrupt` 回其它错误 | `Running(A)` | 事务失败：**所有**等待者收到同一错误，回合可重试取消 |
| `Unwinding(A)` | `turn/completed(A)` `interrupted` | `None` | 恰好一个 `TurnEnd{Cancelled}`；等待者 `Ok(())`（需 `Accepted` 或 `NotRunning`） |
| `Unwinding(A)` | 确认前 EOF / 崩溃 | `None` | `Error` + 恰好一个 `TurnEnd{Failed}`；等待者收到 `Crashed`/`Unavailable`，绝不伪装成 `Cancelled` |
| `Unwinding(A)` | 确认超时 | `None` | `Error{interrupt_unacknowledged}` + `TurnEnd{Failed}` |
| `Running(A)` | `turn/completed(A)` 自然完成 | `None` | 恰好一个 `TurnEnd{原终态}`；若存在等待者，统一 `TurnNotRunning` |
| `None` | `turn/completed(旧回合)` | `None` | 丢弃（不产生第二个 `TurnEnd`） |
| `任意` | 审批写回执 | 不变 | 只有写入成功才提交 `PermissionResolved` 并回 `Ok`；写失败不发决议、进入统一失败收尾 |

只收到 `interrupted` 通知但 RPC 未确认就断线的场景不产生 `Cancelled`：终态与「取消是否被服务端确认」由同一个事务裁决，不接受两条独立路径各自提交。

**撤回语义（审批会过期，且不得被批准）**：0.169.0 在中断一个正等审批的回合时，先发 `serverRequest/resolved` 撤回该线程的未决请求，再发中断回执与终态。撤回后该审批**立即失效**：此后 `respond_permission` 一律返回结构化错误 `AlreadyDecided`，**不写任何帧**（服务端已放弃该请求，写回批准就是一个没有结果的幽灵事件）。协议没有「撤回/过期」枚举，且不改 `regia-protocol`，因此与 Claude 适配器一致用 `PermissionResolved{Deny}` 表示撤回（见 D5）。两条路径都要生效：`serverRequest/resolved` 按**原生** `requestId` 精确失效；`turn/interrupt` 回执被接受（`Accepted` 或 `no active turn`）后，该回合所有未提交的审批一并失效——不能依赖撤回帧一定到达。

**取消回执与终态共同提交**：`turn/completed` 的 `interrupted` 只是终态的一半证据；`Cancelled` 还必须拿到成功的中断回执（`Accepted`/`NotRunning`）。两者顺序不定：终态先到时记录为「待提交终态」（只记第一条，重复的 `turn/completed` 不能改写），回执到达后立即提交；回执先到则继续等终态。回执之前 EOF/崩溃一律 `Error` + `TurnEnd{Failed}`，等待者收到 `Crashed`/`Unavailable`，绝不把「没拿到回执」当成取消成功。自然完成（`completed`/`failed`）不等回执：它不是取消确认，直接提交原终态。

**Ignore 审计（不丢信息）**：`MappedFrame::Ignore` 只有在**另一个已发出的统一事件完整承载了该帧的信息**时才允许使用；否则必须保留为带回合归属的 `NativeEvent`。逐条结论：
- `item/started` / `item/completed` 的 `userMessage`、`hookPrompt`、`agentMessage`、`reasoning`、`plan` 条目 → **保留原帧**。正文虽然通常已由增量送达，但那是「两者都有」而非「一定到过」：进程若在增量之前死掉，这条条目是唯一完整的正文。
- `item/commandExecution/outputDelta`、`item/fileChange/outputDelta` → **保留原帧**。逐块输出只有累积后的 `aggregatedOutput` 才进统一事件，而进程可以在那之前退出。
- `thread/started` → **保留原帧**。线程元数据（`status`、`rootTurnId` 等）没有统一事件承载。
- `item/reasoning/summaryTextDelta` → **保留原帧**（摘要不产出统一文本事件）。
- 最终 `Ignore` 清单只剩**非映射输入**：RPC 响应（由 Pump 按 `id` 关联）、`Closed`、`Broken`。所有通知与请求都产出统一事件或 `NativeEvent`，`mapping` 里不再有任何「内容被丢弃」的分支；`schema_check` 用 `PRESERVED_AS_NATIVE` 表把这一结论钉在测试里（每条被保留的帧都**必须**真的产出 `NativeEvent`）。

**契约自检（不假通过）**：审批契约按**获批请求的原生工具 id** 匹配 `Completed`——Codex 的审批输入带 `item_id`（与 `item/started` 的条目 id 相同，已由录制确认），因此「另一条无关调用在决议之后完成并带上标记」不再算获批执行（Claude 的审批输入没有调用 id，退回原有规则）。steering 契约用**每次现生成的一次性口令**（`regia-steer-<turn id>`）随 `turn/steer` 一起发送，并要求它在回包之后的输出里出现：固定标记可以被任何猜中的假 Agent 冒充，口令不能。

**原生响应的保真**：`NativeSessionAssigned` 的 `native` 是**服务端原始响应信封**（`thread/start` 与 `thread/resume` 相同）：`request_routed` 同时返回解析结果与完整响应帧，事件来源用后者，绝不重建只含 `thread.id` 的对象。被拒绝的服务端请求（如带当前 `turnId` 的 `mcpServer/elicitation/request`）在回 JSON-RPC 错误的同时，`NativeEvent.turn_id` 沿用 Pump 已确定的回合归属（按帧自带的 `turnId` 映射到本地回合），不退化成会话级事件。

**审批决策白名单**：决策只发服务端 `availableDecisions` 里**实际提供过**的值。`Allow → accept`、`AllowForSession → acceptForSession`、`Deny → cancel`（没有 `cancel` 时退到 `decline`，两者都没有则返回结构化错误）。缺失 `availableDecisions` 时按 schema 的完整字符串集合处理。不受支持的决策返回 `Unsupported`，请求保持待决可重选；绝不发送服务端没提供过的值。

**严格映射（不半解析）**：每种参与映射的通知/请求都用 `deny_unknown_fields` + 封闭 enum 的结构体描述；未知字段、未知枚举值、缺必填字段一律让整帧原样降级为 `NativeEvent`（保留回合归属），绝不产出「半懂」的统一事件。`FileChange` 只来自解析通过的 `item/completed` 且 `status == completed`，`item/started` 永不产生 `FileChange`；被拒绝/失败的改动只产生失败的工具更新。统一事件的 `native` 就是收到的完整 JSON-RPC 信封（逐值相等），不再包一层 Adapter 元数据；所有被过滤（旧 `turnId`、无法归属）的服务端请求一律回 JSON-RPC 错误，绝不静默丢弃。

**实测结论（codex-cli 0.169.0，2026-12-03）**：
- 握手：`initialize`（`clientInfo` + 可选 `capabilities.optOutNotificationMethods`）后发 `initialized` 通知，无需 `experimentalApi`。可以按方法名精确压掉运维噪声（MCP 启动状态、hook 进度、账号/配额、警告等），其余未知帧仍作为 `NativeEvent` 保留。
- 线程与回合：`thread/start` 的参数全部可选，我们只显式给 `cwd`（以及配置过时的 `approvalPolicy`/`sandbox`/`model`）；`turn/start` 返回 `turn.id`，随后是 `turn/started` 通知。事件走 `item/*` 通知：`item/agentMessage/delta`（文本）、`item/reasoning/{textDelta,summaryTextDelta}`、`item/started|completed`（`commandExecution`/`fileChange`/`mcpToolCall`/`webSearch`）、`thread/tokenUsage/updated`、`error`、`turn/completed`。`item` 内除快照声明的字段外还会带 `startedAtMs`/`completedAtMs`（快照的 `ThreadItem` 分支未列出，但 `additionalProperties` 默认为真）；不容纳它们会让整条工具条目降级。
- 审批：`item/commandExecution/requestApproval`、`item/fileChange/requestApproval`、`item/permissions/requestApproval` 是**服务端发起的 JSON-RPC 请求**（有 `id`），回应写回 `{"decision":"accept|acceptForSession|decline|cancel"}`（权限提升则是原样回传 `permissions` + `scope: turn|session`），`Allow` 与 `AllowForSession` 不降级。请求还带 `availableDecisions`（schema 未声明、线上实际存在），它才是决策白名单：只发其中出现过的值。权限提升请求在实测中不出现（`approvals_reviewer=user` 下网络访问只发 `item/commandExecution/requestApproval`），其形状按快照建模并由离线合成样本覆盖。审批只在需要时出现：`workspace-write` 会直接放行工作目录内的写操作，实测需 `untrusted`+`read-only` 才能稳定触发单次命令审批。回合终止时未决审批随之失效。
- 取消：`turn/interrupt`，被接受的回合以 `turn/completed` + `status: "interrupted"` 收尾（映射为 `Cancelled`）；回合已结束时服务端回 `-32600 no active turn to interrupt`，视为已完成。
- steering：`turn/steer` 带 `expectedTurnId` 前置条件，实测可在回合中交付新输入并进入后续输出（`evaluate` 时需拼接增量，服务端会任意切词，如 `ste`/`er`/`-marker`）。
- 恢复：`thread/resume`（`excludeTurns: false`）在原线程继续，读取历史原生回合 ID 以防重复归属；真实服务器已验证响应包含已完成回合 ID。实测跨 App Server 进程保留上下文；**恢复后服务端会补发上一条已结束回合的 `thread/tokenUsage/updated`**，驱动必须丢弃这类不属于任何进行中回合的帧，否则会永久卡住后续帧。
- 错误：致命错误以 `error` 通知（`willRetry: false`）到达，随后 `turn/completed` + `status: "failed"`；用不存在的模型名可稳定复现（`modelNotFound`），这份录制已作为 `tests/fixtures/codex/error.jsonl` 提交。
- 推理增量：本机账号即使打开 `model_reasoning_summary` 也不发 `item/reasoning/{textDelta,summaryTextDelta}`，但服务端确实有这两种通知，因此它们的样本由快照合成（标注来源），并逐个用生产解析路径验证。

### D7 daemon 形态
- 路径：socket `$XDG_RUNTIME_DIR/regia/regiad.sock`，数据 `$XDG_STATE_HOME/regia/`，单实例用数据目录下的 flock。
- `regiad serve`（前台）、`regiad connect`（stdio 桥接，必要时拉起 serve 并等待 socket）。S1 中远端即 `ssh host regiad connect`，hc 只负责托管 `regiad serve`。
- 桌面客户端找不到 socket 时 spawn `regiad serve` 并 detach（setsid），不做 systemd 依赖；提供可选 systemd user unit 文件。

**实现决定（2026-12-04）**：状态库使用 `$XDG_STATE_HOME/regia/regia.sqlite3`，未设置时回退到 `$HOME/.local/state/regia/regia.sqlite3`。状态目录与 socket 目录分别持有锁，清理残留路径前只接受 socket 文件；`connect` 等待已有或新启动的 daemon，最多等待 10 秒。订阅先注册实时接收器，再读取持久化高水位并补发至该水位，丢弃缓冲中不高于高水位的事件；接收器溢出时报告 lagged，socket 写入长期阻塞时则超时断开。命令在调用 Provider 前持久化预留；崩溃后若结果未知，重试返回 `internal`、`reason=command_outcome_unknown`，不会重复调用。Provider 使用独立进程组，关闭或组长退出时向组发送 SIGTERM，等待 250ms 后发送 SIGKILL，再回收直接子进程；Linux 上用 `waitid(WNOWAIT)` 检测组长退出并避免过早回收。

**审查修复决定（2026-12-04）**：会话表仅保护会话查找，Provider 操作使用 Thread 独立的同步与共享会话句柄；停机可并发取消并强制回收。Provider 接管后的回合终态由其事件流提交，重复终态不终止消费任务。连接读到 EOF 后停止接收新请求并排空已接收响应；Provider 组长退出后的输出排空使用固定总截止。命令仅在副作用结果确实无法确定时保留预留，确定失败保存并重放首次错误。

**第二轮审查修复（2026-12-04）**：Provider 自 spawn 起在适配器中登记进程组，停机同时覆盖初始化中和已建立的会话，并等待回收。每个 Thread 串行协调发送与回合状态：先持久化命令预留，Provider 接受前缓冲事件，接受后在一个事务中写入 UserMessage 和 TurnStarted，再释放事件；明确拒绝不创建回合并保存首次错误。事件屏障依次覆盖 Provider 队列和持久化队列。已接收请求交由独立任务执行，连接断开仅影响响应投递。Unix socket 路径超出系统限制时返回 `socket_path_too_long` 与 ENAMETOOLONG。

**第三轮审查修复（2026-12-04）**：等待 Provider 接受期间的事件缓存同时限制条数与字节数，可注入阈值；溢出时终止 Provider，并按 UserMessage、TurnStarted、`event_buffer_overflow` Error、Failed TurnEnd 的顺序持久化。daemon 统一跟踪已接收命令，停止接收并关闭 Provider 后有界等待任务，为可判定的在途命令保存确定结果，仅真正无法判断者保留 unknown。进程组注册按 PID 与单调令牌共同校验，避免迟到的清理删除新注册。

**第四轮审查修复（2026-12-04）**：停机时有界等待进行中的 Provider 发送回执。只有返回成功或已观察到属于该回合的事件才确认接受；明确拒绝持久化错误且不创建回合，无接受证据时保留结果未知。Provider 会话失效后下一次发送先回收旧会话，再用保存的原生会话 ID 恢复；发送前确定的恢复失败保存首次错误。

### D8 GPUI 与组件库
- 依赖单一 crate `gpui-kit` 0.12.x（longbridge，GPUI Kit；含 GPUI、`gpui_kit::component`、`gpui_kit::base`、`gpui_kit::assets`），默认后端 `gpui-pre =0.3.15`（Zed GPUI 快照，由 gpui-kit 锁定）。不单独引入 crates.io `gpui`，也不跟 Zed 仓库 commit。启用 `wayland` 与 `x11`。
- 依据：用户在本机（KDE Wayland + fcitx5）使用 Zed 1.31.0 可正常输入中文，GPUI 平台层 IME 已被实证；spike 只需确认 gpui-pre 0.3.15 快照同样可用。
- AI 实现辅助：项目内置官方 skill `.agents/skills/gpui-kit`（含 Coding Guides 与 GPUI 机制参考）与 `gpui-kit-design-guides`，版本与依赖一致。实现 Agent 写 UI 代码前必须读 Coding Guides 的 "Rules for coding agents" 与相关 reference，界面改动先读 Design Guides；对照本地 `.refs/gpui-kit/examples`（stream-markdown、large-text、dock、input、editor 等）编写。API 以编译器与 gpui-kit 源码为准。优先使用高层组件（Input、List/虚拟列表、Dock、Sidebar），少写底层 Element。
- Spike 结果（2026-12-03）：gpui-kit `bdf3987` 的 `input` 示例（gpui-pre 0.3.15）在 KDE Wayland + fcitx5 下中文输入、预编辑与候选框定位全部正常（用户实测）。gpui-pre 0.3.15 需要 Rust ≥ 1.97 级别的新 API（`trim_prefix`），项目工具链固定为 1.100。
- Spike 结果（2026-12-04，`regia-desktop` 自身）：窗口、`TitleBar`、`MessageScroller` 虚拟列表、`Input`/`TextareaState`、Sheet、`StatusBar` 均可编译并渲染（KDE Wayland 实机截图确认）。流式 2,000 行在 headless 渲染器里测得 p95 = 2.3ms，此指标不包含接收队列和实际窗口呈现，不能作为端到端延迟验收。已知限制：纯 X11/XWayland 后端下窗口只渲染首帧、后续唤醒不推进事件循环（Wayland 正常）；S0 的桌面验收仅限 Wayland，X11 问题延后至 S5 platform-support。
- 流式延迟按虚拟列表块粒度采样，包含 overscan：一帧中增量所涉块至少有一个 prepaint，且该帧所有被 prepaint 的所涉块，其已解析前缀均覆盖增量在该块中的片段时，在该帧提交后确认；虚拟化掉的块不要求绘制。用户滚离尾部且增量所涉块持续 2 秒没有 prepaint 时，单独计为不可见，不计入延迟分位数，也不算确认。日志须分别输出确认数和不可见数，二者互斥；不得为采样强制绘制视口外块。分位数基于真实窗口的确认样本计算。
- 可选后端 `gpui-fast`（longbridge 的 GPUI 分支）暂不启用，S0 后按性能需要评估。
- 回退：spike 中若 IME 失败或 AI 反复无法写出可编译的 GPUI 代码，评估 Dioxus 桌面版。daemon/UI 已分离，回退只影响 `regia-desktop`。结论记录在本文档。

### D9 i18n
Fluent（fluent-bundle）+ `.ftl` 资源放在 `crates/regia-desktop/locales/{en,zh-CN}/`，编译期内嵌；`unic-langid` 识别系统 locale；错误码 → message id 映射为 `error-<kind>`。选 Fluent 而非 rust-i18n：复数与参数化更完善，且翻译者不需要懂 Rust。

## Risks / Trade-offs

- [GPUI Linux IME 不可用或候选框错位] → 第 1 组 spike 先验证；若 Wayland 有问题，S0 先以 X11/XWayland 达标并在 PRD 风险中记录。
- [Claude Code 权限回调接口选择不定] → D5 两种方案都做最小验证，择一；记录在本文档 Decisions。
- [Provider 协议升级破坏解析] → 原生事件全部保留；未知事件不致命；fixtures + schema diff 及早发现。
- [单写线程成为瓶颈] → 目标负载（≤10 会话）远低于 SQLite 能力；批量写入事件。
- [daemon 被 detach 后无人管理] → `regia daemon status/stop` 命令；日志滚动；可选 systemd unit。

## Migration Plan

首个版本，无迁移。数据库从 schema_version 1 开始，之后每个 change 只追加迁移。

## Open Questions

- daemon 与 CLI 最终二进制命名（regiad / regia）待项目正式命名后可再调整，不影响结构。
