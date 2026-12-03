# Agent Workspace — Product Requirements Document

**版本：v0.6 | 日期：2026-12-03 | 状态：Draft**
Agent Workspace 为暂定代号。开源项目；作者即产品负责人、开发者与首要用户。

### v0.6 变更摘要
- 定位明确为**个人 IT 咨询工作台**：多客户、多 SSH 服务器、本地与远程 Agent 并用。
- **编排层不做权限管理**：Agent 能做什么完全由其原生权限模式决定；编排层只透传原生权限请求。删除只读强制、production 写入拦截、MCP 读写范围校验。
- 路线重排：本地基础 → SSH / 多 Host → 编排 → 多账号 → Relay / 手机。Relay 与手机端期间沿用 Paseo。
- 纯 SSH 模式升为 P0；远程 daemon 常驻，以 SSH 登录用户（通常 root）运行，不做卸载/清场流程。
- S0 Adapter 改为 Claude Code + Codex；Pi、OpenCode 移至 S1。首版平台 Linux 优先。
- 统一 Task / Thread 层级、事件编号作用域，补齐实体表与 Handoff schema。
- SSH 下优先使用 herdr-core：负责远程 Host 接入、daemon 托管、持久终端与远程文件操作；新增 herdr-core 连接模式。
- 新增多语言适配（P0）：首版简体中文 + English，CJK 输入法与字体在 S0 验证。
- 借鉴 Amp：管理会话（全局助手）、Composer `@thread` 按问题提取、审查默认交叉模型（S2）；端口预览（S1）。不借鉴云端执行环境与官方控制平面。
- 自举：S0 可用后即用 Regia 开发 Regia，S2 起编排循环由 Regia 自身承担。

---

## 01 / 产品定义

**一句话定位：** Local-first 的多 Coding Agent 工作台，把不同厂商的 Agent 跨本地与客户服务器组织成可观察、可控制、可恢复的协作团队。

**出发点：** 结合 T3 Code 的多项目/多会话体验、Paseo 的 daemon + 远程控制模式、Amp 的 Oracle / Librarian / Finder / Handoff / Thread 复用理念，做成原生 GPUI 客户端。不重新实现 LLM 推理、Agent 工具链或供应商 SDK。

**首要用户场景（作者本人）：**
- 同时服务多个客户，每个客户有一台或多台 SSH 服务器（开发 / 测试 / 生产），通常有 root 权限。
- 有的服务器可装常驻 daemon，在服务器上直接运行客户账号登录的 Agent；有的不能装，只能纯 SSH。
- 本地机器用自己的多个 Claude Code / Codex 账号。
- 需要在一个界面里切换客户、Host、Workspace，并让多个 Agent 按角色协作。

### 产品原则
- **Native-first**：GPUI + Rust，不依赖 WebView；UI 与编排核心解耦。
- **Native Adapter first，ACP fallback**：保留各 Agent 独有能力，不追求最低公共能力集。
- **Local-first**：每个 Host 自有 daemon、SQLite、项目与 Agent 进程；无云端业务后端、无遥测。
- **Agent 权限即权限**：编排层不叠加权限系统；Agent 的 sandbox / permission mode 由用户按 Agent 配置，编排层只负责展示与转发原生审批。
- **防失控而非防越权**：编排层只限制递归深度、并发、超时与额度消耗。
- **客户数据隔离**：不同客户之间的上下文、历史、产物默认不互相引用。
- **Agent-agnostic**：角色与供应商解耦。

## 02 / 产品范围与优先级

| 优先级 | 模块 | 首版要求 |
|---|---|---|
| P0 | Host daemon | 本地与远程共用同一实现；常驻；SQLite 事件日志；Agent 进程管理 |
| P0 | Native Providers | S0：Claude Code、Codex；S1：OpenCode、Pi |
| P0 | Chat Runtime | 流式文本、工具状态、原生权限请求透传、取消、错误展示、原始事件诊断 |
| P0 | Workspace / Thread | 按客户组织 Project、跨 Host Workspace、会话创建与切换、历史恢复、Agent 选择 |
| P0 | Multi-Host / SSH | 基于 herdr-core 的 SSH 接入与 daemon 托管、多 Host 并行连接与切换、herdr-core 模式、纯 SSH 模式 |
| P0 | Orchestration | 角色配置、手动委派、MCP 委派、父子任务、结果回传 |
| P0 | Context / Handoff | 引用历史消息、结构化交接、任务产物索引 |
| P0 | Git / Review | Diff、Worktree 隔离、变更归属、用户确认合并 |
| P0 | Persistence | 异常恢复、重复执行防护 |
| P0 | i18n | 界面多语言框架；首版简体中文 + English；CJK 输入法与字体 |
| P1 | Account Manager | 多账号、额度面板、会话账号绑定、手动切换 |
| P1 | Terminal | GPUI 内嵌终端，attach herdr-core 终端（本地与远程统一） |
| P1 | Workflow | 可复用模板、DAG、并行、人工审核节点 |
| P1 | Generic ACP / Amp | 通用 ACP 注册；Amp 在验证会话语义后接入 |
| P2 | Remote Control | E2EE Relay、设备配对、手机客户端（期间沿用 Paseo） |
| — | Team / Cloud | 不做 |

