# Tasks

## 1. 工作区模型与数据迁移

- [ ] 1.1 在客户端目录库与 daemon 库中新增 Client / Project / Host / Workspace 实体及 Thread.workspace_id，编写正向与回滚迁移；验证：迁移单元测试在空库与含 S0 数据的库上均通过，S0 已有 Thread 归入自动创建的默认 Client / Project / 本地 Workspace
- [ ] 1.2 实现 Workspace 创建校验（绝对路径、同 Project 下 Host+路径唯一、Host 与路径不可修改）与环境标签；验证：单元测试覆盖 `workspace_path_not_absolute`、`workspace_already_bound` 场景
- [ ] 1.3 实现 daemon 侧 Client 边界检查（workspace → project → client 链）与错误码 `client_boundary_violation`；验证：集成测试中跨 Client 引用 Thread 被拒绝、同 Client 跨 Project 引用成功
- [ ] 1.4 新增错误码与环境标签的 zh-CN / en 文案；验证：i18n 缺失 key 检查通过，伪本地化下无截断
- [ ] 1.5 在 `docs/` 中记录工作区模型与客户隔离规则；验证：文档中的实体字段与迁移后的表结构一致（评审检查）

## 2. 多 Host 连接层与 Host key 校验

- [ ] 2.1 在客户端 SDK 中抽象按 Host 的 Transport（Unix socket / ssh stdio），每个 Host 独立任务与有界通道；验证：测试中一个 Host 连接挂起时另一个 Host 的事件延迟不受影响
- [ ] 2.2 实现按 Host 的 `host_seq` 游标持久化与重连补发；验证：集成测试模拟断线（120 断开、180 重连）后收到 121–180 全部事件且无重复
- [ ] 2.3 实现按 Host 的命令幂等 ID 与 daemon 侧去重；验证：重发同一幂等 ID 的"发送消息"命令只追加一条用户消息
- [ ] 2.4 实现 SSH 预检与 Host key 流程（严格校验、未知 key 指纹确认、变化 key 拒绝、复用 ssh config / ProxyJump）；验证：在测试 sshd 容器上替换 Host key 后连接返回 `host_key_mismatch`，经跳板容器连接成功
- [ ] 2.5 实现 daemon 身份公钥握手校验与按身份去重；验证：两个 ssh 别名指向同一 daemon 时提示合并；替换 daemon 身份后返回 `host_identity_changed`
- [ ] 2.6 编写连接层文档（游标、幂等、Host key 流程）；验证：文档步骤在测试容器上按文档操作可复现

## 3. herdr-core 客户端与风险验证 spike

- [ ] 3.1 实现 hc JSON-RPC 客户端（`hello` 握手、framed 模式、`machine.*`、`terminal.*`、`file.*`、`machine.exec`、`events.subscribe`）；验证：对本机 hc 0.1.23 的集成测试覆盖握手、`terminal.list`、`file.read`、事件订阅心跳
- [ ] 3.2 实现 hc 版本范围与协议代检查，并把 `hc schema` 输出快照入库，CI 比对方法与签名；验证：伪造不兼容版本握手返回 `hc_version_unsupported`；删除快照中某方法时 CI 失败
- [ ] 3.3 实现 hc 错误与机器状态（在线 / 重连中 / `needs_login`、`keeps_running_after_logout`）到稳定错误码与 Host 状态的映射；验证：单元测试覆盖每种映射，`remote_edit_not_unique` 保留原始错误
- [ ] 3.4 Spike：在 hc 终端中运行 JSONL 回显程序，测量回显、CRLF、大消息与二进制安全，并测量 `machine.exec -i` 能否承载长时双向流；验证：结论与数据写入 `docs/spikes/hc-pty-vs-stdio.md`，并据此确认 design D4
- [ ] 3.5 Spike：验证 Claude Code、Codex 当前版本是否发出 OSC 7501，不发出时用 hooks / 包装脚本发出；验证：结论（含 Agent 版本号）写入 `docs/spikes/osc7501-status.md`，`hc get` 能读到包装后报告的状态
- [ ] 3.6 Spike：实测 `hc machine add` 对未知与已变化 Host key 的行为；验证：结论写入 `docs/spikes/hc-host-key.md`，并确认 2.4 的预检在 hc 之前生效

