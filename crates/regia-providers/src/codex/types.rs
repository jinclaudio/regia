//! 本 Adapter 实际用到的 Codex App Server 消息类型。
//!
//! 只覆盖握手、线程、回合、审批与事件映射需要的字段；其余字段与其余方法一律走
//! [`crate::AdapterEvent::unmapped`] 保留为 `NativeEvent`，不在这里建模。
//!
//! 来源是 `codex app-server generate-json-schema --out <dir>`（codex-cli 0.169.0）的
//! 快照，位于 `crates/regia-providers/schemas/codex-0.169.0/`：
//!
//! | 类型 | schema 定义 |
//! | --- | --- |
//! | [`InitializeParams`] | `ClientRequest.json#/definitions/InitializeParams` |
//! | [`ThreadStartParams`] / [`ThreadStartResponse`] | `ThreadStartParams` / `ThreadStartResponse` |
//! | [`ThreadResumeParams`] | `ThreadResumeParams` |
//! | [`TurnStartParams`] / [`TurnStartResponse`] | `TurnStartParams` / `TurnStartResponse` |
//! | [`TurnSteerParams`] | `TurnSteerParams` |
//! | [`TurnInterruptParams`] | `TurnInterruptParams` |
//! | [`Turn`] | `Turn` |
//! | [`CommandExecutionItem`] / [`FileChangeItem`] / [`McpToolCallItem`] / [`WebSearchItem`] | `ThreadItem` 的对应分支 |
//! | [`CommandExecutionApprovalParams`] | `CommandExecutionRequestApprovalParams` |
//! | [`FileChangeApprovalParams`] | `FileChangeRequestApprovalParams` |
//! | [`PermissionsApprovalParams`] | `PermissionsRequestApprovalParams` |
//!
//! # 封闭程度
//!
//! 「封闭」指的是**不半解析**：绝不接受一个自己没建模的字段却只读懂一部分。因此这里分成两类：
//!
//! 1. **参与事件映射的结构**（回合、条目、增量、用量、错误、审批请求）一律
//!    `#[serde(deny_unknown_fields)]` + 封闭 enum，每个 schema 允许的可选字段都显式列出。
//!    少写一个字段、多出一个未知字段、枚举取值不认识，都会让整帧解析失败，由
//!    [`crate::codex::mapping`] 原样降级为 `NativeEvent`（保留回合归属），绝不产生
//!    「半懂」的统一事件。真实录制的 fixtures 是这条约束的回归测试：它们必须能被这里
//!    的类型解析，否则 `codex_fixtures` 会失败。
//! 2. **只读取元数据、从不映射**的结构（`Thread`、`Turn.items` 回放摘要、`TurnError` 的
//!    `codexErrorInfo` 联合体、`commandActions` 等诊断子结构）不封闭：它们不产出事件，
//!    宽容解析不会丢失已被映射的信息，而封闭它们只会让 schema 在同一 minor 内新增字段时
//!    把整个握手/终态事件变成 `NativeEvent`（那才是真正的数据丢失）。
//!
//! 唯一不在 schema 快照里、但确实出现在线上的字段是审批请求的 `availableDecisions`
//! （`CommandExecutionRequestApprovalParams` 的 `additionalProperties` 未声明该属性，
//! 但真实录制与实测都会发送它）。它按可选字段建模，并作为审批决策的白名单使用。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// `codex --version` / `thread.cliVersion` 的版本号（`major.minor.patch`）。
///
/// 只用于按版本声明能力：解析失败时不声明可选的 `steering`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// 已实测支持 `turn/steer` 的最低版本。
    pub const STEERING_MIN: Version = Version {
        major: 0,
        minor: 169,
        patch: 0,
    };

    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self { major, minor, patch }
    }

    /// 从任意含 `<major>.<minor>.<patch>` 的文本里取版本（`codex-cli 0.169.0`、
    /// userAgent 等）。取第一个完整三元组；解析失败返回 `None`。
    pub fn parse(text: &str) -> Option<Self> {
        for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-')) {
            let token = token.trim_start_matches(|c: char| !c.is_ascii_digit());
            let mut parts = token.split('.');
            let (Some(major), Some(minor), Some(patch)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let patch = patch.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
            let (Ok(major), Ok(minor), Ok(patch)) = (major.parse::<u64>(), minor.parse::<u64>(), patch.parse::<u64>())
            else {
                continue;
            };
            return Some(Self { major, minor, patch });
        }
        None
    }

    /// 是否已实测支持 `turn/steer`。
    pub fn supports_steering(self) -> bool {
        self >= Self::STEERING_MIN
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

// ---------------------------------------------------------------------------
// 出站请求参数（由我们自己构造，因此不需要封闭；序列化必须满足 schema 的必填键）
// ---------------------------------------------------------------------------

/// `initialize` 的参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub client_info: ClientInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<InitializeCapabilities>,
}

