//! Claude Code `--output-format stream-json` 帧分类。
//!
//! 这里只做「原生 JSON → 结构」的纯函数转换，不碰进程、时间或会话状态，
//! 因此可以用录制下来的 fixtures 离线测试。
//!
//! 分类结果只有三种去向：
//!
//! - 能完整映射到统一事件的帧（文本增量、推理增量、工具调用/结果、权限请求、结果帧、init）；
//! - **白名单内的骨架帧**（`Classified::Consumed`）：只有 `content_block_start` /
//!   `content_block_stop` / 无 `abandoned_blocks` 的 `message_stop`，以及
//!   `input_json_delta` / `signature_delta`——这些帧的信息已由增量与 `assistant` 快照
//!   **完整承载**。校验对象是**整帧**（含 `stream_event` 外层包装），每一层都是
//!   `#[serde(deny_unknown_fields)]` 的封闭结构，且**没有** `serde_json::Value` 兜底字段：
//!   未知字段、未知嵌套对象、未知 `type` 一律解析失败，整帧退回 [`Classified::Unmapped`]，
//!   原始 JSON 完整保留。
//! - 带逐消息元数据、且未被其它统一事件承载的帧（`message_start` 的 `ttft_ms` / 初始
//!   usage、`message_delta` 的逐消息用量与 `stop_details`、带 `abandoned_blocks` 的
//!   `message_stop`）**不在**白名单里，一律作为 `NativeEvent` 保留。
//! - `assistant` / `user` 快照只有在**至少产出一个统一事件**时才被消费（原始帧作为这些
//!   事件的 `native` 来源保留）。产出零个统一事件的快照（只有 `thinking` 块、或文本已被
//!   增量表达过的重复快照）整帧退回 [`Classified::Unmapped`]：它们仍携带统一事件没有表达
//!   的信息（`thinking_duration_ms`、`signature`、`usage`、`aborted` …），整帧丢弃就是
//!   静默丢数据。
//! - 其余一切帧（未知 `content_block_delta` 子类型、只含未知内容块的 `assistant` 帧、
//!   `rate_limit_event`、`system/status`、hook 事件等）一律 [`Classified::Unmapped`]。
//!
//! 关键取舍：**只有确认已被其它统一事件完整表达的帧才丢弃**。宁可多留原始 JSON，
//! 也不让新版本 CLI 的新增字段静默消失。
//!
//! 审批建议（`permission_suggestions`）走同一原则：逐项按原生协议定义用封闭 enum
//! 严格反序列化（`type` / `destination` / `behavior` / `mode` 都只接受协议枚举值）。
//! 任何一项无法严格解析，整个建议集就是 [`SuggestionSet::Unsupported`]，调用方必须
//! 拒绝 `AllowForSession`（请求保持待决，仍可用 `Allow` / `Deny`）。

use regia_protocol::event::FileChangeKind;
use serde_json::{Value, json};

/// Provider id（与 `provider.list` 一致）。
pub const PROVIDER_ID: &str = "claude-code";

/// 结果帧报告的一次请求用量。
#[derive(Debug, Clone, PartialEq)]
pub struct UsageInfo {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

/// `assistant` 帧里的内容块。
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text(String),
    ToolUse {
        call_id: String,
        tool: String,
        input: Value,
    },
}

/// `user` 帧里的工具结果块。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultBlock {
    pub call_id: String,
    pub output: Option<String>,
    pub is_error: bool,
}

/// 工具结果帧确认的文件变更（来自 `tool_use_result`）。
#[derive(Debug, Clone, PartialEq)]
pub struct FileChangeBlock {
    /// 产生该结果的工具调用 id（用于「只认本回合已登记的调用」）。
    pub call_id: String,
    pub path: String,
    pub kind: FileChangeKind,
}

/// Claude Code 发出的权限请求（`control_request` / `can_use_tool`）。
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionAsk {
    /// Claude Code 侧的请求 id，回应时必须原样带回。
    pub request_id: String,
    pub tool: String,
    /// 原始工具输入；`updatedInput` 必须原样回传。
    pub input: Value,
    /// 原生 `permission_suggestions`（原始 JSON，供诊断与解析失败时会话保留）。
    pub suggestions: Value,
    /// 严格解析后的审批建议：只有全部逐项匹配协议定义时才是 [`SuggestionSet::Supported`]。
    pub parsed_suggestions: SuggestionSet,
    /// 该审批对应的原生 `tool_use_id`（存在时用于登记归属）。
    pub tool_use_id: Option<String>,
}

