# Spec Delta

## Purpose

定义所有 Agent Adapter 共同遵守的契约，让上层（会话、编排、UI）不依赖任何具体供应商协议，同时保留各 Agent 的原生能力。

## ADDED Requirements

### Requirement: 基本操作
每个 Adapter SHALL 实现：创建会话、恢复会话、发送消息（开始一个回合）、取消当前回合、输出事件流、声明能力。审批与 steering 等为可选能力。

#### Scenario: 契约测试
- **WHEN** 对任一 Adapter 运行统一契约测试套件
- **THEN** 创建、发送、流式输出、回合结束、取消五项全部通过，或被声明为不支持

### Requirement: 能力声明
Adapter SHALL 在创建会话前声明能力（例如 resume、cancel、steering、permission_requests、mcp_injection、reasoning、usage）。调用未声明的能力 MUST 返回错误码 `unsupported`，不得静默模拟。

#### Scenario: 不支持 steering
- **WHEN** 对不支持 steering 的 Adapter 在回合进行中发送消息
- **THEN** 返回 `unsupported`（或按会话设置排队到下一回合），不会伪装成已插入当前回合

### Requirement: 统一事件
Adapter SHALL 把原生输出映射为统一事件：TextDelta、Reasoning（仅供应商公开提供时）、ToolCall、ToolUpdate、PermissionRequest、FileChange、Usage、TurnEnd、Error；每个统一事件 MUST 能关联到其来源原生事件。无法映射的原生事件 SHALL 以 NativeEvent 保留。

#### Scenario: 未知事件
- **WHEN** Agent 输出了 Adapter 不认识的事件类型
- **THEN** 产生一条 NativeEvent，会话不中断

### Requirement: 回合必有终点
每个回合 MUST 以且仅以一个 TurnEnd 结束，携带结果（completed / cancelled / failed / interrupted）与原因；Agent 进程意外退出时 Adapter SHALL 产生 failed 的 TurnEnd。

#### Scenario: Agent 进程崩溃
- **WHEN** 回合进行中 Agent 进程被杀死
- **THEN** 产生一条 Error 与一条 result 为 failed 的 TurnEnd

### Requirement: 原生权限透传
Adapter SHALL 把 Agent 原生的权限请求转为 PermissionRequest 事件，并把用户的回应原样交回 Agent；Adapter MUST NOT 自行批准或拒绝，也不得叠加额外权限规则。Agent 自身配置为无需审批的模式时不产生权限请求。

#### Scenario: 用户批准
- **WHEN** Agent 请求执行一条命令，用户在客户端选择允许
- **THEN** Agent 收到允许并继续执行

### Requirement: 进程环境
Adapter SHALL 在 Workspace 指定的目录中启动 Agent，按会话注入环境变量，MUST NOT 修改全局 HOME 或全局登录状态。

#### Scenario: 工作目录
- **WHEN** 在目录 /tmp/proj 创建会话并让 Agent 执行 pwd
- **THEN** 输出为 /tmp/proj