/// `initialize` 的 `clientInfo`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// 客户端能力协商。只声明我们真正处理的项。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeCapabilities {
    /// 不接收实验性方法；审批走稳定 API。
    #[serde(default)]
    pub experimental_api: bool,
    /// 压掉我们不关心的通知方法，减少噪声与存储。服务端按方法名精确匹配。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_out_notification_methods: Option<Vec<String>>,
}

/// `initialize` 的响应：只用于读取 `userAgent` 里的版本，其余字段不参与映射，因此不封闭。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub codex_home: Option<String>,
}

/// 审批策略（schema `AskForApproval` 的字符串分支；granular 分支不建模）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AskForApproval {
    Untrusted,
    OnRequest,
    Never,
}

/// 沙箱模式（schema `SandboxMode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

/// `thread/start` 参数。
///
/// `approvalPolicy` 与 `sandbox` 都是可选的：**默认不发送**，沿用用户 Codex 自身的配置
/// （PRD：Regia 不做额外权限管理）；只有会话配置显式指定时才发送。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadStartParams {
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<AskForApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer_instructions: Option<String>,
}

/// `thread/resume` 参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadResumeParams {
    pub thread_id: String,
    /// 只要线程元数据与可继续状态；历史由 `thread/turns/list` 分页读取，
    /// 我们的会话不依赖服务端回放。
    pub exclude_turns: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<AskForApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// `thread/start` / `thread/resume` 响应中的线程元数据。
///
/// 只读取 `id` 与少量诊断字段；`Thread` 的其余字段随版本增长且**不参与任何事件映射**，
/// 因此不封闭（封闭只会让新字段把整个握手变成错误）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadInfo {
    pub id: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub cli_version: Option<String>,
}

/// `thread/start` 与 `thread/resume` 的响应（我们只读 `thread`）。
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadStartResponse {
    pub thread: ThreadInfo,
}

/// 回合输入（schema `UserInput` 的 `text` 分支）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UserInput {
    Text { text: String },
}

/// Per-turn sandbox policy accepted by `turn/start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SandboxPolicy {
    ReadOnly {
        #[serde(rename = "networkAccess")]
        network_access: bool,
    },
    WorkspaceWrite {
        #[serde(rename = "writableRoots")]
        writable_roots: Vec<String>,
        #[serde(rename = "networkAccess")]
        network_access: bool,
        #[serde(rename = "excludeTmpdirEnvVar")]
        exclude_tmpdir_env_var: bool,
        #[serde(rename = "excludeSlashTmp")]
        exclude_slash_tmp: bool,
    },
    DangerFullAccess,
}

/// `turn/start` 参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnStartParams {
    pub thread_id: String,
    pub input: Vec<UserInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<AskForApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_policy: Option<SandboxPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// 便于把服务端回合与本地回合对账（诊断用；服务端不要求唯一）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_user_message_id: Option<String>,
}

/// `turn/steer` 参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnSteerParams {
    pub thread_id: String,
    pub expected_turn_id: String,
    pub input: Vec<UserInput>,
}

/// `turn/interrupt` 参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnInterruptParams {
    pub thread_id: String,
    pub turn_id: String,
}

