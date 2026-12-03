# Spec Delta

## Purpose

持久化 Host 上的会话、原生会话与全部规范化事件，保证顺序可追溯、断线可补发、崩溃后历史可恢复。

## ADDED Requirements

### Requirement: 两级单调编号
每个事件 SHALL 同时拥有 `host_seq`（Host 内全局严格递增）与 `thread_seq`（Thread 内严格递增，从 1 开始）。编号 MUST 在写入事务内分配，不出现空洞或重复。

#### Scenario: 多会话并发写入
- **WHEN** 三个 Thread 同时产生事件
- **THEN** 所有事件的 host_seq 严格递增且唯一，每个 Thread 的 thread_seq 连续

### Requirement: 先持久化后广播
事件 MUST 在写入存储成功后才推送给订阅者；推送给客户端的任何事件都 SHALL 能通过游标查询再次取得。

#### Scenario: 写入后崩溃
- **WHEN** daemon 在某事件写入成功后、推送前崩溃
- **THEN** 重启后客户端按游标订阅能收到该事件

### Requirement: 原始事件保留
存储 SHALL 保留 Provider 原生事件，供诊断查看；规范化事件与原生事件通过同一回合关联。

#### Scenario: 诊断查看
- **WHEN** 用户请求某回合的原始事件
- **THEN** 返回该回合 Provider 输出的原生事件，顺序与接收顺序一致

### Requirement: 崩溃恢复
daemon 启动时 SHALL 检查上次处于运行中的回合；无法恢复的 MUST 标记为 interrupted 并记录原因，历史保持完整。系统 MUST NOT 声称所有 Provider 都能无损恢复运行中的请求。

#### Scenario: 强制结束 daemon
- **WHEN** 对话进行中 daemon 被 SIGKILL，随后重新启动
- **THEN** 该回合状态为 interrupted，之前已存储的事件全部可读，Thread 可继续发送新消息

### Requirement: 长历史按需加载
存储 SHALL 支持按 thread_seq 区间分页读取，读取 10,000 条事件的会话中任意一页 MUST NOT 需要加载整个会话。

#### Scenario: 分页读取
- **WHEN** 客户端请求某个 10,000 条事件的 Thread 中第 5,000–5,100 条
- **THEN** 只返回这 101 条事件

### Requirement: 凭据不入库
存储 MUST NOT 保存 API key、OAuth token 或环境变量中的秘密；Provider 事件中出现的已知秘密字段 SHALL 在写入前脱敏。

#### Scenario: 环境变量
- **WHEN** Agent 进程以包含 API key 的环境启动
- **THEN** 数据库与日志中不出现该 key 的值
