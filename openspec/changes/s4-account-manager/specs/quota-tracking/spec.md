# Spec Delta

## Purpose

基于可靠的官方来源展示每个 Account Profile 的额度状态，明确区分已知、未知与过期数据，在额度不足时暂停受影响任务，而不是估算额度或消耗额度去探测。

## ADDED Requirements

### Requirement: 额度快照记录
系统 SHALL 以 QuotaSnapshot 记录每个 Profile 的额度，字段包括 profile_id、bucket_id、window_seconds、used_percent、reset_at、observed_at、source、status；一个 Profile 可有多个额度桶，未取得的字段 MUST 为空而非填入推测值。

#### Scenario: Codex 多个窗口
- **WHEN** Codex 官方接口返回两个不同窗口的额度
- **THEN** 系统为该 Profile 保存两个 bucket 的快照，各自带 reset_at 与 source

### Requirement: 只使用可靠来源
系统 SHALL 只从 Provider 的官方结构化来源获取额度：Codex 优先 App Server 的账号与限额接口；Claude Code 优先官方结构化输出或 Status Line 的 rate_limits，其次在该 Profile 环境下调用 CLI 用量命令。系统 MUST NOT 依赖未公开接口，MUST NOT 为探测额度发送 prompt，MUST NOT 用 token 数估算订阅额度。

#### Scenario: Codex 官方结果一致
- **WHEN** 刷新某 Codex Profile 的额度
- **THEN** Dashboard 显示的已用百分比与重置时间与官方接口返回值一致，source 标明来源

#### Scenario: 无来源不估算
- **WHEN** Claude Code Profile 没有任何可用的结构化来源
- **THEN** 额度显示 Unknown，系统没有发送任何 prompt，也没有根据 Usage 事件推算百分比

### Requirement: Unknown 与 Stale 状态
系统 SHALL 在从未取得额度时将状态置为 Unknown；在最后一次成功观察超过该来源的有效期或最近刷新失败时置为 Stale，并保留最后已知数据与 observed_at；状态以结构化值传给客户端，由客户端本地化显示。

#### Scenario: 刷新失败后变为 Stale
- **WHEN** 某 Profile 曾成功取得额度，之后刷新连续失败
- **THEN** 显示最后已知数值并标记 Stale 及最后更新时间

### Requirement: 刷新下限与 429 退避
系统 SHALL 对每个 Profile 的主动刷新施加最少 5 分钟的间隔，包括用户手动刷新；收到 429 时 MUST 遵循 Retry-After，在其到期前不再请求该来源。来自正常会话事件中顺带携带的额度信息不受此下限约束。

#### Scenario: 5 分钟内重复刷新
- **WHEN** 用户在上次刷新 2 分钟后再次点击刷新
- **THEN** 系统不发起请求，返回下一次可刷新时间

#### Scenario: 收到 429
- **WHEN** 额度来源返回 429 且 Retry-After 为 600 秒
- **THEN** 600 秒内不再请求该来源，状态标记 Stale 并显示下次可刷新时间

### Requirement: 额度不足时暂停任务
当 Provider 报告某 Profile 额度耗尽或限流时，系统 SHALL 将使用该 Profile 的受影响任务置于非终态的等待状态，附额度原因码与已知重置时间，不再向其派发新 turn；系统 MUST NOT 自动轮换到其他账号，恢复由用户手动操作或重置时间到达后由用户确认。

#### Scenario: 额度耗尽
- **WHEN** 运行中任务的 Agent 返回额度耗尽错误
- **THEN** 任务进入等待状态并显示重置时间，系统没有用其他 Profile 重启该任务

### Requirement: Accounts Dashboard
桌面端 SHALL 提供 Accounts Dashboard，按 Host 列出 Profile 的别名、授权类型、订阅类型（若可获取）、登录状态、各额度窗口、已用百分比、重置时间、数据来源与最后更新时间；时间与数字按 locale 格式化，远程 Host 的重置时间可查看 Host 时区。

#### Scenario: 多 Host 展示
- **WHEN** 用户打开 Accounts Dashboard，已连接本地与一个客户 Host
- **THEN** 两个 Host 的 Profile 分组显示，未取得的字段显示 Unknown
