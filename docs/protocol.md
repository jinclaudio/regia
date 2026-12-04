# Regia Daemon 协议

本文档定义客户端（桌面、CLI、远程客户端）与 `regiad` 之间的线协议。协议只规定机器可读的结构；
面向用户的文案（本地化、措辞）由客户端根据错误码与事件自行生成，daemon 不提供自然语言语义。

- 传输：Unix socket 或 stdio，每条消息一行 UTF-8 JSON（消息内不得含裸换行）。
- 编码：JSON-RPC 2.0。请求可并发；daemon 主动推送的事件使用无 `id` 的通知。
- 本版本：`0.1`。

## 版本规则

协议版本为 `major.minor`：

- `major` 不同即不兼容。daemon 必须返回 `protocol_incompatible` 并关闭连接。
- `minor` 不同视为兼容：客户端与 daemon 都必须忽略不认识的字段；新增方法、通知、错误码
  与事件类型只会追加，不改变既有含义。
- 旧客户端遇到不认识的 `event.type` 时必须保留该事件（原始类型与 JSON 原样保留），
  照常推进 `host_seq`，不得因未知类型断开或丢弃整条消息。
- 客户端必须在连接建立后首先发送 `hello`。在 `hello` 之前调用其他方法返回 `handshake_required`。

```json
{"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"regia-cli","client_version":"0.0.1"}}
```

```json
{"jsonrpc":"2.0","id":1,"result":{"protocol":{"major":0,"minor":1},"daemon_version":"0.0.1","host_id":"01930000-0000-7000-8000-000000000005","capabilities":["thread.send","events.page"]}}
```

## 请求与响应

请求：

```json
{"jsonrpc":"2.0","id":2,"method":"thread.send","params":{"command_id":"01930000-0000-7000-8000-000000000020","thread_id":"01930000-0000-7000-8000-000000000001","text":"run the tests"}}
```

成功响应携带 `result`，失败响应携带 `error`：

```json
{"jsonrpc":"2.0","id":2,"result":{"turn_id":"01930000-0000-7000-8000-000000000002","steered":false}}
```

```json
{"jsonrpc":"2.0","id":3,"method":"thread.get","params":{"thread_id":"01930000-0000-7000-8000-0000000000ff"}}
```

```json
{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"not_found","data":{"kind":"not_found","params":{"resource":"thread","id":"01930000-0000-7000-8000-0000000000ff"}}}}
```

`error.message` 固定为该错误的错误码字符串（与 `error.data.kind` 相同），仅为兼容 JSON-RPC；
客户端必须依据 `error.data.kind` 判断语义，并可以用 `error.data.params` 做本地化插值。
`error.data.detail` 是可选英文诊断信息，客户端不得依赖。

## 错误码

| kind | 含义 | 常用参数 |
| --- | --- | --- |
| `protocol_incompatible` | 主版本不兼容，连接将关闭 | `client`, `daemon` |
| `handshake_required` | 未先发送 `hello` | - |
| `invalid_request` | 不是合法的 JSON-RPC 2.0 请求 | - |
| `method_not_found` | 未知方法 | `method` |
| `invalid_params` | 参数缺失或类型错误 | `field` |
| `not_found` | 资源不存在 | `resource`, `id` |
| `workspace_not_found` | 工作目录不存在或不可访问 | `path` |
| `provider_unavailable` | Provider CLI 不可用 | `provider` |
| `unsupported` | Provider 不支持该能力 | `provider`, `capability` |
| `turn_in_progress` | 该 Thread 已有运行中的回合 | `thread_id`, `turn_id` |
| `no_active_turn` | 没有可取消的回合 | `thread_id` |
| `already_decided` | 权限请求已决议 | `request_id` |
| `command_id_conflict` | 同一 `command_id` 已用于另一个方法 | `command_id`, `method`, `stored_method` |
| `turn_mismatch` | 追加输入的目标回合与当前回合不一致 | `thread_id`, `turn_id`, `active_turn_id` |
| `turn_not_running` | 目标回合已结束或从未开始 | `thread_id`, `turn_id` |
| `session_busy` | 目标原生会话已被另一个活跃会话独占 | `resource`, `id` |
| `lagged` | 该订阅落后过多，需按游标重新订阅 | `missed` |
| `shutting_down` | daemon 正在停止 | - |
| `internal` | 内部错误 | - |

未知 `kind` 必须按不透明值处理，不得导致客户端崩溃。

## 幂等

产生副作用的方法必须携带客户端生成的 `command_id`（UUID）。daemon 以 `command_id` 为键记录首次结果：

- 首次结果已保存时，相同 `command_id` 的重复请求返回首次结果，不重复执行副作用。
- 不同 `command_id` 视为不同命令，即使参数相同。
- 每个产生副作用的请求（含文档中的每个示例）都必须使用不同的 `command_id`。
- 同一 `command_id` 不能再用于另一个方法：daemon 在解码结果前比对已存储的 `method`，
  不一致时返回 `command_id_conflict`，不会把旧结果当作新方法的结果。