/// 原生审批建议的解析结果。
#[derive(Debug, Clone, PartialEq)]
pub enum SuggestionSet {
    /// 建议集为空：没有可应用项。
    Empty,
    /// 全部逐项严格解析成功的建议（原样回传给 CLI 的 `updatedPermissions`）。
    ///
    /// `session_scoped` 只有在每一项 `destination` 都是 `session` 时才为真；
    /// 否则这些建议合法但不能用于会话级授权。
    Supported { items: Value, session_scoped: bool },
    /// 至少一项无法严格解析（未知 `type` / `destination` / `behavior` / `mode`、缺字段、
    /// 多出未知字段）。绝不透传。
    Unsupported,
}

/// 结果帧的走向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultOutcome {
    Success,
    Failure,
}

/// 一次帧分类。
#[derive(Debug, Clone, PartialEq)]
pub enum Classified {
    /// `system` / `init`：会话（重新）初始化，携带原生会话 id。
    SessionInit { session_id: Option<String> },
    /// 文本增量。
    TextDelta { message_id: Option<String>, text: String },
    /// 推理增量（`thinking_delta`）。
    ReasoningDelta { message_id: Option<String>, text: String },
    /// 白名单内的流式骨架帧：已由其它统一事件完整表达。
    Consumed,
    /// `assistant` 消息快照：文本与工具调用。
    ///
    /// `has_unknown` 表示该帧里还有本 Adapter 不认识的嵌套内容块（例如未来新增的块类型）。
    /// 调用方除了上报 `blocks`，还必须把整帧作为 `NativeEvent` 保留。
    AssistantContent {
        message_id: Option<String>,
        blocks: Vec<ContentBlock>,
        has_unknown: bool,
    },
    /// `user` 帧里的工具结果。
    ///
    /// `has_unknown` 同上：帧里存在非 `tool_result` 的内容块。
    ToolResults {
        results: Vec<ToolResultBlock>,
        has_unknown: bool,
        /// 该帧 `tool_use_result` 确认的文件变更（仅成功结果为 `create` / `update` / `delete`）。
        file_changes: Vec<FileChangeBlock>,
    },
    /// 原生权限请求。
    PermissionAsk(Box<PermissionAsk>),
    /// 我们发出的控制请求的回执（interrupt 等）。
    ///
    /// `subtype` 只有 `success` 才算确认；`error`（或缺失）不是确认。
    ControlResponse { request_id: Option<String>, success: bool },
    /// CLI 撤回一个尚未回应的控制请求（`control_cancel_request`）。
    ///
    /// 实测（Claude Code 2.1.335）：中断一个正在等待审批的回合时，CLI 先发
    /// `{"type":"control_cancel_request","request_id":<原生审批 id>}`，随后才发 `result`。
    /// 该审批从此不可能再被 CLI 接受，必须立即失效。
    ApprovalWithdrawn {
        /// 原生 `request_id`（与 `control_request` 的 `request_id` 相同）。
        request_id: String,
    },
    /// 回合结果帧：回合的唯一天然终点。
    Result {
        outcome: ResultOutcome,
        subtype: Option<String>,
        usage: Option<UsageInfo>,
        /// 该 result 能否证明「回合被中断」。只有同时满足下列条件才为真：
        ///
        /// - `is_error: true` 且 `subtype: "error_during_execution"`；
        /// - `terminal_reason` 为 `aborted_streaming` / `aborted_tools`（Claude Code 2.1.335
        ///   在中断收尾时给出的终态原因）。
        ///
        /// **必须正向证明**：`terminal_reason` 缺失（老版本、极简脚本）**或**取到其它值
        /// （`max_turns` / `api_error` / `blocking_limit` …）一律不算。宁可报 `Failed`，
        /// 也不能把普通失败伪装成用户取消。
        ///
        /// `stop_reason == "null"` 是中断帧的伴随特征（见 `interrupt.jsonl`），但仅凭它
        /// 不足以证明中断，因此不单独使用。是否映射为 `Cancelled` 还取决于我们是否
        /// 请求过中断且收到回执（见 `Translator::apply`）。
        interrupted: bool,
    },
    /// 无法（完整）映射的帧，调用方原样保留。
    Unmapped,
}

