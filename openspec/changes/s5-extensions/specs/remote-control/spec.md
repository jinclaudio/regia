# Spec Delta

## Purpose

让已配对的手机经盲转发 Relay 端到端加密地完全控制 Host daemon，配对、加密、撤销与断线恢复满足 PRD 06C 的安全要求；daemon 是唯一权威，远程 UI 与本地 UI 使用同一协议。

## ADDED Requirements

### Requirement: daemon 为唯一权威且协议统一
远程设备 SHALL 通过与本地客户端相同的 daemon 协议进行读写，所有状态以 Host daemon 为准；手机与 Relay MUST NOT 维护权威状态，协议中 MUST NOT 含自然语言文案。

#### Scenario: 远程与本地一致
- **WHEN** 手机与桌面同时查看同一 Thread
- **THEN** 两端看到相同的事件序列与 host_seq

### Requirement: 一次性二维码配对
桌面 SHALL 为配对生成一次性二维码，内容包含协议版本、Relay 地址、路由 ID、Host 公钥与短时配对秘密；配对秘密 MUST 只能使用一次，且在生成 5 分钟后过期。

#### Scenario: 秘密过期
- **WHEN** 手机在二维码生成 6 分钟后扫码配对
- **THEN** 配对失败，Host 不记录新设备

#### Scenario: 秘密重复使用
- **WHEN** 第二台设备使用已成功配对过的同一二维码
- **THEN** 配对失败

### Requirement: 认证握手与 Host 本地确认
手机扫码后 SHALL 与 Host 完成经认证的端到端握手，握手 MUST 校验二维码中的 Host 公钥并使用配对秘密认证手机；握手成功后 Host MUST 在本地界面显示新设备并经用户确认后才将其加入设备列表。

#### Scenario: 替换 Host 公钥
- **WHEN** 攻击者用自己的密钥冒充 Host 完成握手
- **THEN** 手机因公钥与二维码不符而中止握手

#### Scenario: 本地未确认
- **WHEN** 握手成功但用户在 Host 本地拒绝或未确认新设备
- **THEN** 该设备无法发送任何命令

### Requirement: 采用成熟 Noise 实现
端到端加密 SHALL 使用成熟的 Noise 协议实现，具体 handshake pattern 在实现前单独设计并评审；系统 MUST NOT 自行拼装密码学原语或自定义握手。

#### Scenario: 实现审查
- **WHEN** 审查加密层实现
- **THEN** 握手与传输加密均由成熟 Noise 库完成，pattern 与设计文档一致

### Requirement: 传输安全属性
加密会话 SHALL 提供前向保密、AEAD、两个方向独立的密钥与单调消息计数；任何认证失败、计数回退或重复的消息 MUST 被拒绝并终止会话，握手 MUST 拒绝低阶或无效公钥。

#### Scenario: 篡改密文
- **WHEN** Relay 或中间人修改了一帧密文
- **THEN** 接收方认证失败并终止会话，不执行任何命令

#### Scenario: 重放消息
- **WHEN** 攻击者重放一条之前捕获的命令帧
- **THEN** 接收方因计数重复而拒绝

#### Scenario: 低阶公钥
- **WHEN** 握手中对端提供低阶公钥
- **THEN** 握手被拒绝

### Requirement: 拒绝协议降级
双方 SHALL 在握手中认证协议版本与加密套件，任何试图协商为更旧版本或更弱套件的行为 MUST 导致握手失败。

#### Scenario: 降级攻击
- **WHEN** 中间人篡改握手中的版本或套件字段
- **THEN** 握手失败，不建立会话

### Requirement: 配对即完整控制
已配对设备 SHALL 拥有与本地客户端相同的完整控制权，包括回应 Agent 原生权限请求；系统 MUST NOT 为设备引入额外的权限分级，回应记录 MUST 包含作出决定的设备。

#### Scenario: 手机回应权限请求
- **WHEN** Agent 发出原生权限请求，用户在手机上批准
- **THEN** Agent 收到批准，PermissionRequest 记录 decided_by 为该设备

### Requirement: 即时撤销设备
用户 SHALL 能在 Host 本地即时撤销任一已配对设备；撤销后该设备的现有会话 MUST 立即终止，之后的任何连接与命令 MUST 被拒绝。

#### Scenario: 撤销后被拒绝
- **WHEN** 用户撤销一台手机后，该手机尝试重新连接并发送命令
- **THEN** 握手或命令被拒绝，Host 状态不变

### Requirement: 命令幂等与按 host_seq 恢复
远程命令 SHALL 携带幂等 ID，重复的命令只执行一次；断线重连时设备提供最后收到的 host_seq，Host MUST 从其后补发事件，Relay MUST NOT 参与历史恢复。

#### Scenario: 断线补发
- **WHEN** 手机在 host_seq 为 100 时断线，期间 Host 产生事件 101–150，手机重连
- **THEN** Host 补发 101–150 的事件，顺序不变

#### Scenario: 重发命令
- **WHEN** 手机未收到响应而以相同幂等 ID 重发取消任务命令
- **THEN** 任务只被取消一次
