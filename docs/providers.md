# Regia Provider 接入说明

本文档描述 `regia-providers` 中各适配器（Provider Adapter）的接入形态：使用的外部 CLI 版本、
启动方式、能力声明、审批 / 取消 / 撤回 / EOF 的语义差异，以及原生帧的保留规则。能力矩阵与
代码中的 `Capabilities` 声明逐项一致，由 `crates/regia-providers/tests/providers_doc.rs`
解析并比对，漂移即失败。

Provider id（与 `provider.list`、统一事件的 `provider` 字段一致）：

| Provider id | 实现 | 外部依赖 | 实测版本 |
| --- | --- | --- | --- |
| `fake` | 脚本化 Adapter（测试用） | 无 | 内置 |
| `claude-code` | Claude Code `stream-json` 长驻进程 | `claude` CLI | 2.1.335 |
| `codex` | Codex App Server（stdio JSON-RPC） | `codex` CLI | 0.169.0 |

所有适配器都实现 `ProviderAdapter`（`start_session` / `resume_session` / `probe`），会话接口
`Session::send` / `cancel` / `steer` / `respond_permission` 在 `Session` 内做能力门控：未声明
能力一律返回 `ProviderError::Unsupported`，不做静默模拟。

## 版本与启动方式

### fake

进程内脚本化 Adapter，不启动任何外部程序。默认声明 `resume` / `cancel` /
`permission_requests` / `reasoning` / `usage`（与两个真实 Provider 的默认并集一致，但不含
`steering` 与 `mcp_injection`）；可用 `FakeAdapter::with_capabilities(...)` 按场景收窄，供契约
测试与 core / daemon / UI 测试复用。

fake 的原生会话状态仅保存在当前进程中；daemon 进程重启后不能恢复旧的 fake 原生会话。
旧 Thread 与历史仍保留，再次发送会返回 `provider_unavailable`，参数包含
`reason: native_session_unknown` 和 `native_session_id`。真实 Provider 使用各自的持久化会话。

### Claude Code（`claude-code`）

长驻子进程，一个会话一个进程，stdin / stdout 均为按行分隔的 `stream-json`：

```text
claude -p --input-format stream-json --output-format stream-json --verbose \
       --include-partial-messages --permission-prompt-tool stdio
```

- 恢复：追加 `--resume <session_id>`；原生 id 来自每个回合的 `system/init.session_id`，会话
  首次拿到时发会话级 `NativeSessionAssigned` 事件。
- 前置参数：`ClaudeAdapter::with_args` 的参数紧跟在程序名之后（例如 `--model haiku`），
  可同时用于 live 测试的最便宜模型。
- 工作目录以 `current_dir` 传给子进程，会话级 `env` 只注入该进程；不修改全局 `HOME`。
- **不传 `--permission-mode`**：权限模式沿用用户自己的 `~/.claude/settings.json`（含
  `permissions` 与 `PermissionRequest` hooks）。用户 hook 先行裁决，未被 hook 裁决的 `ask`
  才变成 `can_use_tool` 控制请求。
- 探测：`claude --version`（取首行），超时 20 s。

### Codex（`codex`）

每个会话一个 `codex app-server` 子进程，stdio 上收发按行分隔的 JSON-RPC 2.0：

```text
codex [<附加参数>] app-server
```

握手与线程：

1. `initialize`：`clientInfo`（name = `regia`，version = crate 版本）+
   `capabilities`（`experimentalApi: false`，`optOutNotificationMethods` 压掉运维噪声）。
2. `initialized` 通知。
3. 新会话 `thread/start`；恢复 `thread/resume`（`excludeTurns: true`）。`cwd` 总是发送；
   `model` / `approvalPolicy` / `sandbox` **仅在显式配置时发送**，否则沿用用户 Codex 配置。
4. 回合 `turn/start`，返回 `turn.id`，随后 `turn/started`。

- 原生线程 id 在会话建立时就已知，立即发会话级 `NativeSessionAssigned`，其 `native` 是
  `thread/start` / `thread/resume` 的**原始响应信封**。
