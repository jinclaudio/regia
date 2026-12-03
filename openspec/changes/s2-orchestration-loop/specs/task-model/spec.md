# Spec Delta

## Purpose

定义编排单元 Task 与其执行记录 TaskAttempt 的层级、状态机、依赖、取消、重试、结果回传与防失控上限，使委派过程可观察、可控制、可恢复。

## ADDED Requirements

### Requirement: Task 层级唯一权威
Task 的父子关系 SHALL 只由 `Task.parent_id` 表达；Thread MUST NOT 携带父子关系。根任务的深度为 0，子任务深度为父任务深度加 1。一个 Task 与其父任务 MUST 属于同一 Client 与同一 Host。

#### Scenario: 子任务深度
- **WHEN** 深度为 1 的任务委派一个子任务
- **THEN** 新任务的 parent_id 指向委派者，深度为 2

#### Scenario: 拒绝跨 Host 子任务
- **WHEN** 委派请求的目标 Workspace 位于与父任务不同的 Host
- **THEN** 委派被拒绝并返回 `cross_host_delegation_unsupported`

### Requirement: Attempt 运行在独立 Thread
Task 的每次执行 SHALL 产生一个 TaskAttempt（attempt_no 从 1 递增），每个 attempt MUST 运行在一个 Thread 中，该 Thread 的创建者标记为 task。

#### Scenario: 首次执行
- **WHEN** 一个新任务开始运行
- **THEN** 产生 attempt_no=1 的 TaskAttempt，并新建一个 created_by=task 的 Thread

### Requirement: 任务状态机
Task SHALL 处于 queued、waiting_dependency、running、waiting_permission、interrupted、succeeded、failed、cancelled 之一。允许的转换：queued→waiting_dependency/running/cancelled；waiting_dependency→running/failed/cancelled；running→waiting_permission/interrupted/succeeded/failed/cancelled；waiting_permission→running/cancelled/failed；interrupted→running/failed/cancelled。其他转换 MUST 被拒绝。

#### Scenario: 非法转换被拒绝
- **WHEN** 试图将已 succeeded 的任务改为 running
- **THEN** 操作被拒绝并返回 `task_invalid_transition`

#### Scenario: 等待权限
- **WHEN** 运行中任务的 Agent 发出原生权限请求
- **THEN** 任务进入 waiting_permission，用户决定后回到 running

### Requirement: 终态显式记录原因
任务进入 succeeded、failed、cancelled 或 interrupted 时 SHALL 记录稳定原因码与结构化参数（如 `timeout`、`cancelled_by_user`、`cancelled_by_parent`、`dependency_failed`、`provider_error`、`daemon_restarted`）。原因 MUST 可在 UI 中本地化显示，MUST NOT 为空。

#### Scenario: 超时失败原因
- **WHEN** 任务运行超过其超时
- **THEN** 任务进入 failed，原因码为 `timeout`，参数包含超时时长

### Requirement: 依赖与阻断
Task SHALL 可声明对同一根任务树内其他 Task 的依赖。依赖未全部成功时任务处于 waiting_dependency；任一依赖 failed 或 cancelled 时，下游任务默认 MUST 进入 failed（原因 `dependency_failed`）。用户 MUST 能重试失败的依赖，或显式跳过该依赖使下游继续。依赖 MUST NOT 成环。

#### Scenario: 依赖失败阻断下游
- **WHEN** 任务 B 依赖任务 A，A 失败
- **THEN** B 进入 failed，原因 `dependency_failed`，参数指向 A

#### Scenario: 显式跳过依赖
- **WHEN** 用户对上述 B 选择"跳过依赖 A"并重新运行
- **THEN** B 开始运行，跳过操作与操作者记录在 B 的时间线中

#### Scenario: 拒绝循环依赖
- **WHEN** 委派请求的依赖会形成环
- **THEN** 委派被拒绝并返回 `task_dependency_cycle`

### Requirement: 取消语义
取消一个 Task SHALL 停止其当前 attempt 的 Agent 回合，并默认取消其全部未终止的后代任务（原因 `cancelled_by_parent`）。取消 MUST NOT 删除或回滚已产生的文件变更。

#### Scenario: 取消父任务
- **WHEN** 用户取消一个有两个运行中子任务的父任务
- **THEN** 父任务与两个子任务都进入 cancelled，子任务原因为 `cancelled_by_parent`，工作区中已修改的文件保持不变

