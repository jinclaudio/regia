# Spec Delta

## Purpose

让桌面界面支持多语言（首版 zh-CN 与 en），把协议错误码本地化为用户可读文案，并保证 CJK 输入与显示可用。

## ADDED Requirements

### Requirement: 文案外置与切换
桌面 UI 的所有用户可见文案 SHALL 来自翻译资源；用户 SHALL 能在 zh-CN 与 en 间运行时切换，无需重启。首次启动 MUST 按系统 locale 选择语言，无匹配时使用 en。

#### Scenario: 运行时切换
- **WHEN** 用户在设置中把语言从 en 切换到 zh-CN
- **THEN** 当前窗口所有文案立即变为中文，进行中的回合不受影响

### Requirement: 回退
某个 key 缺少当前语言的翻译时 SHALL 回退到 en；开发构建中 MUST 记录缺失 key 的警告。

#### Scenario: 缺失翻译
- **WHEN** zh-CN 资源缺少某个 key
- **THEN** 界面显示该 key 的英文文案，日志中出现缺失警告

### Requirement: 错误码本地化
客户端 SHALL 把 daemon 返回的错误码与结构化参数渲染为当前语言的文案；未知错误码 MUST 显示通用文案并附带错误码。

#### Scenario: 未知错误码
- **WHEN** daemon 返回客户端不认识的错误码
- **THEN** 显示通用错误文案，并显示原始错误码

### Requirement: Agent 内容不翻译
Agent 输出、代码、日志与原始诊断信息 MUST 原样显示，不经过翻译。

#### Scenario: 英文回答
- **WHEN** 界面语言为 zh-CN，Agent 用英文回答
- **THEN** 回答原样显示

### Requirement: CJK 输入与显示
Composer SHALL 在 Linux（X11 与 Wayland）下支持 fcitx5 与 ibus 的中文输入，包括预编辑文本显示与候选框跟随光标；中文字体缺失时 SHALL 回退到系统 CJK 字体。S0 仅验收 Wayland，X11 支持延后至 S5 platform-support。

#### Scenario: 拼音输入
- **WHEN** 用户在 Composer 中用 fcitx5 输入拼音并选择候选词
- **THEN** 预编辑文本在光标处显示，确认后中文正确插入，候选框位于光标附近
