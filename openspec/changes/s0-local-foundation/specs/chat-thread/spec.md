# Spec Delta

## Purpose

提供会话（Thread）的创建、对话、取消、权限回应与历史查询，是用户在本地 Workspace 中与单个 Agent 交互的基本单位。

## ADDED Requirements

### Requirement: 创建会话
用户 SHALL 能指定本地目录与 Provider 创建 Thread；目录不存在或 Provider 不可用时 MUST 返回对应错误码（`workspace_not_found`、`provider_unavailable`）。

#### Scenario: Provider 未安装
- **WHEN** 用户选择一个本机未安装的 Provider 创建会话
- **THEN** 返回 `provider_unavailable`，附带 Provider id 与检测到的原因

### Requirement: 发送消息与回合
用户 SHALL 能向空闲的 Thread 发送消息，开始一个回合；同一 Thread 同一时刻 MUST 最多一个运行中的回合。回合运行中再次发送时，Provider 支持 steering 则追加，否则返回 `turn_in_progress`。

#### Scenario: 回合进行中发送
- **WHEN** Provider 不支持 steering，回合运行中用户再次发送消息
- **THEN** 返回 `turn_in_progress`，当前回合不受影响

### Requirement: 多会话并行
不同 Thread SHALL 可以同时运行回合，彼此输出不串扰。

#### Scenario: 三个会话同时运行
- **WHEN** 三个 Thread（含 Claude Code 与 Codex）同时运行回合
- **THEN** 每个 Thread 只收到自己的事件，且全部回合正常结束

### Requirement: 权限请求回应
处于 waiting_permission 的回合 SHALL 在任意已连接客户端显示该请求；第一个有效回应生效，后续重复回应 MUST 返回 `already_decided`。

#### Scenario: 两个客户端同时回应
- **WHEN** 桌面与 CLI 同时对同一权限请求作出回应
- **THEN** 只有一个回应生效，另一个收到 `already_decided`

### Requirement: 历史与列表
用户 SHALL 能列出全部 Thread（含 Provider、目录、状态、最后活动时间），并分页读取任意 Thread 的历史事件。

#### Scenario: 重启后查看
- **WHEN** daemon 重启后用户打开之前的 Thread
- **THEN** 看到完整历史，状态正确（空闲或 interrupted）
