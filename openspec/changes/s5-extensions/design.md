# Design

## Context

动机见 proposal.md。S5 是储备节点：各项彼此独立，按实际使用排序启动。现有基础：统一 Provider Adapter 契约与契约测试（S0）、Host 身份公钥与 host_seq 事件游标（S0 / S1）、Task 树与防失控上限（S2）、命令幂等（S3）、Profile 配置目录（S4）。在 Remote Control 交付前，移动端需求沿用 Paseo（PRD 06C）。

## Goals / Non-Goals

**Goals:**
- 每个子项可单独实现、单独验收，互不阻塞。
- Remote Control 的安全属性在 spec 中完整、可测试（对应 PRD 06C 验收全部条目）。
- 新 Provider 复用统一契约测试，不为单个 Provider 改契约。

**Non-Goals:**
- 不做云端业务后端、账号系统或托管 Relay 服务。
- 不做设备分级权限（PRD：配对即完整控制）。
- 不在本 change 决定手机端框架（PRD 09 待决定），只规定其协议与安全行为。
- 不做跨 Host 自动委派（PRD 06A 放后期，语义未定）。

## Decisions

1. **工作流模板实例化为普通 Task 树**，不引入第二套执行引擎；人工审核节点实现为一种不启动 Agent 的 Task（等待用户决定），复用 Task inspector 展示与 S3 的变更引用。备选：独立工作流引擎 —— 拒绝，会出现两套状态机，违背"Task.parent_id 为唯一层级"。模板只存结构与指令，存于本地客户端配置还是 daemon？选择 daemon（Host 级），因为实例化与执行在 daemon 内。
2. **ACP 使用官方 Rust SDK**，Provider 能力完全由协商结果决定；ACP 的权限请求映射到现有 PermissionRequest 透传路径。
3. **Amp 采用"先验证后启用"的门槛**：实现一个验证命令输出能力矩阵，结果写入 Provider capabilities；PRD 09 "Amp 是否提前"仍未决定，因此本 change 不承诺顺序。
4. **Remote Control 分三层**：Relay（独立二进制，仅内存路由表）、remote-crypto（封装成熟 Noise 库，对上提供"已认证的双向帧通道"）、daemon 的远程会话（在加密通道上跑与本地相同的 daemon 协议）。Noise pattern 在实现前单独写设计文档评审（PRD 要求），候选为带预共享 Host 静态公钥的 pattern 并以配对秘密作 PSK；此处不定稿。
5. **配对状态**：Host 端保存已确认设备的静态公钥与元数据（设备名、配对时间、最后连接），不保存配对秘密；撤销即删除公钥并断开现有会话。
6. **低阶公钥与降级防护**：依赖 Noise 库的 DH 实现拒绝低阶点并额外做全零共享秘密检查（参考 GHSA-2xhx-c69r-qj4j）；协议版本与套件写入握手 prologue，使篡改导致握手失败。
7. **Relay 日志**：只允许无内容的运行指标（连接数、错误计数），且不落盘路由 ID 与设备 / Host 对应关系；PRD 写"无持久化日志"，本设计理解为"不持久化含会话信息的日志"，标准输出的进程级错误允许存在。
8. **平台**：Windows 本地 IPC 使用仅当前用户 ACL 的命名管道，macOS 沿用 Unix socket 与用户目录权限；平台差异限定在 daemon 传输层与路径层。herdr-core 在 Windows 上的可用性未知，若不可用则该平台作为本地 Host 时终端 attach 能力标为 Unsupported，远程 Host 能力不受影响（远程仍为 Linux）。

## Risks / Trade-offs

- [Noise pattern 选择错误导致身份绑定缺陷] → 实现前独立设计文档 + 针对篡改 / 替换 Host key / 重放 / 降级 / 低阶公钥的负向测试套件；必要时外部审阅。
- [Relay 元数据（连接时间、帧长度）泄露活动模式] → 接受；文档说明，用户可自托管 Relay。
- [手机端框架未定导致 Remote Control 无法端到端验收] → 先交付 Rust 实现的命令行测试客户端完成协议与安全验收，手机 UI 后续。
- [ACP / Amp 接口变化] → 契约测试 + 固定版本；Amp 验证不通过即不启用。
- [Windows 上 Agent CLI 的配置目录与环境变量语义与 Linux 不同] → S4 的 Profile 契约测试在 Windows 上重跑，失败即标记 Unsupported。

## Migration Plan

- 各子项通过功能开关独立启用；新增表（工作流模板、已配对设备）走 schema 迁移。Remote Control 未启用时 daemon 不建立任何出站 Relay 连接。
- 回滚：关闭对应开关；撤销所有设备后删除设备表数据即可。

## Open Questions

- Noise handshake pattern 的最终选择（实现前单独设计，不影响 spec）。
- 手机端框架（PRD 09 待决定）。
- 各子项的实施顺序（按实际使用决定）。

## 与 PRODUCT.md 的偏差 / 补充

- PRD 06C"无持久化日志"按决策 7 解释。
- PRD 未说明 herdr-core 在 Windows / macOS 上的支持；按决策 8 降级处理。
- PRD 02 把 Workflow 列为 P1、Remote Control 列为 P2，二者都在 S5；本 change 不改变优先级，只记录行为契约。
