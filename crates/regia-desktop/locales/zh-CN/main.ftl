## Regia 桌面界面文案（简体中文）

app-title = Regia
window-title = Regia
threads-header = 会话
threads-new = 新建会话
threads-empty = 还没有会话
threads-untitled = 新会话
threads-status-idle = 空闲
threads-status-running = 运行中
threads-status-waiting-permission = 等待授权
threads-status-interrupted = 已中断
threads-status-failed = 失败

thread-provider = Provider
thread-cwd = 工作目录

composer-placeholder = 输入消息。Enter 发送，Shift+Enter 换行。
composer-send = 发送
composer-stop = 停止
composer-busy-hint = 回合进行中，结束后才能开始新的输入。
composer-shortcut-stop = Ctrl+. 或 Esc
composer-empty-disabled = 请先选择或新建会话。

chat-empty = 还没有消息。
chat-reasoning = 推理
chat-tool-running = 运行中
chat-tool-completed = 已完成
chat-tool-failed = 失败
chat-tool-input = 输入
chat-tool-output = 输出
chat-turn-completed = 回合完成
chat-turn-cancelled = 回合已取消
chat-turn-failed = 回合失败
chat-turn-interrupted = 回合被中断
chat-usage = 输出 { $output } tokens  { $cost }
chat-turn-with-reason = { $summary }（{ $reason }）
chat-error-detail = { $summary }：{ $detail }
chat-native-event = Provider 事件：{ $type }
chat-unknown-event = 未知事件：{ $type }
chat-error = 错误 { $code }

permission-title = 请求授权
permission-tool = 工具：{ $tool }
permission-input = 请求内容
permission-allow = 允许
permission-allow-session = 本会话允许
permission-deny = 拒绝
permission-pending = 正在提交… 
permission-approved = 已允许
permission-approved-session = 本会话已允许
permission-denied = 已拒绝
permission-resolved-elsewhere = 已被其他客户端处理

status-connecting = 正在连接…
status-connected = 已连接
status-offline = 离线
status-reconnecting = 正在重连…
status-provider = Provider：{ $provider }
status-cwd = 目录：{ $cwd }
status-turn-running = 回合运行中
status-turn-idle = 空闲
status-cursor = 事件游标：{ $seq }
status-latency = 渲染延迟 p95 { $p95 } ms
status-daemon-mock = Mock 后端
status-daemon-unavailable = 后端不可用

settings-title = 设置
settings-language = 语言
settings-shortcuts = 键盘
settings-shortcut-stop = 停止当前回合
settings-shortcut-newline = 在输入框换行
settings-shortcut-send = 发送消息
settings-mock = 模拟 daemon 重启
settings-close = 关闭

error-unknown = 未知错误（{ $code }）
error-protocol_incompatible = 与 daemon 的协议版本不兼容
error-handshake_required = 需要先完成连接握手
error-invalid_request = 协议消息无效
error-method_not_found = 未知方法：{ $method }
error-invalid_params = 参数无效：{ $field }
error-not_found = 会话不存在：{ $id }
error-workspace_not_found = 工作目录不存在：{ $path }
error-provider_unavailable = Provider 不可用：{ $provider }
abandon-create = 放弃创建
error-create-interrupted = 创建在保存前中断，可以重新创建会话。
error-cancel-daemon-upgrade = 请重启或升级 daemon，才能停止当前回合。
error-unsupported-generic = 当前操作不受支持。
error-unsupported = { $provider } 不支持该能力：{ $capability }
error-turn_in_progress = 该会话已有运行中的回合
error-turn_mismatch = 当前回合已变更
error-turn_not_running = 该回合已停止运行
error-session_busy = 该会话正在被使用
permission-expired = 已失效
chat-jump-latest = 跳到最新
chat-copy-message = 复制消息
language-en = 英语
language-zh-cn = 简体中文
language-pseudo = 伪本地化
error-outcome-unknown = 结果未知。请刷新会话核对，或使用相同 ID 重试。
error-disconnected = 连接已断开。重新连接后可使用相同 ID 重试。
composer-retry = 使用相同 ID 重试
composer-abandon-wait = 停止等待
verify-session = 刷新会话核对
error-no_active_turn = 没有可取消的回合
error-already_decided = 该权限请求已决议
error-command_id_conflict = 命令 id 已被其他方法使用
error-lagged = 桌面端落后于事件流
error-shutting_down = daemon 正在停止
error-internal = daemon 内部错误

# 输入区上方的错误提示
error-banner-title = 操作失败
error-banner-dismiss = 关闭提示

chat-event-truncated = 事件内容已截断。
chat-event-truncated-bytes = 事件内容已截断（原始大小：{ $bytes } 字节）。
chat-event-unavailable = 事件过大，内容无法显示。
chat-event-unavailable-bytes = 事件过大，内容无法显示（原始大小：{ $bytes } 字节）。
workspace-add = 添加工作区
workspace-new-thread = 在工作区中新建会话
workspace-toggle = 展开或折叠工作区
workspace-unassigned = 其他会话

status-workspace = 工作区：{ $workspace }
agent-provider = 新会话 Agent
agent-model = 模型
agent-effort = 思考等级
agent-default = 默认
agent-effort-value = 思考：{ $effort }
agent-default-model = 默认模型

status-model = 模型：{ $model }
status-effort = 思考等级：{ $effort }
agent-custom-model = 自定义模型…
agent-custom-model-placeholder = 模型名称
agent-apply = 应用
agent-cancel = 取消
workspace-path-placeholder = 目录的绝对路径
