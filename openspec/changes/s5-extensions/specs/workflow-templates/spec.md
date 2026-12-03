# Spec Delta

## Purpose

让用户把常用的多 Agent 协作流程保存为可复用模板（DAG、并行分支、人工审核节点），并一键实例化为受防失控上限约束的任务树。

## ADDED Requirements

### Requirement: 工作流模板定义
系统 SHALL 支持保存工作流模板，模板由节点与依赖边组成；每个节点为一个角色任务（角色、目标模板、工作模式、可选 Agent 覆盖）或人工审核节点。模板 MUST 带版本号，修改模板 MUST NOT 影响已实例化的运行。

#### Scenario: 保存模板
- **WHEN** 用户保存一个"Finder → Implementer → Reviewer"模板
- **THEN** 模板以新版本保存，可在实例化列表中选择

#### Scenario: 修改不影响运行中实例
- **WHEN** 模板实例运行中用户修改该模板
- **THEN** 运行中实例仍按实例化时的版本执行

### Requirement: DAG 校验
保存与实例化模板时系统 SHALL 校验依赖图无环、所有依赖指向存在的节点、实例化后的任务深度不超过深度上限；校验失败 MUST 以结构化错误码与出错节点返回，且不创建任何任务。

#### Scenario: 存在环
- **WHEN** 用户保存的模板中 A 依赖 B、B 依赖 A
- **THEN** 保存被拒绝，错误中指出构成环的节点

### Requirement: 实例化为任务树
实例化模板时系统 SHALL 在指定 Workspace 下创建一个根任务及与节点一一对应的子任务，依赖关系映射为任务依赖；无依赖关系的节点 MUST 并行调度，但同一根任务的并发 MUST 受并发上限约束。

#### Scenario: 并行分支
- **WHEN** 模板中两个 Finder 节点都只依赖起始节点，且并发上限为 3
- **THEN** 两个 Finder 任务同时运行

#### Scenario: 并发上限
- **WHEN** 模板有 5 个可同时运行的节点而并发上限为 3
- **THEN** 同时最多 3 个处于 running，其余保持 queued

### Requirement: 人工审核节点
人工审核节点 SHALL 在其上游全部完成后进入等待用户决定的状态，展示上游结果与变更引用；用户批准后下游继续，驳回时下游按依赖失败处理。人工审核节点是流程控制，MUST NOT 被当作对 Agent 动作的权限拦截。

#### Scenario: 用户驳回
- **WHEN** 用户在人工审核节点选择驳回
- **THEN** 该节点以驳回原因结束，下游任务被阻断并显示原因

### Requirement: 模板不跨 Client 引用
实例化后的任务 SHALL 只引用目标 Workspace 所属 Client 的 Thread 与产物；模板本身 MUST NOT 内嵌任何 Client 的历史消息或产物，只能包含指令与结构。

#### Scenario: 模板包含引用
- **WHEN** 用户尝试把某客户 Thread 的消息引用保存进模板
- **THEN** 系统拒绝保存该引用并返回结构化错误码
