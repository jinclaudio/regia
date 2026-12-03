# Spec Delta

## Purpose

在 Linux 之外支持 Windows 与 macOS 作为本地 Host 与桌面客户端，保持与 Linux 相同的行为契约，并明确各平台上不可用的能力。

## ADDED Requirements

### Requirement: 桌面与 daemon 在 Windows / macOS 上可用
系统 SHALL 在 Windows 与 macOS 上提供桌面客户端与本地 daemon 构建，通过与 Linux 相同的 Provider 统一契约测试；平台上不可用的能力 MUST 以 Unsupported 明确标注而非静默失效。

#### Scenario: macOS 本地对话
- **WHEN** 在 macOS 上启动桌面并以 Claude Code 新建会话
- **THEN** 可流式对话、取消并处理原生权限请求

#### Scenario: 不可用能力标注
- **WHEN** 某能力（例如本地 herdr-core 终端）在该平台不可用
- **THEN** UI 中相应操作被禁用并说明原因

### Requirement: 本地 IPC 仅当前用户可访问
在每个平台上，本地 daemon IPC 端点 SHALL 只允许当前 OS 用户访问；其他用户的进程连接 MUST 被拒绝。

#### Scenario: 其他用户连接
- **WHEN** 同一台 Windows 机器上另一个 OS 用户的进程尝试连接 daemon IPC
- **THEN** 连接被拒绝

### Requirement: 关闭桌面后 daemon 继续运行
在每个平台上，关闭桌面客户端 SHALL NOT 终止 daemon 及其管理的 Agent 进程；重新打开桌面后 MUST 能按 host_seq 补发事件。

#### Scenario: Windows 上关闭 GUI
- **WHEN** Agent 运行中用户关闭桌面客户端后重新打开
- **THEN** Agent 仍在运行，期间事件被补发

### Requirement: 平台路径与输入法
系统 SHALL 在各平台上使用该平台的数据目录约定与 Provider 配置目录，账号配置目录隔离行为与 Linux 一致；Composer MUST 支持平台原生输入法的中文组合输入。

#### Scenario: Windows 中文输入
- **WHEN** 在 Windows 上使用系统中文输入法在 Composer 中输入
- **THEN** 预编辑与候选框位置正确，提交后文本完整
