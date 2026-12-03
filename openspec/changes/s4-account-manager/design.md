# Design

## Context

动机见 proposal.md。S0 的 Provider Adapter 以 daemon 子进程方式启动 Claude Code / Codex，环境变量继承自 daemon；S1 让 daemon 运行在客户 Host 上（通常以 root），纯 SSH 与 herdr-core 模式下的本地 Agent 在本地 daemon 中运行。PRODUCT.md 06B 给出了实体字段、切换流程与额度来源优先级；凭据只由 Agent 自身保存。

## Goals / Non-Goals

**Goals:**
- 账号隔离完全依赖各 Agent 官方支持的配置目录环境变量，系统不解析、不搬运凭据文件。
- 额度数据只来自官方结构化来源，展示诚实（Unknown / Stale）。
- 切换流程可观察、可回滚，且不自动重发任务。

**Non-Goals:**
- 不做自动账号轮换、负载均衡或按额度自动选号。
- 不做中央账号系统，不跨 Host 同步 Profile。
- 首版不支持 OpenCode、Pi、Amp 的多账号（其配置目录语义未验证）。
- 不估算订阅额度，不为额度发送 prompt。

## Decisions

1. **配置目录由 daemon 统一管理**：默认放在 daemon 数据目录下 `profiles/<provider>/<profile_id>/`，权限仅当前 OS 用户；允许导入已有目录（用户指定路径，系统只记录路径不复制内容）。备选：符号链接切换全局目录 —— 拒绝，会改变全局登录状态且无法并行。
2. **环境注入白名单 + 黑名单**：注入 CLAUDE_CONFIG_DIR / CODEX_HOME；移除已知会覆盖身份的变量（各 Provider 的 API Key / auth token 变量清单写在 Provider 适配层并有测试）。清单放在 Provider 层而不是账号层，保持账号模块与 Provider 协议解耦。
3. **"Host Provider 默认"的存放**：PRD 05 的 Provider 实体没有默认账号字段，本设计在 Provider 配置中增加 default_profile_id（Provider.config 的一部分），Workspace 默认沿用 PRD 已有的 default_profile_by_provider。
4. **额度来源适配**：额度读取作为 Provider Adapter 的可选能力（未实现即返回 Unsupported → Unknown）。Codex 走 App Server 账号 / 限额接口；Claude Code 优先从会话事件中解析 rate_limits，其次在 Profile 环境下执行 CLI 用量命令并解析结构化输出；两者都不可用时 Unknown。会话事件中顺带获得的数据随时更新快照，不受 5 分钟下限约束。
5. **刷新下限对手动刷新同样生效**（PRD 写"刷新下限每 profile 5 分钟"，未区分手动 / 自动；本设计按最保守理解统一施加，UI 显示下次可刷新时间）。
6. **Stale 判定**：每种来源声明有效期（默认 15 分钟，或该桶 reset_at 已过），超过即 Stale；刷新失败立刻 Stale。
7. **额度暂停映射到任务状态**：PRD 05 的任务状态列表没有"暂停 / 等待额度"。本设计在 running 的等待子状态中增加 `waiting_quota`（与 waiting_permission、waiting_dependency 并列），带 reset_at。因为 S2 `task-model` 尚未归档，此处作为本 change 的新增行为在 quota-tracking 中定义，归档顺序上需在 S2 归档后补一个对 task-model 的 MODIFIED delta。
8. **needs_attention 作用于 Thread**：PRD 06B 的 needs_attention 不在任务状态集中；本设计把它作为 Thread 的运行标记，关联任务进入 interrupted（原因码 account_switch_failed），复用 S3 的重试路径。
9. **切换状态机持久化**：每个阶段写入 Thread 事件并在 SQLite 中保存当前阶段，daemon 在切换中途重启时，从记录阶段判断：commit 前一律按回滚处理。
10. **切换中的原生会话处理**：Codex / Claude Code 是否支持"同一 native session 在另一账号下 resume"需实测；默认假设不支持，走 Handoff 路径，实测支持后再开启 resume 分支。

## Risks / Trade-offs

- [Provider 更改配置目录变量名或凭据存储位置（如改用 OS keychain 且不按目录区分）] → Provider 层契约测试检查"两个 Profile 身份不同"；失败时该 Provider 的多账号能力标为 Unsupported。
- [CLI 用量命令输出非结构化或变化] → 解析失败即 Unknown，不猜测；记录原始输出供诊断（脱敏）。
- [root 运行的远端 daemon 下，配置目录对同机其他 root 进程可读] → 符合"不做权限管理"原则，在 Hosts 文档中说明。
- [OS secret store 在无图形会话的服务器上不可用] → 由 Agent 自身处理，系统只展示登录状态。

## Migration Plan

- 新增 AccountProfile、QuotaSnapshot 表与 Provider.config.default_profile_id；已有 Thread 的 account_profile_id 为空，视为"未管理账号"，行为与 S0–S3 一致。
- 回滚：关闭账号管理后所有会话回到继承全局环境的启动方式；Profile 配置目录保留在磁盘。

## Open Questions

- Claude Code Status Line rate_limits 与 CLI 用量命令的具体输出格式与可用性，S4 开始时实测后再定解析细节（不影响 spec）。
- Stale 默认有效期 15 分钟是否合适，按使用调整。

## 与 PRODUCT.md 的偏差 / 补充

- 额度不足"暂停任务"在 PRD 05 状态机中无对应状态 → 新增 waiting_quota（决策 7）。
- needs_attention 不在 PRD 任务状态中 → 定义为 Thread 标记（决策 8）。
- PRD 06B"客户 Host 仅客户账号"未覆盖纯 SSH / herdr-core 模式下在本地运行的 Agent → 用户决定（2026-12-03）：一律使用客户账号。本地 Profile 增加 owner（self / client_id），此类 Agent 只能用 owner 为该 Client 的 Profile，不回退全局登录；用户想用自己的账号时自行在该 Client 的 Profile 中登录。
- "Host Provider 默认"在 PRD 实体中无字段 → 决策 3。
