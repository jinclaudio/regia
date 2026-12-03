# Spec Delta

## Purpose

定义 Host 的注册、身份、连接方式与连接生命周期，使客户端能安全地同时连接本地与多个远端 Host，并在断线后按 Host 补齐事件。

## ADDED Requirements

### Requirement: 四种连接方式
每个 Host SHALL 记录恰好一种连接方式：`local`（本机 daemon，Unix socket）、`daemon_ssh`（远端 daemon 由 hc 托管，经 SSH stdio 连接）、`herdr_core`（远端只有 hc，无本项目 daemon）、`ssh_only`（远端无任何安装，经系统 OpenSSH 执行命令）。Host 的连接方式 MUST 在状态栏与 Hosts 页显示。

#### Scenario: 状态栏显示连接方式
- **WHEN** 用户打开某 `herdr_core` Host 上的 Workspace
- **THEN** 底部状态栏显示该 Host 名称与连接方式 herdr-core

### Requirement: 连接方式推荐优先级
添加远端 Host 时，系统 SHALL 按 Daemon over SSH > herdr-core > 纯 SSH 的优先级探测并推荐连接方式：能安装并运行 daemon 时推荐 `daemon_ssh`；否则能运行 hc 时推荐 `herdr_core`；否则为 `ssh_only`。用户 MUST 能看到每一级未被采用的原因（错误码），并可显式选择更低一级。

#### Scenario: 无法安装 daemon 时降级
- **WHEN** 远端 hc 可用但 daemon 二进制因架构不受支持而无法安装
- **THEN** 系统推荐 `herdr_core`，并显示 `daemon_arch_unsupported` 作为未采用 `daemon_ssh` 的原因

#### Scenario: 用户显式选择纯 SSH
- **WHEN** 探测结果推荐 `daemon_ssh`，用户选择 `ssh_only`
- **THEN** Host 以 `ssh_only` 保存，远端不安装 hc 或 daemon

### Requirement: Host key 严格校验
所有 SSH 连接 SHALL 复用系统 OpenSSH 的 ssh config、known_hosts、SSH agent、ProxyJump、端口与 IdentityFile。系统 MUST NOT 自动接受未知或已变化的 Host key；未知 Host key MUST 先向用户展示指纹并由用户确认后才写入 known_hosts，已变化的 Host key MUST 拒绝连接并返回 `host_key_mismatch`。

#### Scenario: 已变化的 Host key 被拒绝
- **WHEN** 远端 Host key 与 known_hosts 中记录不一致
- **THEN** 连接被拒绝，返回错误码 `host_key_mismatch`，不建立任何 hc 或 daemon 会话

#### Scenario: 未知 Host key 需用户确认
- **WHEN** 首次连接一台 known_hosts 中没有记录的服务器
- **THEN** 系统展示其 Host key 指纹，用户确认前不发送任何命令；用户拒绝则连接终止

#### Scenario: 复用跳板配置
- **WHEN** ssh config 中某 Host 配置了 ProxyJump
- **THEN** 系统经该跳板完成连接，无需在本项目中重复配置

### Requirement: Host 身份与去重
每个 `local` 与 `daemon_ssh` Host SHALL 具有由其 daemon 持有的身份公钥，客户端连接时 MUST 验证该身份。多个连接配置指向同一已验证身份时，系统 MUST 将其视为同一 Host 去重，不重复显示其 Workspace 与 Thread。

#### Scenario: 两个别名指向同一 daemon
- **WHEN** 用户用两个不同 ssh 别名添加了同一台服务器上的同一 daemon
- **THEN** 系统识别为同一 Host 身份，提示合并，合并后只显示一份 Workspace 与 Thread

#### Scenario: daemon 身份变化
- **WHEN** 已保存 Host 的 daemon 身份公钥与记录不一致
- **THEN** 客户端拒绝使用该连接并返回 `host_identity_changed`，等待用户确认

### Requirement: 多 Host 并行连接与切换
客户端 SHALL 同时保持与多个 Host 的连接，各 Host 的连接、重连与事件流互不阻塞。任一 Host 断开或超时 MUST NOT 影响其他 Host 的流式输出与 UI 响应。

#### Scenario: 两个 Host 同时运行 Agent
- **WHEN** 本地 Host 与一个远端 Host 上各有一个 Agent 在流式输出
- **THEN** 两个 Thread 的输出都实时显示，切换查看不丢输出

#### Scenario: 一个 Host 断线不影响其他
- **WHEN** 远端 Host 的 SSH 连接中断
- **THEN** 该 Host 显示为离线并开始重连，本地 Host 上的 Thread 输出不受影响

