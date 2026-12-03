# Proposal

## Why

S2 打通了委派与结果回传，但 Agent 的写操作仍直接落在 Workspace 目录上，多个写任务互相覆盖、无法按任务审查与回退，失败任务也无法安全重试。S3 要在真实客户仓库完成"实现—评审—合并"闭环（PRODUCT.md 04 核心流程第 4–7 步、07、08 节 S3），这需要 Worktree 隔离、按任务的 Diff 与 Review 循环、用户确认合并，以及不重放副作用的重试恢复。

## What Changes

- 每个写任务的 attempt 在独立 Git Worktree（独立分支、记录 base commit）中运行；Reviewer 在同一提交的独立 worktree 中审查。
- 能力受限的 Workspace（herdr-core 模式、纯 SSH 模式）自动跳过 Worktree，纯 SSH 下同一远程目录的写任务串行执行，并在 UI 标注。
- 按任务展示 Diff、文件变更、提交记录；变更归属到 Task / TaskAttempt。
- Reviewer 循环：审查发现问题生成整改任务，循环次数受可配置上限约束，超限后交给用户决定。
- 多个 Implementer 并行产生合并冲突时，生成一个"合并任务"交给指定 Agent，结果仍需用户确认。
- 合并必须经用户显式确认；默认不自动 push、不自动 merge；合并后生成任务报告。
- 任务重试产生新 attempt（默认新 Thread + Handoff 引用上次 attempt），不盲目重放有副作用的动作。
- daemon 重启后无法恢复的运行中 attempt 标记 interrupted 并保留历史；客户端命令带幂等 ID，重复提交不重复执行。

## Capabilities

### New Capabilities
- `git-worktree`: 写任务的 Worktree 生命周期（创建、分支与 base commit 记录、清理保留策略），以及受限连接模式下的自动跳过与串行化。
- `change-review`: 按任务的 Diff 与变更归属、Reviewer 循环与上限、合并冲突生成合并任务、用户确认合并、默认不 push / merge、任务报告。
- `task-recovery`: 重试产生新 attempt、不重放副作用、daemon 重启后 interrupted 标记、客户端命令幂等。

### Modified Capabilities
（无。前序 change 尚未归档，本 change 只新增 capability，不修改其 requirement。）

## Impact

- **依赖前序 change（均未归档）**：
  - S0：`host-daemon`、`daemon-protocol`（命令、错误码、幂等 ID 承载）、`event-store`（host_seq / thread_seq、事件持久化）、`chat-thread`、`desktop-shell`、`i18n`（新增错误码与状态原因的本地化文案）。
  - S1：`workspace-model`（Workspace.git_root、environment）、`remote-host`、`herdr-core-integration`（`hc exec git diff`）、`remote-execution-modes`（各连接模式能力差异）。
  - S2：`task-model`（Task / TaskAttempt 状态机、依赖）、`agent-roles`（Implementer / Reviewer 角色）、`orchestration-mcp`（delegate_task、get_artifacts）、`handoff`（重试引用上一 attempt）、`task-inspector`（重新运行、失败原因）。
- **代码**：git-workspace crate（新增）、orchestrator、storage（Worktree、Artifact、命令去重表的迁移）、protocol（新增命令与错误码）、desktop（Changes 面板、合并确认、任务报告）。
- **外部依赖**：Git CLI（Host 上需要可用的 git，版本要求在 design 中确定）。
- **数据**：新增 Worktree 实体与迁移；Artifact 增加 diff / commit / test_log / report 种类。