**明确不做：** 完整 IDE、LSP、模型网关、向量数据库、低代码画布、中央账号系统、云端协作、无限制自主循环、编排层权限系统、客户服务器离场清理流程。文件浏览与 Diff 优先于代码编辑器。

## 03 / 用户体验与信息架构

三栏布局：左侧 **Client / Project → Workspace（带 Host 与环境标签）→ Threads**；中间流式 Chat + Composer；右侧可折叠 Tasks / Changes / Context。底部状态栏：Host、连接方式（Local / daemon over SSH / 纯 SSH）、Agent、模型、账号、工作目录、Git 分支、运行状态。暗/浅色主题，键盘优先。

| 页面 | 主要能力 |
|---|---|
| Workspace | 按客户分组；绑定本地或远程目录；Host 切换与在线状态；环境标签（dev / staging / prod，仅显示与提醒）；搜索会话 |
| Thread | Agent / 模型 / 账号选择、流式 Markdown、工具调用折叠、原生权限请求、停止/重试 |
| Task inspector | 父子任务树、角色、依赖、时间线、失败原因、取消、重新运行 |
| Changes | 按任务查看 Diff、文件变更、提交记录、合并前确认 |
| Context | Thread 引用、文件引用、Handoff、任务产物及来源 |
| Hosts | 添加 SSH Host、部署/升级 daemon、Agent 检测、连接诊断 |
| Settings | Agent 命令与版本、能力检测、角色映射、各 Agent 默认权限模式、并发与深度上限、数据导出 |

### 多语言适配（P0）
- **首版语言**：简体中文、English；运行时切换，无需重启。架构上支持后续加入其他语言（社区贡献翻译文件即可）。
- **范围**：桌面 UI 文案、错误信息、Settings、Hosts 部署向导、任务状态与原因、内置角色模板说明。**Agent 输出、代码、日志不翻译**。
- **文案外置**：所有 UI 字符串放入资源文件，代码中只引用 key；缺失翻译回退到 English 并在开发构建中告警。复数、变量插值、语序由 i18n 库处理，不做字符串拼接。
- **daemon 与协议不含自然语言**：daemon 返回错误码与结构化参数，由客户端本地化；远端 daemon 不需要知道客户端语言。原始诊断信息保持原文。
- **角色指令语言**：内置角色模板提供中英两版；角色指令语言与界面语言相互独立，可单独设置（例如界面中文、给 Agent 的指令用英文）。Handoff 摘要语言跟随角色设置。
- **格式**：日期、时间、相对时间、数字、文件大小按 locale 格式化；时区显示本地时间，并在远程 Host 相关信息中可查看 Host 时区。
- **CJK 输入与显示**（S0 必须验证）：GPUI 在 Linux（X11 / Wayland，fcitx5 / ibus）下的输入法预编辑、候选框定位、Composer 中的组合输入；CJK 字体回退、中英混排、等宽代码块中的中文宽度。
- **快捷键**：不依赖特定键盘布局的字符键；说明文案随语言切换。
- **验收**：中英切换覆盖全部界面且无硬编码文案；fcitx5 下 Composer 可正常输入中文；伪本地化（加长文案）下布局不截断、不溢出。

**关键交互：** `@oracle` 或角色选择器委派；任务卡打开子会话；父会话只显示子任务进度与结构化结果；切换会话 / Host 不终止运行中的任务；Agent 不支持的能力隐藏或禁用并说明原因；生产环境 Workspace 以醒目颜色标识。

## 04 / Amp 式协作与编排

角色属于编排层，不绑定 Agent。初始模板：Coordinator（规划与分工）、Oracle（复杂推理 / 设计评审）、Librarian（外部资料研究）、Finder（代码检索）、Implementer（实现）、Reviewer（独立审查）。角色 = 指令 + 默认 Agent + 默认权限模式 + 超时；**角色不提供权限保证**，"只读"仅是指令与默认权限模式的约定。

### 核心流程：跨 Agent 实现与审查
1. 用户向 Coordinator 提交需求，指定 Workspace。
2. Coordinator 通过编排 MCP 创建 Finder / Oracle 子任务，独立会话并行执行。
3. 子任务返回摘要、文件引用、证据、未解决问题；Coordinator 生成实现任务。
4. Implementer 在独立 Git Worktree 写代码，产出 diff / commit 与测试日志。
5. Reviewer 在同一提交的独立 worktree 中审查；发现问题生成整改任务，循环次数受限。
6. 多个 Implementer 并行时，合并冲突生成一个"合并任务"交给指定 Agent 处理，结果仍需用户确认。
7. 用户检查变更与验证结果，确认合并；生成任务报告。

