# Spec Delta

## Purpose

通过 Agent Client Protocol 接入任意兼容 ACP 的 Agent，作为原生 Adapter 之外的后备，能力按协商结果如实暴露。

## ADDED Requirements

### Requirement: 注册 ACP Agent
系统 SHALL 允许用户在 Host 上注册一个 ACP Agent（命令、参数、环境），注册时启动 Agent 完成初始化与能力协商，并把协商得到的能力保存为该 Provider 的 capabilities；启动或协商失败 MUST 以结构化错误码返回且不保存注册。

#### Scenario: 注册成功
- **WHEN** 用户注册一个可用的 ACP Agent 命令
- **THEN** Provider 列表出现该 Agent，能力列表与协商结果一致

#### Scenario: 协商失败
- **WHEN** 注册的命令不响应 ACP 初始化
- **THEN** 注册失败并返回错误码，Provider 列表不变

### Requirement: 统一契约与 Unsupported
ACP Provider SHALL 实现统一 Adapter 契约（create / resume、prompt、cancel、events、capabilities），把 ACP 事件映射为统一事件并保留原生事件；Agent 未声明的能力（如 session load）MUST 返回 Unsupported，不静默模拟。

#### Scenario: 不支持 session load
- **WHEN** Agent 未声明 session load 能力，用户尝试恢复历史会话
- **THEN** 系统返回 Unsupported，UI 中恢复操作被禁用并说明原因

#### Scenario: 通过统一契约测试
- **WHEN** 对参考 ACP Agent 运行 Provider 统一契约测试
- **THEN** 所有已声明能力的用例通过，未声明能力的用例得到 Unsupported

### Requirement: 原生权限请求透传
ACP Agent 发出的权限请求 SHALL 作为原生权限请求透传给用户，用户的决定原样回传；编排层 MUST NOT 自行批准或拒绝。

#### Scenario: 用户批准
- **WHEN** ACP Agent 请求执行一个工具调用的权限
- **THEN** 客户端显示该请求，用户批准后 Agent 收到批准结果
