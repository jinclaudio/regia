# 桌面客户端手动验证清单

`regia-desktop` 的自动化测试只覆盖 headless 渲染（`crates/regia-desktop/tests/ui.rs`）
与视图模型/后端（`cargo test -p regia-desktop`）。窗口合成、真实键盘输入、
IME 与滚动流畅度必须手动确认，本文件是这些项目的固定步骤。

后端当前只有脚本化 `MockBackend`；接入真实 daemon 后第 2 步改为连接 daemon，
其余步骤不变。

## 0. 构建与启动

```sh
cargo build -p regia-desktop
cargo run -p regia-desktop -- --script standard --speed normal
```

可选参数：

| 参数 | 取值 | 用途 |
|---|---|---|
| `--script` | `standard` / `long` / `text` | 标准脚本（Markdown+工具+权限）/ 2,000 行长输出 / 纯文本 |
| `--speed` | `fast` / `normal` / `slow` | 分块间隔 1ms / 脚本默认 / 120ms（便于肉眼观察流式） |
| `--threads` | 数字 | 预置会话数量 |
| `--locale` | `en` / `zh-CN` / `pseudo` | 启动语言；省略时跟随系统 locale |

预期：窗口出现标题栏、左侧会话列表、聊天区空态、输入区与底部状态栏；
无 panic，`~/.local/state` 之外不写文件。

## 1. 首屏与连接状态

1. 启动后底部状态栏左侧应显示“连接中”，随后变为“已连接”（绿色），并显示
   Provider 与工作目录。
2. 打开设置（标题栏右侧齿轮或 `Ctrl/Cmd+,`），点“模拟 daemon 重启”：
   状态栏应依次出现“离线 / 重连中”，随后回到“已连接”，会话与消息不丢失。
3. 断开重连期间输入区应禁用发送。

## 2. 会话与流式渲染

1. 点左侧 `+` 新建会话；新会话出现在列表顶部并被选中。
2. 在输入区输入文本并按 `Enter`：消息立即上屏，助手回复逐字流式追加。
3. `Shift+Enter` 换行、`Enter` 发送。
4. `--script standard` 时确认：Markdown 标题/列表/行内代码渲染正确，代码块
   用等宽字体且保留原始缩进，工具调用卡片可展开显示输入与输出，推理行默认折叠。
5. `--script long --speed fast` 时确认 2,000 行流式追加过程中：
   - 滚动保持流畅，可随时上下滚动不被强制拉回；
   - 同一回合的文本始终在一行内追加（不会每块新增一行）；
   - 会话变长后 CPU 占用平稳。

## 3. 事件到可见延迟（任务 8.2 的量化门槛）

headless 用例 `long_stream_records_headless_prepaint_samples` 只检查采样，不能作为实际呈现延迟验收。
真实窗口使用 GPUI profiler 的帧提交记录：

```sh
RUST_LOG=regia_desktop=debug cargo run -p regia-desktop -- --script long --speed fast
```

查看 `local-receive-to-present latency` 日志中的 `p95_ms` 和 `samples`，确认 `p95_ms ≤ 100`。该时间止于平台提交完成，不代表显示器扫描输出；日志缺失、帧记录丢失或样本不足时不能判定通过。

## 4. 权限卡片与多端同步（任务 8.3）

1. `--script standard --speed slow` 跑到权限请求：聊天区出现权限卡片，显示工具名与输入。
2. 点 `Allow`：卡片变为等待态，按钮禁用；后端接受后显示已允许结果，回合继续。
3. 再跑一次并点 `Deny`：mock 回合以失败结束，界面不再处于运行状态。
4. `Allow for session`：同一会话内后续同类请求不再弹出。
5. 多客户端同步（需要 daemon 与 CLI）：桌面端等待权限时，用
   `regia permission respond …` 在 CLI 回应，桌面卡片应在下一次重绘内变为
   “已在别处处理”。

## 5. 停止与快捷键

1. 回合运行中按 `Esc` 或 `Ctrl+.`：回合停止，状态栏回到空闲。
2. 空闲时按 `Esc`：不应发出取消（设置面板打开时先关闭面板）。
3. `Ctrl+L` 聚焦输入区；`Ctrl+N` 新建会话；`Ctrl+,` 打开设置。

## 6. 语言切换（任务 8.4）

1. 设置面板 -> 语言，选择 `简体中文`：窗口标题、会话列表标题、输入区占位、
   按钮、状态栏、错误提示全部立即变为中文，**无需重启**。
2. 切回 `English`：全部恢复英文。
3. 用 `--locale zh-CN` 启动，确认首帧就是中文。
4. 切到 `Pseudo`：所有文案被 `⟦…⟧` 包裹且长度加倍，检查没有截断、重叠或溢出。
5. 错误码本地化：制造一次失败动作（例如无会话时发送），确认提示是本地化文案
   而不是错误码原文。

## 7. 中文输入（fcitx5）

1. 在 KDE Wayland + fcitx5 下聚焦输入区，用 `Ctrl+Space` 切换中文输入法。
2. 输入拼音：预编辑串显示在光标处，候选框出现在光标下方且不遮挡文字。
3. 上屏中文后按 `Enter` 发送，聊天区显示中文内容。
4. 在 X11/XWayland（`WAYLAND_DISPLAY= …`）下重复一次。

> 已知环境限制（2026-12-04）：在纯 X11/XWayland 后端下，GPUI 0.3.15 快照的窗口
> 只渲染首帧，后续唤醒不推进事件循环（状态停在“连接中”，键入无响应）。Wayland
> 下正常。若手动验证必须走 X11，请以 Wayland 结果为准，并把该问题记为上游限制。

## 8. 无障碍与键盘可达

1. 仅用键盘：`Tab` 可在会话列表、输入区、发送按钮、设置按钮之间移动，焦点环可见。
2. 图标按钮（新建会话、设置、发送）都有可访问名称（可用 `accerciser` 或
   Orca 的扁平审查确认），不只依赖 tooltip。

## 9. 窗口与退出

1. 关闭窗口后进程退出；daemon 接入后应保持 daemon 运行（见任务 9.1）。
2. 重启应用后会话列表与历史恢复（daemon 接入后）。