### Requirement: 重试产生新 attempt
重试 Task SHALL 创建新的 TaskAttempt，默认新建 Thread，并以 Handoff 引用上一次 attempt 的 Thread。重试 MUST NOT 自动重放上一次 attempt 中有副作用的动作，只把上一次的结果与状态作为上下文提供。

#### Scenario: 重试失败任务
- **WHEN** 用户重试一个 attempt_no=1 已失败的任务
- **THEN** 产生 attempt_no=2 与新 Thread，新 Thread 的首条上下文为引用第 1 次 attempt 的 Handoff

### Requirement: 结构化结果回传
子任务成功结束时 SHALL 产生结构化结果，至少包含：摘要、文件引用、证据、未解决问题；结果 MUST 可被父任务通过任务查询读取，并作为 Artifact 记录来源（task_id、attempt）。Agent 未给出结构化结果时，系统 MUST 以最后一条回答作为摘要并标记为非结构化。

#### Scenario: 父任务读取子任务结果
- **WHEN** Finder 子任务成功结束
- **THEN** Coordinator 查询该任务可得到摘要、文件引用、证据与未解决问题，且结果带有来源 attempt

### Requirement: 递归深度上限
系统 SHALL 限制子任务最大深度，默认 2，可配置。超出上限的委派 MUST 被拒绝并返回 `task_depth_exceeded`，不创建任务。

#### Scenario: 超出深度
- **WHEN** 默认配置下深度为 2 的任务尝试委派子任务
- **THEN** 委派被拒绝并返回 `task_depth_exceeded`

### Requirement: 并发上限
系统 SHALL 限制每个根任务树内同时处于 running 或 waiting_permission 的任务数，默认 3，可配置。超出上限的任务 MUST 保持 queued 并显示排队原因，有空位时按创建顺序开始。

#### Scenario: 第四个子任务排队
- **WHEN** 同一根任务下已有 3 个任务在运行时再委派一个子任务
- **THEN** 新任务处于 queued，原因 `concurrency_limit`，任一运行中任务结束后它自动开始

### Requirement: 超时上限
每个 Task attempt SHALL 有超时，默认 20 分钟，可按角色或委派请求配置。等待用户权限决定的时间 MUST NOT 计入超时。超时后系统 MUST 取消该 attempt 的 Agent 回合并将任务标记为 failed（原因 `timeout`）。

#### Scenario: 等待权限不计时
- **WHEN** 超时 20 分钟的任务在第 5 分钟进入 waiting_permission 并等待 30 分钟后获批
- **THEN** 任务不会因超时失败，从获批时刻继续计时

### Requirement: 一键停止
系统 SHALL 提供一键停止，取消当前 Host 上全部未终止任务（或按 Client 范围），原因为 `stopped_all_by_user`；MUST NOT 停止不属于任何任务的手动会话。

#### Scenario: 一键停止不影响手动会话
- **WHEN** 有两个运行中任务和一个用户手动聊天的 Thread 时用户点击一键停止
- **THEN** 两个任务进入 cancelled，手动 Thread 继续运行

### Requirement: 重启恢复
daemon 重启后，系统 SHALL 检查每个 running 或 waiting_permission 任务的 Agent 会话是否可恢复；不可恢复的 MUST 标记为 interrupted（原因 `daemon_restarted`）并保留历史，MUST NOT 自动重新执行。

#### Scenario: 重启后标记中断
- **WHEN** daemon 在任务运行中被强制退出后重启，且该 Provider 不能恢复运行中回合
- **THEN** 任务处于 interrupted，原因 `daemon_restarted`，用户可选择重试或取消

### Requirement: 手动委派
用户 SHALL 能在 UI 中手动创建子任务（选择角色、目标 Workspace、目标、上下文引用与依赖），其行为与经 MCP 委派一致并受相同上限约束，供无法注入 MCP 的 Agent 使用。

#### Scenario: 为不支持 MCP 的 Agent 手动委派
- **WHEN** 用户在一个未注入编排 MCP 的 Thread 中通过角色选择器委派 Oracle 任务
- **THEN** 创建一个以该 Thread 所属任务为父任务（若有）的 Oracle 任务并开始运行

### Requirement: 任务事件可追溯
每次任务状态变化、委派、依赖跳过、取消与结果回传 SHALL 作为事件写入所属 Host 的事件日志并分配 `host_seq`，客户端重连后 MUST 能按游标补发。

#### Scenario: 重连后补齐任务状态
- **WHEN** 客户端断线期间子任务从 running 变为 succeeded
- **THEN** 重连补发后任务树显示 succeeded 及其结果
