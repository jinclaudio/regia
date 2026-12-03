# Spec Delta

## Purpose

定义 Pi Provider Adapter 的行为，使 Pi 以统一 Provider 契约接入本地与远端 daemon，并验证其会话恢复与工具注入能力。

## ADDED Requirements

### Requirement: 遵守统一 Provider 契约
Pi Adapter SHALL 实现统一 Provider 契约的必选操作（创建 / 恢复会话、发送 prompt、取消、事件流、能力声明），并 MUST 通过与 S0 Adapter 相同的契约测试套件；不可用能力 MUST 返回 Unsupported，不静默模拟。

#### Scenario: 契约测试通过
- **WHEN** 对 Pi Adapter 运行统一契约测试套件
- **THEN** 全部必选用例通过，可选能力用例按能力声明通过或被标记为 Unsupported

### Requirement: 结构化 RPC 进程
Adapter SHALL 以 Pi 的结构化 RPC 模式通过管道启动 Pi 进程，MUST NOT 使用一次性打印模式或终端屏幕解析。进程异常退出时 MUST 把受影响的 Thread 标记为 interrupted 并记录原因码。

#### Scenario: 进程异常退出
- **WHEN** Pi 进程在回合进行中退出
- **THEN** 对应 Thread 标记为 interrupted，原因码为 `provider_process_exited`

### Requirement: 事件映射
Adapter SHALL 将 Pi 的 RPC 事件映射为统一事件（TextDelta、Reasoning（如提供）、ToolCall、ToolUpdate、FileChange、Usage、TurnEnd、Error），并 MUST 保留原始事件以供诊断。

#### Scenario: 流式文本
- **WHEN** Pi 在回合中流式输出回答
- **THEN** 客户端收到连续的 TextDelta 事件，回合结束收到 TurnEnd

### Requirement: 权限能力如实声明
若 Pi 未提供原生权限审批机制，Adapter SHALL 在能力声明中将审批标记为 Unsupported，UI MUST 说明该 Agent 不提供原生审批；系统 MUST NOT 为其模拟审批。

#### Scenario: 无原生审批时的说明
- **WHEN** 用户为 Pi 会话查看能力
- **THEN** 审批能力显示为不支持并附原因说明，会话中不会出现系统伪造的审批请求

### Requirement: 会话恢复
Adapter SHALL 在 Pi 支持时于 daemon 重启后恢复已有会话并继续对话；无法恢复时 MUST 标记 interrupted 并保留历史。

#### Scenario: daemon 重启后恢复
- **WHEN** daemon 重启后用户在 Pi 的已有 Thread 中继续发送消息
- **THEN** Pi 在原会话上下文中继续回答，或 Thread 被明确标记为 interrupted 且历史保留

### Requirement: 取消回合
Adapter SHALL 支持取消进行中的回合，取消后 MUST 产生原因为取消的 TurnEnd，进程保持可用于下一回合。

#### Scenario: 取消回合
- **WHEN** 用户在 Pi 回合进行中点击停止
- **THEN** 回合结束并产生原因为取消的 TurnEnd，后续消息可正常发送
