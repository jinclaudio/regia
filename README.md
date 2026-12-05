# Regia

个人 IT 咨询用的 local-first 多 Coding Agent 工作台（GPUI + Rust）。

- 产品需求：[PRODUCT.md](PRODUCT.md)（PRD v0.6）
- 规格与路线：[openspec/](openspec/)。每个路线节点一个 change：

| 节点 | Change |
|---|---|
| S0 本地基础 | `openspec/changes/s0-local-foundation` |
| S1 多 Host 工作台 | `openspec/changes/s1-multi-host-workspace` |
| S2 编排闭环 | `openspec/changes/s2-orchestration-loop` |
| S3 工程化 | `openspec/changes/s3-engineering-review` |
| S4 账号管理 | `openspec/changes/s4-account-manager` |
| S5 扩展 | `openspec/changes/s5-extensions` |

## 开发

```sh
cargo build            # 默认不含桌面客户端
cargo test
cargo clippy --all-targets -- -D warnings
openspec list          # 查看各节点进度
```

桌面客户端 `regia-desktop` 需要 GPUI 的系统库（Debian/Ubuntu）：

```sh
# 依据 gpui-kit 的 script/install-linux.sh（Ubuntu 24.04）
sudo apt install -y gcc g++ clang libfontconfig-dev libwayland-dev \
  libwebkit2gtk-4.1-dev libxkbcommon-x11-dev libx11-xcb-dev \
  libssl-dev libzstd-dev libasound2-dev vulkan-validationlayers libvulkan1
cargo build -p regia-desktop
```

启动与手动验证步骤见 [docs/desktop-manual-checks.md](docs/desktop-manual-checks.md)。

## 结构

| crate | 作用 |
|---|---|
| `regia-protocol` | daemon 协议类型（JSON-RPC 2.0，按行分隔），无 IO |
| `regia-storage` | SQLite 事件存储 |
| `regia-providers` | Provider 契约与 Claude Code / Codex Adapter |
| `regia-core` | 会话、回合状态机、事件总线 |
| `regia-daemon` | `regiad` daemon |
| `regia-client` | 客户端库 |
| `regia-cli` | `regia` 调试 CLI |
| `regia-desktop` | GPUI 桌面客户端 |

## 许可证

[Apache License 2.0](LICENSE)。

`.agents/skills/` 中的第三方内容保留各自许可：`gpui-kit` 与 `gpui-kit-design-guides` 来自 [longbridge/gpui-kit](https://github.com/longbridge/gpui-kit)（代码与片段 Apache-2.0，文档正文 CC BY 4.0，署名 GPUI Kit），来源说明见 [GPUI-SKILLS-SOURCE.md](.agents/skills/GPUI-SKILLS-SOURCE.md)；`openspec-*` 技能为 MIT。