// ---------------------------------------------------------------------------
// 回合与条目（参与映射：封闭）
// ---------------------------------------------------------------------------

/// 回合状态（schema `TurnStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
}

/// `turn.items` 的加载程度（schema `TurnItemsView`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnItemsView {
    NotLoaded,
    Summary,
    Full,
}

/// `Turn.items` 里的条目：只是历史回放摘要，不参与映射，因此只读 `type`/`id`。
#[derive(Debug, Clone, Deserialize)]
pub struct TurnItemRef {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

/// 回合（schema `Turn`）。`turn/started`、`turn/completed`、`turn/start` 响应共用。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Turn {
    pub id: String,
    pub status: TurnStatus,
    /// 回放摘要：由 [`TurnItemRef`] 宽容解析（不参与映射）。
    #[serde(default)]
    pub items: Vec<TurnItemRef>,
    #[serde(default)]
    pub items_view: Option<TurnItemsView>,
    #[serde(default)]
    pub root_turn_id: Option<String>,
    #[serde(default)]
    pub error: Option<TurnError>,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
}

/// 回合错误（schema `TurnError`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnError {
    pub message: String,
    /// `CodexErrorInfo` 是「字符串枚举 | 带状态码的对象」联合体；只用于取错误码，
    /// 不参与事件结构，因此保留原始 JSON。
    #[serde(default)]
    pub codex_error_info: Option<Value>,
    #[serde(default)]
    pub additional_details: Option<String>,
    /// 模型对齐错误时的公开说明；不属于我们的映射，保留原始 JSON。
    #[serde(default)]
    pub misalignment: Option<Value>,
}

/// `turn/start` 响应。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnStartResponse {
    pub turn: Turn,
}

/// `turn/steer` 响应（schema `TurnSteerResponse`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnSteerResponse {
    pub turn_id: String,
}

/// `turn/interrupt` 响应：schema 里是空对象。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnInterruptResponse {}

/// 命令执行状态（schema `CommandExecutionStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandExecutionStatus {
    InProgress,
    Completed,
    Failed,
    Declined,
}

/// 文件改动状态（schema `PatchApplyStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PatchApplyStatus {
    InProgress,
    Completed,
    Failed,
    Declined,
}

/// MCP 工具调用状态（schema `McpToolCallStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum McpToolCallStatus {
    InProgress,
    Completed,
    Failed,
}

/// 命令来源（schema `CommandExecutionSource`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandExecutionSource {
    Agent,
    UserShell,
    UnifiedExecStartup,
    UnifiedExecInteraction,
}

/// 文件改动的种类（schema `PatchChangeKind`）。
///
/// 封闭：未知 `type`、未知字段都让整条 `fileChange` 条目解析失败，帧降级为
/// `NativeEvent`，绝不会被猜成 `Modify`。
///
/// 手写 `Deserialize` 而不是 `#[serde(tag = "type", deny_unknown_fields)]`：serde 的
/// 内部标签枚举**不支持** `deny_unknown_fields`（额外字段会被静默忽略），这正是本轮要
/// 堵的洞。这里用「带标签常量的封闭结构体 + untagged」实现同样的语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchChangeKind {
    Add,
    Delete,
    Update { move_path: Option<String> },
}

impl<'de> Deserialize<'de> for PatchChangeKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // 这些结构体**只用于校验**：`kind` 字段由 serde 读出并匹配枚举取值，之后不再被读。
        #[allow(dead_code)]
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct AddBody {
            #[serde(rename = "type")]
            kind: AddTag,
        }
        #[derive(Deserialize)]
        enum AddTag {
            #[serde(rename = "add")]
            Add,
        }
        #[allow(dead_code)]
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct DeleteBody {
            #[serde(rename = "type")]
            kind: DeleteTag,
        }
        #[derive(Deserialize)]
        enum DeleteTag {
            #[serde(rename = "delete")]
            Delete,
        }
        // schema 的 `PatchChangeKind::Update` 用的是 `move_path`（snake_case），
        // 不是 camelCase。
        #[allow(dead_code)]
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct UpdateBody {
            #[serde(rename = "type")]
            kind: UpdateTag,
            #[serde(default, rename = "move_path")]
            move_path: Option<String>,
        }
        #[derive(Deserialize)]
        enum UpdateTag {
            #[serde(rename = "update")]
            Update,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Add(AddBody),
            Delete(DeleteBody),
            Update(UpdateBody),
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Add(_) => Self::Add,
            Wire::Delete(_) => Self::Delete,
            Wire::Update(body) => Self::Update {
                move_path: body.move_path,
            },
        })
    }
}

