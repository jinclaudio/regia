# Design

## Context

仓库为空白项目，只有 PRODUCT.md（v0.6）。本机环境：Linux、Rust 1.96、Claude Code 2.1.335、codex-cli 0.169.0、hc 0.1.23。动机见 proposal.md。S0 只做本机；但协议、存储与 daemon 形态必须直接可用于 S1（远端 daemon 经 SSH stdio 连接、由 hc 托管）。

## Goals / Non-Goals

**Goals:**
- Core（协议、存储、Provider、daemon）完全不依赖 GPUI，可用 CLI 与集成测试单独驱动。
- 同一协议同时服务 Unix socket 与 stdio，S1 无需改协议。
- 两个真实 Provider 跑通统一契约，并用录制的事件做离线回放测试。
- 验证 GPUI 在 Linux 上的中文输入法与 gpui-component 兼容性。

**Non-Goals:**
- Workspace / Project / Client 模型（S1）；S0 中 Thread 直接绑定一个本地目录。
- 编排、MCP 注入、Task（S2）；worktree 与 Diff（S3）；终端（S1）。
- Windows / macOS。

## Decisions

### D1 Cargo workspace 分层
```
crates/
  regia-protocol   # 协议类型：请求/响应/通知、统一事件、错误码；serde，无 IO
  regia-storage    # SQLite 事件存储、迁移、seq 分配
  regia-providers  # Provider trait、契约测试、claude_code、codex、fake
  regia-core       # 会话管理、回合状态机、事件总线、权限请求路由
  regia-daemon     # bin regiad：socket/stdio 服务、单实例、信号处理
  regia-client     # 异步客户端：连接、hello、订阅游标、重连
  regia-cli        # bin regia：调试 CLI（基于 regia-client）
  regia-desktop    # bin regia-desktop：GPUI 客户端（基于 regia-client）
```
依赖方向单向：desktop/cli → client → protocol；daemon → core → providers/storage → protocol。理由：Core 不依赖 GPUI（PRD 原则）；CLI 是测试与诊断的主要入口。替代方案"单 crate + feature"被否决，因为编译时间与边界都更差。

### D2 协议：JSON-RPC 2.0 按行分隔
与 hc、Codex App Server、MCP 一致，调试时可直接用 `socat` 或管道。方法命名 `noun.verb`（`thread.create`、`thread.send`、`turn.cancel`、`permission.respond`、`events.subscribe`、`events.page`）。错误 `data` 字段固定为 `{ "kind": "<snake_case>", "params": {...} }`。协议版本 `major.minor`，主版本不同即拒绝。
替代：gRPC / Cap'n Proto——跨 SSH stdio 与调试成本更高，否决。

### D3 存储
rusqlite（bundled）+ WAL，单写线程（专用 OS 线程 + 通道），读用连接池。表：`threads`、`native_sessions`、`turns`、`events(host_seq PK, thread_id, thread_seq, kind, payload_json, native_ref)`、`native_events`、`commands(command_id PK, result_json)`、`permission_requests`、`meta`。seq 在写事务内分配；事件先提交再广播（tokio broadcast + 每客户端有界队列）。迁移用内嵌 SQL 文件 + `meta.schema_version`。

### D4 Provider 契约
`trait ProviderAdapter { capabilities(); start_session(); resume_session(); }`，会话对象提供 `send(turn_input)`、`cancel()`、`respond_permission()`、事件 `Stream`。附带 `fake` Adapter（脚本化）供 core 与 UI 测试。契约测试套件以宏/泛型函数复用于每个 Adapter；真实 CLI 测试标记 `#[ignore]`，通过 `cargo test -- --ignored` 或 `REGIA_LIVE=1` 运行；同时把真实输出录制为 fixtures 做离线解析测试。

### D5 Claude Code 接入
`claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages`，长驻进程多回合；权限请求通过 `--permission-prompt-tool` 指向 daemon 提供的 stdio MCP 工具（或 SDK 控制协议的 can_use_tool 请求，二选一，以 S0 第一周实测为准），权限模式默认沿用用户配置，不由我们覆盖。恢复用 `--resume <session_id>`。取消：优先控制协议的 interrupt；不支持时结束进程并在下回合 resume。

### D6 Codex 接入
`codex app-server`（stdio JSON-RPC）。启动时用 `codex app-server generate-json-schema` 产出的 schema 生成/校验 Rust 类型，固定到 0.169.0 的 schema 快照并放入 fixtures；版本变化时 CI 对比 schema 差异。审批请求（CommandExecutionRequestApproval、FileChangeRequestApproval、PermissionsRequestApproval）映射为 PermissionRequest。

### D7 daemon 形态
- 路径：socket `$XDG_RUNTIME_DIR/regia/regiad.sock`，数据 `$XDG_STATE_HOME/regia/`，单实例用数据目录下的 flock。
- `regiad serve`（前台）、`regiad connect`（stdio 桥接，必要时拉起 serve 并等待 socket）。S1 中远端即 `ssh host regiad connect`，hc 只负责托管 `regiad serve`。
- 桌面客户端找不到 socket 时 spawn `regiad serve` 并 detach（setsid），不做 systemd 依赖；提供可选 systemd user unit 文件。

### D8 GPUI 与组件库
使用 crates.io 的 `gpui` 0.2.x 与 `gpui-component` 0.12.x（即 PRD 参考中的 GPUI Kit），在 Cargo.lock 中锁定。第一组任务就做"IME + 组件库 spike"，失败则回退到 Zed 仓库的 git 版本 gpui 并自写所需组件，届时记录在本文档。

### D9 i18n
Fluent（fluent-bundle）+ `.ftl` 资源放在 `crates/regia-desktop/locales/{en,zh-CN}/`，编译期内嵌；`unic-langid` 识别系统 locale；错误码 → message id 映射为 `error-<kind>`。选 Fluent 而非 rust-i18n：复数与参数化更完善，且翻译者不需要懂 Rust。

## Risks / Trade-offs

- [GPUI Linux IME 不可用或候选框错位] → 第 1 组 spike 先验证；若 Wayland 有问题，S0 先以 X11/XWayland 达标并在 PRD 风险中记录。
- [Claude Code 权限回调接口选择不定] → D5 两种方案都做最小验证，择一；记录在本文档 Decisions。
- [Provider 协议升级破坏解析] → 原生事件全部保留；未知事件不致命；fixtures + schema diff 及早发现。
- [单写线程成为瓶颈] → 目标负载（≤10 会话）远低于 SQLite 能力；批量写入事件。
- [daemon 被 detach 后无人管理] → `regia daemon status/stop` 命令；日志滚动；可选 systemd unit。

## Migration Plan

首个版本，无迁移。数据库从 schema_version 1 开始，之后每个 change 只追加迁移。

## Open Questions

- daemon 与 CLI 最终二进制命名（regiad / regia）待项目正式命名后可再调整，不影响结构。
