# Proposal

## Why

Regia 的所有后续能力（多 Host、编排、Review、账号、远程控制）都建立在"一个常驻 daemon 管理 Agent 进程、以统一事件协议对外、持久化所有事件"之上。S0 先在本机把这个基座做出来，并用真实的 Claude Code 与 Codex 验证统一 Provider 契约，尽早暴露 GPUI、Provider 协议与中文输入的风险（PRD 08 节 S0）。

## What Changes

- 新增 Host daemon（`regiad`）：本机常驻进程，管理 Agent 子进程；GUI 关闭后继续运行；通过仅当前 OS 用户可访问的 Unix socket 提供服务，并支持 stdio 连接模式（为 S1 经 SSH 连接预留）。
- 新增版本化的 daemon 协议：JSON-RPC 2.0、按行分隔；稳定错误码，不含自然语言文案；事件通知带 `host_seq`，支持断线后按游标补发；命令幂等 ID。
- 新增事件存储：SQLite（WAL），Thread 内 `thread_seq` 与 Host 内 `host_seq` 两级单调编号；daemon 重启后将无法恢复的运行中会话标记为 interrupted。
- 新增统一 Provider 契约：create / resume、prompt、cancel、事件流、能力声明；统一事件类型并保留原生事件；不支持的能力返回 Unsupported。
- 新增 Claude Code Adapter（双向 stream-json）与 Codex Adapter（App Server JSON-RPC），包括原生权限请求透传与取消。
- 新增 Chat Thread 能力：在本地 Workspace 目录中创建会话、发送消息、流式接收、取消、回应权限请求、查看历史。
- 新增 GPUI 桌面外壳：最小三栏布局中的流式聊天、Composer、权限请求卡片；连接 daemon，可断开重连。
- 新增 i18n 基础：桌面 UI 文案外置，zh-CN 与 en 运行时切换；Linux 中文输入法在 Composer 中可用。
- 新增调试 CLI（`regia`）：不依赖 GUI 即可驱动 daemon，用于测试与诊断。

## Capabilities

### New Capabilities
- `host-daemon`: daemon 的生命周期、单实例、本地访问控制、与客户端独立运行
- `daemon-protocol`: 客户端与 daemon 之间的版本化请求/事件协议、错误码、幂等与游标补发
- `event-store`: 事件持久化、两级编号、崩溃恢复与 interrupted 标记
- `provider-adapter`: 所有 Agent Adapter 共同遵守的契约、统一事件与能力声明
- `provider-claude-code`: Claude Code 的接入行为
- `provider-codex`: Codex 的接入行为
- `chat-thread`: 会话的创建、对话、取消、权限请求透传与历史
- `desktop-shell`: GPUI 桌面客户端的 S0 范围
- `i18n`: 界面本地化、错误码本地化与 CJK 输入

### Modified Capabilities
（无，项目首个 change）

## Impact

- 新建 Cargo workspace 与以下 crate：`regia-protocol`、`regia-storage`、`regia-providers`、`regia-core`、`regia-daemon`（bin `regiad`）、`regia-client`、`regia-cli`（bin `regia`）、`regia-desktop`。
- 外部依赖：tokio、serde/serde_json、rusqlite（bundled）、tracing、GPUI 及组件库（固定 git commit）、Fluent 或同类 i18n 库。
- 运行时依赖本机已安装并已登录的 `claude` 与 `codex` CLI；首个验证版本：Claude Code 2.1.335、codex-cli 0.169.0。
- 数据目录：`$XDG_STATE_HOME/regia/`（数据库、日志）与 `$XDG_RUNTIME_DIR/regia/`（socket）。