## 4. 远端接入、daemon 托管与部署

- [ ] 4.1 实现添加 Host 向导与连接方式探测推荐（daemon_ssh > herdr_core > ssh_only，显示未采用原因）；验证：在三种测试容器（可装 daemon / 只能装 hc / 都不能装）上分别得到对应推荐
- [ ] 4.2 实现经 hc 接入机器与确认后自动安装远端 hc；验证：在无 hc 的测试容器上添加 Host 后 `hc machine ls` 可见且 Hosts 页显示在线与 hc 版本
- [ ] 4.3 实现远端环境检测与 daemon 二进制上传（哈希校验、原子安装、复用已有兼容版本）；验证：篡改上传文件时返回 `daemon_hash_mismatch` 且旧版本可用；已装兼容版本时跳过上传
- [ ] 4.4 实现幂等启动脚本与 hc keep 托管（标签、restarted 事件后重新执行或 OSC 7577 resume）；验证：`kill -9` 远端 daemon 后自动恢复且只有一个实例，客户端补发事件
- [ ] 4.5 实现经 ssh stdio 连接远端 daemon（不开放端口）；验证：连接期间远端 `ss -lntu` 无新增监听端口；断开 SSH 后远端 Agent 继续，重连后补发
- [ ] 4.6 实现 daemon 升级（协议协商 + 健康检查）、失败回滚与手动卸载命令；验证：注入协商失败的新版本后显示 `daemon_upgrade_rolled_back` 且旧版本恢复运行
- [ ] 4.7 实现 linger 提示、root 运行提示与连接诊断页（分阶段结果、脱敏）；验证：在未启用 linger 的容器上显示建议命令；诊断输出中不含 token 与环境变量秘密
- [ ] 4.8 实现远端 Agent 检测（版本、登录状态、能力），不复制本地凭据；验证：远端未登录 Codex 显示 `provider_not_logged_in`
- [ ] 4.9 实现 Client 专属 Agent 配置目录（按 Client × Provider），本地运行且作用于客户 Host 的 Agent 只用该目录启动并清除继承 API Key；未配置返回 `client_account_required`；验证：remote-execution-modes 中"客户账号"两个场景
- [ ] 4.10 编写 Hosts 部署向导与"root 运行与 hc 安全边界"文档；验证：按文档在新的测试容器上完成接入与部署

## 5. herdr-core 模式与纯 SSH 模式

- [ ] 5.1 实现 Workspace 能力声明与 UI 标注、不支持步骤自动跳过并记录原因事件；验证：`ssh_only` Workspace 的 Worktree 操作禁用并显示 `capability_unsupported_in_mode`
- [ ] 5.2 实现"远端工作区"工具集（read / write / edit / exec / diff）在 herdr_core 下映射到 hc、在 ssh_only 下映射到 ssh 命令，并注入本地 Agent；验证：本地 Claude Code 在两种模式下各修改一个远端文件成功，两处替换中一处失败时均不生效（herdr_core）
- [ ] 5.3 实现 herdr_core 模式远端 TUI Agent 启动、OSC 7501 状态显示（无报告显示未知）、`blocked` 提示与 `hc read` 结果读取；验证：用会发出 OSC 7501 的测试程序驱动 idle → working → blocked → done，UI 状态一致；不发报告的程序显示"未知"
- [ ] 5.4 实现 herdr_core 下长命令走远端后台终端；验证：断开 SSH 5 分钟后重连，构建命令输出完整、退出码可见
- [ ] 5.5 实现 ssh_only 的 ControlMaster 复用、按目录写任务串行（只读标注可并行）、任务结束后远端 Diff、断线标记 interrupted（`ssh_disconnected`）；验证：集成测试覆盖排队原因码 `serialized_remote_dir`、断线中断与 Diff 显示
- [ ] 5.6 编写两种模式能力对照与使用文档；验证：文档表格与 Workspace 能力声明测试断言一致

