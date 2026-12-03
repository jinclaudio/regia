# Spec Delta

## Purpose

定义桌面客户端中的 Task Inspector 与父会话中的子任务进度展示，使用户能观察任务树、角色、依赖、时间线与失败原因，并执行取消、重跑、跳过依赖与一键停止。

## ADDED Requirements

### Requirement: 任务树
Task Inspector SHALL 以树形展示当前 Client 下的根任务及其后代，每个节点显示角色、Provider、Workspace、Host、状态、当前 attempt 编号与耗时；状态变化 MUST 在收到事件后实时更新。

#### Scenario: 子任务实时出现
- **WHEN** Coordinator 委派了两个 Finder 子任务
- **THEN** 任务树在 Coordinator 节点下出现两个子节点，状态从 queued 变为 running

### Requirement: 客户隔离显示
Task Inspector SHALL 只显示当前选择 Client 的任务；切换 Client 后 MUST NOT 残留其他 Client 的任务节点或结果内容。

#### Scenario: 切换客户
- **WHEN** 用户从 Client A 切换到 Client B
- **THEN** 任务树只显示 Client B 的任务

### Requirement: 任务详情
选中任务时 SHALL 显示：目标、角色与指令语言、依赖及其状态、attempt 列表、时间线（状态变化、委派、消息、权限请求、依赖跳过）、失败或中断的本地化原因与参数、结构化结果与产物，以及打开对应 Thread 的入口。

#### Scenario: 查看失败原因
- **WHEN** 用户选中一个因超时失败的任务
- **THEN** 详情显示本地化的超时说明、超时时长与失败时刻

### Requirement: 任务操作
Task Inspector SHALL 提供取消、重跑（新 attempt）、重试依赖、跳过依赖与手动委派子任务操作；不适用于当前状态的操作 MUST 禁用并说明原因。

#### Scenario: 运行中任务不可重跑
- **WHEN** 用户选中一个 running 任务
- **THEN** 重跑按钮禁用并提示需先取消或等待结束

### Requirement: 一键停止入口
客户端 SHALL 在 Task Inspector 与主界面固定位置提供一键停止入口，执行前 MUST 显示将被取消的任务数量并要求确认。

#### Scenario: 确认后停止
- **WHEN** 有 4 个运行中任务时用户点击一键停止并确认
- **THEN** 4 个任务进入 cancelled，任务树更新

### Requirement: 父会话内的子任务进度
父任务的 Thread SHALL 内联显示其子任务卡片（角色、状态、耗时），子任务成功后卡片 MUST 展示结构化结果摘要并可展开文件引用与证据；点击卡片 MUST 定位到 Task Inspector 中对应节点。

#### Scenario: 子任务完成后显示结果
- **WHEN** Coordinator 的 Finder 子任务成功结束
- **THEN** Coordinator Thread 中的子任务卡片显示 succeeded 与结果摘要

### Requirement: 上限状态可见
Task Inspector SHALL 显示当前根任务的深度、并发占用与上限值；排队中的任务 MUST 显示排队原因。

#### Scenario: 并发占满
- **WHEN** 根任务下 3 个任务运行且 1 个排队
- **THEN** 界面显示并发 3/3，排队任务显示"等待并发空位"

### Requirement: 本地化与可访问性
Task Inspector 的全部界面文本、状态名与原因 SHALL 通过本地化资源显示（简体中文与 English），主要操作 MUST 可通过键盘完成；Agent 原始输出与结果内容 MUST NOT 被翻译。

#### Scenario: 英文界面
- **WHEN** 界面语言切换为 English
- **THEN** 状态名与原因以英文显示，任务结果原文不变