/// schema `CommandAction` 的封闭形状（诊断信息，只用于校验）。
///
/// 未知 `type`、未知字段都让整条条目解析失败：命令动作是用户可见的「这个工具要做什么」
/// 的一部分，半个形状比没有更糟。
/// 只用 `deserialize` 校验形状，字段内容不参与映射（原始 JSON 由 [`CommandActions`] 透传），
/// 因此整组结构体标记为「仅校验」。
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum CommandAction {
    Read(CommandActionRead),
    ListFiles(CommandActionListFiles),
    Search(CommandActionSearch),
    Unknown(CommandActionUnknown),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandActionRead {
    #[serde(rename = "type")]
    kind: ReadTag,
    command: String,
    name: String,
    path: String,
}

#[derive(Debug, Clone, Deserialize)]
enum ReadTag {
    #[serde(rename = "read")]
    Read,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandActionListFiles {
    #[serde(rename = "type")]
    kind: ListFilesTag,
    command: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
enum ListFilesTag {
    #[serde(rename = "listFiles")]
    ListFiles,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandActionSearch {
    #[serde(rename = "type")]
    kind: SearchTag,
    command: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    query: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
enum SearchTag {
    #[serde(rename = "search")]
    Search,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandActionUnknown {
    #[serde(rename = "type")]
    kind: UnknownTag,
    command: String,
}

#[derive(Debug, Clone, Deserialize)]
enum UnknownTag {
    #[serde(rename = "unknown")]
    Unknown,
}

/// `commandActions`：逐个用 [`CommandAction`] 校验，但**保留原始 JSON** 透传。
///
/// 校验与透传分离：校验保证「不半解析」，原始值保证诊断信息逐字节保真。
#[derive(Debug, Clone)]
pub struct CommandActions(pub Vec<Value>);

impl<'de> Deserialize<'de> for CommandActions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let raw = Vec::<Value>::deserialize(deserializer)?;
        for (index, action) in raw.iter().enumerate() {
            serde_json::from_value::<CommandAction>(action.clone())
                .map_err(|err| D::Error::custom(format!("commandActions[{index}] is not a known shape: {err}")))?;
        }
        Ok(Self(raw))
    }
}

impl Serialize for CommandActions {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// `CommandExecutionApprovalKind`（schema）：只允许这三个字符串。
///
/// 未知取值（含「受管检查点」之类的对象分支）会让整个审批请求解析失败，请求被保守拒绝，
/// 绝不会被当成普通命令审批而放过。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandExecutionApprovalKind {
    Command,
    WriteStdin,
    HumanCommand,
}

/// 单个文件改动（schema `FileUpdateChange`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileUpdateChange {
    pub path: String,
    pub kind: PatchChangeKind,
    pub diff: String,
}

/// `commandExecution` 条目（schema `ThreadItem` 的对应分支）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandExecutionItem {
    pub id: String,
    pub command: String,
    /// `CommandAction` 是多种命令解析结果的联合体：逐个封闭校验，原样透传。
    pub command_actions: CommandActions,
    pub cwd: String,
    pub status: CommandExecutionStatus,
    #[serde(default)]
    pub aggregated_output: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub process_id: Option<String>,
    #[serde(default)]
    pub script_path: Option<String>,
    #[serde(default)]
    pub source: Option<CommandExecutionSource>,
    /// 条目内的计时字段：快照的 `ThreadItem` 分支没有声明，但 schema 的
    /// `additionalProperties` 默认为真，线上（录制）确实会带。它们不参与映射，
    /// 只在这里容纳，避免整条条目被当成未知形状降级。
    #[serde(default)]
    pub started_at_ms: Option<i64>,
    #[serde(default)]
    pub completed_at_ms: Option<i64>,
}

/// `fileChange` 条目（schema `ThreadItem` 的对应分支）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileChangeItem {
    pub id: String,
    pub status: PatchApplyStatus,
    pub changes: Vec<FileUpdateChange>,
    /// 同 [`CommandExecutionItem`]：条目内的计时字段。
    #[serde(default)]
    pub started_at_ms: Option<i64>,
    #[serde(default)]
    pub completed_at_ms: Option<i64>,
}

/// `mcpToolCall` 条目（schema `ThreadItem` 的对应分支）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpToolCallItem {
    pub id: String,
    pub server: String,
    pub tool: String,
    pub status: McpToolCallStatus,
    /// MCP 工具的入参：任意 JSON，原样作为 `ToolCall.input` 透传。
    pub arguments: Value,
    #[serde(default)]
    pub app_context: Option<Value>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub error: Option<Value>,
    #[serde(default)]
    pub mcp_app_resource_uri: Option<String>,
    #[serde(default)]
    pub mcp_app_ui: Option<Value>,
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub read_only_hint: Option<bool>,
    #[serde(default)]
    pub result: Option<Value>,
    /// 同 [`CommandExecutionItem`]：条目内的计时字段。
    #[serde(default)]
    pub started_at_ms: Option<i64>,
    #[serde(default)]
    pub completed_at_ms: Option<i64>,
}