## 6. 内嵌终端

- [ ] 6.1 实现 GPUI 终端视图（终端仿真、CJK 宽字符、尺寸同步）并完成渲染组件选型记录；验证：对含中英混排与宽字符的固定输出做快照测试
- [ ] 6.2 实现 framed attach（CREDIT 流控、合帧）、观察 / 接管模式切换、新建终端（Workspace 根目录）；验证：高输出终端运行时另一 Thread 流式输出 p95 延迟仍 ≤ 100ms；默认观察模式下按键不发送
- [ ] 6.3 实现断开后重新 attach 与 restarted 事件自动重新 attach；验证：断开 SSH 3 分钟后重新 attach 可见断开期间输出
- [ ] 6.4 验证接管模式下 fcitx5 中文输入只发送确认文本；验证：手动测试记录写入 `docs/`，并附终端视图使用说明

## 6A. 端口预览

- [ ] 6A.1 daemon 检测 Regia 进程树新开的 TCP 监听端口（Linux 读 /proc/net/tcp{,6} 与进程 inode 映射）并发出事件；验证：集成测试中由会话启动的服务被检测到，预先存在的无关监听不出现
- [ ] 6A.2 客户端实现 SSH 本地端口转发（仅绑定回环、冲突时换端口、herdr-core 模式优先用 hc 通道否则回退 SSH）、一键在浏览器打开；验证：对测试 Host 上的 HTTP 服务转发后可访问，本地端口被占用时自动换端口
- [ ] 6A.3 端口面板（本地地址、远程端口、来源、状态、关闭）、断线重连后自动恢复、退出时清理；验证：断开 SSH 1 分钟后转发自动恢复；退出客户端后 `ss -ltn` 无遗留监听

## 7. OpenCode 与 Pi Adapter

- [ ] 7.1 实现 OpenCode Adapter（服务生命周期、回环监听、SSE 事件映射、权限透传、取消、恢复）；验证：统一契约测试套件以录制夹具回放全部通过；服务崩溃时 Thread 标记 `provider_process_exited`
- [ ] 7.2 实现 Pi Adapter（RPC 管道、事件映射、审批能力如实声明、恢复、取消）；验证：统一契约测试套件以录制夹具回放全部通过；能力视图显示审批不支持及原因
- [ ] 7.3 在本地与一个 daemon_ssh 测试 Host 上对真实 OpenCode、Pi CLI 运行冒烟测试；验证：手动冒烟清单结果与 CLI 版本记录在 `docs/providers/`
- [ ] 7.4 编写两个 Adapter 的能力矩阵文档；验证：文档与 Adapter 能力声明测试断言一致

## 8. 工作区导航与 S1 退出验收

- [ ] 8.1 实现左栏 Client / Project → Workspace（Host、连接方式、环境标签、离线状态）→ Threads 导航、状态栏连接方式、prod 醒目标识与当前 Client 范围内搜索；验证：UI 测试覆盖搜索不含其他 Client、离线 Host 条目可见
- [ ] 8.2 端到端验收：同一 Project 绑定本地与远端 Workspace，两个 Host 同时运行 Agent，切换不串会话、不改变 Git 状态；验证：按 PRD 06A 验收表"多 Workspace"逐项记录结果
- [ ] 8.3 端到端验收：关闭桌面并断开 SSH 后远端 Agent 继续，重连补发；daemon 重启准确标记不可恢复任务；验证：按 PRD 06A"独立生命周期"逐项记录
- [ ] 8.4 端到端验收：herdr-core 与纯 SSH 验收项、安全项（错误 Host key 拒绝、跨 Client 引用拒绝）；验证：按 PRD 06A 验收表逐项记录
- [ ] 8.5 长历史与多会话性能：10,000 条事件 Thread 滚动与搜索、3 个 Agent 跨 Host 并行；验证：测量结果写入 `docs/acceptance/s1.md`，未达 PRD 07 建议值的项列出原因
