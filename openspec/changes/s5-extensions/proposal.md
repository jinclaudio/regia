# Proposal

## Why

S0–S4 完成后，核心工作台已可日常使用；剩余 P1 / P2 项（可复用工作流、通用 ACP、Amp、Remote Control、Windows / macOS）彼此独立，PRODUCT.md 08 节 S5 明确"按实际使用排序"。本 change 把这些储备能力的行为契约一次写清，尤其是 06C Remote Control 的安全要求，使之后任一项可以单独启动实现而不必重新做需求分析。

## What Changes

- **Workflow 模板**：可复用模板描述任务 DAG（角色、依赖、并行分支、人工审核节点），实例化为 S2 的 Task 树，遵守深度 / 并发 / 超时上限，不跨 Client。
- **Generic ACP Provider**：通过 ACP 注册任意兼容 Agent，做能力协商与 session load，不支持的能力返回 Unsupported。
- **Amp Provider**：在验证 thread continuation 与交互控制语义后接入原生 Adapter；验证不通过则不发布。
- **Remote Control（06C）**：daemon 与手机分别出站连接盲转发 Relay；一次性二维码配对 + Host 本地确认；基于成熟 Noise 实现的端到端加密（前向保密、AEAD、方向独立密钥、消息计数、拒绝重放与低阶公钥）；配对即完整控制、可即时撤销设备；命令幂等、按 host_seq 补发；Relay 可自托管、无持久化。在此之前继续沿用 Paseo。
- **平台支持**：Windows 与 macOS 上的桌面与 daemon 构建、本地 IPC 访问控制、Agent 配置目录与 CJK 输入验证。

## Capabilities

### New Capabilities
- `workflow-templates`: 可复用工作流模板、DAG 校验、并行与人工审核节点、实例化为任务树。
- `provider-acp`: 通用 ACP Agent 注册、能力协商、会话创建与加载、事件映射。
- `provider-amp`: Amp 原生 Adapter，含接入前的语义验证门槛。
- `relay-server`: 可自托管的盲转发 Relay：按路由 ID 转发密文、不持有密钥、无数据库与持久化日志。
- `remote-control`: 设备配对、端到端加密会话、设备撤销、远程命令幂等与按 host_seq 恢复、手机回应原生权限请求。
- `platform-support`: Windows / macOS 的构建、本地 IPC、Provider 配置路径与输入法验证。

### Modified Capabilities
（无。前序 change 尚未归档，本 change 只新增 capability，不修改其 requirement。）

## Impact

- **依赖前序 change（均未归档）**：
  - S0：`host-daemon`、`daemon-protocol`（远程 UI 复用同一协议、命令幂等）、`event-store`（host_seq 补发）、`provider-adapter`（统一事件与能力契约）、`chat-thread`（权限请求回应）、`desktop-shell`（配对界面、设备列表）、`i18n`。
  - S1：`remote-host`（Host 身份公钥）、`workspace-model`、`terminal`、`herdr-core-integration`（Windows / macOS 上的可用性）。
  - S2：`task-model`、`agent-roles`、`orchestration-mcp`、`handoff`、`task-inspector`（工作流实例化与展示）。
  - S3：`task-recovery`（幂等 ID 机制）、`change-review`（审核节点可引用变更）。
  - S4：`account-profiles`（Windows / macOS 上的配置目录）。
- **代码**：新 crate provider-acp、remote-crypto、relay；providers 增加 Amp；orchestrator 增加工作流模板；desktop 增加工作流、配对、设备管理界面；构建脚本增加 Windows / macOS 目标。手机客户端框架待定（PRD 09）。
- **外部依赖**：ACP Rust SDK、成熟的 Noise 实现（PRD 举例 snow）、WSS；Relay 为独立可执行程序。
- **运维**：Relay 可自托管；不引入云端业务后端。
