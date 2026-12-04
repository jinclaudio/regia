# regia 调试命令

`regia` 通过 `$XDG_RUNTIME_DIR/regia/regiad.sock` 连接 daemon。可用 `--socket PATH` 指定 socket。`--connect-cmd` 接受一段 shell 程序文本，经 `sh -c` 执行；例如 `--connect-cmd 'ssh host regiad connect'`。也可重复给出 `--connect-argv`，如 `--connect-argv ssh --connect-argv host --connect-argv regiad --connect-argv connect`，按参数数组直接执行，不经过 shell。`--json` 输出逐行 JSON，协议错误码写入标准错误，失败时退出码非零。使用 `--` 结束选项解析，以发送以连字符开头的文本。

```sh
regia daemon status
regia thread new --provider claude-code --cwd "$PWD" --title demo
regia thread list
regia thread show THREAD_ID
regia thread send THREAD_ID 'Hello'
regia thread send THREAD_ID 'Hello' --no-follow
regia thread cancel THREAD_ID
regia permission respond THREAD_ID REQUEST_ID allow-session
regia events tail --after 0 --thread THREAD_ID
regia daemon stop
```

`send` 默认订阅后发送，打印本回合的增量文本并等待 `turn_end`。`--no-follow` 只输出发送结果。`events tail` 持续运行，收到 `lagged` 或断线后从最后交付的事件游标恢复。

库 `regia-client` 提供 `Client`、`Transport`、`Backoff` 和 `Subscription`。`Client::command` 可自动生成 `command_id`，或者接受调用方保留的 ID。若需要在断线后重试，先调用 `Client::command_id` 保存 ID，再传入 `command`，因为副作用命令不会自动重发。daemon 如果无法确定崩溃前的执行结果，将返回 `internal` 和 `command_outcome_unknown`。

一个 `Client` 和它的克隆共享一条连接，支持并发请求及一个活动订阅。连接断开时，所有在途请求返回 `disconnected`；订阅按已交付游标自动恢复。事件队列默认限制 4096 条及 32 MiB，可通过 `with_subscription_limits` 配置；溢出时丢弃未交付的队列并在消费者恢复读取后重新订阅。

实时测试默认忽略，可用 `REGIA_LIVE=1 cargo test -p regia-cli --test live -- --ignored` 启用。测试使用临时 HOME 和配置目录；优先使用对应 API 密钥环境变量，否则只复制现有登录凭据到临时目录。Claude 使用 Haiku，Codex 使用 `gpt-5.6-luna`，该模型需对当前账户可用。
