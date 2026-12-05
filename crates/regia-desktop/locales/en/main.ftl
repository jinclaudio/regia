## Regia desktop UI copy (English source locale)

app-title = Regia
window-title = Regia
threads-header = Threads
threads-new = New thread
threads-empty = No threads yet
threads-untitled = New session
threads-status-idle = Idle
threads-status-running = Running
threads-status-waiting-permission = Waiting for permission
threads-status-interrupted = Interrupted
threads-status-failed = Failed

thread-provider = Provider
thread-cwd = Working directory

composer-placeholder = Send a message. Enter to send, Shift+Enter for a new line.
composer-send = Send
composer-stop = Stop
composer-busy-hint = A turn is running. Enter queues nothing until it ends.
composer-shortcut-stop = Ctrl+. or Esc
composer-empty-disabled = Select or create a thread first.

chat-empty = No messages yet.
chat-reasoning = Reasoning
chat-tool-running = Running
chat-tool-completed = Completed
chat-tool-failed = Failed
chat-tool-input = Input
chat-tool-output = Output
chat-turn-completed = Turn completed
chat-turn-cancelled = Turn cancelled
chat-turn-failed = Turn failed
chat-turn-interrupted = Turn interrupted
chat-usage = Output { $output } tokens  { $cost }
chat-turn-with-reason = { $summary } ({ $reason })
chat-error-detail = { $summary }: { $detail }
chat-native-event = Provider event: { $type }
chat-unknown-event = Unsupported event: { $type }
chat-error = Error { $code }

permission-title = Permission requested
permission-tool = Tool: { $tool }
permission-input = Request
permission-allow = Allow
permission-allow-session = Allow for session
permission-deny = Deny
permission-pending = Sending decision…
permission-approved = Approved
permission-approved-session = Approved for this session
permission-denied = Denied
permission-resolved-elsewhere = Resolved by another client

status-connecting = Connecting…
status-connected = Connected
status-offline = Offline
status-reconnecting = Reconnecting…
status-provider = Provider: { $provider }
status-cwd = Directory: { $cwd }
status-turn-running = Turn running
status-turn-idle = Idle
status-cursor = Event cursor: { $seq }
status-latency = Render latency p95 { $p95 } ms
status-daemon-mock = Mock backend
status-daemon-unavailable = Backend unavailable

settings-title = Settings
settings-language = Language
settings-shortcuts = Keyboard
settings-shortcut-stop = Stop running turn
settings-shortcut-newline = New line in composer
settings-shortcut-send = Send message
settings-mock = Simulate daemon restart
settings-close = Close

error-unknown = Unexpected error ({ $code })
error-protocol_incompatible = Protocol version mismatch with the daemon
error-handshake_required = Connect handshake required
error-invalid_request = Invalid protocol message
error-method_not_found = Unknown method: { $method }
error-invalid_params = Invalid parameter: { $field }
error-not_found = Thread not found: { $id }
error-workspace_not_found = Working directory not found: { $path }
error-provider_unavailable = Provider unavailable: { $provider }
abandon-create = Abandon creation
error-create-interrupted = Creation was interrupted before saving. You can create the thread again.
error-cancel-daemon-upgrade = Restart or upgrade the daemon to stop this turn.
error-unsupported-generic = This operation is not supported.
error-unsupported = { $provider } does not support { $capability }
error-turn_in_progress = A turn is already running in this thread
error-turn_mismatch = The active turn has changed
error-turn_not_running = The turn is no longer running
error-session_busy = The session is already in use
permission-expired = Expired
chat-jump-latest = Jump to latest
chat-copy-message = Copy message
language-en = English
language-zh-cn = Simplified Chinese
language-pseudo = Pseudo
error-outcome-unknown = The result is unknown. Refresh the session or retry with the same ID.
error-disconnected = Connection lost. Retry with the same ID after reconnecting.
composer-retry = Retry with same ID
composer-abandon-wait = Stop waiting
verify-session = Refresh session
error-no_active_turn = No running turn to cancel
error-already_decided = This permission request was already resolved
error-command_id_conflict = Command id was used by another method
error-lagged = The desktop fell behind the event stream
error-shutting_down = The daemon is shutting down
error-internal = Internal daemon error

test-en-only = English only

# 输入区上方的错误提示
error-banner-title = Action failed
error-banner-dismiss = Dismiss

chat-event-truncated = Event content was truncated.
chat-event-truncated-bytes = Event content was truncated (original size: { $bytes } bytes).
chat-event-unavailable = Event content is unavailable because it was too large.
chat-event-unavailable-bytes = Event content is unavailable because it was too large (original size: { $bytes } bytes).
workspace-add = Add workspace
workspace-new-thread = New thread in workspace
workspace-toggle = Toggle workspace
workspace-unassigned = Other threads

status-workspace = Workspace: { $workspace }
agent-provider = New thread agent
agent-model = Model
agent-effort = Thinking
agent-default = default
agent-effort-value = Effort: { $effort }
agent-default-model = Default model

status-model = Model: { $model }
status-effort = Thinking: { $effort }
agent-custom-model = Custom model…
agent-custom-model-placeholder = Model name
agent-apply = Apply
agent-cancel = Cancel
workspace-path-placeholder = Absolute path to a directory
