# Spec Delta

## Purpose

把 Amp 作为原生 Provider 接入，前提是先验证其会话延续与交互控制语义满足统一 Adapter 契约，验证不通过则不对用户启用。

## ADDED Requirements

### Requirement: 接入前语义验证
Amp Provider SHALL 只有在通过验证清单后才对用户可用：thread continuation、取消、事件流、权限请求、非交互运行；验证结果 MUST 作为能力记录，未通过的项标为 Unsupported。

#### Scenario: continuation 未通过
- **WHEN** 验证中 Amp 无法在新进程中继续既有 thread
- **THEN** 该 Provider 的 resume 能力为 Unsupported，UI 中相关操作禁用并说明原因

### Requirement: 统一 Adapter 契约
Amp Provider SHALL 实现统一 Adapter 契约并把 Amp 事件映射为统一事件，保留原生事件；它 MUST 通过 Provider 统一契约测试中已声明能力对应的全部用例。

#### Scenario: 契约测试
- **WHEN** 对 Amp Provider 运行统一契约测试
- **THEN** 已声明能力的用例全部通过

### Requirement: 线程映射
Amp 的原生 thread SHALL 映射为 NativeSession，同一 Thread 下的多次 native thread 通过 Handoff 衔接；系统 MUST NOT 把 Amp 自身的 thread 共享能力当作跨 Client 引用的通道。

#### Scenario: 新 native thread
- **WHEN** Amp 会话因 continuation 失败需新建 native thread
- **THEN** 同一 Thread 下产生新的 NativeSession，并以 Handoff 引用之前的内容
