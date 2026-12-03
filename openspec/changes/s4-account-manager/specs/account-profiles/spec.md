# Spec Delta

## Purpose

管理每个 Host 上各 Provider 的多个 Agent 账号，使不同账号可以独立授权、并行运行且互不影响，并保证凭据始终只由 Agent 自身保存，不进入本系统的任何存储或通道。

## ADDED Requirements

### Requirement: Host 本地账号注册表
每个 Host 的 daemon SHALL 维护本 Host 的 Account Profile 注册表，每个 Profile 至少包含 id、host_id、provider_id、alias、auth_kind、config_dir、status、created_at，可选 external_identity_ref；首版 MUST 支持 Claude Code 与 Codex，每个 Provider 可有多个 Profile。

#### Scenario: 同一 Provider 添加两个账号
- **WHEN** 用户在本地 Host 为 Codex 添加两个 Profile
- **THEN** 注册表中出现两个 host_id 相同、config_dir 不同的 Profile

### Requirement: Profile 生命周期操作
系统 SHALL 支持对 Profile 添加、独立授权、重命名、退出登录、删除、重新授权与查看身份；任一操作 MUST NOT 影响其他 Profile 的登录状态或其正在运行的 Agent 进程。授权流程由 Agent 自身完成，系统只在该 Profile 的配置目录环境下启动授权。

#### Scenario: 退出一个账号不影响其余
- **WHEN** 两个 Claude Code Profile 各自有运行中的会话，用户对其中一个执行退出登录
- **THEN** 另一个 Profile 的会话继续运行，登录状态不变

#### Scenario: 删除有绑定会话的 Profile
- **WHEN** 用户删除一个仍被运行中会话使用的 Profile
- **THEN** 系统拒绝并返回结构化错误码，列出占用的会话

### Requirement: 配置目录隔离与环境注入
系统 SHALL 为每个 Profile 使用独立配置目录（Claude Code 对应 CLAUDE_CONFIG_DIR，Codex 对应 CODEX_HOME），启动 Agent 进程时只向该进程注入所选 Profile 的环境变量，并移除可能覆盖身份的继承 API Key 环境变量；系统 MUST NOT 修改用户的全局登录状态或默认配置目录。

#### Scenario: 并行运行两个账号
- **WHEN** 两个 Codex Profile 同时各运行一个会话
- **THEN** 两个 Agent 进程的身份分别对应各自 Profile，查看身份返回不同结果

#### Scenario: 继承的 API Key 被清理
- **WHEN** daemon 自身环境中存在 Provider 的 API Key 变量，用户以某 Profile 启动会话
- **THEN** Agent 进程环境中不含该继承变量，身份为所选 Profile

### Requirement: 账号归属于 Host
Profile SHALL 只在其 host_id 对应的 Host 上使用；客户 Host 上的 Profile 属于该 Host 所在客户的隔离域。系统 MUST NOT 将凭据或配置目录从本地复制到远程 Host，也 MUST NOT 反向复制；本地 Host 的 Profile SHALL 带归属 owner（`self` 或某个 client_id）。Agent 在本地运行但作用于客户 Host 的连接模式（herdr-core 模式下的本地 Agent、纯 SSH）MUST 只使用 owner 为该 Client 的本地 Profile（由用户自行登录客户账号，承接 S1 的 Client 专属配置目录），MUST NOT 使用 owner 为 `self` 或其他 Client 的 Profile，也 MUST NOT 回退到全局登录状态；无可用 Profile 时返回 `client_account_required`。

#### Scenario: 客户 Host 账号独立管理
- **WHEN** 用户在客户 Host 上添加并登录一个 Claude Code Profile
- **THEN** 该 Profile 只出现在该 Host 的注册表中，本地 Host 与其他客户 Host 的会话无法选择它

#### Scenario: 本地运行的客户工作只用客户 Profile
- **WHEN** 用户在客户 C 的 `ssh_only` Workspace 新建 Claude Code 会话，本地有 owner=self 的 Profile 但没有 owner=C 的 Profile
- **THEN** daemon 拒绝并返回 `client_account_required`，不使用 owner=self 的 Profile

#### Scenario: 拒绝跨 Host 使用
- **WHEN** 客户端请求在 Host A 上以 Host B 的 Profile 启动会话
- **THEN** daemon 拒绝并返回结构化错误码

### Requirement: 账号选择优先级与会话绑定
创建 Thread 时系统 SHALL 按"显式会话选择 > Workspace 默认 > Host Provider 默认"确定 Profile，并将结果记录到 Thread 与对应 NativeSession；之后修改 Workspace 或 Host 默认值 MUST NOT 改变已有会话的账号。

#### Scenario: 默认值变化不影响已有会话
- **WHEN** 会话以 Workspace 默认账号 A 创建后，用户把 Workspace 默认改为账号 B
- **THEN** 该会话后续的 turn 仍使用账号 A，新建会话使用账号 B

#### Scenario: 无任何默认
- **WHEN** 本地 Host 上非客户 Workspace 的三级都没有可用 Profile
- **THEN** 系统使用 Agent 的现有全局登录状态启动，并在会话中标记账号为未管理

#### Scenario: 客户工作无默认时不回退全局登录
- **WHEN** 作用于客户 Host 的本地运行会话三级都没有 owner 为该 Client 的 Profile
- **THEN** 系统拒绝并返回 `client_account_required`

### Requirement: 凭据不进入系统存储与通道
系统 SHALL NOT 在 SQLite、日志、诊断信息、事件、编排 MCP 响应、导出文件或 Agent prompt 中保存或传递凭据；凭据只由各 Agent 保存在其配置目录或 OS secret store 中。账号相关诊断 MUST 默认脱敏。

#### Scenario: 导出不含凭据
- **WHEN** 用户导出包含账号信息的数据
- **THEN** 导出文件只含 Profile 元数据，不含 token、密钥或配置目录中的凭据文件内容

#### Scenario: 日志脱敏
- **WHEN** Agent 授权过程输出含 token 的内容
- **THEN** 系统日志与原始事件诊断中该值被脱敏
