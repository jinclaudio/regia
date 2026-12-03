# Design

## Context

动机见 proposal.md「Why」，需求见本 change 的五个 spec。实现建立在两个尚未归档的 change 之上：

- S0（`s0-local-foundation`）提供 Host daemon、协议与事件日志（`host_seq`）、统一 Provider Adapter 契约（create / resume、prompt、cancel、events、capabilities；审批与 steering 为可选能力，不可用返回 Unsupported）、Claude Code 与 Codex Adapter、Thread 与 i18n。
- S1（`s1-multi-host-workspace`）提供 Client / Project / Workspace 模型与 Client 边界检查、多 Host 连接与按 Host 游标，以及 herdr_core / ssh_only 模式下的能力差异。

PRD 06 拟定编排 MCP Server 运行在 daemon 内，与客户端命令调用同一 Application Service；MCP 实现库拟为 rmcp。约束：编排层不做权限管理、不校验读写范围；只防失控（深度 2、并发 3、超时 20 分钟、一键停止）；daemon 与协议不含自然语言文案。

## Goals / Non-Goals

**Goals:**

- 编排核心（任务状态机、依赖、上限、取消、重试）作为 daemon 内唯一的任务状态写入者，客户端命令与 MCP 工具都经过它。
- 任务状态变化全部事件化，客户端只靠事件重建任务树，重启与断线可恢复。
- 用 Claude Code 与 Codex 两个不同 Agent 跑通「Coordinator 委派 → 子任务执行 → 结构化结果回传」验收路径。

**Non-Goals:**

- Worktree 隔离、Diff 归属、Review 循环、合并（S3）；本 change 只预留 `TaskAttempt.worktree_id` 字段。
- 跨 Host 委派：子任务必须与父任务同 Host（见 D3）。
- 额度 / 用量相关上限（S4 Account Manager）。
- 任何读写范围校验、只读强制、production 写入拦截。
- ACP 与其他扩展 Provider 的 MCP 注入（S5）。

## Decisions

### D1. 编排核心是单一写入者，MCP 与 UI 共用同一 Application Service

daemon 内的 Orchestration Core 拥有 Task / TaskAttempt / Handoff / Artifact 的全部写操作，并在同一数据库事务中写入实体变更与对应事件（`task.created`、`task.state_changed`、`task.result` 等，带 `host_seq`）。编排 MCP 工具与客户端协议命令都只是该服务的两个入口，参数校验、Client 边界、上限检查只实现一次。

- 备选：MCP Server 作为独立进程经协议调用 daemon。否决：多一跳、多一套鉴权，且 PRD 06 已规定 MCP 在 daemon 内。

### D2. 状态机集中定义，转换表即测试数据

状态与允许转换以单一表格定义（见 `task-model` spec），所有转换经同一函数，非法转换返回 `task_invalid_transition`。原因码是封闭枚举 + 结构化参数，客户端按码本地化。

- PRD 冲突：PRD 05 只写了 `running → waiting_dependency`；本设计允许 `queued → waiting_dependency`（任务创建时依赖未完成即应等待，不应先占用并发名额进入 running）。running 中途新增依赖的场景暂不支持。
- PRD 05 写「依赖失败阻断下游，用户可重试或跳过」；本设计让下游进入 failed（原因 `dependency_failed`），用户重试依赖成功后下游可重跑，或跳过后重跑。这样「阻断」有明确终态，不会长期挂在 waiting_dependency。

### D3. 子任务与父任务同 Host、同 Client

任务树内所有任务运行在根任务所在 Host 的 daemon 上；目标 Workspace 只能是同 Client、同 Host 的 Workspace。跨 Host 请求返回 `cross_host_delegation_unsupported`。

- 理由：S1 中每个 Host 有独立事件日志与游标，跨 Host 任务树需要分布式状态机与跨 daemon 的取消传播，超出 S2 范围。远端（herdr_core / ssh_only）Workspace 的 Thread 存在本地 daemon 中（S1 决策），因此「本地 daemon + 远端 Workspace」的任务树仍属于本地 Host，可正常委派。
- 备选：由客户端协调跨 Host 任务。否决：客户端离线时任务树无法推进，违背 daemon 持久运行的原则。

### D4. 会话 token：注入方式与生命周期

为每个需要编排 MCP 的 Agent 会话生成 256 bit 随机 token，仅保存在 daemon 内存与该会话的 MCP 连接配置中（不入 SQLite、不入日志、不入 prompt）。token 与 (thread_id, task_id?, workspace_id, client_id) 绑定，会话结束、任务进入终态或 daemon 重启时失效；恢复的会话重新签发。

- MCP 传输：优先使用 Agent 支持的本地 streamable HTTP（仅绑定回环地址，token 放请求头）；对只支持 stdio MCP 的 Agent，由 daemon 提供一个小型 stdio 桥接命令，token 通过环境变量传给桥接进程。具体注入方式由 Adapter 的「MCP 注入」能力声明；不支持注入的 Provider 只能走 UI 手动委派。
- 防冒充只针对「本机其他进程」：同一 OS 用户的进程理论上能读到 Agent 子进程环境；这是 PRD 威胁模型接受的边界（防误用 / 防误连，不防同用户恶意进程）。
- 备选：所有会话共用一个 daemon token。否决：无法从 token 推出调用者，父任务与 Client 边界将依赖参数，可被伪造。

### D5. 父任务、Client 由 token 推导，不信任参数

delegate_task 等工具中的调用者、父任务、Client 均由 token 绑定推导；参数中出现的父任务字段被忽略。Client 边界检查复用 S1 的 workspace → project → client 链；跨 Client 与不存在返回相同错误形状，避免泄露存在性。

### D6. 上限执行

