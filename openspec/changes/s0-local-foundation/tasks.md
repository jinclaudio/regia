# Tasks

## 1. 基座与 GPUI 风险验证

- [x] 1.1 建立 Cargo workspace（edition 2024）与 D1 中的 8 个 crate 骨架、rustfmt/clippy 配置；验证 `cargo build --workspace` 与 `cargo clippy --workspace -- -D warnings` 通过
- [x] 1.2 建立 CI（GitHub Actions：fmt、clippy、test，Linux）；验证本地 `act` 或推送后流水线通过
- [ ] 1.3 GPUI spike（先读 `.agents/skills/gpui-kit` Coding Guides 与 `.refs/gpui-kit/examples`）：`regia-desktop` 打开窗口，依赖 `gpui-kit` 0.12，使用其 Input 与虚拟列表（流式追加 2,000 行不卡顿）；验证 X11 与 Wayland 下 fcitx5 拼音输入、预编辑与候选框位置，结果记录到 design.md D8
- [x] 1.4 i18n spike：Fluent 加载 en / zh-CN，运行时切换一个窗口标题与按钮；验证切换无需重启

## 2. 协议

- [x] 2.1 在 `regia-protocol` 定义 JSON-RPC 信封、hello、错误结构 `{kind, params}` 与错误码枚举；验证序列化往返单元测试
- [x] 2.2 定义统一事件类型（TextDelta、Reasoning、ToolCall、ToolUpdate、PermissionRequest、FileChange、Usage、TurnEnd、Error、NativeEvent）与 Thread/Turn 方法参数；验证 JSON 快照测试（insta）
- [x] 2.3 编写 `docs/protocol.md`（方法、通知、错误码、版本规则）；验证文档中示例可被测试反序列化

## 3. 事件存储

- [x] 3.1 实现迁移框架与 schema v1；验证空库初始化与重复启动幂等的测试
- [x] 3.2 实现单写者 Store API（写方法 `&mut self`）、host_seq/thread_seq 事务内分配与批量写入；验证多会话并发写入后编号连续唯一的测试（专用写线程、写通道与读连接池移至 6.1）
- [x] 3.3 实现分页读取、按游标读取、命令幂等表、原生事件表；验证 10,000 事件分页测试与 command_id 重复测试
- [x] 3.4 实现启动时 interrupted 标记与秘密脱敏；验证模拟崩溃恢复测试与 API key 不入库测试

## 4. Provider 契约与 fake Adapter

- [x] 4.1 定义 Provider trait、能力声明与会话接口；实现脚本化 fake Adapter；验证 fake 通过契约测试套件
- [x] 4.2 编写可复用契约测试套件（创建、发送、流式、TurnEnd 唯一、取消、进程崩溃、unsupported）；验证 fake 全部通过

## 5. Claude Code 与 Codex Adapter

- [x] 5.1 Claude Code：stream-json 双向会话、多回合、增量文本与工具事件映射；验证录制 fixtures 的离线解析测试与 `REGIA_LIVE=1` 实测
- [x] 5.2 Claude Code：权限请求通路（D5 二选一并记录）、取消、`--resume` 恢复；验证契约套件 live 运行通过
- [x] 5.3 Codex：按 0.169.0 JSON schema 手写 App Server 消息类型（不做代码生成）；用已提交的 `schemas/codex-0.169.0` 快照做**逐消息**离线校验（每种收/发消息至少一个样本，校验必填键；缺录制的消息用快照合成样本或脚本 App Server 生成，并标注来源），握手、线程、回合、事件映射；验证 fixtures 离线测试与 live 测试。离线门禁逐条覆盖 **入站通知 + 服务端请求 + 出站请求 + 全部 RPC 响应**（握手、`thread/start|resume`、`turn/start|steer|interrupt`），缺 schema 节点或某条消息没有样本都直接失败，必填键校验带「删掉字段必须失败」的负向对照
- [x] 5.4 Codex：审批透传、interrupt、steering 能力探测、线程恢复；验证契约套件 live 运行通过。审批撤回（`serverRequest/resolved` 与中断回执两条路径）后立即失效、`Cancelled` 须同时拿到中断回执与 `interrupted` 终态、逐块输出增量与正文条目在崩溃前保留为原生帧、被拒绝的服务端请求保留回合归属、`NativeSessionAssigned` 保留原始响应信封；均有脚本 App Server 回归测试与负向对照
- [x] 5.5 编写 `docs/providers.md`（版本、能力矩阵、已知差异）；验证与能力声明代码一致

## 6. Core 与 daemon

- [x] 6.1 `regia-core`：存储专用写线程 + 写通道 + 只读连接池（async 调用不阻塞运行时），会话管理、回合状态机、事件总线（先持久化后广播）、权限请求单次决议；验证基于 fake Adapter 的单元测试（含 already_decided、turn_in_progress）
- [x] 6.2 `regiad serve`：Unix socket（0700）、单实例 flock、残留 socket 清理、hello 握手、请求分发；验证集成测试启动两个实例时第二个失败
- [x] 6.3 事件订阅：游标补发到实时的无缝切换、慢客户端 lagged 断开；验证断线补发与慢客户端集成测试
- [x] 6.4 `regiad connect` stdio 桥接与按需拉起；优雅停止（SIGTERM → cancel → interrupted）；验证管道 hello 测试与停止后无残留子进程
- [x] 6.5 可选 systemd user unit 与 `docs/daemon.md`；验证 unit 文件 `systemd-analyze --user verify` 通过（CLI 连接验证留待第 7 组）

## 7. 调试 CLI 与客户端库

- [x] 7.1 `regia-client`：连接、hello、请求、订阅游标、自动重连；验证对真实 daemon 的集成测试
- [x] 7.2 `regia` CLI：`daemon status/stop`、`thread new/list/show/send/cancel`、`permission respond`、`events tail --after`；验证端到端脚本：用 fake 与真实 Provider 各跑一轮对话

## 8. 桌面客户端

- [ ] 8.1 主窗口布局与连接：已接入真实 daemon、自动拉起、重连和命令重试；隔离环境自动拉起原有证据来自人工实施报告，`autostarted_daemon_survives_desktop_process_exit` 补充验证自动启动和桌面进程退出后 daemon 常驻；仍需完整验证故障边界。
- [ ] 8.2 流式渲染：已按 D8 的虚拟块口径实现同帧确认及不可见计数，并覆盖单次 2,000 行代码围栏和滚离尾部场景。release 真实窗口无并行 rustc 测得：单条长围栏 3 个确认、0 个不可见，p95/p99 36.08ms；逐行流 2,002 个确认、0 个不可见，p95 59.70ms、p99 63.02ms。长历史滚动仍需验收。
- [ ] 8.3 权限请求与停止：真实 daemon 的权限决议、CLI 跨端事件、取消及权限等待期间崩溃恢复已有 headless 集成测试；工具调用已通过服务代码及 fake provider 验证，尚未通过真实进程入口验证。
- [ ] 8.4 本地化：截断和未知错误保留原始信息并已测试，真实 Claude Code 对话已显示；平台输入法仍需验收。

## 9. S0 验收

- [ ] 9.1 按 PRD 08 节 S0 退出条件逐项验收：3 个并行会话（含 Claude Code 与 Codex）、关闭 GUI 后 daemon 继续运行、重启恢复、中英切换、fcitx5 中文输入；结果记录在 `docs/acceptance/s0.md`
