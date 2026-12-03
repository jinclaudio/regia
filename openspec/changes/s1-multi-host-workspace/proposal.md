# Proposal

## Why

S0 只交付了本地 daemon 与本地聊天，而作者的真实工作场景是同时服务多个客户、每个客户有一台或多台 SSH 服务器（PRODUCT.md 01、06A）。S1 要让同一个界面按客户组织 Project / Workspace，并在本地、远端 daemon、herdr-core、纯 SSH 四种连接方式下并行运行 Agent，同时补齐 OpenCode 与 Pi 两个 Adapter（PRODUCT.md 08 节 S1）。

## What Changes

- 引入 Client / Project / Workspace 工作区模型与环境标签（dev / staging / prod），以 Client 作为客户数据隔离边界；客户端本地保存目录与连接配置，不复制远程会话库。
- 引入 Host 抽象与四种连接方式（local / daemon_ssh / herdr_core / ssh_only）及推荐优先级 Daemon over SSH > herdr-core > 纯 SSH；严格校验 SSH Host key；多 Host 并行连接与切换；事件游标、命令去重按 Host 管理；按已验证身份对同一 Host 去重。
- 通过 herdr-core（`hc`）接入 SSH 机器：`hc machine add` 接入与自动安装远端 hc、以 `hc run --bg --keep --on` 托管远端 daemon、经 SSH stdio 连接远端 daemon；固定兼容的 hc 版本范围。
- 定义 herdr-core 模式与纯 SSH 模式下的行为与能力差异（Diff 获取、Worktree、断线语义、远程文件操作、任务历史位置），能力受限时在 UI 中标注、不支持的步骤自动跳过。
- GPUI 内嵌终端 attach hc 终端（本地与远程统一），支持断开后重新 attach。
- 新增 OpenCode（HTTP / SSE）与 Pi（RPC / JSONL）两个 Provider Adapter，遵守 S0 定义的统一 Provider 契约并通过同一套契约测试。
- 验证并记录原生 Adapter 与 hc 的边界（PTY vs 结构化 stdio）、OSC 7501 状态来源、root 运行、无 API 鉴权、协议 0.x 等风险的结论与回退方案。
- 无 **BREAKING** 变更（S0 尚未发布）。

## Capabilities

### New Capabilities
- `workspace-model`: Client / Project / Workspace 的组织、环境标签、Workspace 与 Host / 绝对路径的绑定、客户隔离边界与客户端本地目录。
- `remote-host`: Host 的注册与身份、四种连接方式及优先级、Host key 严格校验、多 Host 并行连接与切换、按 Host 的事件游标与命令去重、远端 daemon 部署 / 升级 / 回滚。
- `herdr-core-integration`: 通过 hc 接入 SSH 机器、托管远端 daemon、经 SSH stdio 连接 daemon、hc 版本固定与兼容性检查、hc 状态与错误映射。
- `remote-execution-modes`: herdr-core 模式与纯 SSH 模式下 Agent 运行位置、Diff、Worktree、权限请求、断线、远程文件操作、任务历史的行为与能力标注。
- `port-preview`: 检测 Agent / 终端在 Host 上启动的 Web 服务端口，经 SSH（或 hc）转发到本机浏览器预览，断线自动恢复，不经第三方中继。
- `terminal`: GPUI 内嵌终端 attach hc 终端（本地与远程）、观察与接管、断开后重新 attach。
- `provider-opencode`: OpenCode Adapter，按统一 Provider 契约提供会话、流式事件、取消、原生权限请求透传与能力声明。
- `provider-pi`: Pi Adapter，按统一 Provider 契约提供会话、流式事件、取消、会话恢复与能力声明。

### Modified Capabilities
<!-- 无。S0 的 capability 尚未归档，S1 不对其做 MODIFIED；需要扩展时以上述新 capability 表达。 -->

## Impact

- **依赖 S0（change `s0-local-foundation`，尚未归档）**：`host-daemon`（远端 daemon 与本地共用同一实现）、`daemon-protocol`（新增远程连接、Host 身份、能力声明需要的消息，由 S1 的新 capability 约束其行为）、`event-store`（`host_seq` / `thread_seq` 与补发）、`provider-adapter`（统一契约与契约测试）、`provider-claude-code`、`provider-codex`（纯 SSH / herdr-core 模式下作为本地 Agent 使用）、`chat-thread`（Thread 归属 Workspace）、`desktop-shell`（左栏 Client / Project → Workspace → Threads、底部状态栏）、`i18n`（新增文案与错误码本地化）。S0 实施后若这些 capability 的行为与 S1 假设不符，需在 S1 实施前对齐。
- **外部依赖**：herdr-core `hc`（Apache-2.0，协议 preview / 0.x，本机实测版本 0.1.23）；系统 OpenSSH（ssh config、known_hosts、SSH agent、ProxyJump）；OpenCode、Pi CLI。
- **代码范围（建议 crate）**：`herdr-client`（hc JSON-RPC 客户端）、`ssh-bootstrap`、`client-sdk`（多 Host 连接）、`providers`（opencode、pi）、`desktop`（工作区导航、Hosts 页、终端视图）、`storage`（客户端目录库与 daemon 侧 Workspace 表迁移）。
- **数据**：新增 Client、Project、Host、Workspace 实体及迁移；客户端本地目录库与 daemon 侧会话库分离。
- **安全**：远端 daemon 以 SSH 登录用户（通常 root）运行；hc 无 API 鉴权；均按 PRD "不做权限管理"原则接受并在 UI / 文档中告知。
