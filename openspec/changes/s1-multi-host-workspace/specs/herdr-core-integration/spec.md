# Spec Delta

## Purpose

定义本项目如何把 herdr-core（hc）作为远程 Host 接入、远端 daemon 托管、持久终端与远程文件操作层使用，以及 hc 版本兼容与错误映射规则。

## ADDED Requirements

### Requirement: 通过 hc 接入 SSH 机器
`daemon_ssh` 与 `herdr_core` Host SHALL 通过 hc 的机器接入能力添加，复用 ssh config 解析与自定义连接命令（跳板、容器、WSL）。远端无 hc 或版本过旧时，系统 MUST 在用户确认后由 hc 自动安装或升级远端 hc。接入 MUST 在 Host key 已通过严格校验之后进行。

#### Scenario: 经 hc 添加 Host 并自动安装
- **WHEN** 用户添加一台未安装 hc 的 Linux 服务器并确认安装
- **THEN** 远端安装 hc，Host 出现在 Hosts 页且状态为在线

#### Scenario: Host key 未校验时不接入
- **WHEN** 目标服务器 Host key 尚未被用户确认
- **THEN** 系统不调用 hc 接入该机器，并返回 `host_key_unverified`

### Requirement: hc 连接状态映射
系统 SHALL 将 hc 报告的机器连接状态映射为 Host 在线状态：可达为在线、重连中为连接中、需要重新登录（`needs_login`）为需要登录。需要登录时 MUST 提供在内嵌终端中完成登录的入口，MUST NOT 保存 SSH 密码或一次性验证码。

#### Scenario: 机器需要重新登录
- **WHEN** hc 报告某机器为 `needs_login`
- **THEN** Host 显示"需要登录"，用户可打开终端完成交互式登录，成功后 Host 恢复在线

### Requirement: hc 托管远端 daemon
`daemon_ssh` Host 上的 daemon SHALL 以 hc 后台、保活（keep）方式运行在一个带固定标签的 hc 终端中，不依赖 systemd。daemon 进程丢失后由 hc 恢复终端时，启动脚本 MUST 幂等：已有健康 daemon 时不启动第二个实例，无健康实例时启动一个。

#### Scenario: daemon 崩溃后被重新拉起
- **WHEN** 远端 daemon 进程被信号杀死
- **THEN** hc 恢复该终端，启动脚本重新启动 daemon，客户端重连后补发事件

#### Scenario: 不出现重复 daemon
- **WHEN** 保活恢复时远端已有一个健康运行的 daemon 实例
- **THEN** 启动脚本不再启动第二个实例，且退出码与日志可被诊断读取

### Requirement: 登出后保持运行提示
当 hc 报告远端 `keeps_running_after_logout=false` 时，系统 SHALL 在 Hosts 页提示该 Host 在最后一次登录会话关闭后程序会结束，并显示需要在远端执行的 `loginctl enable-linger` 命令；值为未知时 MUST 显示为未知而不是正常。

#### Scenario: 远端未启用 linger
- **WHEN** hc 对某 Host 报告 `keeps_running_after_logout=false`
- **THEN** Hosts 页显示警告与建议命令，Host 仍可使用

### Requirement: 经 SSH stdio 连接远端 daemon
客户端 SHALL 通过 SSH 执行远端 daemon 的连接入口并在其 stdin/stdout 上传输协议（与 `hc connect` 同一模式），MUST NOT 在远端开放任何监听端口。连接断开后客户端 MUST 自动重连，并按 Host 游标补发事件。

#### Scenario: 远端无新增监听端口
- **WHEN** 客户端与 `daemon_ssh` Host 建立连接并运行 Agent
- **THEN** 远端 daemon 不新增任何 TCP 或 UDP 监听端口

### Requirement: 原生 Adapter 不经 PTY 传输
需要结构化 stdio 的原生 Adapter SHALL 由本项目 daemon 以管道直接启动 Agent 进程；hc 只托管 daemon 本身与终端。在未通过兼容性验证前，系统 MUST NOT 将结构化协议经 hc 的 PTY 终端传输。

#### Scenario: daemon 模式下的原生 Adapter
- **WHEN** 在 `daemon_ssh` Host 上启动 Claude Code 会话
- **THEN** Agent 进程由远端 daemon 以管道启动，事件以结构化形式到达客户端，不存在对应的 hc 终端

### Requirement: hc 版本固定
系统 SHALL 声明一个兼容的 hc 版本范围与协议代（protocol generation），连接本地或远端 hc 时 MUST 读取其握手信息进行检查；不在范围内时 MUST 拒绝使用并返回 `hc_version_unsupported`（附实际版本与要求范围），不得自动升级本地 hc。

#### Scenario: 远端 hc 版本过新
- **WHEN** 远端 hc 握手报告的协议代不在兼容范围内
- **THEN** Host 显示 `hc_version_unsupported` 及实际版本与要求范围，herdr-core 功能对该 Host 不可用

#### Scenario: 记录 hc 版本
- **WHEN** Host 接入成功
- **THEN** Host 记录其 hc 机器名与 hc 版本，并在 Hosts 页显示

### Requirement: hc 错误映射为稳定错误码
系统 SHALL 把 hc 返回的错误映射为本项目稳定错误码与结构化参数，由客户端本地化显示；hc 原始错误信息 MUST 作为诊断原文保留，不翻译。

#### Scenario: 远程精确编辑失败
- **WHEN** 远程文件编辑因旧文本不唯一而被 hc 拒绝
- **THEN** 系统返回 `remote_edit_not_unique`，诊断中保留 hc 原始错误

### Requirement: hc 任务树不替代编排任务树
系统 SHALL 以本项目 Task 模型作为唯一编排任务树。hc 的父子终端关系 MUST 只用于 herdr-core 模式下的 TUI Agent 终端管理，MUST NOT 被展示或解释为编排任务。

#### Scenario: hc 子终端不出现在任务树
- **WHEN** herdr-core 模式下某 TUI Agent 自行通过 hc 启动了子终端
- **THEN** 该子终端可在终端列表中看到，但不出现在 Task 树中
