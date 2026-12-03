# Tasks

## 1. 数据模型与迁移

- [ ] 1.1 新增 Role、Task（parent_id、depth、root_id、client_id、workspace_id、状态、原因码与参数）、TaskAttempt（attempt_no、thread_id、预留 worktree_id）、TaskDependency、Handoff、Artifact 表与正向 / 回滚迁移；验证：迁移单元测试在空库与含 S0 / S1 数据的库上正向、回滚均通过，S0 / S1 数据不变
- [ ] 1.2 实现任务实体变更与对应事件（带 `host_seq`）的同事务写入；验证：故障注入测试中事务中途失败时实体与事件均未写入
- [ ] 1.3 在 `docs/` 中记录编排数据模型（实体、字段、与 Thread / Workspace 的关系）；验证：文档字段与迁移后表结构一致（评审检查）

## 2. 角色注册表

- [ ] 2.1 实现角色实体（指令中英两版、默认 Provider、默认权限模式、超时）与六个内置模板的首启写入，修改内置模板时复制为用户版本；验证：单元测试确认首启后有六个内置角色，升级内置模板不覆盖用户版本
- [ ] 2.2 实现委派时的角色解析（显式参数优先、指令语言选择、任务创建时快照指令）与 `provider_unavailable`、`role_timeout_invalid` 校验；验证：单元测试覆盖默认值、覆盖值、修改角色不影响运行中任务、Provider 未安装被拒绝
- [ ] 2.3 编写六个内置角色的中英指令（含结构化结果输出约定与「角色不提供权限保证」说明）并入库为资源；验证：资源检查脚本确认每个角色两种语言齐全，评审确认指令中无权限承诺
- [ ] 2.5 实现审查交叉模型：角色备选 Provider / 模型列表，审查委派时避开实现者的组合，无可用备选时标记 `same_model_review`；验证：单元测试覆盖自动换用、显式指定优先、无备选时标记
- [ ] 2.4 在 `docs/` 中说明角色概念、指令语言与「角色不是权限边界」；验证：文档评审

## 3. 任务状态机、依赖与上限

- [ ] 3.1 实现集中状态转换表与 `task_invalid_transition`，原因码封闭枚举；验证：表驱动单元测试覆盖全部允许与若干禁止转换
- [ ] 3.2 实现依赖声明、成环检测（`task_dependency_cycle`）、依赖失败导致下游 failed / `dependency_failed`、跳过依赖并记录操作者；验证：单元测试覆盖链式依赖、菱形依赖、成环拒绝、跳过后运行
- [ ] 3.3 实现深度检查（`task_depth_exceeded`）、按根任务的并发调度队列（running + waiting_permission 计数、`concurrency_limit`、按创建顺序出队）与跨 Host 拒绝；验证：单元测试中深度 2 的任务委派被拒绝、第 4 个任务排队并在空位出现后自动开始
- [ ] 3.4 实现可暂停的 attempt 超时计时器（waiting_permission 暂停）与超时失败；验证：使用可控时钟的测试确认等待权限期间不计时、到期标记 failed / `timeout`
- [ ] 3.5 新增任务状态与原因码的 zh-CN / en 文案；验证：i18n 缺失 key 检查通过

## 4. 任务执行、取消、重试与恢复

- [ ] 4.1 实现任务启动：按角色解析结果经 Provider Adapter 创建会话、新建 created_by=task 的 Thread、发送角色指令与目标，并透传原生权限请求驱动 waiting_permission；验证：用模拟 Adapter 的集成测试确认状态 queued → running → waiting_permission → running → succeeded
- [ ] 4.2 实现取消传播（后代 `cancelled_by_parent`、Adapter cancel 宽限后强制终止并记录 `forced=true`、不回滚文件）与一键停止（`stopped_all_by_user`，不影响手动 Thread）；验证：集成测试中取消父任务后后代全部 cancelled 且工作区文件未变，手动 Thread 仍在运行
- [ ] 4.3 实现重试：新 attempt、新 Thread、自动生成 created_by=task 的 Handoff，不重放副作用；验证：集成测试中重试后 attempt_no=2，新 Thread 首个上下文为引用 attempt 1 的 Handoff
- [ ] 4.4 实现结构化结果三级获取（handoff 工具 → 最后回答中的 JSON 块 → 非结构化退化）并写入带 provenance 的 Artifact；验证：单元测试覆盖三种路径
- [ ] 4.5 实现 daemon 重启恢复（可恢复则 resume，否则 interrupted / `daemon_restarted`，不自动重跑；queued / waiting_dependency 重新调度）；验证：集成测试中强制杀死 daemon 后重启，运行中任务显示 interrupted 且未被重跑
- [ ] 4.6 在 `docs/` 中记录取消、重试与重启恢复语义；验证：文档评审，示例与测试场景一致

## 5. Handoff

- [ ] 5.1 实现 Handoff 创建与 schema 校验（`handoff_invalid`）、Client 边界校验、summary 超长提示 `summary_over_limit`、内容语言字段；验证：单元测试覆盖合法创建、非法 kind、跨 Client 引用、超长摘要不截断
- [ ] 5.2 实现引用解析与失效标记（保留 excerpt）、被使用后不可修改、「复制为新 Handoff」；验证：集成测试中删除被引用文件后 Handoff 仍可查看且引用标记失效
- [ ] 5.3 实现从 Handoff 新建 Thread（首个上下文、回填 target_thread_id）与摘要语言跟随角色指令语言；验证：集成测试确认新 Thread 首条上下文与 target_thread_id，英文角色生成的摘要语言字段为 en
- [ ] 5.4 在 `docs/` 中记录 Handoff schema 与使用方式；验证：文档中的字段与校验实现一致（评审检查）

