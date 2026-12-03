# Spec Delta

## Purpose

定义运行在 Host daemon 内的编排 MCP 端点：向 Agent 暴露委派、查询、等待、消息、读取历史、交接、产物与取消工具，只校验调用者身份与客户边界并执行防失控上限。

## ADDED Requirements

### Requirement: 工具合同
编排 MCP 端点 SHALL 提供工具：list_agents、list_roles、delegate_task、get_task_status、wait_for_task、send_message、list_threads、search_threads、read_thread、handoff、get_artifacts、cancel_task。每个工具 MUST 有机器可读的输入输出 schema，输入不符合 schema 时 MUST 返回 `invalid_arguments` 而不执行。

#### Scenario: 列出工具
- **WHEN** 已注入编排 MCP 的 Agent 列出可用工具
- **THEN** 返回上述十二个工具及各自 schema

#### Scenario: 参数不合法
- **WHEN** Agent 调用 delegate_task 时缺少角色字段
- **THEN** 返回 `invalid_arguments`，不创建任务

### Requirement: 每会话独立 token
系统 SHALL 为每个注入编排 MCP 的 Agent 会话生成独立、不可预测的 token，并把它与该会话的 Thread、Task（若有）、Workspace、Client 绑定。缺少或无效 token 的调用 MUST 被拒绝（`mcp_unauthenticated`）。会话结束或任务终止后 token MUST 失效。token MUST NOT 写入日志或 Agent 可见的指令文本。

#### Scenario: 伪造 token 被拒绝
- **WHEN** 本机其他进程以随机 token 调用 delegate_task
- **THEN** 调用被拒绝并返回 `mcp_unauthenticated`

#### Scenario: 任务结束后 token 失效
- **WHEN** 任务进入终态后，其会话 token 再次被用于调用 list_roles
- **THEN** 调用被拒绝并返回 `mcp_unauthenticated`

### Requirement: 调用者身份决定父任务
经 MCP 创建的任务 SHALL 以 token 绑定的调用者任务作为父任务；调用者不属于任何任务（手动会话）时，新任务成为根任务并记录来源 Thread。调用者 MUST NOT 通过参数冒充其他任务或 Thread。

#### Scenario: 子任务父任务来自 token
- **WHEN** Coordinator 任务的会话调用 delegate_task 并在参数中填写另一任务的 ID 作为父任务
- **THEN** 参数中的父任务被忽略或拒绝，新任务的 parent_id 为 Coordinator 任务

### Requirement: 客户边界校验
所有接受 Thread、Task、Artifact、Handoff 或 Workspace 引用的工具 SHALL 校验被引用对象在调用者的可见范围内（默认为同一 Client，见“管理会话与可见范围”）；不同 Client 的引用 MUST 被拒绝并返回 `client_boundary_violation`，响应 MUST NOT 泄露被引用对象是否存在。

#### Scenario: read_thread 跨客户被拒绝
- **WHEN** Client A 下的任务调用 read_thread 读取 Client B 的 Thread
- **THEN** 返回 `client_boundary_violation`，与读取不存在的 Thread 返回相同形式的错误

### Requirement: 不校验读写范围
编排 MCP 端点 SHALL 只执行身份校验、客户边界校验与深度 / 并发 / 超时上限。端点 MUST NOT 校验或限制被委派任务的读写路径、命令或 production 环境写入。

#### Scenario: 委派写 prod 目录的任务
- **WHEN** Agent 委派一个目标为修改 prod Workspace 文件的 Implementer 任务
- **THEN** 委派成功，端点不附加任何读写范围限制

### Requirement: delegate_task
delegate_task SHALL 接受角色、目标、目标 Workspace（默认调用者 Workspace）、上下文引用、依赖、可选 Provider 与超时，成功时返回 task_id。上限超出时 MUST 分别返回 `task_depth_exceeded` 或在排队时返回 task_id 与 queued 状态。

#### Scenario: 委派成功
- **WHEN** Coordinator 调用 delegate_task 委派 Finder 任务
- **THEN** 返回新的 task_id，Task Inspector 中出现该子任务

### Requirement: 有界等待
wait_for_task SHALL 在任务到达终态或等待超时（调用方指定，且不超过系统上限）时返回当前状态；MUST NOT 无限阻塞。get_task_status MUST 立即返回状态、原因与（若有）结构化结果。

#### Scenario: 等待超时返回
- **WHEN** Agent 以 60 秒超时等待一个仍在运行的任务
- **THEN** 60 秒后返回 running 状态与 `wait_timeout` 标记，任务本身不受影响

### Requirement: send_message 与 steering
send_message SHALL 向目标任务的当前会话或目标 Thread 的会话发送消息（参数二选一：task_id 或 thread_id）：Provider 支持 steering 时立即送达；不支持时按调用方选择排队到下一回合或拒绝（`steering_unsupported`）；MUST NOT 静默丢弃。目标 Thread 空闲时，消息 MUST 作为新回合的用户消息发送，并在其时间线中标注来源会话。

#### Scenario: 不支持 steering 时排队
- **WHEN** 向一个不支持 steering 的运行中任务发送消息并选择排队
- **THEN** 消息在当前回合结束后作为下一条用户消息送达，排队状态可在时间线中看到

