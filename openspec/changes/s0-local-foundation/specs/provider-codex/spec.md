# Spec Delta

## Purpose

把本机已安装并登录的 Codex CLI 通过其 App Server 协议接入统一 Provider 契约，支持流式对话、审批、取消、steering 与线程恢复。

## ADDED Requirements

### Requirement: App Server 会话
Codex Adapter SHALL 通过 Codex App Server 协议创建线程并执行回合，把增量输出、命令执行、文件修改映射为统一事件。

#### Scenario: 一个回合
- **WHEN** 用户发送"列出当前目录文件"
- **THEN** 产生 ToolCall（命令执行）、其结果的 ToolUpdate、TextDelta 与 TurnEnd

### Requirement: 审批
Codex 发出的命令执行与文件修改审批请求 SHALL 作为 PermissionRequest 透传，用户回应后原样返回给 Codex。

#### Scenario: 批准命令
- **WHEN** Codex 请求执行命令且用户批准
- **THEN** 命令被执行，结果出现在后续事件中

### Requirement: 取消与 steering
Adapter SHALL 支持中断当前回合；若 Codex 版本支持在回合中追加输入，Adapter SHALL 声明 steering 能力并实现。

#### Scenario: 中断
- **WHEN** 回合进行中用户取消
- **THEN** 回合以 cancelled 结束，线程可继续使用

### Requirement: 线程恢复
Adapter SHALL 记录 Codex 原生线程 id，并在 App Server 进程重启后恢复该线程继续对话。

#### Scenario: 进程重启后继续
- **WHEN** App Server 进程重启后在原 Thread 发送消息
- **THEN** Codex 在原线程上下文中回答
