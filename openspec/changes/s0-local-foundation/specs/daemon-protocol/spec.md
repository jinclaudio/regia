# Spec Delta

## Purpose

定义客户端与 daemon 之间的版本化请求/事件协议，使桌面、CLI 与后续远程客户端使用同一套命令与事件，并能在断线后无损续接。

## ADDED Requirements

### Requirement: 消息格式
协议 SHALL 使用 JSON-RPC 2.0，每条消息一行 UTF-8 JSON。请求可并发；daemon 主动推送的事件 MUST 以无 id 的通知发送。

#### Scenario: 并发请求
- **WHEN** 客户端连续发送两个请求而不等待响应
- **THEN** 两个响应都按各自 id 返回，顺序不受限制

### Requirement: 版本握手
连接建立后客户端 MUST 首先发送 hello，携带协议版本与客户端信息；daemon SHALL 返回协议版本、daemon 版本、host_id 与能力列表。协议主版本不兼容时 daemon MUST 返回错误码 `protocol_incompatible` 并关闭连接。

#### Scenario: 版本不兼容
- **WHEN** 客户端声明的协议主版本与 daemon 不同
- **THEN** 收到错误码 `protocol_incompatible`，连接被关闭

#### Scenario: 未握手即调用
- **WHEN** 客户端在 hello 之前调用其他方法
- **THEN** 收到错误码 `handshake_required`

### Requirement: 错误不含自然语言
所有错误 SHALL 携带稳定的机器可读错误码（snake_case）与结构化参数；协议字段 MUST NOT 依赖自然语言文案表达语义。可附带英文诊断信息，但客户端 MUST NOT 依赖其内容。

#### Scenario: 资源不存在
- **WHEN** 客户端请求不存在的 thread_id
- **THEN** 错误包含 `kind = "not_found"` 及 `{ "resource": "thread", "id": ... }`

### Requirement: 事件订阅与游标补发
客户端 SHALL 能以 `after_host_seq` 订阅事件；daemon MUST 先按顺序补发该游标之后的全部已存储事件，再无缝切换到实时事件，过程中不丢失、不重复。

#### Scenario: 断线重连
- **WHEN** 客户端记录最后收到的 host_seq 为 N，断线期间产生了 N+1..N+20 的事件，随后以 N 重新订阅
- **THEN** 客户端按顺序收到 N+1..N+20，之后继续收到实时事件

### Requirement: 慢客户端不阻塞
单个客户端消费过慢时 daemon MUST NOT 阻塞 Agent 或其他客户端；超过有界缓冲后 SHALL 断开该订阅。socket 可写时 SHALL 先发送 `lagged` 通知；socket 写入长期阻塞并超时时 SHALL 直接关闭连接。客户端可按游标重新订阅。

#### Scenario: 客户端停止读取
- **WHEN** 一个客户端停止读取 socket，另一个客户端正常订阅
- **THEN** Agent 输出与另一个客户端不受影响，停止读取的客户端在缓冲满后被断开；socket 可写时先收到 `lagged`

#### Scenario: 慢客户端写入超时
- **WHEN** 客户端停止读取且 socket 长期不可写，daemon 的写入超时
- **THEN** daemon 直接关闭连接，客户端可按最后收到的游标重新订阅

### Requirement: 命令幂等
产生副作用的命令（创建会话、发送消息、取消、回应权限）SHALL 接受客户端生成的 `command_id`；首次结果已保存时，相同 `command_id` 的重复请求 MUST 返回首次结果而不重复执行。执行中崩溃且结果无法确定时，daemon MUST 返回 `internal`、参数 `reason = command_outcome_unknown`，且不得重复执行。

#### Scenario: 网络重试
- **WHEN** 客户端以相同 command_id 两次发送同一条消息
- **THEN** Agent 只收到一次该消息，两次请求返回相同结果

#### Scenario: 执行中崩溃后重试
- **WHEN** 命令执行期间 daemon 崩溃，重启后客户端以相同 command_id 重试且首次结果未知
- **THEN** 返回 `internal`，参数包含 `reason = command_outcome_unknown` 和 `command_id`，且不重复执行命令