- 版本：`CodexAdapter::probe` 运行 `codex --version`；握手响应的 `userAgent` 也会解析版本。
  `CodexConfig.version` 显式给出时优先。版本只用于决定是否声明 `steering`。
- 同一原生线程在进程内独占（租约），并发恢复返回 `SessionBusy`。
- 探测 / 握手失败返回 `Unavailable`，不建立会话。

## 能力矩阵

列名即 `Capability` 的线格式字符串（`provider.list` 的 `capabilities` 数组元素）。`✓` 表示
声明，`✗` 表示未声明；未声明能力的调用返回 `unsupported`。`fake` 的能力是默认配置下的声明，
测试中可按场景收窄。

| Provider | 构造 | resume | cancel | steering | permission_requests | mcp_injection | reasoning | usage | 说明 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `fake` | `default` | ✓ | ✓ | ✗ | ✓ | ✗ | ✓ | ✓ | 脚本化 Adapter 的默认能力，可覆盖 |
| `claude-code` | `default` | ✓ | ✓ | ✗ | ✓ | ✗ | ✗ | ✓ | 权限通路开启（默认） |
| `claude-code` | `permission_channel=false` | ✓ | ✓ | ✗ | ✗ | ✗ | ✗ | ✓ | 关闭控制协议权限通路时同步收窄 |
| `codex` | `version=0.169.0` | ✓ | ✓ | ✓ | ✓ | ✗ | ✓ | ✓ | 已验证版本（≥ 0.169.0）声明 steering |
| `codex` | `version=unknown` | ✓ | ✓ | ✗ | ✓ | ✗ | ✓ | ✓ | 未探测到版本或低于 0.169.0 |

要点：

- `steering` 只有 Codex 在版本 ≥ 0.169.0 时声明；Claude Code 的 `stream-json` 不支持回合中
  插入输入。
- 两个真实 Adapter 都不声明 `mcp_injection`：Codex 的 MCP 配置来自用户 `config.toml`，
  Claude 走 `--permission-prompt-tool stdio` 的内建控制通道，Regia 不改写全局配置。
- Claude 未声明 `reasoning`（默认不公开推理正文），但开启 thinking 时 `thinking_delta` 仍会
  映射为 `Reasoning` 事件（见「已知差异」）。
- `usage`：Claude 从 `result` 帧报告 token 与 `cost_usd`；Codex 从
  `thread/tokenUsage/updated` 报告 token（无费用）。

## 审批、取消与回合终点

两个 Provider 的审批通路完全不同，但都遵循同一组上层语义：原生请求 → `PermissionRequest`，
用户决定原样交回；`Allow` 与 `AllowForSession` 不得互相降级；回合终止时未决审批失效。

### 审批请求

| 维度 | Claude Code | Codex |
| --- | --- | --- |
| 通路 | SDK 控制协议 `control_request` / `can_use_tool`（`--permission-prompt-tool stdio`） | 服务端 JSON-RPC 请求 `item/commandExecution/requestApproval`、`item/fileChange/requestApproval`、`item/permissions/requestApproval` |
| 回应形态 | `control_response.response.response`：`{behavior:"allow", updatedInput}` 或 `{behavior:"deny", message}` | `{decision:"accept"\|"acceptForSession"\|"decline"\|"cancel"}`；权限提升为 `{permissions, scope:"turn"\|"session"}` |
| 会话级授权 | `AllowForSession` 仅当 `permission_suggestions` **逐项严格匹配协议定义**且全部 `destination:"session"` 时原样回传 `updatedPermissions`；否则 `Unsupported`，请求保持待决，仍可 `Allow` / `Deny` | `AllowForSession` → `acceptForSession`，只发 `availableDecisions` 实际提供的值 |
| 决策白名单 | 建议集的 `type` / `destination` / `behavior` / `mode` 是封闭枚举，任一越界即整集 `Unsupported`，不透传 | `availableDecisions`（schema 未声明、线上存在）；缺失时按 schema 全集；不受支持的值返回 `Unsupported`，请求保持待决 |
| 提交顺序 | 写回执成功后 `PermissionResolved` 才入队，因此一定先于同一回合的 `TurnEnd` | 写入回执成功后提交 `PermissionResolved` 并回 `Ok`；写失败不发决议，进入统一失败收尾 |

