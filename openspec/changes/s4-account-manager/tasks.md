# Tasks

## 1. 数据模型与协议

- [ ] 1.1 新增 AccountProfile、QuotaSnapshot 表、Provider.config.default_profile_id 与切换阶段持久化字段的迁移，验证：迁移往返测试与 S3 数据库升级测试通过，已有 Thread 的账号为空
- [ ] 1.2 在 daemon 协议中定义 Profile 管理、额度查询 / 刷新、账号切换命令与稳定错误码，并补齐 zh-CN / en 文案，验证：协议序列化测试通过，i18n 缺失 key 检查无告警
- [ ] 1.3 凭据防泄漏护栏：存储层、日志、事件、MCP 响应与导出的脱敏 / 拒绝规则，验证：测试以含假 token 的 Agent 输出与环境变量驱动全链路，断言 SQLite、日志、导出文件中均无该值

## 2. Profile 注册表与配置目录隔离

- [ ] 2.1 实现 Profile 生命周期（添加、重命名、退出、删除、重新授权、查看身份），删除被占用 Profile 时返回错误码，验证：使用假 Provider 的单元与集成测试
- [ ] 2.2 每个 Profile 的配置目录创建（仅当前用户可访问）与已有目录导入，验证：测试检查目录权限与导入时不复制内容
- [ ] 2.3 Provider 层环境注入与继承 API Key 变量清理（Claude Code、Codex 各自清单），验证：契约测试断言子进程环境；文档记录清单
- [ ] 2.4 Profile 的 Host 归属校验：拒绝跨 Host 使用，本地运行模式只能用本地 Profile，验证：协议层测试覆盖跨 Host 请求被拒

## 3. 账号选择与会话绑定

- [ ] 3.1 按"显式 > Workspace 默认 > Host Provider 默认"解析 Profile，写入 Thread 与 NativeSession，无默认时标记未管理，验证：单元测试覆盖四种组合
- [ ] 3.2 修改默认值不影响已有会话，验证：集成测试中修改 Workspace 默认后旧会话下一个 turn 仍为原账号
- [ ] 3.3 真机验证：本地 Claude Code 与 Codex 各两个账号独立登录并行执行，退出一个不影响其余，验证：手动验收记录写入项目文档（对应 06B 多账号验收）

## 4. 额度追踪

- [ ] 4.1 QuotaSnapshot 写入与 Unknown / Stale 判定，验证：单元测试覆盖从未取得、过期、刷新失败
- [ ] 4.2 Codex 额度读取（App Server 账号与限额接口），验证：使用录制响应的测试，并真机对比 UI 与官方结果一致
- [ ] 4.3 Claude Code 额度读取（会话事件 rate_limits，其次 Profile 环境下 CLI 用量命令），无来源时 Unknown 且不发 prompt，验证：测试断言没有 prompt 请求被发送
- [ ] 4.4 每 Profile 5 分钟刷新下限（含手动）与 429 Retry-After 退避，验证：使用假时钟的单元测试

## 5. 额度不足暂停

- [ ] 5.1 识别 Provider 的额度耗尽 / 限流错误，将受影响任务置为 waiting_quota 并附 reset_at，不派发新 turn、不轮换账号，验证：假 Provider 返回限额错误的编排测试
- [ ] 5.2 用户手动恢复与 reset_at 到达后的提示，验证：集成测试与 UI 走查；文档说明暂停与恢复行为

## 6. 会话内账号切换

- [ ] 6.1 实现 prepare → 等待空闲 → stop → launch → resume → verify → commit 状态机，各阶段写事件并持久化，验证：状态机单元测试覆盖每个阶段的成功路径与可取消性
- [ ] 6.2 失败回滚与 needs_attention 标记、daemon 中途重启时 commit 前一律回滚、不自动重发原任务，验证：故障注入测试（launch 失败、verify 失败、回滚失败、重启）
- [ ] 6.3 无法保留原生会话时经 Handoff 新建 NativeSession，验证：集成测试中同一 Thread 下出现新 NativeSession 且首个输入引用原会话
- [ ] 6.4 切换命令幂等与单 Thread 单切换约束，验证：重复提交测试只执行一次

## 7. 桌面 UI

- [ ] 7.1 Accounts Dashboard（按 Host 分组、各额度字段、Unknown / Stale、来源与更新时间、locale 格式化、Host 时区），验证：GPUI 视图测试与中英切换走查
- [ ] 7.2 Thread 账号选择器、状态栏账号显示、切换流程进度与 needs_attention 提示，验证：手动走查截图写入开发文档
- [ ] 7.3 S4 退出验证：逐项执行 06B 验收（多账号、额度、会话绑定、远程 Host 账号独立），验证：验收记录写入项目文档
