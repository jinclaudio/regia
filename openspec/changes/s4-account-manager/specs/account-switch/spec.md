# Spec Delta

## Purpose

让用户在会话内手动更换 Agent 账号，过程可回滚、失败可见，并在无法保留原生会话时通过 Handoff 延续上下文，而不是静默丢失或自动重发任务。

## ADDED Requirements

### Requirement: 分阶段切换流程
会话内手动切换账号 SHALL 依次经过 prepare、等待空闲、stop、launch（注入目标 Profile）、resume（Provider 支持时）、verify、commit 各阶段；每个阶段的进入与结果 MUST 作为事件记录到该 Thread，只有 commit 成功后 Thread 的当前账号才变为目标 Profile。

#### Scenario: 成功切换并保留原生会话
- **WHEN** 用户在空闲的 Codex 会话中切换到同 Host 的另一个 Profile，且 Provider 支持 resume
- **THEN** 系统依次完成各阶段，新 NativeSession 记录目标 Profile，Thread 历史连续

#### Scenario: 等待运行中的 turn
- **WHEN** 用户在 turn 进行中请求切换
- **THEN** 系统停留在等待空闲阶段直到 turn 结束，不中断该 turn；用户可取消切换

### Requirement: 切换只能在同 Host 同 Provider 内进行
系统 SHALL 只允许切换到与当前会话同 Host、同 Provider 且已登录的 Profile；目标不满足时 MUST 在 prepare 阶段以结构化错误码拒绝，不改变会话状态。

#### Scenario: 目标未登录
- **WHEN** 用户选择一个登录状态无效的 Profile 作为切换目标
- **THEN** 切换在 prepare 阶段被拒绝，原会话不受影响

### Requirement: 失败回滚
launch、resume 或 verify 阶段失败时，系统 SHALL 回滚：以原 Profile 恢复原 native session（若可恢复），Thread 的账号保持不变，并记录失败阶段与原因码。

#### Scenario: verify 失败回滚
- **WHEN** 以目标 Profile 启动后身份验证不符
- **THEN** 系统停止新进程，以原 Profile 恢复会话，Thread 账号仍为原 Profile

### Requirement: 无法保留原生会话时经 Handoff 延续
当 Provider 不支持跨账号 resume 或 resume 失败而用户选择继续切换时，系统 SHALL 以目标 Profile 新建 native session，并以 Handoff 引用原会话的摘要与关键消息；保留原生会话 MUST NOT 被当作硬性保证。

#### Scenario: 走 Handoff 新建会话
- **WHEN** Claude Code 会话切换账号时 resume 失败，用户选择继续
- **THEN** 同一 Thread 下产生新的 NativeSession，首个输入为引用原会话的 Handoff

### Requirement: 无法恢复时标记 needs_attention
回滚也失败时，系统 SHALL 将 Thread 标记为 needs_attention 并附原因码，相关任务不再派发新 turn；系统 MUST NOT 自动重发原任务或原消息。

#### Scenario: 回滚失败
- **WHEN** 切换失败且原 native session 也无法恢复
- **THEN** Thread 显示 needs_attention，用户可选择经 Handoff 新建会话或放弃，原任务未被自动重发

### Requirement: 切换命令幂等
切换请求 SHALL 携带幂等 ID；同一 Thread 同时只允许一个进行中的切换，重复请求返回进行中切换的状态。

#### Scenario: 重复点击切换
- **WHEN** 用户连续两次以相同幂等 ID 提交切换
- **THEN** 只执行一次切换流程
