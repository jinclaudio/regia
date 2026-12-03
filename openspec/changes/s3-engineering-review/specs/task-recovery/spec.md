# Spec Delta

## Purpose

让失败、中断或被取消的任务可以安全地重新运行，并保证 daemon 重启或客户端重复提交时不会盲目重放有副作用的动作。

## ADDED Requirements

### Requirement: 重试产生新 attempt
重试任务时系统 SHALL 创建新的 TaskAttempt（attempt_no 递增），默认新建 Thread，并通过 Handoff 引用上一次 attempt；上一次 attempt 的历史、Thread 与产物 MUST 保持不变。写任务的新 attempt 使用新的 Worktree。

#### Scenario: 重试失败任务
- **WHEN** 用户在 Task inspector 中对一个 failed 任务点击重新运行
- **THEN** 系统创建 attempt_no 加一的新 attempt 与新 Thread，其 Handoff 引用上一 attempt
- **AND** 上一 attempt 的状态与事件不被修改

### Requirement: 不重放有副作用的动作
系统 SHALL NOT 在重试或恢复时自动重放上一 attempt 中已发出的工具调用、命令或文件写入；新 attempt 只接收 Handoff 中的目标、摘要与引用，是否重做由新会话中的 Agent 决定。

#### Scenario: 恢复不重放命令
- **WHEN** 上一 attempt 在执行一条 shell 命令期间中断，用户重试该任务
- **THEN** 系统不重新执行该命令，新 attempt 的 Handoff 中记录该命令及其未知结果

### Requirement: daemon 重启后标记 interrupted
daemon 启动时系统 SHALL 检查上次遗留的运行中 attempt：能恢复原生会话的按 Provider 能力恢复，不能恢复的 MUST 标记为 interrupted 并附结构化原因码，保留其全部历史；系统 MUST NOT 声称不支持恢复的 Provider 已无损恢复。

#### Scenario: 不可恢复的任务
- **WHEN** daemon 在任务运行中被强制终止后重新启动，且该 Provider 不支持恢复运行中请求
- **THEN** 该 attempt 状态变为 interrupted 并带原因码，历史事件可完整查看

#### Scenario: 中断任务可重试
- **WHEN** 用户对 interrupted 任务发起重试
- **THEN** 系统按重试规则创建新 attempt

### Requirement: 客户端命令幂等
每个会改变状态的客户端命令（创建任务、重试、取消、确认合并等）SHALL 携带幂等 ID；daemon 对同一 Host 内重复的幂等 ID MUST 返回首次执行的结果而不再次执行，幂等记录 MUST 在 daemon 重启后仍然有效。

#### Scenario: 断线后重发命令
- **WHEN** 客户端发送确认合并命令后断线，重连后以相同幂等 ID 重发
- **THEN** 合并只执行一次，第二次请求返回第一次的结果

#### Scenario: 不同幂等 ID
- **WHEN** 客户端以两个不同幂等 ID 发送两次重试命令
- **THEN** 系统将其视为两次独立请求
