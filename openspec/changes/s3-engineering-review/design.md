# Design

## Context

动机见 proposal.md。S2 结束时已有 Task / TaskAttempt 状态机、角色、编排 MCP、Handoff 与 Task inspector，但 attempt 直接在 Workspace 根目录运行。各连接模式的能力差异由 S1 `remote-execution-modes` 定义：只有 Local 与 Daemon over SSH 由本项目 daemon 直接操作 Git；herdr-core 模式经 `hc exec` 远程执行；纯 SSH 模式只能在任务结束后执行 ssh 命令。PRODUCT.md 07 明确 Worktree 只是 Git 变更隔离、不是 OS 沙箱，默认不 push / merge；编排层不做权限管理。

## Goals / Non-Goals

**Goals:**
- 用 Git CLI 实现 Worktree 生命周期，daemon 是唯一执行者（与 PRD 06 "Git CLI 管理 worktree 与变更"一致）。
- 合并路径只有一条：用户确认 → daemon 执行；编排 MCP 无合并工具。
- 重试 / 恢复语义建立在"新 attempt + Handoff"之上，不做动作级重放。

**Non-Goals:**
- 不托管 herdr-core 模式下 Agent 自建的 worktree；不在纯 SSH 模式提供隔离。
- 不实现 push、PR 创建、远程分支同步、跨 Host Git 同步（PRD 06A：须显式触发，放到后续）。
- 不拦截 Agent 自行执行的 git 命令（包括 Agent 自己 merge / push）。
- 不提供代码编辑器式的三方合并 UI；冲突交给合并任务中的 Agent。

## Decisions

1. **Worktree 归属到 attempt 而非 task。** PRD 05 的 Worktree 实体只有 `task_id`，而 TaskAttempt 有 `worktree_id?`。重试要求新 attempt 不污染上一 attempt 的变更，因此每个写 attempt 新建 Worktree，Worktree 记录同时保存 task_id 与创建它的 attempt；整改任务是新 Task，自然有新 Worktree，但以上一轮提交为 base。备选：同一 task 复用 Worktree —— 拒绝，因为会让"不重放副作用"与 Diff 归属失效。
2. **Worktree 位置与命名。** 放在 Git 仓库之外、daemon 数据目录下按 workspace 分目录（避免被 Agent 的全仓搜索或构建扫到）；分支名使用固定前缀 + task 短 ID + attempt_no。备选：仓库内 `.worktrees/` —— 拒绝，会污染 `git status` 与工具扫描。
3. **任务的工作模式由角色默认值 + 委派参数决定**（write / review / none）。这是隔离提示，不是权限；Finder / Oracle 默认 none，Implementer 默认 write，Reviewer 默认 review。
4. **Diff 计算以 base commit 为锚**，attempt 结束时自动提交未提交变更为"快照提交"还是保留工作区？选择：不替 Agent 提交；Diff = base..HEAD + 工作区未提交部分，两者分开展示。确认合并时若有未提交变更则拒绝并提示（错误码），避免编排层擅自写提交。
5. **合并实现**：在 daemon 内对 Workspace 目标分支执行非交互式合并；冲突检测先在临时 Worktree 中试合并，冲突则放弃试合并并生成合并任务，绝不在用户主工作区留下冲突状态。确认请求携带确认时看到的提交哈希，不一致即拒绝（防 TOCTOU）。
6. **Review 循环上限默认 3 轮**，在 Settings 中可配置；计数挂在实现链根任务上。PRD 只写"循环次数受限"，默认值为本设计假设。
7. **幂等记录持久化在 Host 的 SQLite 中**，键为 (host_id, idempotency_key)，保存命令类型、参数摘要与首次结果，保留期至少覆盖客户端最长重连窗口（默认 7 天）。若 S0 `daemon-protocol` 已定义通用幂等机制，本 change 只把编排与 Git 类命令纳入其中，不另建一套。
8. **interrupted 判定复用 S0 启动检查**：S0 对 Thread / NativeSession 做遗留进程检查；本 change 在其结果上把对应 TaskAttempt 映射为 interrupted 并写原因码，不重复实现进程探测。
9. **所有新错误与原因均为稳定错误码 + 结构化参数**（如 worktree 跳过原因、合并拒绝原因、循环上限），文案只在客户端 i18n 资源中。

## Risks / Trade-offs

- [大型仓库创建 Worktree 慢、占磁盘] → 共享对象库的 git worktree 本身开销小；提供清理入口与磁盘占用显示，合并或放弃后提示清理。
- [Agent 无视工作目录写到主仓库] → 不拦截（原则如此）；变更归属会显示主工作区的意外变化并标记不确定。
- [子模块、LFS、钩子在 Worktree 中行为不同] → S3 演示仓库实测；不支持的情况以错误码呈现，Workspace 可选择关闭 Worktree。
- [纯 SSH 串行降低吞吐] → 这是 PRD 06A 明确的取舍；UI 显示排队原因。
- [合并任务中的 Agent 产生错误合并] → 结果同样走 Diff + 用户确认。

## Migration Plan

- 新增 Worktree 表、幂等记录表、Artifact 新种类，使用 S0 的 schema 迁移框架；迁移有往返测试。已有任务的 worktree_id 为空，视为"无 Worktree"历史数据。
- 回滚：功能开关关闭 Worktree 后任务回到在 Workspace 根目录运行；已创建的 Worktree 保留不删。

## Open Questions

- Git 最低版本（预期 ≥ 2.20 以使用 `worktree` 子命令全部特性），在 S3 演示仓库与客户服务器上实测后确定。
- 幂等记录保留期 7 天是否足够，按实际使用调整。

## 与 PRODUCT.md 的偏差 / 补充

- PRD 05 Worktree 实体只有 `task_id`；本设计增加 attempt 归属（决策 1），属于补充而非冲突。
- PRD 未给出 Review 循环上限默认值，本设计取 3（决策 6）。
- 依赖失败阻断下游已由 S2 `task-model` 覆盖，本 change 不重复定义。
