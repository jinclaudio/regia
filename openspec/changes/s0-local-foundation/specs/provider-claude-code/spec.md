# Spec Delta

## Purpose

把本机已安装并登录的 Claude Code CLI 接入统一 Provider 契约，支持流式对话、原生权限请求、取消与会话恢复。

## ADDED Requirements

### Requirement: 双向流式会话
Claude Code Adapter SHALL 以非交互的双向流式 JSON 模式运行 Claude Code，在同一进程内连续进行多个回合，并输出增量文本。

#### Scenario: 两个回合
- **WHEN** 用户在同一会话中先后发送两条消息
- **THEN** 两个回合都流式返回并各自以 TurnEnd 结束，第二个回合能引用第一个回合的内容

### Requirement: 权限请求
Claude Code 需要用户确认的工具调用 SHALL 作为 PermissionRequest 出现，包含工具名与输入摘要；用户回应允许或拒绝后 Claude Code 据此继续。

#### Scenario: 拒绝写文件
- **WHEN** Claude Code 请求写入文件，用户选择拒绝
- **THEN** 文件未被写入，回合继续并最终正常结束

### Requirement: 取消
取消请求 SHALL 中断 Claude Code 当前回合而不结束会话；之后可继续发送消息。

#### Scenario: 取消后继续
- **WHEN** 长回合进行中用户取消，然后发送新消息
- **THEN** 前一回合以 cancelled 结束，新消息正常得到回复

### Requirement: 会话恢复
Adapter SHALL 记录 Claude Code 的原生 session id；进程结束后在同一 Thread 发消息时 MUST 以该 session id 恢复上下文。

#### Scenario: daemon 重启后继续
- **WHEN** daemon 重启后用户在原 Thread 继续提问"我上一个问题是什么"
- **THEN** Claude Code 能回答出上一个问题
