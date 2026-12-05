# GPUI skills 来源
- `gpui-kit`、`gpui-kit-design-guides`：来自 https://github.com/longbridge/gpui-kit （skills/ 目录，版本见 skills-lock.json；代码与片段 Apache-2.0，文档正文 CC BY 4.0，署名 GPUI Kit）。与 Regia 使用的 `gpui-kit` 0.12 / `gpui-pre =0.3.15` 版本一致，是 GPUI 代码的首要参考。
- 曾评估 cnwzhu/gpui-skills（面向 gpui 0.2.2，版本不符），已不采用。
- 安装与更新：由 `npx skills` 管理（锁文件 `skills-lock.json`）。安装：`npx skills add longbridge/gpui-kit --skill '*' -a claude-code -a codex -y`；更新：`npx skills update -p -y`。不要手动复制。