### MCP 工具合同（拟定）
| Tool | 行为 |
|---|---|
| list_agents / list_roles | 返回可用 Agent、能力与角色 |
| delegate_task | 指定角色、目标、上下文引用、依赖；返回 task_id |
| get_task_status / wait_for_task | 查询状态或有界等待；支持超时 |
| send_message | 向任务或 Thread 发消息；无 steering 能力时排队或拒绝；空闲 Thread 开始新回合 |
| list_threads / search_threads | 按状态、Workspace、Host 列出或按关键词检索可见范围内的 Thread（只返回元数据与命中片段） |
| read_thread | 分页读取历史；带 `question` 时由提取模型只返回相关结论与消息引用，不灌入完整历史 |
| handoff | 创建带来源引用的交接包并启动目标会话 |
| get_artifacts / cancel_task | 获取产物引用或终止任务 |

### 管理会话（借鉴 Amp Puck）
任意 Thread 可设为管理会话：跨 Workspace / Host 查找会话、查看状态、给运行中的 Agent 发指令、汇总多个 Agent 的结果。**可见范围默认是当前 Client**；跨 Client 只能由用户在 UI 中显式开启，Agent 无法自行扩大范围，每次跨 Client 访问写入时间线并持续标识。委派出的子任务归属目标 Workspace 的 Client，使用该 Client 的账号。

### Thread 引用（借鉴 Amp Read Thread）
Composer 支持 `@thread`：选择同一 Client 内的 Thread 并附问题，发送前由提取模型给出相关结论与引用，可预览、编辑、移除。用于"按上次会话里定的方案继续"，避免把整段历史塞进上下文。

### 审查默认交叉模型
Reviewer 配置备选 Provider / 模型列表；审查时自动避开实现者使用的组合（例如 DeepSeek 实现、GPT 审查），无可用备选时照常审查并标记 `same_model_review`。

### 不借鉴的部分
Amp 的云端 Orb、官方控制平面与默认免审批执行与本产品的 local-first、客户数据不出客户机器、沿用 Agent 原生权限的原则冲突，不采用。Spaces（多 Agent 编排）、Runner（远程执行节点）分别已由 S2 编排与 S1 Host/daemon 覆盖。

MCP 端点仅做两类校验：**调用者身份**（每个会话注入独立 token，防止本机其他进程冒充）与**客户边界**（不得引用其他客户的 Thread / 产物）。另执行递归深度、并发、超时上限。不校验读写范围。无法注入 MCP 的 Agent 仍可通过 UI 手动委派。

## 05 / 运行时与数据模型

### Task 与 Thread 的关系
- **Thread** 是一段对话，可以独立存在（用户手动聊天）。一个 Thread 在生命周期内可能对应多个 native session（例如切换账号后）。
- **Task** 是编排单元。父子关系只由 `Task.parent_id` 表达，这是唯一权威层级；Thread 不再有 parent 字段。
- 每次 Task attempt 运行在一个 Thread 中（`TaskAttempt.thread_id`）。重试产生新 attempt，默认新建 Thread，并以 Handoff 引用上一次 attempt。

### 任务状态
queued → running → succeeded / failed / cancelled；running 可进入 waiting_permission、waiting_dependency、interrupted，再按条件恢复或终止。终态显式记录原因。取消父任务默认取消后代；已产生的文件变更不自动删除。重试不盲目重放有副作用的动作。依赖失败默认阻断下游，用户可重试或显式跳过。

### 实体
| 实体 | 关键字段 |
|---|---|
| Client | id, name, notes（客户隔离边界，原 tenant） |
| Project | id, client_id, name |
| Host | id, client_id?, identity_public_key, connection_mode (local / daemon_ssh / herdr_core / ssh_only), hc_machine_name?, hc_version?, ssh_target, daemon_version, capabilities |
| Workspace | id, project_id, host_id, root_path, git_root, environment (dev / staging / prod), default_profile_by_provider |
| Provider | id, host_id, command, version, capabilities, config, default_permission_mode |
| Role | id, name, instructions, default_provider_id, default_permission_mode, timeout |
| Thread | id, workspace_id, provider_id, account_profile_id?, created_by (user / task) |
| NativeSession | id, thread_id, native_session_id, account_profile_id, started_at, ended_at |
| Task | id, parent_id, role_id, status, status_reason, dependencies, depth |
| TaskAttempt | id, task_id, attempt_no, thread_id, worktree_id?, status |
| Worktree | id, workspace_id, path, branch, base_commit, task_id |
| Event | host_seq, thread_id, thread_seq, type, payload, timestamp |
| Artifact | id, task_id, kind, path_or_ref, provenance |
| Handoff | 见下 |
| PermissionRequest | id, thread_id, native_request_id, summary, decision, decided_by (device), timestamp |
| AccountProfile / QuotaSnapshot | 见 06B |