### 审批撤回

两个 Provider 都可能在用户回应前撤回审批，撤回后该请求**立即失效**，绝不能写回批准：

- Claude：`control_cancel_request`（按原生 `request_id` 精确定位）→ 立即发
  `PermissionResolved{Deny}`，不写任何帧；此后 `respond_permission` 返回 `AlreadyDecided`。
- Codex：`serverRequest/resolved`（按原生 `requestId`）→ 同上；此外 `turn/interrupt` 回执为
  `Accepted` 或 `no active turn` 后，该回合所有未提交审批一并失效（不依赖撤回帧一定到达）。
- 协议没有「撤回 / 过期」枚举，且 Regia 不改 `regia-protocol`，因此统一用
  `PermissionResolved{Deny}` 表示撤回：它是唯一不会冒充用户批准的现有表示，且不静默丢弃。

### 取消

取消都是「请求 + 确认」：回执只表示已收到，终态由实际到达的回合结果决定。

| 维度 | Claude Code | Codex |
| --- | --- | --- |
| 请求 | stdin 写 `{"type":"control_request","request":{"subtype":"interrupt"}}` | `turn/interrupt`（`threadId` + `turnId`） |
| 确认 | 匹配 `request_id` 的 `control_response`（`success`）**且** `result` 正向证明中断（`is_error:true` + `subtype:"error_during_execution"` + `terminal_reason` 为 `aborted_streaming`/`aborted_tools`） | `turn/completed` 的 `status:"interrupted"` **且** `turn/interrupt` 回 `Accepted`/`no active turn`；两者顺序不定，缺一即 `Failed` |
| 终态 | `TurnEnd{Cancelled}`；确认前自然完成 / 普通错误保留原终态，`cancel` 返回 `TurnNotRunning` | 同上；自然完成不等回执，直接提交原终态 |
| 并发取消 | `begin_cancel` 幂等；仅 `error` 回执后允许重发一次 | 首个取消建立唯一事务，后来者只追加等待者，绝不写第二个 `turn/interrupt` |
| 超时 | 等确认 20 s；`result` 已到、回执未到 10 s 后发会话级 `Error{interrupt_unacknowledged}` 并关闭进程；写回执 10 s；收尾宽限 5 s | 等确认 30 s；超时后 `cancel` 返回 `Crashed`，发 `Error{provider_unavailable}`（原因 `cancellation was not confirmed within timeout`）+ 该回合唯一 `TurnEnd{Failed}` 并关闭连接；单请求 120 s；单帧写 30 s；关闭宽限 10 s |
| 未确认即崩溃 | `Error(agent_crashed)` + `TurnEnd{Failed}`，`cancel` 返回 `Crashed`；绝不伪装成取消 | 同左，等待者收到 `Crashed` / `Unavailable` |

回合的 `turn_id` 与原生 id 的映射由各驱动维护；迟到帧按原生标识归属首次出现的回合，绝不落到
下一回合，且每回合恰好一个 `TurnEnd`。

### EOF 与进程退出

- 回合仍在进行时进程退出：`Error(agent_crashed)` + 该回合唯一 `TurnEnd{Failed}`。即使此前
  已请求取消但未拿到确认，也按失败处理，不猜「取消成功」。
- 回合的 `TurnEnd` 已经发出、仅停在等待中断回执时退出：只发**会话级**错误，**不补发**第二个
  `TurnEnd`。Claude 在拿到 `result` 时就已提交 `TurnEnd`（`Unwinding` 只等回执），因此这时是
  会话级 `Error{agent_crashed}`；Codex 要等「终态 + 中断回执」齐了才提交 `TurnEnd`，所以在
  确认前退出仍由崩溃路径给出 `Error` + `TurnEnd{Failed}`（仍只有一个 `TurnEnd`）。
- stdin 写失败、stdout EOF、读错误走同一收尾路径；Claude 由泵任务自行触发收尾，调用方丢弃
  future 不会让回合挂住。

