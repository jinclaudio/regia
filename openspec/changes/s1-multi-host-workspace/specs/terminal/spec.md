# Spec Delta

## Purpose

定义 GPUI 内嵌终端如何 attach 本地与远端 hc 持久终端，使用户能以统一方式观察、接管与重新连接终端会话。

## ADDED Requirements

### Requirement: 内嵌终端 attach hc 终端
桌面客户端 SHALL 提供内嵌终端视图，能 attach 本地或任一已接入 Host 上的 hc 终端，本地与远端使用同一交互方式。系统 MUST NOT 另行实现独立的 PTY 托管层。

#### Scenario: attach 远端终端
- **WHEN** 用户在 Hosts 或 Thread 中选择远端 Host 上的某个 hc 终端并打开
- **THEN** 内嵌终端显示该终端当前屏幕与可滚动历史，并实时更新

### Requirement: 新建终端
用户 SHALL 能在任一 Workspace 中新建 hc 终端，其工作目录 MUST 为该 Workspace 的根路径，所在 Host MUST 为该 Workspace 的 Host。

#### Scenario: 在远端 Workspace 新建终端
- **WHEN** 用户在远端 Workspace `/srv/app` 中新建终端
- **THEN** 远端 Host 上出现一个工作目录为 `/srv/app` 的新 hc 终端，并自动 attach

### Requirement: 观察与接管
内嵌终端 SHALL 支持观察模式（只显示、不发送输入）与接管模式（键盘输入发送到终端）。默认打开 Agent 运行的终端时 MUST 处于观察模式，切换到接管模式需要用户显式操作。

#### Scenario: 默认观察 Agent 终端
- **WHEN** 用户打开一个正在运行 TUI Agent 的终端
- **THEN** 终端处于观察模式，用户按键不会发送给 Agent，直到用户切换为接管

### Requirement: 断开后重新 attach
SSH 断开或客户端关闭 SHALL NOT 结束远端 hc 终端中的程序。连接恢复后，用户 MUST 能重新 attach 同一终端并看到断开期间产生的输出。终端被 hc 恢复（restart）后，客户端 MUST 自动重新 attach。

#### Scenario: 断开 SSH 后重新 attach
- **WHEN** 远端终端运行中 SSH 断开，3 分钟后恢复
- **THEN** 程序仍在运行，重新 attach 后可看到断开期间的输出

### Requirement: 流控与 UI 响应
终端流 SHALL 使用流控，使高输出量的终端 MUST NOT 阻塞 UI 线程或其他 Host 的事件处理；客户端渲染跟不上时允许丢弃中间帧，但最终屏幕内容 MUST 与终端实际状态一致。

#### Scenario: 高输出量不阻塞 UI
- **WHEN** 某远端终端持续输出大量日志，同时另一 Thread 在流式输出
- **THEN** UI 保持可交互，另一 Thread 的输出照常实时显示

### Requirement: 终端尺寸与 CJK 显示
内嵌终端 SHALL 将视图尺寸同步给 hc 终端，并正确显示 CJK 宽字符与中英混排；输入法组合输入 MUST 在接管模式下提交为最终文本后发送。

#### Scenario: 中文输入发送到终端
- **WHEN** 用户在接管模式下用 fcitx5 输入中文并确认候选
- **THEN** 终端只收到确认后的中文文本，不收到预编辑中间态