/// `webSearch` 条目（schema `ThreadItem` 的对应分支）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebSearchItem {
    pub id: String,
    pub query: String,
    #[serde(default)]
    pub action: Option<Value>,
    #[serde(default)]
    pub results: Option<Value>,
    /// 同 [`CommandExecutionItem`]：条目内的计时字段。
    #[serde(default)]
    pub started_at_ms: Option<i64>,
    #[serde(default)]
    pub completed_at_ms: Option<i64>,
}

// ---------------------------------------------------------------------------
// 通知（参与映射：封闭）
// ---------------------------------------------------------------------------

/// `turn/started` / `turn/completed` 的外壳。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnNotification {
    pub thread_id: String,
    pub turn: Turn,
}

/// `item/started`。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ItemStartedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub started_at_ms: i64,
    /// 条目本身由 [`crate::codex::mapping`] 按 `type` 严格解析；未知类型保留原帧。
    pub item: Value,
}

/// `item/completed`。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ItemCompletedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub completed_at_ms: i64,
    /// 完成遥测，不属于条目本身。
    #[serde(default)]
    pub content_token_count: Option<u64>,
    pub item: Value,
}

/// `item/agentMessage/delta`（schema `AgentMessageDeltaNotification`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentMessageDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
}

/// `item/reasoning/textDelta`（schema `ReasoningTextDeltaNotification`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReasoningTextDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub content_index: i64,
    pub delta: String,
}

/// `item/reasoning/summaryTextDelta`（schema `ReasoningSummaryTextDeltaNotification`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReasoningSummaryDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub summary_index: i64,
    pub delta: String,
}

/// 命令/文件改动的逐块输出增量（schema `CommandExecutionOutputDeltaNotification` /
/// `FileChangeOutputDeltaNotification`：两者字段集合相同）。
///
/// 只用于**校验形状**：这一帧的信息（`delta` 的累计结果）理论上由后续
/// `item/completed` 的 `aggregatedOutput` 承载，但进程可能在最终结果之前退出，因此
/// 校验通过的增量仍以 `NativeEvent` 保留原帧，不产出统一事件。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutputDeltaOnly {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
}

/// `thread/tokenUsage/updated`。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenUsageNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub token_usage: ThreadTokenUsage,
}

/// 线程用量（schema `ThreadTokenUsage`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ThreadTokenUsage {
    pub last: TokenBreakdown,
    pub total: TokenBreakdown,
    #[serde(default)]
    pub model_context_window: Option<i64>,
}