- 如果 daemon 在外部副作用执行过程中崩溃，且无法判断结果，重试返回 `internal`，其 `params` 包含
  `reason: "command_outcome_unknown"` 和 `command_id`。daemon 不会自动重复执行；此情况下无法保证返回首次结果。

```json
{"jsonrpc":"2.0","id":4,"method":"thread.create","params":{"command_id":"01930000-0000-7000-8000-000000000021","provider":"claude-code","cwd":"/home/user/project","title":"demo"}}
```

```json
{"jsonrpc":"2.0","id":4,"result":{"thread":{"thread_id":"01930000-0000-7000-8000-000000000001","provider":"claude-code","cwd":"/home/user/project","title":"demo","status":"idle","created_ms":1767000000000,"last_activity_ms":1767000000000,"last_thread_seq":0}}}
```

## 方法

| 方法 | 参数 | 结果 | 幂等 |
| --- | --- | --- | --- |
| `hello` | `HelloParams` | `HelloResult` | - |
| `thread.create` | `ThreadCreateParams` | `ThreadCreateResult` | 需要 |
| `thread.list` | 无 | `ThreadListResult` | - |
| `thread.get` | `ThreadRef` | `ThreadInfo` | - |
| `thread.send` | `ThreadSendParams` | `ThreadSendResult` | 需要 |
| `turn.cancel` | `TurnCancelParams` | `TurnCancelResult` | 需要 |
| `permission.respond` | `PermissionRespondParams` | `PermissionRespondResult` | 需要 |
| `events.subscribe` | `EventsSubscribeParams` | `EventsSubscribeResult` | - |
| `events.page` | `EventsPageParams` | `EventsPage` | - |
| `provider.list` | 无 | `ProviderListResult` | - |
| `daemon.status` | 无 | `DaemonStatus` | - |
| `daemon.shutdown` | 无 | `{}` | - |

方法名为 `noun.verb`，未列出的方法一律返回 `method_not_found`。Provider ID 是数据而不是封闭枚举，客户端必须允许不认识的 ID。

### thread.list / thread.get

```json
{"jsonrpc":"2.0","id":5,"method":"thread.list"}
```

```json
{"jsonrpc":"2.0","id":5,"result":{"threads":[{"thread_id":"01930000-0000-7000-8000-000000000001","provider":"claude-code","cwd":"/home/user/project","title":"demo","status":"waiting_permission","active_turn":"01930000-0000-7000-8000-000000000002","created_ms":1767000000000,"last_activity_ms":1767000000000,"last_thread_seq":7}]}}
```

```json
{"jsonrpc":"2.0","id":12,"method":"thread.get","params":{"thread_id":"01930000-0000-7000-8000-000000000001"}}
```

```json
{"jsonrpc":"2.0","id":12,"result":{"thread_id":"01930000-0000-7000-8000-000000000001","provider":"claude-code","cwd":"/home/user/project","title":"demo","status":"idle","created_ms":1767000000000,"last_activity_ms":1767000000000,"last_thread_seq":7}}
```

### provider.list

`capabilities` 中的字符串是机器可读的能力 id；`available` 为 false 时 `unavailable_reason` 是诊断用的英文信息。

```json
{"jsonrpc":"2.0","id":13,"method":"provider.list"}
```

```json
{"jsonrpc":"2.0","id":13,"result":{"providers":[{"id":"claude-code","available":true,"version":"2.1.335","capabilities":["resume","permissions"]},{"id":"codex","available":false,"capabilities":[],"unavailable_reason":"codex not found on PATH"}]}}
```

### turn.cancel

```json
{"jsonrpc":"2.0","id":6,"method":"turn.cancel","params":{"command_id":"01930000-0000-7000-8000-000000000022","thread_id":"01930000-0000-7000-8000-000000000001"}}
```

```json
{"jsonrpc":"2.0","id":6,"result":{"cancelled":true,"turn_id":"01930000-0000-7000-8000-000000000002"}}
```

### permission.respond

```json
{"jsonrpc":"2.0","id":7,"method":"permission.respond","params":{"command_id":"01930000-0000-7000-8000-000000000023","request_id":"01930000-0000-7000-8000-000000000004","decision":"allow_for_session"}}
```

```json
{"jsonrpc":"2.0","id":7,"result":{"request_id":"01930000-0000-7000-8000-000000000004","decision":"allow_for_session"}}
```

### events.page

按 `thread_seq` 闭区间起点分页：返回 `thread_seq >= from_seq` 的连续窗口。
读取长历史时 daemon 只取请求的窗口，不加载整个 Thread。
`limit` 是返回条数上限；`has_more` 表示窗口之后仍有事件。

