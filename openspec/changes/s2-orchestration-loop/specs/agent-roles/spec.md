# Spec Delta

## Purpose

定义编排层的角色：角色与具体 Agent 解耦，由指令、默认 Agent、默认权限模式与超时组成，用于委派子任务时决定由谁、以什么指令和默认配置执行。

## ADDED Requirements

### Requirement: 角色组成
每个 Role SHALL 由名称、指令、默认 Provider、默认权限模式与超时组成。委派任务时未显式指定的 Provider、权限模式与超时 MUST 取自角色默认值；显式指定的值 MUST 优先于角色默认值。

#### Scenario: 使用角色默认值
- **WHEN** 以角色 Finder 委派任务且未指定 Provider
- **THEN** 子任务使用 Finder 的默认 Provider、默认权限模式与超时启动

#### Scenario: 显式指定覆盖默认
- **WHEN** 以角色 Reviewer 委派任务并显式指定 Provider 为 Codex
- **THEN** 子任务使用 Codex 启动，权限模式与超时仍取 Reviewer 默认值

### Requirement: 内置角色模板
系统 SHALL 提供 Coordinator、Oracle、Librarian、Finder、Implementer、Reviewer 六个内置角色模板，每个模板 MUST 同时提供简体中文与 English 两版指令。用户 MUST 能复制、修改内置模板或新建自定义角色；修改不影响已在运行的任务。

#### Scenario: 列出内置角色
- **WHEN** 新安装后查询角色列表
- **THEN** 返回六个内置角色，每个都有中英两版指令

#### Scenario: 修改角色不影响运行中任务
- **WHEN** 某 Implementer 任务运行中，用户修改 Implementer 的指令
- **THEN** 运行中任务继续使用启动时的指令，新委派的任务使用修改后的指令

### Requirement: 角色指令语言独立于界面语言
角色指令语言 SHALL 可独立于界面语言设置（全局默认，角色可覆盖）。委派时 MUST 使用当前指令语言版本的角色指令，Handoff 摘要语言 MUST 跟随该角色的指令语言。

#### Scenario: 界面中文、指令英文
- **WHEN** 界面语言为简体中文、指令语言设为 English 时委派 Oracle 任务
- **THEN** 发送给 Agent 的角色指令为英文版，界面中的任务状态仍以中文显示

### Requirement: 角色不提供权限保证
角色 SHALL 只决定指令与默认配置。系统 MUST NOT 依据角色拦截、改写或额外确认 Agent 的任何动作；"只读"类角色仅是指令与默认权限模式的约定，UI MUST 以说明文字表明这一点。

#### Scenario: 只读角色写文件不被拦截
- **WHEN** 以 Finder 角色运行的 Agent 在其原生权限模式允许的情况下写入文件
- **THEN** 编排层不拦截、不报错，写入按 Agent 原生权限模式执行

### Requirement: 默认 Provider 不可用时明确失败
委派时若角色解析出的 Provider 在目标 Host 上不存在、未登录或缺少所需能力，系统 SHALL 拒绝委派并返回稳定错误码（如 `provider_unavailable`），MUST NOT 自动替换为其他 Provider。

#### Scenario: 默认 Agent 未安装
- **WHEN** Oracle 默认 Provider 为 Codex，而目标 Host 未安装 Codex
- **THEN** 委派被拒绝并返回 `provider_unavailable`，参数中包含 Provider 与 Host 标识

### Requirement: 角色设置
Settings SHALL 提供角色映射界面，用于编辑每个角色的默认 Provider、默认权限模式、超时与指令，以及每个 Agent 的默认权限模式；超时 MUST 为正值且不超过全局超时上限的配置范围。

#### Scenario: 超时非法
- **WHEN** 用户把某角色超时设为 0
- **THEN** 保存被拒绝并显示 `role_timeout_invalid`

### Requirement: 审查默认交叉模型
Reviewer（及用户标记为审查用途的自定义角色）SHALL 支持"备选 Provider / 模型"列表。审查委派未显式指定 Provider 时，若角色默认 Provider 与模型与被审查任务的实现者相同，系统 MUST 依次选用备选列表中第一个可用且不同的组合；没有可用的不同组合时，MUST 仍按默认值委派，并在任务结果与 Task Inspector 中标记 `same_model_review`。显式指定 MUST 优先于此规则。

#### Scenario: 自动换用不同模型审查
- **WHEN** 实现任务由 DeepSeek 完成，Reviewer 默认也是 DeepSeek，备选列表首项为 GPT
- **THEN** 审查任务使用 GPT 启动，任务详情显示该选择原因

#### Scenario: 无可用备选
- **WHEN** 备选列表中的 Provider 在目标 Host 上均不可用
- **THEN** 审查以默认 Provider 运行，结果标记 `same_model_review`
