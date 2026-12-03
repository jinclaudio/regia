# Spec Delta

## Purpose

定义 herdr-core 模式与纯 SSH 模式下 Agent 的运行位置、远程文件与 Diff、Worktree、权限请求、断线与任务历史的行为差异，并要求系统如实标注能力而不静默模拟。

## ADDED Requirements

### Requirement: Workspace 能力声明
每个 Workspace SHALL 根据其 Host 连接方式对外声明能力集合，至少包括：结构化 Agent 事件、远端 Agent、实时 Diff、Worktree 隔离、断线后继续、远程精确文件编辑。UI MUST 对能力受限的 Workspace 加以标注，被隐藏或禁用的操作 MUST 说明原因。

#### Scenario: 纯 SSH Workspace 标注受限
- **WHEN** 用户打开一个 `ssh_only` Host 上的 Workspace
- **THEN** UI 标注其为受限模式，Worktree 相关操作被禁用并显示原因 `capability_unsupported_in_mode`

### Requirement: 不支持的步骤自动跳过
在能力受限的 Workspace 中，系统 SHALL 自动跳过当前模式不支持的步骤（如创建 Worktree），并在 Thread 中记录一条带原因码的跳过事件；MUST NOT 静默模拟该能力。

#### Scenario: 纯 SSH 下跳过 Worktree
- **WHEN** 在 `ssh_only` Workspace 中启动一个默认需要 Worktree 的写任务
- **THEN** 任务在原目录运行，Thread 中出现"已跳过 Worktree"事件及原因码

### Requirement: herdr-core 模式下的 Agent 运行位置
在 `herdr_core` Workspace 中，系统 SHALL 支持两类 Agent：在本地运行、通过 hc 远程执行与远程文件操作作用于远端目录的原生 Adapter Agent；以及以 TUI 形式运行在远端 hc 持久终端中的远端 Agent。远端 TUI Agent MUST NOT 被声称提供结构化事件。

#### Scenario: 启动远端 TUI Agent
- **WHEN** 用户在 `herdr_core` Workspace 中选择"在远端运行"启动 Claude Code
- **THEN** 远端出现一个运行该 Agent 的 hc 终端，客户端以内嵌终端显示，Thread 标注为终端会话

### Requirement: herdr-core 模式下远端 TUI Agent 的状态
远端 TUI Agent 的运行状态 SHALL 只来自程序主动发出的 OSC 7501 状态报告（idle、working、done、blocked、error）。未收到报告时状态 MUST 显示为未知，系统 MUST NOT 通过识别屏幕文本推断状态。

#### Scenario: 无状态报告时显示未知
- **WHEN** 某远端 TUI Agent 未发出任何 OSC 7501 报告
- **THEN** 其状态显示为"未知"，而不是"运行中"或"空闲"

#### Scenario: blocked 状态提示用户
- **WHEN** 远端 TUI Agent 报告 blocked
- **THEN** UI 提示需要用户处理，并提供打开终端的入口；系统不代替用户回应

### Requirement: herdr-core 模式下的远程文件操作与 Diff
在 `herdr_core` Workspace 中，本地 Agent 对远端文件的读、写与精确编辑 SHALL 通过 hc 远程文件操作完成；精确编辑 MUST 原子化（多处替换全部成功或全部不生效）。远端 Diff SHALL 通过 hc 远程执行 git 获取。

#### Scenario: 本地 Agent 修改远端文件
- **WHEN** 本地 Agent 在 `herdr_core` Workspace 中对远端文件做两处替换，其中一处旧文本不存在
- **THEN** 两处替换都不生效，Agent 收到编辑失败结果

#### Scenario: 查看远端 Diff
- **WHEN** 用户在 `herdr_core` Workspace 中打开 Changes
- **THEN** 显示远端工作目录当前的 git diff

### Requirement: herdr-core 模式下的长命令
在 `herdr_core` Workspace 中，预期超过远程单次执行时限的命令 SHALL 在远端 hc 后台终端中运行，SSH 断开 MUST NOT 中断它们；重连后用户 MUST 能查看其输出与退出状态。

#### Scenario: 断开 SSH 后远端长命令继续
- **WHEN** 远端后台终端中的构建命令运行期间本地 SSH 断开 5 分钟后重连
- **THEN** 构建在远端持续运行，重连后可查看完整输出与最终退出码