### 事件编号
- `thread_seq`：Thread 内单调递增，用于渲染与按会话恢复。
- `host_seq`：Host 内全局单调递增，作为客户端同步游标；断线重连按 `host_seq` 补发。
- SQLite 保存规范化事件与必要的原始事件。重启时检查遗留进程与会话恢复能力，无法恢复则标记 interrupted 并保留历史。不声称所有 Provider 都能无损恢复运行中的请求。

### Handoff schema（拟定）
```
Handoff {
  id, source_thread_id, target_thread_id?, created_by (user / task / agent),
  goal,                 // 目标任务的一句话描述
  summary,              // 由源 Agent 或指定摘要 Agent 生成，建议 ≤ 2k tokens
  decisions[],          // 已做决定及理由
  open_questions[],
  references[] { kind: message / file / artifact / commit, ref, excerpt? },
  constraints[],        // 用户给的约束
  client_id             // 不得跨客户引用
}
```
引用指向的消息或文件被删除时，Handoff 保留 excerpt 并标记引用失效。

## 06 / 技术架构

GPUI 客户端 → Client SDK →（本地 IPC / SSH 隧道 / 后期 E2EE Relay）→ Host daemon（Application Service → Orchestration Core → Provider Registry → Native Adapters / ACP Adapter → Agent 进程）。编排 MCP Server 运行在 daemon 内，调用同一 Application Service。Git CLI 管理 worktree 与变更。GPUI 不依赖具体 Provider 协议；Core 不依赖 GPUI。

| 层 | 拟定技术 |
|---|---|
| Desktop | GPUI + 组件库（固定兼容版本或 commit） |
| Core | Rust，Tokio；消息通道连接 GPUI executor 与异步运行时 |
| Provider | serde、JSON-RPC / JSONL、SSE（按接口选择）；ACP Rust SDK |
| MCP | rmcp；会话 token 鉴权、schema 校验 |
| Storage | SQLite + rusqlite；WAL、迁移、事务；凭据不入库 |
| Git / 终端 | Git CLI；终端与远程进程托管使用 herdr-core（hc） |
| SSH | herdr-core 机器连接（底层为系统 OpenSSH）；纯 SSH 模式直接用系统 OpenSSH |
| Diagnostics | tracing；默认脱敏 |
| i18n | Fluent（fluent-rs）或 rust-i18n，S0 选定；系统 locale 检测 |

### Provider 策略
| Agent | 阶段 | 拟采用接口 | 重点验证 |
|---|---|---|---|
| Claude Code | S0 | 双向 stream-json / CLI 或 SDK | permission 透传、resume、MCP 注入、取消 |
| Codex | S0 | App Server / JSON-RPC | thread resume、审批、steering、取消 |
| OpenCode | S1 | HTTP / SSE | 服务生命周期、会话事件、权限 |
| Pi | S1 | RPC / JSONL | 会话恢复、扩展、工具注入 |
| Amp | P1 | CLI JSON 或 SDK | thread continuation、交互控制 |
| Generic ACP | P1 | ACP JSON-RPC | capability negotiation、session load |

每个 Adapter 实现 create / resume、prompt、cancel、events、capabilities；审批、steering 为可选能力。统一事件：TextDelta、Reasoning（如公开提供）、ToolCall、ToolUpdate、PermissionRequest、FileChange、Usage、TurnEnd、Error，并保留 NativeEvent。不可用能力返回 Unsupported，不静默模拟。

建议 Cargo Workspace：desktop、host-daemon、client-sdk、protocol、herdr-client（hc JSON-RPC 客户端）、ssh-bootstrap、app-core、orchestrator、providers、mcp、storage、git-workspace；后期加入 provider-acp、remote-crypto、relay。首版可合并较小 crate。

## 06A / Multi-Host 与 SSH（P0）

### 产品语义
- Client 是隔离边界；Project 归属 Client；一个 Project 可绑定多个 Workspace，每个 Workspace 固定属于一个 Host 和一个绝对路径，带环境标签。
- 切换只改变当前视图与新任务目标，不迁移运行中的进程、会话、未提交变更或凭据。跨 Host 的 Git 同步、部署与上下文交接须显式触发。
- 客户端以 host_id + workspace_id + thread_id 定位资源；事件游标与命令去重按 Host 管理。多个连接方式指向同一 Host 时按已验证身份去重。
- 客户端本地保存 Client / Project / Host / Workspace 目录与连接配置，不复制远程会话库。

