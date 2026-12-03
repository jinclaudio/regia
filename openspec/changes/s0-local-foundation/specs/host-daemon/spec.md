# Spec Delta

## Purpose

Host daemon 是每台 Host 上 Agent 进程、会话与事件的唯一权威，独立于任何客户端运行，供桌面、CLI 与后续远程客户端连接。

## ADDED Requirements

### Requirement: 单实例运行
每个 OS 用户在同一 Host 上 SHALL 只运行一个 daemon 实例（同一状态目录）。启动第二个实例时 MUST 检测到已有实例并退出，返回明确的退出码。

#### Scenario: 重复启动
- **WHEN** 已有 daemon 在运行，用户再次启动 daemon
- **THEN** 新进程不接管 socket 与数据库，以非零退出码退出并提示已有实例

#### Scenario: 残留 socket
- **WHEN** 上次 daemon 异常退出留下 socket 文件，且无进程在监听
- **THEN** 新 daemon 清理残留 socket 并正常启动

### Requirement: 本地访问控制
daemon SHALL 仅通过本地 Unix socket 提供服务，socket 及其所在目录 MUST 只允许当前 OS 用户访问（目录权限 0700）。daemon MUST NOT 监听任何 TCP 端口。

#### Scenario: 权限检查
- **WHEN** daemon 启动后检查 socket 目录
- **THEN** 目录权限为 0700，且没有任何 TCP 监听端口

### Requirement: stdio 连接模式
daemon SHALL 提供 stdio 连接模式：一个命令把标准输入输出桥接到正在运行的 daemon（不存在则先启动），协议与 socket 连接完全相同。

#### Scenario: 经管道连接
- **WHEN** 客户端以子进程方式运行 stdio 连接命令并写入 hello 请求
- **THEN** 收到与 socket 连接相同的 hello 响应

### Requirement: 独立于客户端运行
客户端断开连接 MUST NOT 终止 daemon 或其管理的 Agent 进程；正在进行的对话 SHALL 继续运行，事件继续写入存储。

#### Scenario: 关闭桌面窗口
- **WHEN** 一个对话正在流式输出时用户关闭桌面客户端
- **THEN** Agent 继续运行；重新打开客户端后能看到关闭期间产生的全部事件

### Requirement: 优雅停止
daemon 收到停止指令或 SIGTERM 时 SHALL 停止接受新请求，向运行中的 Agent 发送取消，等待有界时间后结束子进程，并把未完成的回合记录为 interrupted。

#### Scenario: 停止时有运行中回合
- **WHEN** daemon 停止时某个 Thread 正在运行
- **THEN** 该回合以 interrupted 结束并记录原因，Agent 子进程不残留