/// 分类一帧。未知或形状不符的帧一律落到 [`Classified::Unmapped`]，绝不导致解析失败。
pub fn classify(frame: &Value) -> Classified {
    match string_at(frame, &["type"]) {
        Some("system") => classify_system(frame),
        Some("stream_event") => classify_stream_event(frame),
        Some("assistant") => classify_assistant(frame),
        Some("user") => classify_user(frame),
        Some("control_request") => classify_control_request(frame),
        Some("control_response") => Classified::ControlResponse {
            request_id: string_at(frame, &["response", "request_id"]).map(str::to_owned),
            success: string_at(frame, &["response", "subtype"]) == Some("success"),
        },
        Some("control_cancel_request") => match string_at(frame, &["request_id"]) {
            Some(request_id) => Classified::ApprovalWithdrawn {
                request_id: request_id.to_owned(),
            },
            None => Classified::Unmapped,
        },
        Some("result") => classify_result(frame),
        _ => Classified::Unmapped,
    }
}

fn classify_system(frame: &Value) -> Classified {
    match string_at(frame, &["subtype"]) {
        Some("init") => Classified::SessionInit {
            session_id: string_at(frame, &["session_id"]).map(str::to_owned),
        },
        // hook_started / hook_response / status / compact_boundary 等：原始 JSON 保留。
        _ => Classified::Unmapped,
    }
}

// ---------------------------------------------------------------------------
// 流式骨架帧：严格反序列化（白名单 = 精确描述已知形状）
// ---------------------------------------------------------------------------

/// 骨架帧的严格形状。
///
/// 白名单只收「信息已被其它统一事件完整承载」的帧：`content_block_start` /
/// `content_block_stop` / 无 `abandoned_blocks` 的 `message_stop` / `input_json_delta` /
/// `signature_delta`。校验对象是**整帧**（含 `stream_event` 外层包装），每一层都是
/// `deny_unknown_fields` 的封闭结构；这里没有任何 `serde_json::Value` 兜底字段，
/// 因而不存在「看起来合法、其实藏着未知对象」的形状。
///
/// `message_start`（逐消息 `ttft_ms`、初始 usage）与 `message_delta`（逐消息用量、
/// `stop_details`）以及带 `abandoned_blocks` 的 `message_stop` 都携带其它统一事件没有
/// 承载的信息，因此**不**在白名单里，一律保留为 `NativeEvent`。
///
/// 字段只作为形状见证参与反序列化，不被读取，因此整个模块允许 dead_code。
#[allow(dead_code)]
mod skeleton {
    use serde::Deserialize;

    /// `stream_event` 帧的外层包装：与 Claude Code 2.1.335 的真实帧一一对应。
    ///
    /// 出现任何未知键（包括 `message_start` 才有的 `ttft_ms`，以及
    /// `message_stop` 外侧的 `abandoned_blocks`）都会让整帧解析失败，退回 `Unmapped`。
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Envelope<E> {
        #[serde(rename = "type")]
        pub kind: String,
        pub event: E,
        pub session_id: Option<String>,
        pub parent_tool_use_id: Option<String>,
        pub uuid: Option<String>,
        pub api_message_id: Option<String>,
        pub thinking_display: Option<String>,
    }