### 连接方式
| 模式 | 设计 | 能力 |
|---|---|---|
| Local | Unix socket；本地 daemon | 完整 |
| Daemon over SSH | 远端 daemon 由 herdr-core 托管运行，客户端经 SSH stdio 连接 | 完整；Agent 在服务器上运行，使用客户账号 |
| herdr-core | 远端只装 herdr-core（`hc`），不装本项目 daemon | 中等：持久终端、远程 exec / 文件操作、TUI Agent，见下表 |
| 纯 SSH | 远端什么都不装；Agent 在本地运行，通过 ssh 命令操作 | 受限，见下表 |

**优先级：Daemon over SSH > herdr-core > 纯 SSH。** 能装 daemon 的装 daemon；不能装 daemon 但能装 hc 的用 hc；都不行才用纯 SSH。

首版采用系统 OpenSSH，复用 ssh config、known_hosts、SSH agent、ProxyJump、端口与 IdentityFile。禁止自动接受未知或变化的 Host key。

### herdr-core 集成（SSH 下优先使用）
[herdr-core](https://github.com/herdrdev/herdr-core)（`hc`，Rust，Apache-2.0）是专为 Agent 设计的持久终端核心：无 UI，后台 core + holder 进程托管终端，core 重启或升级时终端不中断；通过 `hc machine add` 经 SSH 连接远端 core，自动安装或升级远端 hc，断线自动重连；对外提供 JSON-RPC API（OpenRPC schema、framed 模式的终端流、带 `seq` 的事件订阅、版本化 doc 存储）。

本项目把 hc 作为**远程终端与进程托管层**，不重复实现：

| 用途 | 做法 |
|---|---|
| SSH 连接管理 | 远程 Host 通过 `hc machine add` 接入；复用其 SSH config 解析、`--via` 自定义连接（跳板、WSL、容器）、断线重连与 `needs_login` 状态 |
| 远端 daemon 托管 | 以 `hc run --bg --keep --on <host>` 启动本项目 daemon，不依赖 systemd；daemon 崩溃由 hc 拉起新 shell 后重新启动（hc 不会重放原命令，需由启动脚本保证幂等） |
| daemon 连接 | 客户端经 `ssh <host> agentd connect` 走 stdio 连接 daemon（与 `hc connect` 同一模式），不开放端口 |
| 终端（原 P1 Terminal） | GPUI 内嵌终端直接 attach hc 终端（framed 模式、CREDIT 流控、观察者模式），本地与远程统一；不再自建 portable-pty 层 |
| herdr-core 模式下的 Agent | 远端 Agent 以 TUI 形式运行在 hc 持久终端中，GPUI attach 显示与接管；状态来自 OSC 7501 Program Status Protocol；结果通过 `hc read` 获取 |
| 本地 Agent 操作远端 | 优先使用 `hc exec --on` 和 `hc file read/edit/write --on`（精确编辑、原子多处替换）替代裸 ssh 命令；长命令用 `hc run --bg --on`，SSH 断开不中断 |
| 远端 Diff | `hc exec --on <host> git diff` |

**需要在 S1 验证的风险：**
- **结构化协议能否跑在 hc 上**：hc 以 PTY 终端为核心。Claude Code stream-json、Codex App Server 等原生 Adapter 需要干净的 stdio 管道，经 PTY 传输会受回显、行规程、CRLF 影响。因此原生 Adapter 仍由本项目 daemon 直接以管道启动 Agent；hc 只托管 daemon 本身和终端。若 `hc exec -i` 支持长时间双向流，再评估在 herdr-core 模式下直接运行原生 Adapter。
- **Agent 状态**：hc 只读取程序主动发出的 OSC 7501 状态，不识别 Agent 品牌、不猜屏幕文本。需确认 Claude Code / Codex 是否已支持，或通过 hooks / 包装脚本发出。
- **root 运行**：hc 文档建议不要以 root 运行 core。你的客户机通常用 root 登录，此时 hc 的所有客户端都拥有 root 能力。按本 PRD"不做权限管理"的原则可以接受，但要知道这一点。
- **安全边界**：hc 没有 API 密码或按客户端鉴权，同一 OS 用户的任何进程都能控制它；更新只校验 SHA-256，没有独立签名。
- **协议成熟度**：API 目前为 preview（protocol generation 1，版本 0.x），承诺只增不删。需要固定兼容的 hc 版本。
- **与编排的重叠**：hc 也有父子 Agent（`hc send` / `hc wait --children`）和模板。本项目编排以 Task 模型为准，hc 的父子关系只用于 herdr-core 模式下的 TUI Agent，避免出现两套任务树。

### 各模式能力差异
| 能力 | Daemon 模式 | herdr-core 模式 | 纯 SSH 模式 |
|---|---|---|---|
| 原生 Adapter（结构化事件） | 有 | 本地 Agent 有；远端 TUI Agent 无 | 本地 Agent 有 |
| Diff / 变更归属 | 远端 Git 实时追踪 | `hc exec git diff` 获取 | 任务结束后 ssh 执行 `git diff` |
| Worktree 隔离 | 有 | 可由 Agent 自建，编排不托管 | 不提供；同一远程目录的写任务串行 |
| 权限请求 | Agent 原生审批 | 本地 Agent 原生审批；远端 TUI Agent 在终端内处理 | Agent 原生审批（表现为整条 ssh 命令） |
| 断线后继续 | daemon 常驻 | hc 持久终端，远端程序继续 | 长命令随 SSH 断开中断 |
| 远程文件操作 | daemon API | `hc file` 精确编辑 | ssh + shell 命令 |
| 任务历史 | 远端 daemon | 本地 daemon + 远端 hc 终端历史 | 本地 daemon |

所有模式下写操作都按 Agent 自己的权限模式执行，编排层不额外确认。能力受限的 Workspace 在 UI 中标注，编排可用，不支持的步骤（如 Worktree）自动跳过。

### 远程部署
1. 用户选择 SSH Host（复用 ssh config），通过 `hc machine add --install` 接入：验证 Host key，hc 自动安装或升级远端 hc。首版目标 Linux x86_64 / aarch64。
2. 检测 OS / CPU / ABI、磁盘、已装 daemon 版本。经确认后上传带哈希校验的版本化 daemon 二进制（可用 `hc put` 或 `hc file write`）；原子安装、版本协商、失败回滚。无 Docker、无额外公网监听。已有 daemon 可复用。不能装 daemon 的 Host 停留在 herdr-core 模式。
3. 以 SSH 登录用户运行 daemon（通常为 root），由 hc 持久终端托管（`--keep`）；若 hc 报告 `keeps_running_after_logout=false`，提示执行 `loginctl enable-linger`。服务器重启后的自启动可选 systemd。SSH 断开不结束 daemon 或 Agent。**daemon 常驻，不提供离场清理流程**；升级与手动卸载命令保留。
4. 在远端检测 Agent、依赖、登录状态与能力；缺失时提示安装或登录。远端 Agent 使用该服务器上客户自己的账号。
5. 浏览远端目录并绑定 Workspace。

### 跨 Host 编排
P0 支持多 Host 并行连接、切换，以及各 Host 内独立编排。自动跨 Host 委派放到后期：预留 host_id、任务路由、产物引用、幂等 ID；待定义协调者离线、部分失败与恢复语义后实现。不跨 Client 委派。

### 验收
| 测试 | 条件 |
|---|---|
| SSH Bootstrap | 连接、验证 Host key、安装 / 升级 / 回滚；支持 SSH config 与跳板 |
| 多 Workspace | 同项目绑定本地与远端路径，两个 Host 同时运行 Agent；切换不串会话、不改变 Git 状态 |
| 独立生命周期 | 关闭桌面、断开 SSH 后远端 Agent 继续；重连后补发事件；daemon 重启准确标记不可恢复任务 |
| herdr-core | 经 hc 添加 Host 并自动安装；GPUI attach 远端 hc 终端；断开 SSH 后远端终端继续，重连后可 attach；本地 Agent 通过 `hc file` 修改远端文件 |
| 纯 SSH | 本地 Agent 通过 SSH 修改远端文件；任务结束后可查看远端 diff |
| 安全 | 错误 Host key 拒绝连接；不同 Client 的 Thread / 产物不可互相引用 |

## 06B / Agent Account Manager（P1）

### 账号归属
- **本地 Host**：作者自己的多个 Claude Code / Codex 账号。
- **客户 Host**：客户自己的账号，只在该 Host 上登录和使用，属于该客户的隔离域；不从本地复制凭据到远程，也不反向复制。 本地运行但作用于客户 Host 的 Agent（herdr-core 本地 Agent、纯 SSH）同样只用该客户的账号（Client 专属配置目录），不回退到作者账号；需要用自己的账号时由用户自行在该目录登录。

### 产品需求
- 每个 Provider 支持多个 Account Profile（首版 Claude Code、Codex）：添加、独立授权、重命名、退出、删除、重新授权、查看身份；不影响其他账号的运行进程。
- Accounts Dashboard：Host、别名、授权类型、订阅类型（若可获取）、登录状态、额度窗口、已用百分比、重置时间、数据来源、最后更新时间。未知显示 Unknown，过期显示 Stale；不用 token 数估算订阅额度。
- 账号选择优先级：显式会话选择 > Workspace 默认 > Host Provider 默认。
- 会话内手动切换账号：**尽力保留 native session，失败则通过 Handoff 新建 native session**，不作为硬性保证。
- 额度不足时暂停受影响任务并显示重置时间；不自动轮换账号。

### 实现方案
- daemon 持有本地账号注册表。Codex 使用独立 CODEX_HOME；Claude Code 使用独立 CLAUDE_CONFIG_DIR。按进程注入环境变量，不修改全局登录状态，清理可能覆盖身份的继承 API Key 环境变量。
- Codex 额度：优先 account/read、account/rateLimits/read 等 App Server 接口。
- Claude Code 额度：优先官方结构化输出 / Status Line rate_limits；其次在指定账号环境调用 CLI /usage；无可靠来源时只显示最后已知数据或 Unknown。不依赖未公开接口，不发 prompt 探测额度。刷新下限每 profile 5 分钟，429 遵循 Retry-After。
- 切换流程：prepare → 等待空闲 → stop → launch（注入目标 profile）→ resume（若支持）→ verify → commit；失败 rollback，无法恢复则标记 needs_attention，不自动重发原任务。
- AccountProfile {id, host_id, provider_id, alias, external_identity_ref?, auth_kind, config_dir, status, created_at}；QuotaSnapshot {profile_id, bucket_id, window_seconds?, used_percent?, reset_at?, observed_at, source, status}。
- 凭据只由各 Agent 自己保存在其 config dir / OS secret store 中；不进入 SQLite、日志、MCP、导出文件或 Agent prompt。

### 验收
| 场景 | 条件 |
|---|---|
| 多账号 | 本地 Claude Code 与 Codex 各两个账号独立登录、并行执行；退出一个不影响其余 |
| 额度 | Codex 官方查询结果与 UI 一致；Claude 无来源时显示 Unknown / Stale |
| 会话绑定 | 切换默认账号不改变已有会话身份；手动切换失败可回滚或走 Handoff |
| 远程 | 客户 Host 上的账号独立管理、只在该 Host 使用 |

## 06C / Remote Control（P2，期间沿用 Paseo）

手机控制放到最后。在此之前用 Paseo 满足移动端需求。设计约束保留，供实现时使用：

- **架构**：Host daemon 与手机分别主动建立出站 WSS 连到盲转发 Relay；Relay 按随机路由 ID 转发密文，不持有密钥，无数据库、无持久化日志，可自托管。daemon 是唯一权威，本地 UI 与远程 UI 使用同一协议。
- **配对**：桌面显示一次性二维码（协议版本、Relay 地址、路由 ID、Host 公钥、短时配对秘密）；手机扫码后完成经认证的端到端握手，Host 本地确认新设备；配对秘密一次性、5 分钟过期。
- **加密**：采用成熟 Noise 实现（如 Rust snow），具体 pattern 在实现前单独设计；前向保密、AEAD、方向独立密钥、消息计数、拒绝重放与低阶公钥。不自行拼装密码协议。参考 Paseo 低阶公钥漏洞 GHSA-2xhx-c69r-qj4j。
- **设备权限**：配对即拥有完整控制权；支持即时撤销设备。手机上可回应 Agent 原生权限请求。
- **恢复**：命令带幂等 ID，按 `host_seq` 补发事件；Relay 不参与历史恢复。
- **验收**：蜂窝网络经 Relay 控制 Host；抓包和 Relay 进程中只有密文；篡改、替换 Host key、重放、降级均失败；撤销设备被拒绝；Relay 重启不丢 Host 历史。

## 07 / 可靠性与资源保护

- **不做权限管理**：编排层不拦截 Agent 动作，不强制只读，不限制 production 写入；Agent 实际能力由其原生 sandbox / permission mode 及运行用户的 OS 权限决定。Settings 中可为每个 Agent、每个角色设置默认权限模式。
- **防失控**：子任务默认最大深度 2、每个根任务并发 3、单任务超时 20 分钟（可配置）；一键停止所有任务。
- **客户隔离**：read_thread、handoff、Context 引用不跨 Client。
- **认证**：本地 daemon IPC 仅当前 OS 用户可访问；MCP 端点使用会话 token；SSH 严格校验 Host key。
- **数据**：日志不记录 token 与环境变量秘密；导出含源码时提示。数据库事务、schema 迁移、异常恢复需有测试。
- Worktree 只是 Git 变更隔离，不是 OS 沙箱。默认不自动 push / merge。

### MVP 验收目标（建议值，待实测）
| 指标 | 条件 |
|---|---|
| Provider | S0 两个、S1 四个 Adapter 通过统一契约测试；不支持的能力明确标注 |
| 多会话 | 3 个 Agent 同时运行（可跨 Host），切换不丢输出、不阻塞 UI |
| 流式展示 | 本地收到事件到 UI 可见 p95 ≤ 100ms |
| 长历史 | 10,000 条事件的会话可滚动、搜索、按需加载 |
| 编排 | 双 Agent 委派、返回、失败、超时、取消均可追溯 |
| 恢复 | 强制退出后历史可恢复；未完成任务正确标记 |
| Git | 两个写任务使用独立 worktree；未经确认不合并 |
| 性能 | Linux 冷启动 ≤ 3s、空闲 RSS ≤ 200MB（不含 Agent） |

## 08 / 实施路线

| 阶段 | 交付物 | 退出条件 |
|---|---|---|
| S0 本地基础 | 本地 daemon、Claude Code + Codex Adapter、GPUI 流式聊天、SQLite 事件日志 | Linux 构建；两个 Agent 可在 GPUI 中对话、取消、处理原生权限请求；关闭 GUI 后 daemon 继续运行；确认 GPUI 组件库兼容性；i18n 框架接入，中英切换可用；Linux 中文输入法在 Composer 中可用 |
| S1 多 Host 工作台 | Client / Project / Workspace / Thread；herdr-core 集成（Host 接入、daemon 托管、终端 attach）；herdr-core 模式与纯 SSH 模式；端口预览（SSH 转发到本机浏览器）；OpenCode、Pi Adapter | 同项目本地与远端 Workspace 并行运行；SSH 断开后远端任务继续、重连补发事件；GPUI attach 远端 hc 终端；验证原生 Adapter 与 hc 的边界、OSC 7501 状态来源；历史恢复与长列表性能验证 |
| S2 编排闭环 | Role Registry、编排 MCP、Handoff、Task Inspector、管理会话、`@thread` 引用、审查交叉模型 | 两个不同 Agent 完成委派与结果回传；失败 / 取消 / 超时可追踪；不跨 Client 引用 |
| S3 工程化 | Worktree、Diff、Review 循环、合并任务、重试恢复 | 在真实客户仓库完成"实现—评审—合并"演示 |
| S4 账号 | Account Manager、额度面板、手动切换 | 06B 验收通过 |
| S5 扩展 | Workflow / DAG、ACP、Amp、Remote Control（Relay + 手机）、Windows / macOS | 按实际使用排序 |

不部署云端业务后端。不承诺日期，先用 S0 实测结果估算。

**自举（dogfooding）**：S0 退出后，Regia 自身的开发改在 Regia 中进行（本地 Thread 对话、实现与审查）；S1 后用它管理客户 Host；S2 编排闭环可用后，"DeepSeek 实现 → GPT 审查 → 修复 → 复核"的循环由 Regia 的编排 MCP 与管理会话承担，取代当前经 Paseo 的外部编排。每个阶段的退出验收都至少包含一次用 Regia 完成的真实开发任务，使用中发现的问题作为下一阶段的输入。

## 09 / 待决定事项与参考

**待决定：** 产品名称；开源许可证；GPUI 组件库选型；Amp 是否提前；跨 Host 自动委派语义；手机端框架（P2 时再定）。

**需要核实的引用（v0.5 中出现、尚未打开确认）：**
- GPUI 组件库：已确认为 [longbridge/gpui-kit](https://github.com/longbridge/gpui-kit)（crate `gpui-kit` 0.12，包含原 gpui-component），自带 AI skill，见 S0 design D8。
- Codex App Server 文档地址 `learn.chatgpt.com/docs/app-server`
- `anthropics/claude-code/issues/89993`

**参考：** herdr-core https://github.com/herdrdev/herdr-core （docs/machines.md、docs/security.md、schema/README.md，2026-12-03 查阅）；T3 Code https://github.com/pingdotgg/t3code ；Paseo https://github.com/getpaseo/paseo （SECURITY.md、docs/architecture.md、public-docs/connectivity.md）；Paseo 安全公告 https://github.com/getpaseo/paseo/security/advisories/GHSA-2xhx-c69r-qj4j ；Amp https://ampcode.com/ ；GPUI https://www.gpui.rs/ ；Codex https://github.com/openai/codex ；OpenCode https://github.com/anomalyco/opencode ；Pi https://github.com/badlogic/pi-mono ；ACP https://agentclientprotocol.com/ ；Claude Code 设置 https://code.claude.com/docs/en/settings ；Paseo Account Switcher https://github.com/dutchakdev/paseo-plugin-account-switcher ；T3 Code Provider 文档 https://github.com/pingdotgg/t3code/tree/main/docs/user ；Magpie https://github.com/yetone/magpie ；Zed Remote Development https://zed.dev/docs/remote-development ；VS Code Remote SSH https://code.visualstudio.com/docs/remote/ssh 。

当前仅为产品与架构设计；未审计参考项目源码，未实测 GPUI / Provider 兼容性、远程部署、凭据隔离与性能。S0 需记录参考 commit、CLI 版本与许可证。
