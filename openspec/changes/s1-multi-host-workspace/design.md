# Design

## Context

- 动机见 proposal.md - Why；行为合同见 `specs/`。
- S0（change `s0-local-foundation`，并行编写、尚未归档）提供：本地 daemon、Unix socket 协议、SQLite 事件日志（`host_seq` / `thread_seq`）、统一 Provider 契约与 Claude Code / Codex Adapter、GPUI 外壳与 i18n。S1 假设这些已按 PRD 05、06 节实现；若 S0 定稿后不一致，在 S1 实施前对齐（见 Open Questions）。
- 本机 hc 版本 0.1.23。只读查看 `hc --help`、`hc --skill`、`hc schema` 得到的事实（影响本设计）：
  - JSON-RPC API 方法：`hello`（协议代、core 身份、`framed: true` 切换到帧模式）、`terminal.run/list/get/read/attach/send/keys/interrupt/wait/keep/label/kill/rm/put*`、`machine.add/list/connect/rename/rm`、`machine.exec`、`file.read/write/edit`、`doc.get/set`、`events.subscribe`、`server.status/restart/stop`、`rpc.discover`。
  - `hc connect` 在 stdin/stdout 上讲协议（`ssh box hc connect` 模式）；`machine.add` 经 ssh（或 `--via` 自定义命令，要求"双向原样传字节且不提问"）拨号并检查远端 hc；`--install` 无交互安装远端 hc。
  - `machine.exec`：无终端，返回退出码与原始输出（base64），默认超时 60 s、最大 600 s，调用者断开即结束；`-i` 只是把管道输入喂给 stdin。**它不是长时间双向流通道。**
  - `file.edit`：每个 `old` 必须恰好出现一次，多处替换全成或全败；`file.write` 整体替换（读者只看到旧或新）。
  - `events.subscribe`：快照 + 有序事实变化（created / lost / restarted / status / turn / …），15 s 心跳，落后时发 `missed` + 新快照。
  - 状态只来自 OSC 7501（idle / working / done / blocked / error）；普通程序不报告。`--keep` 在丢失后用 OSC 7577 resume 命令或新 shell 恢复，**不重放原命令**。
  - 机器 JSON 含 `keeps_running_after_logout`（true / false / null）与 `needs_login` 状态。
  - hc 文档未说明 `machine add` 对未知 Host key 的处理方式（取决于其调用的系统 ssh 选项），需实测。

## Goals / Non-Goals

**Goals:**
- 四种连接方式在同一客户端内并存，Host 之间故障隔离。
- 远端 daemon 与本地 daemon 为同一二进制、同一协议；远端只多一层"hc 托管 + ssh stdio 传输"。
- 把 hc 的风险收敛在 `herdr-client` 一个 crate 后面，hc 不可用时 `daemon_ssh` 有回退路径。
- OpenCode、Pi 通过同一契约测试。

**Non-Goals:**
- 跨 Host 自动委派、跨 Host Git 同步（PRD 06A 后期）。
- 账号管理（S4）、Worktree / 合并（S3）、编排 MCP（S2）。
- Windows / macOS 远端；远端离场清理流程。
- 在 hc PTY 上运行结构化原生 Adapter（仅做验证 spike，见 D4）。

## Decisions

### D1. 客户端目录库与 daemon 会话库分离
客户端本地 SQLite（目录库）保存 Client / Project / Host / Workspace 与连接配置、每个 Host 的 `host_seq` 游标；Thread / Event / Provider 只在所属 Host 的 daemon 库中。`herdr_core` 与 `ssh_only` Host 没有远端 daemon，其 Thread 存在**本地 daemon**中，Workspace 记录指向远端 Host + 路径。
- 备选：客户端缓存远端事件以便离线浏览 → 违反 PRD 06A"不复制远程会话库"，且引入双写一致性问题，放弃。
- Workspace 表在 daemon 侧也存一份（Thread 需要 workspace_id 外键）；客户端目录为权威，daemon 侧为投影，以 workspace_id 关联。Client 隔离检查在 daemon 侧按 workspace → project → client 链执行，因此 daemon 侧需要 client_id 投影（只含 id，不含 name / notes）。