### Requirement: herdr-core 模式下的任务历史位置
`herdr_core` Workspace 的 Thread 与事件 SHALL 保存在本地 daemon；远端 TUI Agent 的屏幕历史保存在远端 hc 终端中，Thread MUST 记录对应的 hc 终端地址以便重新 attach 与读取。

#### Scenario: 读取远端 TUI Agent 结果
- **WHEN** 远端 TUI Agent 报告 done
- **THEN** 用户可从 Thread 中读取该终端的屏幕与历史文本

### Requirement: 纯 SSH 模式下的 Agent 与文件操作
在 `ssh_only` Workspace 中，Agent SHALL 在本地运行，对远端的操作 MUST 通过系统 OpenSSH 执行的 shell 命令完成；Agent 的原生权限请求 MUST 照常透传，其内容表现为整条 ssh 命令。

#### Scenario: 本地 Agent 通过 SSH 修改远端文件
- **WHEN** 本地 Agent 在 `ssh_only` Workspace 中修改远端文件
- **THEN** 修改经 ssh 命令完成，若 Agent 权限模式要求审批，审批内容显示完整 ssh 命令

### Requirement: 纯 SSH 模式下的 Diff 与断线语义
`ssh_only` Workspace SHALL 在任务结束后通过 ssh 执行 git diff 获取远端变更。长命令随 SSH 断开而中断，系统 MUST 将受影响的运行标记为 interrupted 并记录原因码，MUST NOT 声称远端命令仍在继续。

#### Scenario: 任务结束后查看远端 Diff
- **WHEN** `ssh_only` Workspace 中的任务结束
- **THEN** Changes 中显示经 ssh 获取的远端 git diff

#### Scenario: SSH 断开中断命令
- **WHEN** `ssh_only` Workspace 中长命令运行时 SSH 断开
- **THEN** 该运行被标记为 interrupted，原因码为 `ssh_disconnected`

### Requirement: 纯 SSH 模式下同目录写任务串行
在 `ssh_only` Workspace 中，同一远程目录上的 Agent 运行 SHALL 默认视为写任务并串行执行；只有用户显式标注为"只读"的运行可并行（该标注仅为调度约定，不提供权限保证）。后到的写任务 MUST 排队并显示等待原因。

#### Scenario: 第二个写任务排队
- **WHEN** 同一 `ssh_only` Workspace 已有一个写任务运行时提交第二个未标注只读的运行
- **THEN** 第二个运行显示为排队，原因码为 `serialized_remote_dir`，前一运行结束后自动开始

#### Scenario: 只读标注的运行可并行
- **WHEN** 已有写任务运行时，用户提交一个标注为只读的运行
- **THEN** 该运行立即开始，不排队

### Requirement: 本地运行的 Agent 作用于客户 Host 时使用客户账号
当 Agent 在本地运行但作用于客户 Host 的 Workspace（`herdr_core` 的本地原生 Agent、`ssh_only`）时，系统 SHALL 只使用该 Client 专属的 Agent 配置目录（Claude Code 的 CLAUDE_CONFIG_DIR、Codex 的 CODEX_HOME，按 Client 与 Provider 各一个，由用户自行登录客户账号）启动 Agent，并清除继承的 Provider API Key 环境变量；MUST NOT 回退到用户的全局登录状态或其他 Client 的配置目录。未配置或未登录时 MUST 拒绝启动并返回 `client_account_required`。用户若想在客户工作中使用自己的账号，须自行在该 Client 的配置目录中登录，系统不做判断。

#### Scenario: 客户账号未配置
- **WHEN** 用户在某客户的 `ssh_only` Workspace 新建 Codex 会话，而该 Client 尚未配置 Codex 配置目录
- **THEN** 系统拒绝启动并返回 `client_account_required`，不使用用户全局登录的 Codex

#### Scenario: 使用客户配置目录启动
- **WHEN** 该 Client 已配置并登录 Claude Code 配置目录，用户在其 `herdr_core` Workspace 启动本地 Claude Code 会话
- **THEN** Agent 进程的 CLAUDE_CONFIG_DIR 指向该 Client 的目录，环境中不含继承的 API Key

### Requirement: 所有模式不额外确认写操作
所有连接模式下，写操作 SHALL 只按 Agent 自身的原生权限模式执行；编排层与连接层 MUST NOT 增加额外的确认或拦截。

#### Scenario: herdr-core 模式下写文件无额外确认
- **WHEN** 权限模式为自动批准的本地 Agent 通过 hc 写远端文件
- **THEN** 写入直接执行，系统不弹出额外确认