## 原生帧保留规则（Ignore 清单）

原则：`Ignore` 只在**另一个已发出的统一事件完整承载了该帧信息**时才允许使用；否则整帧保留为
`NativeEvent`（带回合归属）。无法映射的帧从不丢弃。

### Claude Code

- 唯一被消费（`Consumed`）的骨架帧：`content_block_start`、`content_block_stop`、不带
  `abandoned_blocks` 的 `message_stop`、`input_json_delta`、`signature_delta`。消费前必须把
  **整帧**（含 `stream_event` 外层包装与嵌套对象）严格反序列化进 `deny_unknown_fields` 的
  封闭结构；任何未知字段或畸形都退回整帧保留。
- 保留为 `NativeEvent`：`message_start`（含 `ttft_ms`、初始 usage）、`message_delta`（逐消息
  usage、`stop_details`）、带 `abandoned_blocks` 的 `message_stop`、未知 delta 子类型、
  `assistant` / `user` 快照中**零产出**统一事件的帧（例如只含 `thinking` 块、带
  `thinking_duration_ms` / `signature` / 逐消息 usage 的快照）、`system/hook_started` /
  `hook_response` 等 hook 帧、`status` / `compact_boundary` 等未建模 system 帧。
- 不产生事件但不丢信息：同一原生 session id 的重复 `system/init`（信息已由首次
  `NativeSessionAssigned` 承载）；与当前取消匹配的 `control_response` 回执（回执本身不是统一
  事件，只释放槽位）；外来 `request_id` 的回执与 interrupt 回显一律忽略，不改变状态。
- 归属：按 `hook_id`、`api_message_id` / `message.id`、`tool_use_id` 登记首次出现于哪个回合。
  只有 `hook_started` 能在进行中的回合首次登记；未登记的 `hook_response` 变为会话级
  `NativeEvent`（`turn_id: None`），绝不回落到当前活动回合。

### Codex

- `MappedFrame::Ignore` 只剩**非映射输入**：RPC 响应（Pump 按 `id` 关联）、`Closed`、
  `Broken`。所有通知与服务端请求都会产出统一事件或 `NativeEvent`。
- 保留为 `NativeEvent`（`PRESERVED_AS_NATIVE` / `PRESERVED_ITEM_TYPES`）：
  `item/commandExecution/outputDelta`、`item/fileChange/outputDelta`（逐块输出，进程可能在
  `aggregatedOutput` 之前退出）、`thread/started`（线程元数据无统一事件承载）、
  `item/started` / `item/completed` 的 `userMessage`、`hookPrompt`、`agentMessage`、
  `reasoning`、`plan` 条目（进程若在增量前死掉，条目是唯一完整正文）。
- 映射为统一事件：`item/agentMessage/delta` → `TextDelta`；`item/reasoning/textDelta` 与
  `item/reasoning/summaryTextDelta` → `Reasoning`；`item/started|completed` 的
  `commandExecution` / `fileChange` / `webSearch` / `mcpToolCall` → `ToolCall` /
  `ToolUpdate`；`thread/tokenUsage/updated` → `Usage`；`error`（`willRetry: false`）→ `Error`；
  `turn/completed` → `TurnEnd`。`FileChange` 只来自 `item/completed` 且 `status == completed`。
- 严格映射：参与映射的帧用 `deny_unknown_fields` + 封闭枚举描述；未知字段 / 枚举 / 缺必填
  字段让整帧降级为 `NativeEvent`（保留回合归属），绝不产出「半懂」事件。
- 初始化时通过 `optOutNotificationMethods` 让服务端**不发送**运维噪声（MCP 启动状态、hook
  进度、账号 / 配额、警告、realtime / process 流等）；这是「不接收」，不是本地丢弃。

## 已知差异与限制

- **Claude 未启用 `--include-hook-events`**：hook 帧仍可能由用户配置的 `PermissionRequest` /
  `Stop` hook 产生，适配器按 `hook_id` 归属并原样保留；将来启用该开关不需要改动归属逻辑。