/// 用量明细（schema `TokenUsageBreakdown`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenBreakdown {
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
}

impl TokenBreakdown {
    /// 输出侧总量（含推理输出），用于协议里没有 reasoning 字段的统计。
    pub fn output_with_reasoning(&self) -> u64 {
        self.output_tokens.saturating_add(self.reasoning_output_tokens)
    }
}

/// `error` 通知（schema `ErrorNotification`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ErrorNotification {
    pub error: TurnError,
    pub thread_id: String,
    /// schema 标为必填；解析时放宽为可选（线程级错误可能没有回合），缺失即会话级。
    #[serde(default)]
    pub turn_id: Option<String>,
    pub will_retry: bool,
}

/// `serverRequest/resolved` 通知（schema `ServerRequestResolvedNotification`）。
///
/// Codex 0.169.0 在**撤回**一个尚未回应的服务端请求（例如中断一个正在等待审批的回合）
/// 时发出它：`requestId` 是该请求的原生 JSON-RPC id，此后该审批不可能再被服务端接受。
/// 驱动必须按原生 id 立即让它失效（与 Claude 的 `control_cancel_request` 同义）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerRequestResolvedNotification {
    /// `RequestId`：schema 是 `string | int64` 联合体，这里原样保留。
    pub request_id: Value,
    pub thread_id: String,
}

/// `thread/started` 通知（schema `ThreadStartedNotification`）。
///
/// 会话建立时已经由 Adapter 发出 `NativeSessionAssigned`，因此这条通知只用于离线校验
/// 线程元数据；`Thread` 的其余字段随版本增长且不参与映射，故只读 `id`。
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadStartedNotification {
    pub thread: ThreadInfo,
}

// ---------------------------------------------------------------------------
// 审批请求（服务端发起的 JSON-RPC 请求；封闭）
// ---------------------------------------------------------------------------

/// 命令执行审批的 `availableDecisions` 中被支持的字符串分支。
///
/// 对象分支（`acceptWithExecpolicyAmendment`、`applyNetworkPolicyAmendment`）我们从不发送，
/// 解析时被忽略；但**永远只发送这里列出的值**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferedCommandDecision {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
}

impl OfferedCommandDecision {
    /// 线上取值（schema `CommandExecutionApprovalDecision` 的字符串分支）。
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::AcceptForSession => "acceptForSession",
            Self::Decline => "decline",
            Self::Cancel => "cancel",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "accept" => Some(Self::Accept),
            "acceptForSession" => Some(Self::AcceptForSession),
            "decline" => Some(Self::Decline),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// 文件改动审批可用的决策（schema `FileChangeApprovalDecision`，全部是字符串分支）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferedFileChangeDecision {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
}

impl OfferedFileChangeDecision {
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::AcceptForSession => "acceptForSession",
            Self::Decline => "decline",
            Self::Cancel => "cancel",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "accept" => Some(Self::Accept),
            "acceptForSession" => Some(Self::AcceptForSession),
            "decline" => Some(Self::Decline),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// 把服务端给出的 `availableDecisions` 字符串分支收成封闭集合。
///
/// 未知字符串一律丢弃：我们不会发送自己不认识的值，因此它们只可能是服务端在同一 minor
/// 内新增的形态（例如带 execpolicy 认领的变体），对本地三档决策无意义。
fn parse_offered<T: Copy>(values: &[Value], parse: fn(&str) -> Option<T>) -> Vec<T> {
    values.iter().filter_map(Value::as_str).filter_map(parse).collect()
}

/// `item/commandExecution/requestApproval` 的参数（schema 定义 + 线上 `availableDecisions`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandExecutionApprovalParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub started_at_ms: i64,
    #[serde(default)]
    pub approval_id: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub command_actions: Option<CommandActions>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub environment_id: Option<String>,
    /// `CommandExecutionApprovalKind`：封闭枚举；只作诊断。
    #[serde(default)]
    pub kind: Option<CommandExecutionApprovalKind>,
    #[serde(default)]
    pub network_approval_context: Option<Value>,
    #[serde(default)]
    pub proposed_execpolicy_amendment: Option<Vec<String>>,
    #[serde(default)]
    pub proposed_network_policy_amendments: Option<Vec<Value>>,
    #[serde(default)]
    pub reason: Option<String>,
    /// 服务端允许的决策（schema 未声明、线上实际存在）。缺失时按 schema 的完整字符串集合处理。
    #[serde(default)]
    pub available_decisions: Option<Vec<Value>>,
}