### D2. Host 身份
- `local` / `daemon_ssh`：daemon 首次启动生成 Ed25519 身份密钥（PRD `identity_public_key`），协议握手中签名挑战；客户端按公钥去重与防替换。
- `herdr_core`：以 hc `hello` 返回的 core 身份 + SSH Host key 指纹作为身份。
- `ssh_only`：以 SSH Host key 指纹作为身份。
- 备选：只用 SSH Host key → 无法区分同一机器上的多个 daemon / hc session，也无法发现 daemon 被替换，放弃。

### D3. Host key 严格校验放在 hc 之前
接入流程：`ssh -o StrictHostKeyChecking=yes -o BatchMode=yes <target> true` 预检 → 失败且原因为未知 key 时，用 `ssh-keyscan`（经相同 ProxyJump）取指纹给用户确认 → 用户确认后写入 known_hosts → 再调用 `machine.add`。已变化 key 直接拒绝（`host_key_mismatch`）。
- 理由：hc 用系统 ssh，但我们无法确认它是否带 `accept-new` 之类选项；在 hc 之前完成校验，保证 hc 拨号时 known_hosts 已有确定记录，hc 无论采用什么策略都不会"首次接受"。实测 hc 行为后如果它本身严格，预检仍保留（成本低）。
- `--via` 自定义连接（容器 / WSL）不经 SSH，Host key 校验不适用，UI 标注"自定义通道，未校验 Host key"。

### D4. 原生 Adapter 不跑在 hc PTY 上（PRD 风险：PTY vs 结构化 stdio）
- `daemon_ssh`：Agent 由远端 daemon 以管道启动（与本地一致），hc 只托管 daemon 进程本身。
- `herdr_core`：原生 Adapter Agent 在本地运行（本地 daemon 管理），远端只运行 TUI Agent。
- 客户端 ↔ 远端 daemon：`ssh <target> regia-daemon connect`（暂名），**直接走系统 ssh 的 stdio**，不经 hc。原因：`machine.exec` 有 600 s 上限且随调用者断开结束，不能承载常驻协议连接；而 ssh 管道是干净的 8-bit 通道，无 PTY 回显 / 行规程 / CRLF 问题（ssh 不分配 tty：`-T`）。
- 验证 spike（tasks 组 3）：在 hc 终端中运行一个 JSONL 回显程序，测量回显、CRLF 转换、大消息与二进制安全；结论写入 `docs/`。仅当 spike 证明安全才考虑在 `herdr_core` 模式下远端运行原生 Adapter（S1 不实现）。
- 回退：若未来 hc 提供长时双向流，可替换 ssh 直连；接口在 `client-sdk` 的 Transport trait 后面，替换不影响上层。

### D5. hc 托管 daemon 与幂等启动
- 启动：`terminal.run`（on = 机器名，argv = 启动脚本，`keep: true`，`outlive_parent`，标签 `regia.role=daemon`、`regia.version=<v>`）。
- 启动脚本：持有 daemon 数据目录下的 flock 锁 → 若已有健康实例（锁被持有且健康 socket 应答）则以 0 退出并打印状态 → 否则 `exec` daemon。hc 不重放原命令，`--keep` 恢复时得到的是新 shell，因此启动脚本还需在恢复时被重新执行：首版做法是由客户端在 `events.subscribe` 收到该终端 `restarted` 事件时调用 `terminal.send` 重新执行启动脚本；并评估 daemon 发出 OSC 7577 resume 命令（让 hc 直接重启 daemon，而不是开 shell）——若 7577 可用则优先，send 方案作为回退。
- 不依赖 systemd；服务器重启后的自启动作为可选项，仅文档说明 systemd unit 示例。
- 备选：systemd 用户服务 → PRD 明确"不依赖 systemd"；需要 linger 与 root 差异处理，放弃为默认。

