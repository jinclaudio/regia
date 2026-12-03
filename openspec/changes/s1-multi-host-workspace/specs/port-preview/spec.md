# Spec Delta

## Purpose

把 Host 上 Agent 或终端启动的 Web 服务转发到本机浏览器预览（类似 Amp Portals），只用 SSH / herdr-core 自带的端口转发，不经过任何第三方中继。

## ADDED Requirements

### Requirement: 端口检测
daemon SHALL 检测其 Host 上由本 Workspace 的 Agent 会话或终端进程树新开的 TCP 监听端口（含回环地址），并以事件通知客户端（端口、进程、所属 Thread / 终端、监听地址）。检测 MUST 只针对 Regia 启动的进程树，MUST NOT 列出 Host 上其他用户或无关服务的端口。

#### Scenario: Agent 启动开发服务器
- **WHEN** 远程 Workspace 中的 Agent 运行 `npm run dev` 并监听 127.0.0.1:5173
- **THEN** 该 Thread 的界面出现可预览端口 5173 的提示，标明来源进程

#### Scenario: 无关端口不出现
- **WHEN** Host 上已有的 PostgreSQL 监听 5432，且不是 Regia 启动的进程
- **THEN** 5432 不出现在可预览端口列表中

### Requirement: 一键转发与打开
用户 SHALL 能对检测到的端口或手动输入的端口一键建立转发并在本机默认浏览器打开。转发 MUST 只绑定本机回环地址，本地端口冲突时 MUST 自动选择其他空闲端口并显示实际地址。连接模式为 daemon over SSH 或纯 SSH 时 MUST 使用 SSH 本地端口转发；herdr-core 模式 MUST 使用 hc 提供的通道（若 hc 不支持则回退为 SSH 转发）。本地 Host 上的端口直接打开，不建转发。

#### Scenario: 打开远程预览
- **WHEN** 用户点击远程端口 5173 的"预览"
- **THEN** 本机回环地址上建立转发并在浏览器打开，界面显示本地地址与远程端口的对应关系

#### Scenario: 本地端口被占用
- **WHEN** 本机 5173 已被占用
- **THEN** 自动改用另一个空闲本地端口，并在界面显示实际地址

### Requirement: 转发生命周期
转发 SHALL 在 Workspace 的端口面板中列出（本地地址、远程端口、来源、状态），用户可随时关闭。远程进程停止监听时转发 MUST 标为已失效；SSH 断开重连后 MUST 自动恢复用户未关闭的转发。客户端退出时转发随之关闭，MUST NOT 在本机遗留监听。

#### Scenario: 断线后恢复
- **WHEN** 预览中途 SSH 断开 1 分钟后重连
- **THEN** 转发自动恢复，浏览器刷新后可继续访问

#### Scenario: 关闭客户端
- **WHEN** 用户退出桌面客户端
- **THEN** 本机不再有该转发的监听端口