- **Claude 不传 `--permission-mode`**：用户权限配置与 hooks 保持生效；Regia 不叠加额外权限规则。
- **Claude 不支持 steering**；也不声明 `mcp_injection`、`reasoning`。开启 thinking 时
  `thinking_delta` 仍映射为 `Reasoning` 事件（能力矩阵按「供应商公开提供」声明，因此不声明）。
- **Claude 取消的终态证明较严**：`terminal_reason` 缺失或为 `max_turns` / `api_error` 等值时
  一律不算取消，保留 `Failed`，避免把普通失败伪装成用户取消。
- **Claude 没有进程内会话租约**：同一原生 session 的并发恢复没有被适配器阻止，由 core 保证
  不并发驱动同一会话。
- **Codex 默认不发送 `approvalPolicy` / `sandbox`**：`thread/start` 只显式给 `cwd`（以及配置
  过时的 `model`），沿用用户 Codex 配置；只有会话显式配置或 live 审批用例才写入。
- **Codex 审批触发取决于用户配置**：`workspace-write` 会直接放行工作目录内的写入，通常需
  `untrusted` + `read-only` 才稳定触发单次命令审批。
- **Codex steering 有版本门槛**：仅 ≥ 0.169.0 声明；版本未知或更旧时调用返回 `unsupported`。
- **Codex 推理增量依赖账号 / 模型**：本机实测即使开启 `model_reasoning_summary` 也不发送，
  离线样本由 schema 快照合成并在测试中标注来源；`summaryTextDelta` 当前也映射为 `Reasoning`
  （design.md D6 最初计划只保留原帧，实际实现为统一事件，摘要与推理正文共用同一事件类型）。
- **Codex 不注入 MCP 配置**：MCP 来自用户 `config.toml`，因此不声明 `mcp_injection`。
- **Codex 恢复会补发旧用量**：`thread/resume` 后服务端可能重发上一条已结束回合的
  `thread/tokenUsage/updated`，驱动丢弃不属于任何进行中回合的帧，避免卡住后续帧。
- **Codex 线程独占**：同一原生线程同时只允许一个活跃会话，返回 `SessionBusy`。
- **撤回统一表示为 `PermissionResolved{Deny}`**：协议没有撤回 / 过期枚举；撤回后一律不可批准。
- **live 测试跳过未知事件场景**：真实 CLI 无法被要求稳定输出未知帧，`UnknownEvent` 由脚本化
  测试覆盖，live 报告中记为 `Skipped`。

## live 测试

真实 Adapter 的 live 用例都标 `#[ignore]`，只有显式启用才运行，且不触碰用户全局配置：会话在
临时目录中进行，不设置或改写 `HOME`、不注入登录态、不改写 `~/.codex/config.toml`。

```text
# Claude Code（默认最便宜模型 haiku，可用 REGIA_LIVE_MODEL 覆盖）
REGIA_LIVE=1 cargo test -p regia-providers --test claude_live -- --ignored --nocapture

# Codex（可用 REGIA_CODEX_BIN 指定可执行文件）
REGIA_LIVE=1 cargo test -p regia-providers --test codex_live -- --ignored --nocapture
```

Claude 用例：`claude_live_contract` / `claude_live_contract_report`（复用统一契约套件）、
`claude_live_smoke`（最便宜的一条路径）、`claude_live_permission_and_resume`（允许 / 拒绝、
取消后继续、`--resume` 上下文）、`claude_live_withdrawn_approval_cannot_be_allowed`（撤回后
不可批准）。

Codex 用例：`codex_live_contract`（统一契约套件，含真实崩溃复现与审批）、
`codex_live_resume_keeps_context`（跨进程恢复上下文）、
`codex_schema_snapshot_matches_installed_cli`（重新生成 schema 并与
`crates/regia-providers/schemas/codex-0.169.0/` 逐文件比对，发现漂移即失败）。

未设置 `REGIA_LIVE=1` 时这些用例不会被普通 `cargo test` 执行；离线测试只依赖已提交的
fixtures 与 schema 快照，CI 不需要安装任何 Agent CLI。