#### Scenario: 向手动会话发送指令
- **WHEN** 管理会话以 thread_id 向一个空闲的手动 Thread 发送消息
- **THEN** 该 Thread 开始新回合，消息在其时间线中标注来源为该管理会话

### Requirement: list_threads 与 search_threads
list_threads SHALL 按 Workspace、Host、Provider、状态（running / idle / waiting_permission / failed）与时间范围列出调用者可见范围内的 Thread 摘要（标题、状态、Provider、Workspace、最近活动时间、关联任务）；search_threads SHALL 按关键词在可见范围内的 Thread 标题与消息文本中检索，返回命中的 Thread 与消息引用标识。两者都 MUST 分页，MUST 只返回元数据与命中片段，不返回完整历史。

#### Scenario: 查找运行中的会话
- **WHEN** 管理会话调用 list_threads 过滤 status=running
- **THEN** 返回可见范围内所有运行中 Thread 的摘要及下一页游标

#### Scenario: 按关键词找历史会话
- **WHEN** Agent 以"RBAC"调用 search_threads
- **THEN** 返回同一 Client 内提到 RBAC 的 Thread 与消息引用，不包含其他 Client 的结果

### Requirement: read_thread
read_thread SHALL 返回可见范围内指定 Thread 的消息或摘要，支持按范围分页；返回内容 MUST 包含消息引用标识，以便在 Handoff 中引用。调用方提供 `question` 参数时，系统 SHALL 由提取模型（设置中的"上下文提取"Provider / 模型，默认较便宜的模型）读取该 Thread 历史，只返回与问题相关的提取结果，每条结论 MUST 附消息引用标识；完整历史 MUST NOT 进入调用方上下文。提取 MUST 使用目标 Thread 所属 Client 的账号执行。

#### Scenario: 分页读取
- **WHEN** Agent 请求某 Thread 的最近 20 条消息
- **THEN** 返回最多 20 条消息及其引用标识与下一页游标

#### Scenario: 按问题提取
- **WHEN** Agent 以 question="最终确定的 RBAC 方案是什么" 调用 read_thread
- **THEN** 返回简短的方案提取，每条结论附消息引用标识，长度不超过设置的提取上限

#### Scenario: 找不到相关内容
- **WHEN** 被读取 Thread 中没有与问题相关的内容
- **THEN** 返回 `not_found_in_thread`，而不是生成推测内容

### Requirement: 管理会话与可见范围
任意 Thread SHALL 可被用户设为管理会话（全局助手），用于跨 Workspace 与 Host 查找会话、查看状态、发送指令与汇总结果。可见范围默认是该会话所属 Client 的全部 Workspace 与 Host；用户 MAY 在桌面端把某个管理会话显式设为"跨 Client"范围，该设置 MUST 只能由用户在 UI 中开启，MUST NOT 能经 MCP 或 Agent 开启。跨 Client 管理会话的每次跨 Client 访问 MUST 记录到该会话时间线，UI MUST 持续显示跨 Client 标识。经管理会话委派的子任务 MUST 属于目标 Workspace 的 Client 并使用该 Client 的账号。

#### Scenario: 默认只看当前 Client
- **WHEN** Client A 下的管理会话调用 list_threads
- **THEN** 只返回 Client A 的 Thread

#### Scenario: Agent 不能自行扩大范围
- **WHEN** Agent 通过任何 MCP 参数请求跨 Client 范围
- **THEN** 请求被拒绝并返回 `client_boundary_violation`，范围设置不变

#### Scenario: 跨 Client 访问留痕
- **WHEN** 用户开启跨 Client 的管理会话读取 Client B 的 Thread
- **THEN** 读取成功，该会话时间线出现一条标明 Client B 与目标 Thread 的访问记录

### Requirement: get_artifacts 与 cancel_task
get_artifacts SHALL 返回指定任务（同一 Client）的产物引用及来源；cancel_task SHALL 按任务取消语义取消目标任务及其后代。调用者 MUST 只能取消自己的后代任务，否则返回 `task_not_descendant`。

#### Scenario: 取消非后代任务被拒绝
- **WHEN** 子任务调用 cancel_task 取消其兄弟任务
- **THEN** 返回 `task_not_descendant`，兄弟任务不受影响

### Requirement: 端点只在本机可达
编排 MCP 端点 SHALL 只对其所在 Host 上的 Agent 进程可达，MUST NOT 在非回环网络接口上监听。

#### Scenario: 无外部监听
- **WHEN** daemon 启动编排 MCP 端点
- **THEN** 该端点不在任何非回环网络接口上监听

### Requirement: 错误码不含自然语言
编排 MCP 工具的错误 SHALL 使用稳定错误码与结构化参数；返回给 Agent 的错误 MAY 附带英文说明以便 Agent 理解，但客户端 UI MUST 根据错误码本地化显示。

#### Scenario: 客户端本地化 MCP 错误
- **WHEN** 委派因 `task_depth_exceeded` 失败，界面语言为简体中文
- **THEN** Task Inspector 显示中文的深度超限说明与当前上限值
