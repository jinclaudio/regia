# Spec Delta

## Purpose

定义 Handoff：在 Thread 之间、任务重试之间传递上下文的结构化交接记录，包括其 schema、创建者、引用有效性与语言规则，确保交接可审阅、可追溯且不跨越客户边界。

## ADDED Requirements

### Requirement: Handoff 结构
Handoff SHALL 包含：id、source_thread_id、可选 target_thread_id、created_by（user / task / agent 之一）、goal、summary、decisions 列表、open_questions 列表、references 列表、constraints 列表、client_id。每个 reference MUST 包含 kind（message / file / artifact / commit 之一）、ref，可选 excerpt。缺少必填字段的 Handoff MUST 被拒绝（`handoff_invalid`）。

#### Scenario: 创建合法 Handoff
- **WHEN** 用户从 Thread A 创建包含目标、摘要与两条文件引用的 Handoff
- **THEN** Handoff 被保存，created_by 为 user，client_id 与 Thread A 相同

#### Scenario: 非法 kind 被拒绝
- **WHEN** Agent 提交的 Handoff 中某个 reference 的 kind 为 url
- **THEN** 提交被拒绝并返回 `handoff_invalid`，参数指出非法字段

### Requirement: 摘要长度建议
系统 SHALL 对 summary 采用建议长度上限（默认约 2k tokens，可配置）。超出时系统 MUST 提示并保留完整内容，MUST NOT 静默截断。

#### Scenario: 摘要过长
- **WHEN** Agent 生成的 summary 超过建议上限
- **THEN** Handoff 被保存并带有 `summary_over_limit` 提示，UI 显示该提示

### Requirement: 客户边界
Handoff 的 source、target 与全部 references SHALL 属于同一 Client。引用其他 Client 对象的 Handoff MUST 被拒绝（`client_boundary_violation`）。

#### Scenario: 引用其他客户的消息
- **WHEN** 创建 Handoff 时引用了另一 Client 的 Thread 中的消息
- **THEN** 创建被拒绝并返回 `client_boundary_violation`

### Requirement: 引用失效处理
被引用对象被删除或不可达时，系统 SHALL 保留该 reference 的 excerpt（若有），并把该引用标记为 invalid；MUST NOT 删除该引用或使整个 Handoff 不可用。

#### Scenario: 被引用文件已删除
- **WHEN** 查看一条 Handoff，其引用的文件已从工作区删除
- **THEN** 该引用显示为失效并展示保存的摘录，其余字段正常显示

### Requirement: 用于新 Thread 与重试
从 Handoff 新建 Thread 时，系统 SHALL 把 Handoff 的结构化内容作为新 Thread 的首个上下文，并把 target_thread_id 设为新 Thread；任务重试时系统 MUST 自动创建 created_by=task 的 Handoff，引用上一次 attempt 的 Thread 与结果。

#### Scenario: 从 Handoff 新建 Thread
- **WHEN** 用户在 Handoff 视图中选择"在新 Thread 中继续"
- **THEN** 新 Thread 创建，首条上下文为该 Handoff，Handoff 的 target_thread_id 指向新 Thread

### Requirement: 摘要语言跟随角色
由 Agent 生成的 Handoff 摘要 SHALL 使用目标角色（无角色时为生成者角色）的指令语言；用户手写的 Handoff 不受此限制。Handoff MUST 记录其内容语言。

#### Scenario: 英文角色生成摘要
- **WHEN** 界面为中文、Reviewer 指令语言为 English 时，任务为 Reviewer 生成交接
- **THEN** Handoff 摘要为英文，内容语言字段为 en

### Requirement: 可审阅与可编辑
Handoff 在被用于启动新 Thread 前 SHALL 可由用户查看与编辑；由任务自动创建并立即使用的 Handoff MUST 在任务时间线中可查看。Handoff 一旦被某 Thread 使用，其内容 MUST NOT 再被修改。

#### Scenario: 已使用的 Handoff 不可修改
- **WHEN** 用户尝试编辑已被某 Thread 使用的 Handoff
- **THEN** 编辑被拒绝，UI 提供"复制为新 Handoff"

### Requirement: Composer 中引用 Thread
Composer SHALL 支持 `@thread` 引用：用户选择可见范围内的一个 Thread 并附上问题（可选）。发送时系统 MUST 以 read_thread（带 question）提取相关内容，把提取结果与消息引用作为上下文附在本条消息中，并在时间线中显示被引用的 Thread 与提取结果（可展开、可在发送前编辑或移除）。未附问题时 MUST 使用该 Thread 最新 Handoff 或自动摘要，而不是完整历史。

#### Scenario: 引用另一会话的结论
- **WHEN** 用户在新 Thread 中输入"按 @thread:架构设计 里定的 RBAC 方案实现后端"
- **THEN** 发送前显示从"架构设计"中提取的 RBAC 方案及引用；确认后该提取作为上下文随消息发出

#### Scenario: 跨 Client 引用不可选
- **WHEN** 用户在 Client A 的 Thread 中打开 `@thread` 选择器
- **THEN** 列表中不出现其他 Client 的 Thread