## 6. 编排 MCP 端点

- [ ] 6.1 在 daemon 内启动仅监听回环地址的 MCP 端点，实现每会话 token 签发、绑定、失效（不入库、不入日志）与 `mcp_unauthenticated`；验证：集成测试中伪造 token 与任务结束后的 token 均被拒绝，日志扫描测试确认无 token 明文；端口扫描确认无非回环监听
- [ ] 6.2 实现十二个工具的 schema 与 `invalid_arguments`，父任务与 Client 由 token 推导；验证：契约测试对每个工具做合法 / 非法调用，参数中伪造的父任务不生效
- [ ] 6.3 实现 Client 边界校验（跨 Client 与不存在返回相同错误形状）、cancel_task 后代限制 `task_not_descendant`，确认无任何读写范围校验；验证：集成测试覆盖跨 Client read_thread、取消兄弟任务被拒绝、委派修改 prod Workspace 的任务成功
- [ ] 6.4 实现 wait_for_task 有界等待（`wait_timeout`）、get_task_status、send_message（task_id / thread_id；steering / 排队 / `steering_unsupported`）、read_thread 分页、get_artifacts；验证：集成测试覆盖等待超时返回、不支持 steering 时排队送达、向空闲手动 Thread 发送后开始新回合
- [ ] 6.7 实现 list_threads / search_threads（按可见范围过滤、分页、只返回元数据与命中片段；search 用 SQLite FTS5）；验证：集成测试中 Client A 的搜索不返回 Client B 内容，结果不含完整历史
- [ ] 6.8 实现 read_thread 的 `question` 提取（设置中的上下文提取 Provider / 模型、提取上限、每条结论附消息引用、`not_found_in_thread`、使用目标 Thread 所属 Client 账号）；验证：fake Provider 测试覆盖引用附带、无相关内容返回 `not_found_in_thread`、提取结果长度受限
- [ ] 6.9 实现管理会话与可见范围（默认当前 Client；跨 Client 仅能在 UI 开启、MCP 无法开启、跨 Client 访问写入时间线）；验证：集成测试覆盖 Agent 请求扩大范围被拒、跨 Client 读取留痕、委派子任务归属目标 Workspace 的 Client
- [ ] 6.5 实现 Claude Code 与 Codex Adapter 的 MCP 注入（按 Adapter 能力选择回环 HTTP 或 stdio 桥接），注入失败时降级为仅手动委派；验证：对固定版本的两个 Agent 做冒烟测试，Agent 能列出十二个工具
- [ ] 6.6 在 `docs/` 中发布 MCP 工具合同与错误码表；验证：文档由 schema 生成或与 schema 比对的检查通过

## 7. Task Inspector 与桌面集成

- [ ] 7.1 在客户端 SDK 中订阅任务事件并维护按 Client 过滤的任务树模型（断线后按 Host 游标补齐）；验证：单元测试中模拟断线期间子任务成功，重连后模型状态正确；切换 Client 无残留节点
- [ ] 7.2 实现右侧 Tasks 面板的任务树、任务详情（目标、角色与指令语言、依赖、attempt、时间线、本地化原因、结果与产物、打开 Thread）与上限状态显示；验证：GPUI 视图测试或截图检查覆盖运行中、排队、失败、超时状态
- [ ] 7.3 实现任务操作（取消、重跑、重试依赖、跳过依赖）的可用性规则与禁用原因、带数量确认的一键停止入口；验证：视图测试确认 running 任务重跑禁用，一键停止确认框显示正确数量
- [ ] 7.4 实现父 Thread 内的子任务卡（状态、耗时、结果摘要、文件引用与证据展开、定位到 Inspector）；验证：视图测试中子任务成功后卡片显示结果摘要
- [ ] 7.5 实现手动委派对话框与角色设置页（默认 Provider、权限模式、超时、指令、指令语言）；验证：视图测试中经手动委派创建的任务与 MCP 委派受相同上限约束，非法超时显示 `role_timeout_invalid` 文案
- [ ] 7.7 实现 Composer `@thread` 引用（可见范围内选择器、带问题提取、发送前预览 / 编辑 / 移除、时间线展示）与管理会话设置（跨 Client 开关与持续标识）；验证：视图测试覆盖跨 Client Thread 不出现在选择器、提取预览可移除
- [ ] 7.6 补齐 Task Inspector 中英文案与键盘操作；验证：i18n 缺失 key 检查通过，伪本地化下无截断，主要操作可仅用键盘完成

## 8. 端到端验收

- [ ] 8.1 端到端：Claude Code 作为 Coordinator 经编排 MCP 委派 Codex 作为 Finder 与 Oracle，两个子任务并行运行并回传结构化结果，Coordinator 汇总；验证：脚本化验收在本机通过，Task Inspector 显示完整树与结果
- [ ] 8.2 端到端：失败、取消、超时三条路径（含依赖失败阻断与跳过、一键停止）均在 Inspector 中可追踪；验证：验收脚本断言事件序列与本地化原因
- [ ] 8.3 端到端：跨 Client 引用（read_thread、Handoff 引用、委派目标 Workspace）全部被拒绝；验证：验收脚本断言 `client_boundary_violation` 且不泄露存在性
- [ ] 8.4 在 `docs/` 中记录 S2 验收步骤与结果；验证：按文档可复现 8.1–8.3
