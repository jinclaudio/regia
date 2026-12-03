# Spec Delta

## Purpose

S0 阶段的 GPUI 原生桌面客户端：连接本机 daemon，提供会话列表、流式聊天、Composer 与权限请求交互，验证原生 UI 路线可行。

## ADDED Requirements

### Requirement: 连接 daemon
桌面客户端 SHALL 通过本地 socket 连接 daemon；daemon 未运行时 SHALL 自动启动它；连接断开时显示离线状态并自动重连，重连后按游标补齐事件。

#### Scenario: daemon 重启
- **WHEN** 桌面运行中 daemon 被重启
- **THEN** 界面显示短暂离线后自动恢复，不丢失任何已存储事件

### Requirement: 布局
主界面 SHALL 包含左侧 Thread 列表、中间聊天区与 Composer、底部状态栏（Provider、工作目录、运行状态）。右侧面板在 S0 可为空占位。

#### Scenario: 切换会话
- **WHEN** 用户在列表中切换到另一个 Thread
- **THEN** 聊天区显示该 Thread 历史，原 Thread 的回合继续运行

### Requirement: 流式渲染
聊天区 SHALL 增量渲染文本与工具调用（可折叠），渲染 Markdown 与代码块；本地收到事件到界面可见的 p95 延迟 MUST ≤ 100ms。

#### Scenario: 长回答
- **WHEN** Agent 流式输出 2,000 行内容
- **THEN** 界面持续响应输入与滚动，无明显卡顿

### Requirement: 权限请求卡片
回合进入 waiting_permission 时 SHALL 在聊天区显示请求卡片（工具、参数摘要、允许 / 拒绝），回应后卡片显示结果；其他客户端先回应时卡片同步更新。

#### Scenario: 在 CLI 回应
- **WHEN** 权限请求在 CLI 中被批准
- **THEN** 桌面上的卡片变为已批准且按钮失效

### Requirement: 停止
Composer SHALL 在回合运行时提供停止按钮和快捷键，触发取消。

#### Scenario: 停止
- **WHEN** 用户在回合运行中按停止快捷键
- **THEN** 回合以 cancelled 结束，Composer 恢复可输入
