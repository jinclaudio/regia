# Spec Delta

## Purpose

提供一个可自托管的盲转发 Relay，让位于 NAT 之后的 Host daemon 与手机都只需出站连接即可通信，而 Relay 永远只能看到密文、不保存任何状态。

## ADDED Requirements

### Requirement: 双方出站连接
Relay SHALL 只接受出站建立的 WSS 连接：Host daemon 与手机各自主动连接 Relay，Host 与手机 MUST NOT 需要开放任何入站端口。

#### Scenario: 蜂窝网络控制 Host
- **WHEN** Host 位于 NAT 后、手机使用蜂窝网络，二者都连到同一 Relay
- **THEN** 手机可以经 Relay 控制该 Host，Host 未开放任何入站端口

### Requirement: 按路由 ID 盲转发
Relay SHALL 按随机路由 ID 在对应连接之间转发不透明的帧，MUST NOT 解析、修改或依赖帧内容；路由 ID MUST 由足够熵的随机值生成且不包含 Host 或设备身份信息。

#### Scenario: Relay 只见密文
- **WHEN** 在 Relay 进程与网络链路上抓取一次完整会话的数据
- **THEN** 除路由 ID 与帧长度等元数据外，只能看到密文，找不到任何明文命令、事件或密钥

### Requirement: Relay 不持有密钥与状态
Relay SHALL NOT 持有任何端到端密钥，MUST NOT 使用数据库，MUST NOT 写入包含帧内容或路由与设备对应关系的持久化日志；所有路由状态只存在内存中。

#### Scenario: Relay 重启
- **WHEN** Relay 进程重启
- **THEN** Host 与手机重新连接后会话可继续，Host 历史完整，Relay 磁盘上没有残留的会话数据

### Requirement: 可自托管
Relay SHALL 作为独立可执行程序发布，可由用户自行部署，地址可在 Host 配对设置中配置；Relay MUST NOT 依赖本项目的任何云端服务。

#### Scenario: 使用自建 Relay
- **WHEN** 用户在自己的服务器上运行 Relay 并在 Host 设置中填写其地址
- **THEN** 配对二维码中的 Relay 地址为该地址，通信不经过任何其他服务
