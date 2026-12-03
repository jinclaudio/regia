# Spec Delta

## Purpose

定义 OpenCode Provider Adapter 的行为，使 OpenCode 以与其他 Agent 相同的统一 Provider 契约接入本地与远端 daemon。

## ADDED Requirements

### Requirement: 遵守统一 Provider 契约
OpenCode Adapter SHALL 实现统一 Provider 契约的必选操作（创建 / 恢复会话、发送 prompt、取消、事件流、能力声明），并 MUST 通过与 S0 Adapter 相同的契约测试套件；不可用能力 MUST 返回 Unsupported，不静默模拟。

#### Scenario: 契约测试通过
- **WHEN** 对 OpenCode Adapter 运行统一契约测试套件
- **THEN** 全部必选用例通过，可选能力用例按能力声明通过或被标记为 Unsupported

### Requirement: 服务生命周期
Adapter SHALL 负责 OpenCode 服务进程的启动、健康检查与停止：首次需要时启动，服务异常退出时 MUST 把受影响的 Thread 标记为 interrupted 并记录原因码，MUST NOT 自动重发未完成的 prompt。服务端口 MUST 只绑定回环地址。

#### Scenario: 服务异常退出
- **WHEN** OpenCode 服务在回合进行中崩溃
- **THEN** 对应 Thread 标记为 interrupted，原因码为 `provider_process_exited`，未完成的 prompt 不被重发

#### Scenario: 只监听回环地址
- **WHEN** Adapter 启动 OpenCode 服务
- **THEN** 服务仅在回环地址上监听

### Requirement: 事件映射
Adapter SHALL 将 OpenCode 会话事件映射为统一事件（TextDelta、Reasoning（如提供）、ToolCall、ToolUpdate、PermissionRequest、FileChange、Usage、TurnEnd、Error），并 MUST 为每个事件保留对应的原始事件以供诊断。

#### Scenario: 工具调用事件
- **WHEN** OpenCode 在回合中调用文件编辑工具
- **THEN** 客户端收到 ToolCall 与后续 ToolUpdate 统一事件，诊断视图可查看原始事件

### Requirement: 原生权限请求透传
OpenCode 发出权限请求时，Adapter SHALL 生成 PermissionRequest 事件并把用户决定原样回传给 OpenCode；Adapter MUST NOT 自行批准、拒绝或改写请求。

#### Scenario: 用户拒绝权限请求
- **WHEN** OpenCode 请求执行 shell 命令，用户在 UI 中拒绝
- **THEN** 拒绝决定回传给 OpenCode，PermissionRequest 记录决定与时间

### Requirement: 会话恢复与取消
Adapter SHALL 支持取消进行中的回合，并在 OpenCode 支持时恢复已有会话；无法恢复时 MUST 返回 Unsupported 或明确错误码，由上层标记 interrupted。

#### Scenario: 取消回合
- **WHEN** 用户在 OpenCode 回合进行中点击停止
- **THEN** 回合结束并产生 TurnEnd（原因为取消），服务进程继续可用
