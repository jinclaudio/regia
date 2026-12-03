# Proposal

## Why

作者在本地同时使用多个 Claude Code / Codex 账号，客户服务器上又有客户自己的账号；目前每个 Provider 只能使用进程继承的全局登录状态，无法并行使用多账号、看不到额度、额度耗尽时任务直接失败。S4 落实 PRODUCT.md 06B（Agent Account Manager，P1），让账号成为可选择、可观察、可切换的一等对象，同时保证凭据不离开各 Agent 自己的存储。

## What Changes

- 每个 Host 的 daemon 持有本地账号注册表：每个 Provider（首版 Claude Code、Codex）可有多个 Account Profile，支持添加、独立授权、重命名、退出、删除、重新授权、查看身份。
- 每个 Profile 使用独立配置目录（Claude Code 的 CLAUDE_CONFIG_DIR、Codex 的 CODEX_HOME），按进程注入环境变量并清理可能覆盖身份的继承 API Key 变量；不修改全局登录状态。
- 账号归属：本地 Host 的 Profile 为作者账号；客户 Host 的 Profile 只在该 Host 上登录和使用，不跨 Host 复制凭据；本地运行却作用于客户 Host 的 Agent 只用归属该 Client 的本地 Profile（客户账号），不回退到作者账号。
- 账号选择优先级：显式会话选择 > Workspace 默认 > Host Provider 默认；会话绑定账号后不随默认值变化。
- 额度追踪：按 Profile 记录 QuotaSnapshot（来源、窗口、已用百分比、重置时间、观察时间），未知显示 Unknown、过期显示 Stale；不用 token 数估算订阅额度、不发 prompt 探测；刷新下限每 Profile 5 分钟，429 遵循 Retry-After。
- Accounts Dashboard 与状态栏账号显示。
- 额度不足时暂停受影响任务并显示重置时间，不自动轮换账号。
- 会话内手动切换账号：prepare → 等待空闲 → stop → launch → resume（若支持）→ verify → commit；失败 rollback，无法恢复标记 needs_attention；尽力保留 native session，否则经 Handoff 新建 native session。
- 凭据不进入 SQLite、日志、MCP、导出文件或 Agent prompt。

## Capabilities

### New Capabilities
- `account-profiles`: Account Profile 注册表与生命周期、配置目录隔离与环境注入、Host 归属、账号选择优先级与会话绑定、凭据不入库。
- `quota-tracking`: 额度快照的来源与状态（Unknown / Stale）、刷新下限与 429 退避、禁止 prompt 探测与 token 估算、额度不足时暂停任务、Accounts Dashboard 数据。
- `account-switch`: 会话内手动切换账号的分阶段流程、rollback、needs_attention、失败时经 Handoff 新建 native session。

### Modified Capabilities
（无。前序 change 尚未归档，本 change 只新增 capability，不修改其 requirement。）

## Impact

- **依赖前序 change（均未归档）**：
  - S0：`host-daemon`（Provider 进程启动与环境）、`daemon-protocol`（新命令与错误码）、`event-store`（NativeSession 记录、账号事件）、`provider-adapter`（create / resume、Usage 事件、能力声明）、`provider-claude-code`、`provider-codex`（各自额度来源）、`chat-thread`（Thread.account_profile_id）、`desktop-shell`（状态栏、Accounts 页面）、`i18n`。
  - S1：`remote-host`、`workspace-model`（default_profile_by_provider）、`remote-execution-modes`（纯 SSH / herdr-core 模式下 Agent 在本地运行，使用本地 Profile）。
  - S2：`task-model`（暂停所需的等待状态）、`handoff`（切换失败时的会话延续）。
  - S3：`task-recovery`（切换与暂停期间命令幂等）。
- **代码**：新增 accounts 模块（daemon 内），providers（环境注入、额度读取）、storage（AccountProfile、QuotaSnapshot 迁移）、protocol、desktop（Accounts Dashboard、Thread 账号选择、切换流程 UI）。
- **数据**：新增 AccountProfile、QuotaSnapshot 表；凭据只留在各 Agent 的配置目录或 OS secret store。
