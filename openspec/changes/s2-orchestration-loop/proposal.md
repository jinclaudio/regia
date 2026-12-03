# Proposal

## Why

S0 / S1 让单个 Agent 可以在本地与远端 Host 上对话，但还不能让不同厂商的 Agent 按角色分工协作。S2 要交付 Amp 式编排闭环：角色、父子任务、经编排 MCP 委派、结构化交接与结果回传，并保证失败、取消、超时可追踪、不跨 Client 引用（PRODUCT.md 04、05、07 节，08 节 S2）。

## What Changes

- 新增角色注册表：Coordinator、Oracle、Librarian、Finder、Implementer、Reviewer 六个内置模板（中英两版指令），角色 = 指令 + 默认 Agent + 默认权限模式 + 超时；角色不提供权限保证。
- 新增 Task / TaskAttempt 编排模型：`Task.parent_id` 是唯一权威层级；状态机（queued、waiting_dependency、running、waiting_permission、interrupted、succeeded、failed、cancelled）与显式原因；依赖与阻断 / 跳过；取消传播；重试产生新 attempt 与新 Thread；结构化结果回传；递归深度、并发、超时上限与一键停止。
- 新增 daemon 内的编排 MCP 端点及工具合同（list_agents、list_roles、delegate_task、get_task_status、wait_for_task、send_message、list_threads、search_threads、read_thread（支持按问题提取）、handoff、get_artifacts、cancel_task）；每会话注入独立 token；只校验调用者身份与客户边界，另执行深度 / 并发 / 超时上限；**不校验读写范围**。
- 新增管理会话（全局助手）：任意 Thread 可设为管理会话，跨 Workspace / Host 查找会话、查看状态、发送指令、汇总结果；默认只见当前 Client，跨 Client 只能由用户在 UI 中开启并留痕。
- 新增 Composer `@thread` 引用：按问题从其他 Thread 提取相关结论与引用，不灌入完整历史。
- Reviewer 默认交叉模型：审查者自动避开实现者的 Provider / 模型组合。
- 新增 Handoff：按 PRD 05 schema 创建带来源引用的交接包并启动目标会话；引用失效时保留摘录并标记。
- 新增 Task Inspector：父子任务树、角色、依赖、时间线、失败原因、取消、重新运行；父会话内的子任务进度卡与结构化结果；手动委派入口（供无法注入 MCP 的 Agent 使用）。
- 编排层不新增任何权限检查、只读强制或 production 写入拦截；Agent 原生权限请求照常透传。
- 无 **BREAKING** 变更。

## Capabilities

### New Capabilities
- `agent-roles`: 角色定义、内置模板、角色指令语言、角色到 Agent / 权限模式 / 超时的默认映射，以及"角色不提供权限保证"的约束。
- `task-model`: Task / TaskAttempt 实体、状态机与原因、依赖、取消语义、重试、结构化结果回传、深度 / 并发 / 超时上限、重启恢复与手动委派。
- `orchestration-mcp`: 编排 MCP 端点的工具合同、会话 token 身份校验、客户边界校验、上限执行与稳定错误码。
- `handoff`: Handoff 交接包的结构、生成、引用解析与失效处理、客户边界、启动目标会话。
- `task-inspector`: 桌面端任务树与任务详情界面、父会话中的子任务卡、取消 / 重新运行 / 跳过依赖 / 一键停止操作。

### Modified Capabilities
<!-- 无。S0 / S1 的 capability 尚未归档，S2 不对其做 MODIFIED；需要扩展时以上述新 capability 表达。 -->

## Impact

- **依赖 S0（`s0-local-foundation`，未归档）**：`host-daemon`（编排核心与 MCP 端点运行在 daemon 内）、`daemon-protocol`（新增 Task / Role / Handoff 相关命令与事件）、`event-store`（Task 状态变化作为事件，`host_seq` 补发）、`provider-adapter`（MCP 注入能力、steering 能力、取消）、`provider-claude-code`、`provider-codex`（S2 验收用的两个不同 Agent）、`chat-thread`（Thread.created_by = task）、`desktop-shell`（右侧 Tasks 面板）、`i18n`（任务状态、原因码、角色模板说明的中英文案）。
- **依赖 S1（`s1-multi-host-workspace`，未归档）**：`workspace-model`（Client 边界与 Workspace 归属）、`remote-host`（任务在所属 Host 内编排，按 Host 补发事件）、`remote-execution-modes`（能力受限 Workspace 中的任务行为）、`provider-opencode`、`provider-pi`（可作为角色默认 Agent）。
- **与 S3 的边界**：Worktree 隔离、Diff 归属、Review 循环、合并任务属于 `s3-engineering-review`；S2 的 Task 模型为其预留 `TaskAttempt.worktree_id`，但不实现。
- **代码范围（建议 crate）**：`orchestrator`、`mcp`、`app-core`、`storage`（Role / Task / TaskAttempt / Handoff / Artifact 表与迁移）、`desktop`（Task Inspector、角色设置）。
- **外部依赖**：MCP 服务端实现库（PRD 06 拟定），各 Agent 的 MCP 注入机制。
