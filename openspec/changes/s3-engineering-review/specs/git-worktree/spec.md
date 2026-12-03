# Spec Delta

## Purpose

为每个写任务提供独立的 Git Worktree，使并行写任务的变更互不干扰、可按任务审查与合并；在不支持 Worktree 的连接模式下自动降级。Worktree 只是 Git 变更隔离，不是 OS 沙箱。

## ADDED Requirements

### Requirement: 写任务在独立 Worktree 中运行
当 Workspace 的连接模式为 Local 或 Daemon over SSH 且 Workspace 位于 Git 仓库内时，系统 SHALL 为每个写任务的每个 attempt 创建独立的 Worktree，包含唯一分支名、base commit 与所属 task_id，并让该 attempt 的 Agent 以该 Worktree 为工作目录启动。两个并行写任务 MUST NOT 共享同一 Worktree。

#### Scenario: 两个并行写任务隔离
- **WHEN** Coordinator 在同一 Workspace 下并行创建两个 Implementer 任务
- **THEN** 系统为两者分别创建 Worktree，路径与分支互不相同，且各自记录相同或各自指定的 base commit
- **AND** 一个任务修改的文件不出现在另一个任务的工作目录中

#### Scenario: Worktree 记录可查询
- **WHEN** 客户端查询某个 TaskAttempt
- **THEN** 返回结果包含 worktree_id，且对应 Worktree 记录包含 workspace_id、path、branch、base_commit、task_id

### Requirement: 只读角色任务不强制创建 Worktree
系统 SHALL 依据任务声明的工作模式（写 / 审查 / 不需要 Worktree）决定是否创建 Worktree；该判定只用于变更隔离，MUST NOT 被当作权限限制，Agent 的实际能力仍由其原生权限模式决定。

#### Scenario: Finder 任务不创建 Worktree
- **WHEN** 创建一个声明为不需要 Worktree 的 Finder 任务
- **THEN** 该 attempt 的 worktree_id 为空，Agent 在 Workspace 根目录启动
- **AND** 系统不对该 Agent 的写操作做任何拦截

### Requirement: Reviewer 在同一提交的独立 Worktree 中审查
审查任务 SHALL 在一个新的独立 Worktree 中运行，该 Worktree 检出被审查 attempt 的确切提交；审查 Worktree MUST NOT 与实现任务的 Worktree 相同。

#### Scenario: 审查检出同一提交
- **WHEN** 为某个已产出提交 C 的实现任务创建审查任务
- **THEN** 审查 attempt 的 Worktree 的 HEAD 等于 C，且路径不同于实现 attempt 的 Worktree

### Requirement: 受限连接模式自动跳过 Worktree
当 Workspace 的连接模式为 herdr-core 或纯 SSH 时，系统 SHALL 跳过 Worktree 创建且不使任务失败，并在任务记录中写入结构化的跳过原因码；UI MUST 标注该 Workspace 不提供 Worktree 隔离。

#### Scenario: 纯 SSH Workspace 中的写任务
- **WHEN** 在纯 SSH 模式的 Workspace 中创建写任务
- **THEN** 任务直接在 Workspace 目录运行，worktree_id 为空，记录跳过原因码
- **AND** 任务状态不因缺少 Worktree 而变为 failed

#### Scenario: 非 Git 目录
- **WHEN** Workspace 不在 Git 仓库内且创建写任务
- **THEN** 系统跳过 Worktree 并记录对应的跳过原因码

### Requirement: 纯 SSH 下同目录写任务串行
在纯 SSH 模式下，针对同一远程目录的写任务 SHALL 串行执行：后到的写任务进入 queued 并带等待原因，直到前一写任务进入终态。

#### Scenario: 第二个写任务排队
- **WHEN** 纯 SSH Workspace 中已有一个写任务 running，又提交第二个写任务
- **THEN** 第二个任务保持 queued 并带"等待同目录写任务"原因码，第一个任务进入终态后它才开始运行

### Requirement: Worktree 保留与清理
系统 SHALL 在任务进入终态后保留其 Worktree 与分支，直到变更被合并或被用户放弃；清理 MUST 由用户操作或合并完成触发，MUST NOT 删除含未提交变更的 Worktree，除非用户显式确认丢弃。取消任务不自动删除已产生的文件变更。

#### Scenario: 取消任务后保留变更
- **WHEN** 用户取消一个已修改文件的写任务
- **THEN** 其 Worktree 与文件变更保留，可在 Changes 中查看

#### Scenario: 含未提交变更时拒绝清理
- **WHEN** 用户请求清理一个含未提交变更的 Worktree 且未确认丢弃
- **THEN** 系统拒绝并返回结构化错误码，Worktree 保持不变