impl CommandExecutionApprovalParams {
    /// 服务端提供的决策集合；`None` 表示请求没有限制（走 schema 的全集）。
    pub fn offered_decisions(&self) -> Option<Vec<OfferedCommandDecision>> {
        self.available_decisions
            .as_deref()
            .map(|values| parse_offered(values, OfferedCommandDecision::parse))
    }
}

/// `item/fileChange/requestApproval` 的参数（schema `FileChangeRequestApprovalParams`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileChangeApprovalParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub started_at_ms: i64,
    #[serde(default)]
    pub grant_root: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    /// 服务端允许的决策。录制里未出现（快照也没声明），但同一套 App Server 对命令审批
    /// 会带，因此按可选字段建模并作为白名单使用，语义与命令审批一致。
    #[serde(default)]
    pub available_decisions: Option<Vec<Value>>,
}

impl FileChangeApprovalParams {
    /// 服务端提供的决策集合；`None` 表示请求没有限制。
    pub fn offered_decisions(&self) -> Option<Vec<OfferedFileChangeDecision>> {
        self.available_decisions
            .as_deref()
            .map(|values| parse_offered(values, OfferedFileChangeDecision::parse))
    }
}

/// `item/permissions/requestApproval` 的参数（schema `PermissionsRequestApprovalParams`）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionsApprovalParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub started_at_ms: i64,
    pub cwd: String,
    /// `RequestPermissionProfile`：原样回传，不解释。
    pub permissions: Value,
    #[serde(default)]
    pub environment_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// 出站审批响应（严格按 schema 编码）
// ---------------------------------------------------------------------------

/// 命令执行审批的响应（schema `CommandExecutionRequestApprovalResponse`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandExecutionApprovalResponse {
    pub decision: CommandApprovalDecision,
}

/// 命令执行决策（schema `CommandExecutionApprovalDecision` 的字符串分支）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandApprovalDecision {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
}

impl From<OfferedCommandDecision> for CommandApprovalDecision {
    fn from(value: OfferedCommandDecision) -> Self {
        match value {
            OfferedCommandDecision::Accept => Self::Accept,
            OfferedCommandDecision::AcceptForSession => Self::AcceptForSession,
            OfferedCommandDecision::Decline => Self::Decline,
            OfferedCommandDecision::Cancel => Self::Cancel,
        }
    }
}

/// 文件改动审批的响应（schema `FileChangeRequestApprovalResponse`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChangeApprovalResponse {
    pub decision: FileChangeApprovalDecision,
}

/// 文件改动决策（schema `FileChangeApprovalDecision`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileChangeApprovalDecision {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
}

impl From<OfferedFileChangeDecision> for FileChangeApprovalDecision {
    fn from(value: OfferedFileChangeDecision) -> Self {
        match value {
            OfferedFileChangeDecision::Accept => Self::Accept,
            OfferedFileChangeDecision::AcceptForSession => Self::AcceptForSession,
            OfferedFileChangeDecision::Decline => Self::Decline,
            OfferedFileChangeDecision::Cancel => Self::Cancel,
        }
    }
}

/// 权限提升审批的响应（schema `PermissionsRequestApprovalResponse`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionsApprovalResponse {
    /// 原样回传请求中的 profile。
    pub permissions: Value,
    /// `turn`（默认）或 `session`。
    pub scope: PermissionGrantScope,
}

/// 权限授予范围（schema `PermissionGrantScope`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionGrantScope {
    Turn,
    Session,
}
