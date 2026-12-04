# regiad

`regiad serve` 启动本机守护进程，客户端通过 `$XDG_RUNTIME_DIR/regia/regiad.sock` 使用逐行 JSON-RPC 2.0 通信。运行目录权限为 0700，socket 权限为 0600。同一运行目录只能有一个实例。

`regiad connect` 将标准输入输出桥接到 socket；若 daemon 尚未运行，会按需启动。连接后首先发送 `hello`，消息格式见 [协议文档](protocol.md)。客户端可用 `events.subscribe` 的 `after_host_seq` 在断线后补发事件。

数据默认保存在 `$XDG_STATE_HOME/regia/regia.sqlite3`，未设置时使用 `$HOME/.local/state/regia/regia.sqlite3`。关闭客户端不会停止 daemon。发送 `daemon.shutdown` 或 SIGTERM 可请求停止。

`contrib/systemd/regiad.service` 是可选的 user unit 模板。安装前请按实际安装位置调整 `ExecStart`；本项目不会自动安装或启用该服务。模板以隔离 HOME 和占位可执行文件通过 `systemd-analyze --user verify`；实际 CLI 连接验证留待第 7 组。

## 当前验证对照

| 规格场景 | 测试或状态 |
| --- | --- |
| 重复启动、经管道连接 | `duplicate_instance_and_pipe_hello_shutdown` |
| 残留 socket、权限检查 | `duplicate_start_stale_socket_and_permissions` |
| 未握手即调用、版本不兼容 | `handshake_required_and_incompatible_closes_connection` |
| 并发请求、资源不存在 | `concurrent_requests_preserve_ids_and_missing_resource` |
| 断线重连 | `reconnect_replays_then_receives_live_events` |
| 客户端停止读取、慢客户端写入超时 | `slow_subscriber_lags_without_blocking_fast_subscriber`、`blocked_socket_times_out_and_client_can_reconnect` |
| 网络重试、执行中崩溃后重试 | `command_id_replays_success_without_duplicate_side_effects`、`pending_command_after_side_effect_is_not_replayed_after_restart`、`uncertain_command_retry_returns_structured_error_without_execution` |
| 回合进行中发送 | `turn_in_progress_and_permission_already_decided` |
| 两个客户端同时回应 | `concurrent_permission_responses_accept_only_one`（core 层并发） |
| 停止时有运行中回合、重启后查看 | `sigterm_interrupts_running_turn_before_exit`、`daemon_sigterm_reaps_provider_process_group`、`shutdown_interrupts_running_turn_and_startup_recovers` |
| 多会话并发写入 | `concurrent_writers_assign_unique_continuous_sequences` |
| 写入后崩溃 | `event_committed_before_broadcast_is_readable_after_crash` |
| 诊断查看 | `native_events_are_stored_in_receive_order` |
| 强制结束 daemon | `sigkill_running_turn_recovers_interrupted_after_restart`（fake Provider，真实进程 SIGKILL） |
| 分页读取 | `paging_ten_thousand_events_returns_only_the_requested_window` |
| 环境变量 | `api_keys_never_reach_the_database` |
| Provider 未安装 | `unavailable_provider_and_missing_workspace_return_structured_errors`（模拟未知 Provider） |
| 三个会话同时运行 | `three_fake_sessions_run_without_cross_talk`（三个 fake，会话间隔离；真实 Provider 尚未验收） |
| 关闭桌面窗口 | `disconnected_client_can_replay_events_produced_while_away`（模拟客户端断开） |