- 深度：创建时检查 `parent.depth + 1 ≤ max_depth`（默认 2），超出直接拒绝，不创建记录。
- 并发：按根任务计数 running + waiting_permission（等待权限的任务仍持有 Agent 会话资源）；超出者保持 queued（原因 `concurrency_limit`），由调度器按创建顺序出队。
- 超时：每个 attempt 一个可暂停计时器，进入 waiting_permission 暂停、回到 running 恢复；到期执行 Adapter cancel 并标记 failed / `timeout`。计时基于 daemon 单调时钟；daemon 重启后不恢复计时（任务按 D9 处理）。
- 一键停止：按 Host（可选按 Client）遍历未终止任务执行取消，原因 `stopped_all_by_user`；不触碰无任务归属的手动 Thread。

### D7. 取消与重试

取消自上而下：先把节点与后代标记为 cancelling 意图并拒绝新委派，再对每个 running attempt 调用 Adapter cancel，最终写入 cancelled。Adapter cancel 失败或超时（默认 10 秒）时强制终止 Agent 进程，并在原因参数中记录 `forced=true`。不回滚文件。

重试新建 attempt 与 Thread，自动生成 created_by=task 的 Handoff（引用上一 attempt 的 Thread、最后结果与失败原因），不重放副作用。

### D8. 结构化结果的获取

角色指令要求 Agent 在结束前调用 MCP 工具 `handoff`（target 为父任务）或以约定的 JSON 块输出结果；编排核心优先采用工具调用结果，其次解析最后回答中的 JSON 块，再次退化为「最后一条回答作为摘要 + `unstructured=true`」。结果写入 Artifact（provenance 含 task_id、attempt_no）。

- 备选：新增专用 `report_result` 工具。否决：PRD 工具合同未列出；复用 `handoff` 语义一致（子任务向父任务交接）。若实践中 Agent 混淆，再在后续 change 中提出新增工具。

### D9. 重启恢复

daemon 启动时扫描 running / waiting_permission 任务：Adapter 声明可恢复运行中回合的，尝试 resume；否则标记 interrupted / `daemon_restarted`。queued 与 waiting_dependency 任务保持原状态由调度器重新评估。不自动重跑，避免重复副作用。

### D10. Task Inspector 只消费事件

客户端 Task Inspector 通过订阅任务事件与按需查询（任务详情、结果、时间线分页）构建视图，不直接读数据库；父 Thread 中的子任务卡由同一事件流驱动。所有状态与原因经 i18n 资源显示，Agent 原文不翻译。

### D11. 角色模板与指令语言

内置角色模板随应用发布（中英两版），首次启动写入角色表并标记 builtin；用户修改时复制为用户版本，升级内置模板不覆盖用户版本。任务创建时快照角色指令（文本 + 语言），因此修改角色不影响运行中任务。

## Risks / Trade-offs

- [Agent 不按约定回传结构化结果] → D8 三级退化；结果卡显示「非结构化」；角色模板中给出示例；验收测试覆盖退化路径。
- [不同 Agent 的 MCP 注入方式差异大，Codex / Claude Code 版本变化导致注入失败] → Adapter 能力探测，注入失败时会话仍可用并提示仅支持手动委派；在 CI 中对固定版本做冒烟测试。
- [wait_for_task 长时间阻塞占用 Agent 回合，导致父任务超时] → wait 有系统上限（默认 5 分钟）；父任务等待子任务时不暂停父任务超时，文档说明 Coordinator 应分段等待；该取舍可能让深层任务树在默认 20 分钟内失败，可通过角色超时调整。
- [并发上限按根任务计算，多个根任务同时运行时总并发仍可能很高] → S2 接受；一键停止兜底；全局上限留作配置项（默认关闭）。
- [强制终止 Agent 进程可能留下半写文件] → 不回滚是 PRD 决定；时间线记录强制终止，S3 的 worktree / diff 可帮助用户检查。
- [token 对同 OS 用户进程不保密] → 接受（D4）；端点只监听回环地址。
- [远端 Workspace 上的子任务依赖 S1 远端执行模式] → ssh_only 模式下能力受限（如无终端 attach）在任务详情中按 S1 能力表显示，不在编排层模拟。

## Migration Plan

- 新增 Role、Task、TaskAttempt、Handoff、Artifact 表与索引的正向迁移；Thread 已有 created_by 字段（S0）复用 task 值。回滚迁移删除新表，不影响 S0 / S1 数据。
- 首次启动写入内置角色；已有 Thread 不关联任何任务。
- 编排 MCP 默认对 Claude Code 与 Codex 会话启用，可在 Settings 中按 Provider 关闭；关闭后回退到手动委派。

## Conflicts with PRODUCT.md（明确指出）

1. PRD 05 状态图只有 `running → waiting_dependency`；本设计增加 `queued → waiting_dependency`（D2）。
2. PRD 05「依赖失败阻断下游」未定义下游状态；本设计定为下游 failed / `dependency_failed`，并允许重试或跳过后重跑（D2）。
3. PRD 07 防失控上限列出深度、并发、超时，PRD 04 提到额度消耗；额度相关上限依赖 S4，本 change 不实现。
4. PRD 04 闭环步骤中的 worktree、Review、合并属于 S3，本 change 不实现。
5. PRD 05 未给出结构化结果的回传通道；本设计复用 `handoff` 工具（D8），未新增 PRD 工具合同之外的工具。
6. PRD 未说明跨 Host 委派；本设计明确拒绝（D3）。

## Open Questions

- wait_for_task 的系统上限默认值（暂定 5 分钟）需在验收中按 Agent 的工具调用超时实测调整；不影响 spec 与任务拆分。
- 强制终止 Agent 前的 cancel 宽限时间（暂定 10 秒）按实测调整。
