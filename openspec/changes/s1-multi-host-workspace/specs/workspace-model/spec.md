# Spec Delta

## Purpose

定义 Client / Project / Workspace 三层工作区模型、环境标签与客户隔离边界，使用户能按客户组织跨本地与远端 Host 的工作目录与会话。

## ADDED Requirements

### Requirement: Client 是数据隔离边界
系统 SHALL 以 Client 作为客户数据隔离边界。每个 Project MUST 恰好属于一个 Client；Workspace、Thread、Task、Artifact 通过 Project 归属到唯一 Client。任何上下文引用（Thread 引用、Handoff、产物引用）MUST NOT 跨 Client 解析，违例时返回稳定错误码 `client_boundary_violation`。

#### Scenario: 拒绝跨客户引用
- **WHEN** 用户或系统在 Client A 的 Thread 中引用 Client B 下某 Thread 的消息
- **THEN** 系统拒绝该引用并返回错误码 `client_boundary_violation`，不返回被引用内容

#### Scenario: 同客户引用正常
- **WHEN** 在 Client A 的 Thread 中引用同属 Client A 另一 Project 的 Thread 消息
- **THEN** 引用成功解析

### Requirement: Project 可绑定多个 Workspace
系统 SHALL 允许一个 Project 绑定多个 Workspace。每个 Workspace MUST 固定属于一个 Host 与该 Host 上的一个绝对路径，创建后其 Host 与路径不可修改；同一 Host 上同一绝对路径在同一 Project 下 MUST NOT 重复绑定。

#### Scenario: 同项目绑定本地与远端目录
- **WHEN** 用户为同一 Project 分别绑定本地 Host 的 `/home/u/app` 与远端 Host 的 `/srv/app`
- **THEN** Project 下出现两个 Workspace，各自显示所属 Host 与路径

#### Scenario: 拒绝相对路径
- **WHEN** 用户以相对路径 `app/` 创建 Workspace
- **THEN** 系统拒绝并返回错误码 `workspace_path_not_absolute`

#### Scenario: 拒绝重复绑定
- **WHEN** 用户在同一 Project 下再次绑定已绑定过的 Host 与路径
- **THEN** 系统拒绝并返回错误码 `workspace_already_bound`

### Requirement: 环境标签仅用于显示与提醒
每个 Workspace SHALL 带有环境标签 dev、staging 或 prod 之一，默认 dev。环境标签 MUST 只影响显示与提醒（prod 以醒目颜色标识），MUST NOT 拦截、改变或额外确认任何 Agent 动作。

#### Scenario: 生产环境醒目标识
- **WHEN** 用户打开环境标签为 prod 的 Workspace
- **THEN** 导航栏、Thread 标题与状态栏以醒目颜色标识该 Workspace 为生产环境

#### Scenario: 生产环境不拦截写操作
- **WHEN** Agent 在 prod Workspace 中按其原生权限模式执行写文件操作
- **THEN** 编排层不额外拦截或确认，行为与 dev Workspace 相同

### Requirement: 切换只改变视图与新任务目标
在 Client、Project、Workspace、Host 之间切换 SHALL 只改变当前视图与新建任务的目标。切换 MUST NOT 停止、迁移或暂停运行中的进程、会话、未提交变更或凭据。

#### Scenario: 切换不终止运行中的任务
- **GIVEN** Workspace A 中有一个正在流式输出的 Thread
- **WHEN** 用户切换到另一 Host 上的 Workspace B，稍后再切回 A
- **THEN** A 的 Thread 仍在运行或已正常结束，期间输出无丢失，且 A 的 Git 工作区状态未被改变

### Requirement: 客户端本地目录
客户端 SHALL 在本地保存 Client、Project、Host、Workspace 目录与连接配置，MUST NOT 复制远端 daemon 的会话库或事件库；Thread 与事件按需从所属 Host 获取。

#### Scenario: 离线时仍可浏览目录
- **WHEN** 某远端 Host 处于离线状态时用户打开客户端
- **THEN** 左栏仍显示该 Host 下的 Workspace 条目并标记离线，其 Thread 列表在重连后加载

### Requirement: 资源以 Host 限定的标识定位
系统 SHALL 以 `host_id + workspace_id + thread_id` 组合定位 Workspace 与 Thread 资源。不同 Host 上相同的 workspace_id 或 thread_id 值 MUST NOT 被视为同一资源。

#### Scenario: 不同 Host 同号 Thread 不串会话
- **WHEN** 两个 Host 恰好各有一个 thread_id 相同的 Thread
- **THEN** 客户端分别显示两者，向其中一个发送消息不会出现在另一个中

### Requirement: 工作区导航与会话搜索
桌面左栏 SHALL 按 Client / Project → Workspace（带 Host、连接方式与环境标签）→ Threads 层级展示，并 MUST 支持在当前 Client 范围内按标题搜索 Thread；搜索结果 MUST NOT 包含其他 Client 的 Thread。

#### Scenario: 搜索限定在当前客户
- **WHEN** 用户在 Client A 下搜索关键词，而 Client B 也有标题匹配的 Thread
- **THEN** 结果只包含 Client A 的 Thread