    /// 流式 `input` 的起点：协议规定为空对象，内容由 `input_json_delta` 与 `assistant`
    /// 快照承载。用封闭的「必须为空」类型校验，而不是 `Value`。
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct EmptyObject {}

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ContentBlockStartBody {
        #[serde(rename = "type")]
        pub kind: String,
        pub index: u64,
        pub content_block: ContentBlockStart,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", deny_unknown_fields)]
    pub enum ContentBlockStart {
        #[serde(rename = "text")]
        Text { text: String },
        #[serde(rename = "thinking")]
        Thinking { thinking: String, signature: String },
        #[serde(rename = "redacted_thinking")]
        RedactedThinking { data: String },
        #[serde(rename = "server_tool_use")]
        ServerToolUse {
            id: String,
            name: String,
            input: EmptyObject,
        },
        #[serde(rename = "tool_use")]
        ToolUse {
            id: String,
            name: String,
            input: EmptyObject,
        },
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ContentBlockStopBody {
        #[serde(rename = "type")]
        pub kind: String,
        pub index: u64,
    }

    /// 无 `abandoned_blocks` 的 `message_stop`：没有信息，可以丢弃。
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct MessageStopBody {
        #[serde(rename = "type")]
        pub kind: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct InputJsonDeltaBody {
        #[serde(rename = "type")]
        pub kind: String,
        pub index: u64,
        pub delta: InputJsonDelta,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct InputJsonDelta {
        pub partial_json: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct SignatureDeltaBody {
        #[serde(rename = "type")]
        pub kind: String,
        pub index: u64,
        pub delta: SignatureDelta,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct SignatureDelta {
        pub signature: String,
    }

    /// 解析整帧；只有严格成功（含外层包装）才允许丢弃。
    pub fn parse<E: serde::de::DeserializeOwned>(frame: &serde_json::Value) -> bool {
        serde_json::from_value::<Envelope<E>>(frame.clone()).is_ok()
    }
}

/// 严格解析**整帧**；只有形状与信息量都允许丢弃时才返回 `true`。
fn is_known_skeleton(frame: &Value) -> bool {
    match string_at(frame, &["event", "type"]) {
        Some("content_block_start") => skeleton::parse::<skeleton::ContentBlockStartBody>(frame),
        Some("content_block_stop") => skeleton::parse::<skeleton::ContentBlockStopBody>(frame),
        // 带 `abandoned_blocks` 的 `message_stop` 会因外层未知字段而解析失败 → 保留。
        Some("message_stop") => skeleton::parse::<skeleton::MessageStopBody>(frame),
        Some("content_block_delta") => match string_at(frame, &["event", "delta", "type"]) {
            Some("input_json_delta") => skeleton::parse::<skeleton::InputJsonDeltaBody>(frame),
            Some("signature_delta") => skeleton::parse::<skeleton::SignatureDeltaBody>(frame),
            _ => false,
        },
        _ => false,
    }
}

fn classify_stream_event(frame: &Value) -> Classified {
    let Some(event) = frame.get("event") else {
        return Classified::Unmapped;
    };
    let message_id = string_at(event, &["message", "id"])
        .or_else(|| string_at(frame, &["api_message_id"]))
        .map(str::to_owned);
    let Some(kind) = string_at(event, &["type"]) else {
        return Classified::Unmapped;
    };
    match kind {
        "content_block_start" | "content_block_stop" | "message_stop" => {
            if is_known_skeleton(frame) {
                Classified::Consumed
            } else {
                // 未知字段 / 未知嵌套对象 / 缺字段：整帧保留。
                Classified::Unmapped
            }
        }
        "content_block_delta" => match string_at(event, &["delta", "type"]) {
            Some("text_delta") => Classified::TextDelta {
                message_id,
                text: string_at(event, &["delta", "text"]).unwrap_or_default().to_owned(),
            },
            Some("thinking_delta") => Classified::ReasoningDelta {
                message_id,
                text: string_at(event, &["delta", "thinking"]).unwrap_or_default().to_owned(),
            },
            // 完整输入由 `assistant` 快照承载；签名正文在 print 模式下本就为空。
            Some("input_json_delta") => {
                if is_known_skeleton(frame) {
                    Classified::Consumed
                } else {
                    Classified::Unmapped
                }
            }
            Some("signature_delta") => {
                if is_known_skeleton(frame) {
                    Classified::Consumed
                } else {
                    Classified::Unmapped
                }
            }
            // 未知 delta 子类型：不能假设已被表达，保留原始 JSON。
            _ => Classified::Unmapped,
        },
        // `message_start`（逐消息 `ttft_ms` / 初始 usage）、`message_delta`（逐消息用量、
        // `stop_details`）以及未知的 stream_event 类型：信息未被完整承载，保留原始 JSON。
        _ => Classified::Unmapped,
    }
}

// ---------------------------------------------------------------------------
// assistant / user 帧
// ---------------------------------------------------------------------------

fn classify_assistant(frame: &Value) -> Classified {
    let message_id = string_at(frame, &["message", "id"]).map(str::to_owned);
    let Some(content) = frame
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return Classified::Unmapped;
    };
    let mut blocks = Vec::new();
    let mut has_unknown = false;
    for block in content {
        match string_at(block, &["type"]) {
            Some("text") => {
                if let Some(text) = string_at(block, &["text"]) {
                    blocks.push(ContentBlock::Text(text.to_owned()));
                }
            }
            // thinking 块在 print 模式下正文被清空（只留 signature），正文已由
            // `thinking_delta` 增量表达，不作为统一事件。
            Some("thinking") => {}
            Some("tool_use") => {
                if let (Some(call_id), Some(tool)) = (string_at(block, &["id"]), string_at(block, &["name"])) {
                    blocks.push(ContentBlock::ToolUse {
                        call_id: call_id.to_owned(),
                        tool: tool.to_owned(),
                        input: block.get("input").cloned().unwrap_or_else(|| json!({})),
                    });
                } else {
                    // 形状不完整的 tool_use：无法安全映射。
                    has_unknown = true;
                }
            }
            // 未知内容块：整帧必须保留原始 JSON。
            _ => has_unknown = true,
        }
    }
    if blocks.is_empty() {
        // 没有任何可映射的统一内容（只有 thinking 块，或全部是未知块）。这类快照仍携带
        // 统一事件没有表达的信息（`thinking_duration_ms`、`thinking_display`、`signature`、
        // 逐消息 `usage` / `stop_reason`、`aborted` …），整帧原样保留，绝不当作「已完整
        // 表达」而丢弃（真实录制 `permission_allow.jsonl:14` 的 `thinking_duration_ms`
        // 曾在这里整帧消失）。
        return Classified::Unmapped;
    }
    Classified::AssistantContent {
        message_id,
        blocks,
        has_unknown,
    }
}

fn classify_user(frame: &Value) -> Classified {
    let Some(content) = frame
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return Classified::Unmapped;
    };
    let mut results = Vec::new();
    let mut has_unknown = false;
    for block in content {
        if string_at(block, &["type"]) != Some("tool_result") {
            has_unknown = true;
            continue;
        }
        let Some(call_id) = string_at(block, &["tool_use_id"]) else {
            has_unknown = true;
            continue;
        };
        results.push(ToolResultBlock {
            call_id: call_id.to_owned(),
            output: block.get("content").and_then(render_content),
            is_error: block.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    if results.is_empty() {
        // 纯文本 user 帧（例如中断回显）：完整保留原始 JSON。
        return Classified::Unmapped;
    }
    // 文件变更只从「已确认成功」的原生结果生成：整帧里任何一条工具结果标记为错误，
    // 或结果块数量与本帧的 `tool_use_result` 无法对应，都不产生 `FileChange`。
    let confirmed = results.len() == 1 && !results[0].is_error;
    let file_changes = if confirmed {
        file_changes(frame.get("tool_use_result"), &results[0].call_id, frame)
    } else {
        Vec::new()
    };
    Classified::ToolResults {
        results,
        has_unknown,
        file_changes,
    }
}

/// 从 `tool_use_result` 提取已确认的文件变更。
///
/// 只接受对象形状且 `type` 为 `create` / `update` / `delete`、`filePath` 为非空字符串的
/// 结果；其余（字符串错误信息、未知类型）都不产生 `FileChange`。调用方保证该帧的
/// 工具结果没有标记 `is_error`。
pub fn file_changes(value: Option<&Value>, call_id: &str, frame: &Value) -> Vec<FileChangeBlock> {
    let Some(Value::Object(map)) = value else {
        return Vec::new();
    };
    // 归属校验：结果帧的 `tool_result_meta`（若出现）必须指向同一个 tool_use_id。
    // 缺失时以工具结果块自己的 `tool_use_id` 为准（已由 classify_user 保证存在）。
    if let Some(meta) = frame.get("tool_result_meta").and_then(Value::as_array) {
        let mismatched = meta
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .any(|id| id != call_id);
        if mismatched {
            return Vec::new();
        }
    }
    let kind = match map.get("type").and_then(Value::as_str) {
        Some("create") => FileChangeKind::Add,
        Some("update") => FileChangeKind::Modify,
        Some("delete") => FileChangeKind::Delete,
        _ => return Vec::new(),
    };
    let Some(path) = map
        .get("filePath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    else {
        return Vec::new();
    };
    vec![FileChangeBlock {
        call_id: call_id.to_owned(),
        path: path.to_owned(),
        kind,
    }]
}

/// 工具结果的 `content` 可能是字符串，也可能是内容块数组。
fn render_content(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter(|block| string_at(block, &["type"]) == Some("text"))
                .filter_map(|block| string_at(block, &["text"]))
                .collect();
            if parts.is_empty() { None } else { Some(parts.join("")) }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 权限请求与审批建议
// ---------------------------------------------------------------------------

fn classify_control_request(frame: &Value) -> Classified {
    let request = match frame.get("request") {
        Some(request) => request,
        None => return Classified::Unmapped,
    };
    let Some("can_use_tool") = string_at(request, &["subtype"]) else {
        return Classified::Unmapped;
    };
    let (Some(request_id), Some(tool)) = (string_at(frame, &["request_id"]), string_at(request, &["tool_name"])) else {
        return Classified::Unmapped;
    };
    let suggestions = request
        .get("permission_suggestions")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Classified::PermissionAsk(Box::new(PermissionAsk {
        request_id: request_id.to_owned(),
        tool: tool.to_owned(),
        input: request.get("input").cloned().unwrap_or_else(|| json!({})),
        parsed_suggestions: parse_suggestions(&suggestions),
        suggestions,
        tool_use_id: string_at(request, &["tool_use_id"]).map(str::to_owned),
    }))
}

/// 原生审批建议的封闭形状（Claude Code 2.1.335 协议定义）。
///
/// 从 CLI 二进制中的协议定义确认：`type` 只有 `addRules` / `replaceRules` /
/// `removeRules` / `setMode` / `addDirectories` / `removeDirectories`；`destination`
/// 只有 `userSettings` / `projectSettings` / `localSettings` / `session` / `cliArg`；
/// `behavior` 只有 `allow` / `deny` / `ask`；`mode` 只有
/// `acceptEdits` / `auto` / `bypassPermissions` / `default` / `dontAsk` / `plan`。
///
/// 与 `skeleton` 一样，字段是形状见证：只用于反序列化校验，不参与业务计算。
#[allow(dead_code)]
mod suggestions {
    use serde::Deserialize;
    use serde_json::Value;

    #[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub enum Destination {
        UserSettings,
        ProjectSettings,
        LocalSettings,
        Session,
        CliArg,
    }

    #[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
    #[serde(rename_all = "lowercase")]
    pub enum Behavior {
        Allow,
        Deny,
        Ask,
    }

    #[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub enum Mode {
        AcceptEdits,
        Auto,
        BypassPermissions,
        Default,
        DontAsk,
        Plan,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Rule {
        #[serde(rename = "toolName")]
        pub tool_name: String,
        #[serde(rename = "ruleContent")]
        pub rule_content: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", deny_unknown_fields)]
    pub enum Suggestion {
        #[serde(rename = "addRules")]
        AddRules {
            rules: Vec<Rule>,
            behavior: Behavior,
            destination: Destination,
        },
        #[serde(rename = "replaceRules")]
        ReplaceRules {
            rules: Vec<Rule>,
            behavior: Behavior,
            destination: Destination,
        },
        #[serde(rename = "removeRules")]
        RemoveRules {
            rules: Vec<Rule>,
            behavior: Behavior,
            destination: Destination,
        },
        #[serde(rename = "setMode")]
        SetMode { mode: Mode, destination: Destination },
        #[serde(rename = "addDirectories")]
        AddDirectories {
            directories: Vec<String>,
            destination: Destination,
        },
        #[serde(rename = "removeDirectories")]
        RemoveDirectories {
            directories: Vec<String>,
            destination: Destination,
        },
    }

    impl Suggestion {
        pub fn destination(&self) -> Destination {
            match self {
                Suggestion::AddRules { destination, .. }
                | Suggestion::ReplaceRules { destination, .. }
                | Suggestion::RemoveRules { destination, .. }
                | Suggestion::SetMode { destination, .. }
                | Suggestion::AddDirectories { destination, .. }
                | Suggestion::RemoveDirectories { destination, .. } => *destination,
            }
        }

        /// 规则/目录类建议必须非空（CLI 侧同样拒绝空列表）。
        pub fn is_applicable(&self) -> bool {
            match self {
                Suggestion::AddRules { rules, .. }
                | Suggestion::ReplaceRules { rules, .. }
                | Suggestion::RemoveRules { rules, .. } => {
                    !rules.is_empty() && rules.iter().all(|rule| !rule.tool_name.is_empty())
                }
                Suggestion::AddDirectories { directories, .. } | Suggestion::RemoveDirectories { directories, .. } => {
                    !directories.is_empty() && directories.iter().all(|dir| !dir.is_empty())
                }
                Suggestion::SetMode { .. } => true,
            }
        }
    }

    pub fn parse(suggestions: &Value) -> Option<Vec<Suggestion>> {
        let array = suggestions.as_array()?;
        let mut parsed = Vec::with_capacity(array.len());
        for item in array {
            let suggestion: Suggestion = serde_json::from_value(item.clone()).ok()?;
            parsed.push(suggestion);
        }
        Some(parsed)
    }
}

/// 解析审批建议。任何一项严格解析失败 → [`SuggestionSet::Unsupported`]。
fn parse_suggestions(suggestions: &Value) -> SuggestionSet {
    if suggestions.as_array().is_some_and(Vec::is_empty) {
        return SuggestionSet::Empty;
    }
    let Some(parsed) = suggestions::parse(suggestions) else {
        return SuggestionSet::Unsupported;
    };
    if parsed.is_empty() {
        return SuggestionSet::Empty;
    }
    if !parsed.iter().all(suggestions::Suggestion::is_applicable) {
        return SuggestionSet::Unsupported;
    }
    let session_scoped = parsed
        .iter()
        .all(|suggestion| suggestion.destination() == suggestions::Destination::Session);
    SuggestionSet::Supported {
        items: suggestions.clone(),
        session_scoped,
    }
}

// ---------------------------------------------------------------------------
// 结果帧
// ---------------------------------------------------------------------------

/// Claude Code 2.1.335 的 `terminal_reason` 全集（协议定义）。
const TERMINAL_ABORTED: [&str; 2] = ["aborted_streaming", "aborted_tools"];

/// 该 `result` 能否**证明**回合是被中断结束的。
///
/// 必须正向证明，默认答案是「不能」：
///
/// - 只有 `is_error: true` + `subtype: "error_during_execution"` **且** `terminal_reason`
///   为 `aborted_streaming` / `aborted_tools` 算证明（真机中断收尾的形状，见
///   `interrupt.jsonl`）。
/// - 缺 `terminal_reason`、或取到其它值（`max_turns` / `api_error` / `blocking_limit` …）
///   都不算：那些情况下的 `error_during_execution` 与中断无关，宁可报 `Failed` 也不能
///   把普通失败伪装成用户取消。
fn proves_abort(subtype: Option<&str>, is_error: bool, terminal_reason: Option<&str>) -> bool {
    is_error
        && subtype == Some("error_during_execution")
        && terminal_reason.is_some_and(|reason| TERMINAL_ABORTED.contains(&reason))
}

fn classify_result(frame: &Value) -> Classified {
    let subtype = string_at(frame, &["subtype"]).map(str::to_owned);
    let is_error = frame.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    let interrupted = proves_abort(subtype.as_deref(), is_error, string_at(frame, &["terminal_reason"]));
    let outcome = if subtype.as_deref() == Some("success") && !is_error {
        ResultOutcome::Success
    } else {
        ResultOutcome::Failure
    };
    Classified::Result {
        outcome,
        subtype,
        usage: frame.get("usage").map(|usage| UsageInfo {
            input_tokens: u64_at(usage, "input_tokens"),
            output_tokens: u64_at(usage, "output_tokens"),
            cost_usd: frame.get("total_cost_usd").and_then(Value::as_f64),
        }),
        interrupted,
    }
}

pub(crate) fn string_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cursor = value;
    for key in path {
        cursor = cursor.get(*key)?;
    }
    cursor.as_str()
}

fn u64_at(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}