游标超出存储可表示的范围（大于 `9223372036854775807`，SQLite `INTEGER` 上界）时，
daemon 按空页返回（`events` 为空、`has_more` 为 `false`），不报错。

```json
{"jsonrpc":"2.0","id":8,"method":"events.page","params":{"thread_id":"01930000-0000-7000-8000-000000000001","from_seq":5,"limit":2}}
```

```json
{"jsonrpc":"2.0","id":8,"result":{"events":[{"host_seq":41,"thread_id":"01930000-0000-7000-8000-000000000001","thread_seq":5,"turn_id":"01930000-0000-7000-8000-000000000002","ts_ms":1767000000000,"event":{"type":"text_delta","text":"first"}},{"host_seq":42,"thread_id":"01930000-0000-7000-8000-000000000001","thread_seq":6,"turn_id":"01930000-0000-7000-8000-000000000002","ts_ms":1767000000000,"event":{"type":"text_delta","text":"second"}}],"has_more":true}}
```

### daemon.status

```json
{"jsonrpc":"2.0","id":9,"method":"daemon.status"}
```

```json
{"jsonrpc":"2.0","id":9,"result":{"host_id":"01930000-0000-7000-8000-000000000005","daemon_version":"0.0.1","pid":4242,"started_ms":1767000000000,"last_host_seq":42,"running_threads":1}}
```

### daemon.shutdown

```json
{"jsonrpc":"2.0","id":10,"method":"daemon.shutdown"}
```

```json
{"jsonrpc":"2.0","id":10,"result":{}}
```

## 通知

daemon 主动推送的消息不带 `id`。

### event

`event` 通知的 `params` 是事件信封。事件先写入存储、再推送；客户端可用 `host_seq` 在断线后补发，
因此推送过的任何事件都能再次按游标取得。

```json
{"jsonrpc":"2.0","method":"event","params":{"host_seq":42,"thread_id":"01930000-0000-7000-8000-000000000001","thread_seq":7,"turn_id":"01930000-0000-7000-8000-000000000002","ts_ms":1767000000000,"event":{"type":"permission_request","request_id":"01930000-0000-7000-8000-000000000004","tool":"Bash","input":{"command":"ls"}}}}
```

事件类型（`event.type`）为 `user_message`、`turn_started`、`text_delta`、`reasoning`、`tool_call`、
`tool_update`、`permission_request`、`permission_resolved`、`file_change`、`usage`、`turn_end`、
`error`、`native_event`、`native_session_assigned`。每个回合以且仅以一个 `turn_end` 结束，`outcome` 为 `completed`、
`cancelled`、`failed` 或 `interrupted`。

`native_session_assigned` 是会话级事件：信封**省略** `turn_id` 字段（不是输出 `null`）：
Adapter 首次获知原生会话 id（例如 Claude Code 在首轮输出后才分配）时发出，core 据此持久化并在
daemon 重启后恢复会话。客户端应把它并入该 Thread 的历史，但不得视为某回合的输出。

同理，`turn_id`、`native_ref` 等可选信封/负载字段为空时一律省略而不是写 `null`；
客户端必须把缺失等价于「不属于任何回合/没有原生来源」。

同一 `major` 版本内可以追加新的事件类型。以 `event.type` 标识的负载与 `event` 对象上
并列的信封字段（如 `native_ref`）互不干扰；客户端遇到不认识的 `event.type` 时，必须把
`event` 视为不透明对象（至少保留完整 JSON 与 `type`），继续按 `host_seq` 推进游标，
不得因为无法解释该事件而丢弃消息或断开连接。已知 `event.type` 但字段不合法的消息仍然
是协议错误（`invalid_request`）。

### lagged

订阅者消费过慢且超出有界缓冲时，daemon 断开该订阅。socket 可写时先发送 `lagged`；
写入长期阻塞并超时时直接关闭连接。客户端应记录最后收到的 `host_seq`，重新调用
`events.subscribe` 携带 `after_host_seq`。

```json
{"jsonrpc":"2.0","method":"lagged","params":{"missed":128}}
```

## 事件订阅与游标

`events.subscribe` 的 `after_host_seq` 表示“从该 host_seq 之后开始”。daemon 必须先按顺序补发
`after_host_seq + 1` 起的所有已存储事件，再无缝切换到实时事件；补发与实时切换不得丢失或重复。
`after_host_seq` 缺失时只推送实时事件。游标大于 `9223372036854775807`
（SQLite `INTEGER` 上界）时没有可补发的事件，daemon 直接进入实时推送阶段。

```json
{"jsonrpc":"2.0","id":11,"method":"events.subscribe","params":{"after_host_seq":41}}
```

```json
{"jsonrpc":"2.0","id":11,"result":{"after_host_seq":41,"replayed":20}}
```