### D6. hc 版本固定（PRD 风险：协议 0.x）
- 在 `herdr-client` 声明 `SUPPORTED_PROTOCOL_GENERATION = 1` 与 hc 版本范围（初始 `>=0.1.23, <0.2.0`，S1 实测后确定）；`hello` 握手检查，不符即 `hc_version_unsupported`。
- hc 的 OpenRPC 文档（`rpc.discover` / `hc schema`）快照入库（`crates/herdr-client/schema/`），CI 中对比快照，新增方法允许、缺失或签名变化则失败——对应 hc "只增不删" 承诺的自动核验。
- 远端 hc 版本由 hc 自身的 machine update 管理；我们只在接入 / 升级前检查并提示，不自动升级本地 hc。

### D7. OSC 7501 状态来源（PRD 风险）
- hc 只读程序主动发出的 OSC 7501；不识别 Agent 品牌。S1 验证 Claude Code、Codex 当前版本是否原生发出（实测记录版本号）。
- 若不发出：提供可选包装方式——优先用 Agent 自身 hooks（如 Claude Code 的 hooks 在 UserPromptSubmit / Stop / Notification 时输出 OSC 7501 到终端），其次为 Codex 写 notify 包装脚本；包装只发状态，不改变 Agent 行为。
- 无论是否可用，spec 要求无报告时显示"未知"，绝不猜屏幕文本；因此即使包装失败，功能仍正确，只是降级。

### D8. root 运行与 hc 无 API 鉴权（PRD 风险：安全边界）
- 事实：客户机通常 root 登录；hc core 无 API 密码、无按客户端鉴权，同一 OS 用户的任何进程都能控制它；更新只校验 SHA-256，无独立签名。
- 决定：按 PRD"不做权限管理"接受，不自建鉴权层。措施仅限于：
  - Hosts 页对 root 运行的 Host 显示提示（一次性、可关闭），并在文档中写明影响面：该服务器上任何 root 进程都可操作 hc 与 daemon；本项目 daemon 的本地 IPC 也仅按 OS 用户隔离。
  - daemon 二进制上传由我们自己做 SHA-256 校验（发布清单），与 hc 的更新机制无关。
  - 远端 daemon 不监听端口（D4），攻击面不扩大到网络。
- 这与 PRD 07 "认证：本地 daemon IPC 仅当前 OS 用户可访问"一致，不是新增冲突。

### D9. herdr-core 模式下本地 Agent 操作远端
本地 Agent 的原生工具只操作本地文件系统。方案：为 `herdr_core` / `ssh_only` Workspace 的本地 Agent 注入一个"远端工作区"MCP 工具集（read / write / edit / exec / diff），在 daemon 内实现，分别映射到 hc `file.*`、`machine.exec`（herdr_core）或 ssh 命令（ssh_only）；同时在会话指令中说明目标目录在远端。Agent 的本地 cwd 为本地 daemon 下的临时目录。
- 无法注入 MCP 的 Agent：退化为在指令中给出 `hc exec --on` / `ssh` 命令用法，由 Agent 用自身 shell 工具执行（审批表现为整条命令，符合 PRD 06A 表格）。
- 该 MCP 不做读写范围校验（PRD 原则），只做 Workspace→Host 路由。
- 这与 S2 的编排 MCP 是两个工具集；S2 合并注入策略时统一。

### D10. 纯 SSH 模式
- 通过系统 OpenSSH ControlMaster 复用连接（ControlPath 放在本地 daemon 运行目录，权限 0700），减少每条命令的握手开销。
- 同目录串行：本地 daemon 维护按 `(host_id, root_path)` 的写锁；只读标注只影响调度，不是权限保证。
- Diff：任务结束后执行 `git -C <root> diff` 与 `git status --porcelain`。

### D11. 终端 attach
- 使用 hc framed 模式 `terminal.attach`（CREDIT 流控、观察者模式）；每个 Host 一条 hc 连接，终端流复用。
- 渲染：S1 选定一个终端仿真 + GPUI 渲染实现（候选在实施时评估，选型写入 design 附录与 docs），要求 CJK 宽字符正确；渲染落后时合帧。
- `restarted` 事件后自动重新 attach（hc 文档：丢失会结束流，需在 restarted 后重新 attach）。