### Requirement: 按 Host 的事件游标与补发
客户端 SHALL 为每个 Host 独立保存最后确认的 `host_seq` 游标。与 `local` 或 `daemon_ssh` Host 重连后，客户端 MUST 从该游标之后请求补发事件，补发结果 MUST 无缺失、无重复。

#### Scenario: 断线重连补发事件
- **GIVEN** 远端 daemon 上 Agent 持续运行，客户端在 `host_seq=120` 时断线
- **WHEN** 客户端在 daemon 产生到 `host_seq=180` 后重连
- **THEN** 客户端收到 121 到 180 的全部事件，各 Thread 按 `thread_seq` 顺序渲染且无重复

### Requirement: 按 Host 的命令去重
客户端发往某 Host 的有副作用命令 SHALL 携带幂等 ID，去重范围按 Host 管理。daemon 收到同一 Host 范围内重复的幂等 ID 时 MUST 返回首次执行的结果而不重复执行。

#### Scenario: 重连后重发命令不重复执行
- **WHEN** 客户端在发出"发送消息"命令后断线，重连后以同一幂等 ID 重发
- **THEN** daemon 只追加一次用户消息，并返回首次执行的结果

### Requirement: 远端 daemon 部署
对选择 `daemon_ssh` 的 Host，系统 SHALL 检测远端 OS、CPU 架构、ABI、可用磁盘与已装 daemon 版本，经用户确认后上传带哈希校验的版本化 daemon 二进制并原子安装。首版 MUST 支持 Linux x86_64 与 aarch64；哈希不匹配 MUST 中止安装并保留原版本。已装且兼容的 daemon MUST 直接复用。

#### Scenario: 哈希校验失败
- **WHEN** 上传后远端二进制哈希与发布清单不一致
- **THEN** 安装中止，返回 `daemon_hash_mismatch`，远端原有 daemon 版本保持可用

#### Scenario: 复用已有 daemon
- **WHEN** 远端已安装与客户端协议兼容的 daemon
- **THEN** 系统跳过上传，直接连接

### Requirement: 远端 daemon 升级与回滚
系统 SHALL 支持对 `daemon_ssh` Host 升级 daemon：升级前保留旧版本，新版本启动后完成协议版本协商与健康检查才视为成功；任一步失败 MUST 回滚到旧版本并恢复其运行。系统 MUST 提供手动卸载命令，但不提供自动离场清理流程。

#### Scenario: 升级后协商失败自动回滚
- **WHEN** 新版 daemon 启动后与客户端协议版本协商失败
- **THEN** 系统停止新版本、恢复旧版本运行，并显示 `daemon_upgrade_rolled_back`

### Requirement: 远端 daemon 常驻
`daemon_ssh` Host 上的 daemon SHALL 以 SSH 登录用户身份常驻运行；关闭桌面客户端或断开 SSH MUST NOT 结束 daemon 或其管理的 Agent 进程。daemon 重启后，无法恢复的运行中任务 MUST 被标记为 interrupted 并保留历史。

#### Scenario: 关闭桌面后远端 Agent 继续
- **WHEN** 远端 Agent 运行中用户关闭桌面客户端，10 分钟后重新打开
- **THEN** 该 Agent 期间的输出全部可见，若仍在运行则继续流式显示

#### Scenario: daemon 重启标记不可恢复任务
- **WHEN** 远端 daemon 被重启且某运行中会话的 Provider 不支持恢复
- **THEN** 该 Thread 被标记为 interrupted，原因记录为可本地化的错误码，历史完整保留

### Requirement: 远端 Agent 检测
连接远端 Host 后，系统 SHALL 检测该 Host 上已安装的 Agent、版本、登录状态与能力，并在 Hosts 页展示；缺失或未登录时 MUST 给出可本地化的提示，远端 Agent 使用该服务器上客户自己的账号，MUST NOT 从本地复制凭据到远端。

#### Scenario: 远端 Agent 未登录
- **WHEN** 远端已安装 Codex 但未登录
- **THEN** Hosts 页显示 Codex 版本与 `provider_not_logged_in` 状态，且不尝试使用本地凭据

### Requirement: 连接诊断
Hosts 页 SHALL 为每个 Host 提供连接诊断，显示各阶段（SSH、Host key、hc、daemon、协议协商）的结果与错误码；诊断原文 MUST 保持原文不翻译，且 MUST 对 token 与环境变量秘密脱敏。

#### Scenario: 诊断定位失败阶段
- **WHEN** SSH 登录成功但远端 daemon 未运行
- **THEN** 诊断显示 SSH 与 Host key 阶段成功、daemon 阶段失败及其错误码
