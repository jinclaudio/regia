# Spec Delta

## Purpose

让用户按任务查看 Agent 产生的代码变更、驱动有上限的 Reviewer 整改循环、处理并行实现的合并冲突，并且只有在用户显式确认后才合并；默认不 push、不自动 merge。

## ADDED Requirements

### Requirement: 按任务的 Diff 与提交记录
系统 SHALL 为每个写任务 attempt 提供相对其 base commit 的 Diff、变更文件列表（新增 / 修改 / 删除 / 重命名）与提交记录，并作为该任务的 Artifact 可通过协议与编排 MCP 获取。

#### Scenario: 查看任务 Diff
- **WHEN** 用户在 Changes 面板选择一个已结束的实现任务
- **THEN** 显示该 attempt 相对 base commit 的 Diff、文件列表与提交列表

#### Scenario: 编排获取产物
- **WHEN** Coordinator 通过编排 MCP 请求某任务的产物
- **THEN** 返回包含 diff 与 commit 种类的 Artifact 引用，且不包含其他 Client 的产物

### Requirement: 变更归属
系统 SHALL 将每个文件变更与提交归属到产生它的 Task 与 TaskAttempt；在无 Worktree 的 Workspace 中，系统 MUST 以任务开始与结束时的 Diff 差异作为归属依据，并在并发写入导致归属不确定时标记为不确定而非猜测。

#### Scenario: Worktree 模式归属
- **WHEN** 两个并行写任务各自提交了变更
- **THEN** 每个提交只归属到产生它的 attempt

#### Scenario: 归属不确定
- **WHEN** 无 Worktree 的 Workspace 中某任务运行期间目录还被任务之外的进程修改
- **THEN** 该任务的变更归属标记为不确定，并附结构化原因码

### Requirement: 远端 Diff 获取方式随连接模式而定
系统 SHALL 按 Workspace 连接模式获取 Diff：daemon 模式由远端 daemon 实时追踪，herdr-core 模式经远程执行 git 获取，纯 SSH 模式在任务结束后经 SSH 执行 git 获取；获取失败 MUST 以结构化错误码呈现且不影响任务终态。

#### Scenario: 纯 SSH 任务结束后查看 Diff
- **WHEN** 纯 SSH Workspace 中的写任务结束
- **THEN** 系统经 SSH 获取远端 diff 并可在 Changes 中查看

### Requirement: Reviewer 整改循环有上限
Reviewer 审查发现问题时，系统 SHALL 生成引用审查结论的整改任务交给实现方；同一实现链的"审查—整改"轮数 MUST 受可配置上限约束（默认值在 Settings 中可配置），达到上限后系统停止自动生成整改任务，并将该链标记为需要用户决定。

#### Scenario: 审查不通过生成整改任务
- **WHEN** Reviewer 返回带问题列表的审查结果
- **THEN** 系统创建一个整改任务，其上下文引用审查结论与被审查提交

#### Scenario: 达到循环上限
- **WHEN** 整改轮数达到上限且最近一次审查仍不通过
- **THEN** 系统不再创建整改任务，该链进入需要用户决定的状态并带上限原因码

### Requirement: 合并冲突生成合并任务
当多个已通过审查的并行实现需要合并到同一目标分支且出现冲突时，系统 SHALL 生成一个合并任务，在独立 Worktree 中交给用户或角色配置指定的 Agent 处理；合并任务的结果 MUST 同样需要用户确认才能合并。

#### Scenario: 两个实现冲突
- **WHEN** 两个实现任务修改了同一文件的同一区域，用户请求合并二者
- **THEN** 系统创建一个合并任务，引用两个来源提交，结果以 Diff 形式等待用户确认

### Requirement: 合并必须经用户确认
系统 SHALL 只在用户对指定任务变更显式确认后执行合并；Agent、编排 MCP 与自动流程 MUST NOT 触发合并。确认请求 MUST 绑定确认时所见的提交，若提交在确认前发生变化则拒绝合并。

#### Scenario: 用户确认合并
- **WHEN** 用户在 Changes 面板确认合并某任务提交
- **THEN** 系统将该提交合并到 Workspace 目标分支，并记录确认者与时间

#### Scenario: Agent 尝试经编排合并
- **WHEN** 编排 MCP 调用方请求合并某任务变更
- **THEN** 系统拒绝并返回结构化错误码，不改变任何分支

#### Scenario: 确认后提交已变化
- **WHEN** 用户确认时绑定的提交与当前任务分支头不一致
- **THEN** 系统拒绝合并并提示重新查看 Diff

### Requirement: 默认不 push 不自动 merge
系统 SHALL 默认不执行任何 push，也不在任务成功后自动合并；该行为与 Agent 自身的权限模式无关，编排层不拦截 Agent 自行执行的 git 操作。

#### Scenario: 任务成功后不自动合并
- **WHEN** 实现任务与审查均成功
- **THEN** 目标分支保持不变，直到用户确认合并
- **AND** 系统未向任何远程仓库 push

### Requirement: 任务报告
合并完成或用户结束一条实现链后，系统 SHALL 生成任务报告 Artifact，包含参与任务、角色与 Agent、提交、审查轮数、验证结果引用与最终状态；报告只引用同一 Client 内的数据。

#### Scenario: 合并后生成报告
- **WHEN** 用户确认的合并完成
- **THEN** 根任务下出现一个 report 种类的 Artifact，列出上述字段