### D12. OpenCode / Pi Adapter
- OpenCode：daemon 启动 `opencode serve`（绑定 127.0.0.1、随机端口），HTTP + SSE；每个 daemon 一个服务实例，多会话复用；健康检查失败即重启服务，并把受影响 Thread 标记 interrupted。
- Pi：管道启动 RPC 模式（JSONL）；每个 Thread 一个进程。
- 两者先写契约测试的录制夹具（fixture），CI 中用夹具回放；真实 CLI 的冒烟测试标记为需本机安装，手动运行。

## Risks / Trade-offs

- [结构化协议经 PTY 失真] → D4：原生 Adapter 永不经 hc PTY；客户端↔daemon 走 ssh 管道；spike 记录结论。
- [OSC 7501 不被 Agent 支持] → D7：hooks / 包装脚本；否则状态显示"未知"，功能降级但正确。
- [hc 以 root 运行、无 API 鉴权、更新无签名] → D8：接受并告知；不扩大网络攻击面；daemon 二进制自行哈希校验。
- [hc 协议 0.x 变化] → D6：版本范围 + 握手检查 + OpenRPC 快照比对；所有 hc 调用集中在 `herdr-client`。
- [hc 不可用或被弃用] → `daemon_ssh` 回退：daemon 可由 `ssh` 直接以 `nohup`/`setsid` 启动并由启动脚本守护（无持久终端、无终端 attach），连接方式仍为 ssh stdio；`herdr_core` 模式回退为 `ssh_only`。回退路径在 tasks 中只做最小可用验证。
- [hc 父子终端与 Task 树重叠] → spec 规定 Task 模型唯一权威；hc 父子关系仅用于 TUI 终端列表。
- [hc keep 不重放原命令] → D5 幂等启动脚本 + restarted 事件重执行 / OSC 7577。
- [ssh_only 断线中断长命令] → spec 如实标注 interrupted；建议用户升级到 herdr-core 模式。
- [多 Host 并行导致 UI 阻塞] → 每 Host 独立 tokio 任务与有界通道，UI 只消费合并后的快照。

## Migration Plan

- 数据：S0 库新增 Client / Project / Host / Workspace 表与 Thread.workspace_id 外键；对 S0 已有 Thread 迁移到一个自动创建的"默认 Client / 默认 Project / 本地 Workspace"下。迁移有回滚测试。
- 远端部署回滚：见 remote-host spec "升级与回滚"；旧版本二进制保留至下次成功升级。
- 无对外发布用户，无兼容负担。

## Conflicts with PRODUCT.md（明确指出）

- PRD 06A "daemon 连接：客户端经 `ssh <host> agentd connect` 走 stdio" 与 "远端 daemon 由 herdr-core 托管运行，客户端经 SSH stdio 连接" 一致；但 PRD 06A 连接方式表把 daemon over SSH 描述为"由 herdr-core 托管"，本设计额外提供无 hc 的回退（见 Risks 中"hc 不可用或被弃用"），属于补充而非偏离。
- PRD 06A 表格 herdr-core 模式"Worktree：可由 Agent 自建，编排不托管"与 PRD 06A 正文"不支持的步骤（如 Worktree）自动跳过"一致；本设计按"编排不托管，自动跳过"实现。
- PRD 06A "纯 SSH：同一远程目录的写任务串行"，但 PRD 不做权限管理、系统无法判断写操作；本设计默认所有运行视为写任务，只读仅为用户调度标注（spec 已写明），需产品负责人确认。

## Open Questions

- S0 定稿的协议握手是否已包含 daemon 身份签名；若无，S1 在 `remote-host` 范围内补充（不改变 S1 spec）。
- hc `machine add` 对未知 Host key 的实际行为（D3 预检保证无论如何都安全，只影响提示文案）。
- 终端仿真 / 渲染组件选型（不影响 spec）。
- OpenCode 是否提供原生权限请求事件的稳定接口版本（影响能力声明，不影响 spec 结构）。
