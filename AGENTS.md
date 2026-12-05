# Regia — Agent 指南

实现/审查 Agent（jcode、Codex、Claude 等）在本仓库工作时遵守：

## 代码索引：code-review-graph（不要裸 grep）
本仓库用 [code-review-graph](https://github.com/tirth8205/code-review-graph) 建立了代码知识图谱（`.code-review-graph/`，已 gitignore）。**探索、定位、追踪调用关系、评估影响、审查改动时，先用图谱，不要直接 grep/find/通读文件。**

- 有 MCP 工具时（jcode 已注册 `code-review-graph` server）：`semantic_search_nodes_tool`、`query_graph_tool`（callers_of / callees_of / tests_for / importers_of / file_summary）、`get_impact_radius_tool`、`detect_changes_tool`、`get_review_context_tool`、`get_architecture_overview_tool`。
- 无 MCP 时用命令行（输出 JSON）：
  - `code-review-graph search <名称或关键词> [--kind Function|Class|Type|Test]`
  - `code-review-graph query <callers_of|callees_of|tests_for|importers_of|file_summary> <符号或文件>`
  - `code-review-graph impact`、`code-review-graph detect-changes --brief`（审查改动）
- 改动文件后图谱需要刷新：`code-review-graph update`（git pre-commit 钩子也会执行）。
- 只有图谱覆盖不到的内容（非代码文件、字符串字面量、配置、文档）才用 grep/Read。

## GPUI / 桌面端
写 `regia-desktop` 前先读 `.agents/skills/gpui-kit`（Coding Guides 的 "Rules for coding agents"）与 `.refs/gpui-kit/examples`。见 openspec/changes/s0-local-foundation/design.md D8。
- **UI 必须使用 gpui-kit 组件**（`gpui_kit::component`）：按钮、输入、列表、侧栏（Sidebar）、选择器（Select/Dropdown）、对话框（Dialog/Sheet）、菜单、标签页、提示、滚动等一律用 kit 现成组件。只有 kit 确实没有对应组件时才自行实现，并在代码注释与 PR/报告中写明“kit 无此组件”的依据（查过的 skill 文档或 examples）。
- `div()` 只用于纯布局容器与文本；不要用 `div` + 事件手搓 kit 已有的交互控件。
- 审查时把“可用 kit 组件却手写”视为需修复的问题。

## 通用约束
- 规格在 `openspec/changes/<节点>/`；除非任务说明允许，不要修改 openspec/ 与 PRODUCT.md。
- 提交前必须通过：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`（工具链 1.100，见 rust-toolchain.toml）。
- 禁止 `unsafe`；协议中不得出现面向用户的自然语言文案。
- 不要自行 git commit / push，由编排者统一提交。

<!-- code-review-graph MCP tools -->
## MCP Tools: code-review-graph

**IMPORTANT: This project has a knowledge graph. ALWAYS use the
code-review-graph MCP tools BEFORE using Grep/Glob/Read to explore
the codebase.** The graph is faster, cheaper (fewer tokens), and gives
you structural context (callers, dependents, test coverage) that file
scanning cannot.

### When to use graph tools FIRST

- **Exploring code**: `semantic_search_nodes_tool` or `query_graph_tool` instead of Grep
- **Understanding impact**: `get_impact_radius_tool` instead of manually tracing imports
- **Code review**: `detect_changes_tool` + `get_review_context_tool` instead of reading entire files
- **Finding relationships**: `query_graph_tool` with callers_of/callees_of/imports_of/tests_for
- **Architecture questions**: `get_architecture_overview_tool` + `list_communities_tool`

Fall back to Grep/Glob/Read **only** when the graph doesn't cover what you need.

### Key Tools

| Tool | Use when |
| ------ | ---------- |
| `detect_changes_tool` | Reviewing code changes — gives risk-scored analysis |
| `get_review_context_tool` | Need source snippets for review — token-efficient |
| `get_impact_radius_tool` | Understanding blast radius of a change |
| `get_affected_flows_tool` | Finding which execution paths are impacted |
| `query_graph_tool` | Tracing callers, callees, imports, tests, dependencies |
| `semantic_search_nodes_tool` | Finding functions/classes by name or keyword |
| `get_architecture_overview_tool` | Understanding high-level codebase structure |
| `refactor_tool` | Planning renames, finding dead code |

### Workflow

1. The graph auto-updates on file changes (via hooks).
2. Use `detect_changes_tool` for code review.
3. Use `get_affected_flows_tool` to understand impact.
4. Use `query_graph_tool` pattern="tests_for" to check coverage.
