//! Codex Adapter 与 SessionDriver。
//!
//! 每个会话一个 `codex app-server` 子进程（stdio JSON-RPC）。全部统一事件都由后台任务
//! （[`Pump`]）写出：命令、原生帧都走同一个 `select!`，因此「A 的 TurnEnd 先于 B 的
//! 任何事件」「每回合恰好一个 TurnEnd」由单写者保证。
//!
//! # 回合状态机
//!
//! 回合只有三个状态，全部由 [`Pump`] 独占持有与提交：
//!
//! | 状态 | 含义 | 允许的动作 |
//! | --- | --- | --- |
//! | 无回合 | 会话空闲 | `send` 开始新回合；`cancel` → `TurnNotRunning`/`NoActiveTurn` |
//! | `Running` | 回合进行中（原生 id 可能尚未到达） | `cancel`/`steer`/审批回应 |
//! | `Unwinding` | 已有取消事务，等待终态 | 追加取消等待者；拒绝 `steer` 与新回合 |
//!
//! 状态转移只有四条边，且都由同一处代码提交：
//!
//! 1. 无回合 → `Running`：`Cmd::StartTurn` 在**写请求之前**占住槽位（调用方 drop
//!    future 不会泄漏槽位）；`turn/start` 响应带来原生回合 id。
//! 2. `Running` → `Unwinding`：第一条 `Cmd::Cancel` 建立**唯一**的中断事务。之后的所有
//!    `cancel` 只往该事务追加等待者，永远不会再写第二个 `turn/interrupt`。
//! 3. `Unwinding` → 无回合：`turn/completed` 的终态提交。终态是唯一裁判：`interrupted`
//!    给全部等待者 `Ok(())`，`completed` 给 `TurnNotRunning`，`failed` 给结构化错误。
//! 4. 任意 → 无回合：`turn/start` 失败/超时、进程退出、会话关闭。统一走
//!    [`Pump::commit_turn_end`]，因此终止事件只有一个来源。
//!
//! 事务的等待者可以被逐个丢弃（调用方 drop 了 `cancel` 的 future），事务本身不受影响：
//! 它继续等 `turn/start` 响应、继续写 `turn/interrupt`、继续等终态。这就是「取消由同一个
//! 状态机提交」的含义。
//!
//! # 其它不变式
//!
//! - **入站只有一条有序队列**（见 [`crate::codex::native`]）：`turn/start` 响应、通知、
//!   EOF、写失败按到达顺序处理，失败绝不会抢在已排队的帧之前提交；
//! - 审批决议先写、后提交：写入回执成功后才发 `PermissionResolved` 并回复调用方；
//! - 审批请求的 `native` 来源就是收到的完整 RPC 信封（不包一层 Adapter 元数据）；
//!   被丢弃或迟到的服务端请求统一回 JSON-RPC 错误，不会静默消失。

use crate::codex::mapping::{Approval, MappedFrame, PROVIDER, map_frame};
use crate::codex::native::{CodexIncoming, Connection, QueuedFrame, RpcError};
use crate::codex::types::{
    AskForApproval, ClientInfo, InitializeCapabilities, InitializeParams, SandboxMode, SandboxPolicy, ThreadInfo,
    ThreadResumeParams, ThreadStartParams, TurnInterruptParams, TurnStartParams, TurnSteerParams, UserInput, Version,
};
use crate::session::SessionDriver;
use crate::stream::{EventChannel, StreamControl};
use crate::{
    AdapterEvent, Capabilities, Capability, NativeEvent, ProviderAdapter, ProviderError, Session, SessionContext,
    TurnInput,
};
use async_trait::async_trait;
use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
use regia_protocol::ids::{NativeSessionId, PermissionRequestId, TurnId};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

fn permission_session_policy(mode: Option<&str>) -> Result<Option<(AskForApproval, SandboxMode)>, ProviderError> {
    Ok(match mode {
        None | Some("default") => None,
        Some("read-only") => Some((AskForApproval::Never, SandboxMode::ReadOnly)),
        Some("ask") => Some((AskForApproval::OnRequest, SandboxMode::WorkspaceWrite)),
        Some("auto-edit") => Some((AskForApproval::Never, SandboxMode::WorkspaceWrite)),
        Some("full-access") => Some((AskForApproval::Never, SandboxMode::DangerFullAccess)),
        Some(_) => {
            return Err(ProviderError::UnsupportedWithReason {
                capability: Capability::PermissionRequests,
                reason: "unknown_permission_mode".into(),
            });
        }
    })
}

/// 默认客户端名（`initialize.clientInfo.name`）。
const CLIENT_NAME: &str = "regia";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// `close()` 等待后台任务收尾的上限；超过后强制回收子进程。
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// 初始化时声明不接收的通知：服务端自身的运维噪声（MCP 启动状态、hook 进度、远程控制、
/// 账号变化、警告等），与对话无关。让服务端根本不发送，而不是由我们丢弃。其余不认识的
/// 帧仍会作为 `NativeEvent` 保留。
fn opted_out_notifications() -> Vec<String> {
    [
        "thread/status/changed",
        "thread/readState/changed",
        "thread/name/updated",
        "thread/section/changed",
        "thread/attachment/updated",
        "thread/goal/updated",
        "thread/prediction/updated",
        "thread/goal/cleared",
        "thread/queue/changed",
        "thread/settings/updated",
        "thread/environment/connected",
        "thread/environment/disconnected",
        "thread/compacted",
        "mcpServer/startupStatus/updated",
        "mcpServer/oauthLogin/completed",
        "mcpServer/event/stream/notification",
        "account/updated",
        "account/login/completed",
        "account/rateLimits/updated",
        "account/gatewayOAuth/changed",
        "remoteControl/status/changed",
        "hook/started",
        "hook/completed",
        "warning",
        "guardianWarning",
        "deprecationNotice",
        "configWarning",
        "turn/moderationMetadata",
        "model/safetyBuffering/updated",
        "model/rerouted",
        "model/verification",
        "app/list/updated",
        "skills/changed",
        "project/changed",
        "plugin/installed",
        "item/autoApprovalReview/started",
        "item/autoApprovalReview/completed",
        "autoApprovalReview/strictReviewRequired",
        "thread/realtime/started",
        "thread/realtime/closed",
        "thread/realtime/error",
        "thread/realtime/itemAdded",
        "thread/realtime/itemStarted",
        "thread/realtime/itemCompleted",
        "thread/realtime/transcriptDelta",
        "thread/realtime/transcriptDone",
        "thread/realtime/transcriptDeltaDone",
        "thread/realtime/outputAudioDelta",
        "thread/realtime/sdp",
        "process/outputDelta",
        "process/exited",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// Adapter 配置。
///
/// `approval_policy` 与 `sandbox` 默认是 `None`：**不发送**给服务端，沿用用户 Codex 自身的
/// 配置（PRD：Regia 不做额外权限管理）。只有会话配置显式指定时才发送。
#[derive(Debug, Clone)]
pub struct CodexConfig {
    /// `codex` 可执行文件（默认取 `REGIA_CODEX_BIN`，否则 `codex`）。
    pub program: String,
    /// 插在程序名之后、`app-server` 之前的参数（脚本化测试入口用）。
    pub args: Vec<String>,
    /// `thread/start` 的模型覆盖；`None` 表示用用户配置。
    pub model: Option<String>,
    /// 审批策略；`None` 表示沿用用户配置。
    pub approval_policy: Option<AskForApproval>,
    /// 沙箱模式；`None` 表示沿用用户配置。
    pub sandbox: Option<SandboxMode>,
    /// 单次 JSON-RPC 请求（`turn/start`、`turn/interrupt`、`turn/steer`）的等待上限。
    pub request_timeout: Duration,
    /// **单帧**写入 stdout 的上限。超过即让连接进入统一失败收尾。
    pub write_timeout: Duration,
    /// 取消后等待服务端确认终态的上限。
    pub cancel_confirm_timeout: Duration,
    /// 测试钩子：首个文本增量后立刻杀掉子进程（复现「进程崩溃」契约场景）。
    pub kill_after_first_delta: bool,
    /// 已验证的 Codex 版本（[`CodexAdapter::probe`] 的结果）；`None` 时在握手响应里解析。
    pub version: Option<Version>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            program: std::env::var("REGIA_CODEX_BIN").unwrap_or_else(|_| "codex".to_owned()),
            args: Vec::new(),
            model: None,
            approval_policy: None,
            sandbox: None,
            request_timeout: Duration::from_secs(120),
            write_timeout: Duration::from_secs(30),
            cancel_confirm_timeout: Duration::from_secs(30),
            kill_after_first_delta: false,
            version: None,
        }
    }
}

/// 进程内独占租约：同一原生线程同一时刻只允许一个活跃会话，避免两个 Adapter
/// 同时驱动同一条 Codex 线程。
fn leases() -> &'static Mutex<HashMap<String, u64>> {
    static LEASES: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    LEASES.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_LEASE: AtomicU64 = AtomicU64::new(1);

fn acquire_lease(id: &NativeSessionId) -> Option<u64> {
    let token = NEXT_LEASE.fetch_add(1, Ordering::Relaxed);
    let mut map = leases().lock().expect("codex lease map poisoned");
    if map.contains_key(&id.0) {
        return None;
    }
    map.insert(id.0.clone(), token);
    Some(token)
}

fn release_lease(id: &NativeSessionId, token: u64) {
    let mut map = leases().lock().expect("codex lease map poisoned");
    if map.get(&id.0) == Some(&token) {
        map.remove(&id.0);
    }
}

/// RAII 租约：无论从哪条路径离开（含调用方取消 / 会话构建失败），租约都会释放。
#[derive(Debug)]
struct Lease {
    id: NativeSessionId,
    token: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        release_lease(&self.id, self.token);
    }
}

/// 按版本声明能力：只有已验证版本（>= 0.169.0）才声明 `steering`。
fn capabilities_for(version: Option<Version>) -> Capabilities {
    let mut caps = vec![
        Capability::Resume,
        Capability::Cancel,
        Capability::PermissionRequests,
        Capability::Reasoning,
        Capability::Usage,
    ];
    if version.is_some_and(Version::supports_steering) {
        caps.push(Capability::Steering);
    }
    Capabilities::new(caps)
}

/// Codex App Server Adapter。
#[derive(Debug, Clone, Default)]
pub struct CodexAdapter {
    config: CodexConfig,
    /// `probe()` / 握手解析到的版本；`config.version` 优先。
    version: Arc<Mutex<Option<Version>>>,
    processes: Arc<crate::process::ProcessRegistry>,
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config(config: CodexConfig) -> Self {
        Self {
            config,
            version: Arc::new(Mutex::new(None)),
            processes: Arc::default(),
        }
    }

    pub fn config(&self) -> &CodexConfig {
        &self.config
    }

    /// 已知版本：配置显式给出的优先，其次是 `probe()` / 握手解析到的。
    pub fn version(&self) -> Option<Version> {
        self.config
            .version
            .or_else(|| *self.version.lock().expect("codex version poisoned"))
    }

    /// 能力集（按版本决定是否声明 `steering`）：
    ///
    /// - `resume`：`thread/resume`，实测可跨进程恢复上下文；
    /// - `cancel`：`turn/interrupt`，实测终态为 `interrupted`；
    /// - `steering`：`turn/steer` 带 `expectedTurnId` 前置条件，仅在已验证版本
    ///   `>= 0.169.0` 时声明（版本未知或更旧时不声明，调用返回 `unsupported`）；
    /// - `permission_requests`：三个 `requestApproval` 请求；
    /// - `reasoning`：`item/reasoning/*Delta`；
    /// - `usage`：`thread/tokenUsage/updated`；
    /// - 不声明 `mcp_injection`：Codex 的 MCP 配置来自用户 `config.toml`，本 Adapter
    ///   不注入，以免改动全局配置。
    pub fn capabilities(&self) -> Capabilities {
        capabilities_for(self.version())
    }
}

#[async_trait]
impl ProviderAdapter for CodexAdapter {
    fn id(&self) -> &'static str {
        PROVIDER
    }

    fn capabilities(&self) -> Capabilities {
        CodexAdapter::capabilities(self)
    }

    async fn shutdown(&self) {
        self.processes.shutdown().await;
    }

    async fn probe(&self) -> Result<Option<String>, ProviderError> {
        let output = tokio::process::Command::new(&self.config.program)
            .args(&self.config.args)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|err| ProviderError::Unavailable {
                detail: format!("failed to run `{} --version`: {err}", self.config.program),
            })?;
        if !output.status.success() {
            return Err(ProviderError::Unavailable {
                detail: format!("`{} --version` exited with {}", self.config.program, output.status),
            });
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if let Some(version) = Version::parse(&text) {
            *self.version.lock().expect("codex version poisoned") = Some(version);
        }
        Ok(Some(text))
    }

    async fn models(&self) -> Vec<regia_protocol::methods::ProviderModel> {
        let fallback = || {
            vec![regia_protocol::methods::ProviderModel {
                id: "gpt-6.2-sol".into(),
                display_name: None,
                is_default: false,
                hidden: false,
                efforts: ["low", "medium", "high", "xhigh"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                default_effort: None,
            }]
        };
        let Ok(cwd) = std::env::current_dir() else {
            return fallback();
        };
        let Ok((connection, incoming)) = self.connect(&SessionContext::new(cwd)) else {
            return fallback();
        };
        let mut skipped = Vec::new();
        let result = async {
            let (_, mut incoming) = self.handshake(&connection, incoming, &mut skipped).await?;
            let mut cursor: Option<String> = None;
            let mut models = Vec::new();
            for _ in 0..10 {
                let params = json!({"limit": 100, "cursor": cursor, "includeHidden": true});
                let (response, next) = request_routed(
                    connection.clone(),
                    incoming,
                    &mut skipped,
                    "model/list",
                    &params,
                    self.config.request_timeout,
                    None,
                )
                .await?;
                incoming = next;
                if let Some(data) = response.result.get("data").and_then(Value::as_array) {
                    for entry in data {
                        if let Some(id) = entry.get("model").and_then(Value::as_str) {
                            models.push(regia_protocol::methods::ProviderModel {
                                id: id.into(),
                                display_name: entry.get("displayName").and_then(Value::as_str).map(str::to_owned),
                                is_default: entry.get("isDefault").and_then(Value::as_bool).unwrap_or(false),
                                hidden: entry.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                                efforts: entry
                                    .get("supportedReasoningEfforts")
                                    .and_then(Value::as_array)
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|effort| {
                                        effort.get("reasoningEffort").and_then(Value::as_str).map(str::to_owned)
                                    })
                                    .collect(),
                                default_effort: entry
                                    .get("defaultReasoningEffort")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            });
                        }
                    }
                }
                cursor = response
                    .result
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            Ok::<_, ProviderError>(models)
        }
        .await;
        connection.shutdown().await;
        result.ok().filter(|models| !models.is_empty()).unwrap_or_else(fallback)
    }

    async fn start_session(&self, ctx: SessionContext) -> Result<Session, ProviderError> {
        if !ctx.cwd.is_dir() {
            return Err(ProviderError::Unavailable {
                detail: format!("cwd is not a directory: {}", ctx.cwd.display()),
            });
        }
        let permission = permission_session_policy(ctx.permission_mode.as_deref())?;
        let (connection, incoming) = self.connect(&ctx)?;
        let mut skipped = Vec::new();
        let (init, incoming) = match self.handshake(&connection, incoming, &mut skipped).await {
            Ok(init) => init,
            Err(err) => {
                connection.shutdown().await;
                return Err(err);
            }
        };
        let version = self.note_version(&init);
        let params = ThreadStartParams {
            cwd: ctx.cwd.to_string_lossy().into_owned(),
            ephemeral: None,
            approval_policy: permission.map(|p| p.0).or(self.config.approval_policy),
            approvals_reviewer: permission.map(|_| "user".into()),
            sandbox: permission.map(|p| p.1).or(self.config.sandbox),
            model: ctx.model.clone().or_else(|| self.config.model.clone()),
            base_instructions: None,
            developer_instructions: None,
        };
        let (response, incoming) = match request_routed(
            connection.clone(),
            incoming,
            &mut skipped,
            "thread/start",
            &params,
            self.config.request_timeout,
            None,
        )
        .await
        {
            Ok(pair) => pair,
            Err(err) => {
                connection.shutdown().await;
                return Err(err);
            }
        };
        let thread = match parse_thread(&response.result, "thread/start") {
            Ok(thread) => thread,
            Err(err) => {
                connection.shutdown().await;
                return Err(err);
            }
        };
        let native_id = NativeSessionId(thread.id.clone());
        let Some(token) = acquire_lease(&native_id) else {
            connection.shutdown().await;
            return Err(ProviderError::SessionBusy {
                native_session_id: native_id.0,
            });
        };
        let lease = Lease {
            id: native_id.clone(),
            token,
        };
        Ok(self.build_session(
            ctx,
            connection,
            incoming,
            skipped,
            native_id,
            lease,
            version,
            response.raw,
        ))
    }

    async fn resume_session(&self, ctx: SessionContext) -> Result<Session, ProviderError> {
        if !self.capabilities().contains(Capability::Resume) {
            return Err(ProviderError::Unsupported {
                capability: Capability::Resume,
            });
        }
        let Some(id) = ctx.resume.clone() else {
            return Err(crate::adapter::missing_resume_id());
        };
        if !ctx.cwd.is_dir() {
            return Err(ProviderError::Unavailable {
                detail: format!("cwd is not a directory: {}", ctx.cwd.display()),
            });
        }
        // 先占住请求的线程 id，防止同一线程被并发恢复；返回的 id 不同时改持返回的 id。
        let Some(token) = acquire_lease(&id) else {
            return Err(ProviderError::SessionBusy {
                native_session_id: id.clone().0,
            });
        };
        let mut lease = Lease { id, token };
        let permission = permission_session_policy(ctx.permission_mode.as_deref())?;
        let (connection, incoming) = self.connect(&ctx)?;
        let mut skipped = Vec::new();
        let (init, mut incoming) = match self.handshake(&connection, incoming, &mut skipped).await {
            Ok(init) => init,
            Err(err) => {
                connection.shutdown().await;
                return Err(err);
            }
        };
        let version = self.note_version(&init);
        let mut permission = permission;
        let mut reviewer = permission.map(|_| "user".to_owned());
        if ctx.permission_mode.as_deref() == Some("default") {
            let defaults = ThreadStartParams {
                cwd: ctx.cwd.to_string_lossy().into_owned(),
                ephemeral: Some(true),
                approval_policy: None,
                approvals_reviewer: None,
                sandbox: None,
                model: None,
                base_instructions: None,
                developer_instructions: None,
            };
            let (response, next) = match request_routed(
                connection.clone(),
                incoming,
                &mut skipped,
                "thread/start",
                &defaults,
                self.config.request_timeout,
                None,
            )
            .await
            {
                Ok(pair) => pair,
                Err(error) => {
                    connection.shutdown().await;
                    return Err(error);
                }
            };
            incoming = next;
            let approval = serde_json::from_value::<AskForApproval>(
                response.result.get("approvalPolicy").cloned().unwrap_or(Value::Null),
            );
            let sandbox = match response.result.pointer("/sandbox/type").and_then(Value::as_str) {
                Some("readOnly") => Some(SandboxMode::ReadOnly),
                Some("workspaceWrite") => Some(SandboxMode::WorkspaceWrite),
                Some("dangerFullAccess") => Some(SandboxMode::DangerFullAccess),
                _ => None,
            };
            match (approval, sandbox) {
                (Ok(approval), Some(sandbox)) => permission = Some((approval, sandbox)),
                _ => {
                    connection.shutdown().await;
                    return Err(ProviderError::UnsupportedWithReason {
                        capability: Capability::PermissionRequests,
                        reason: "unsupported_default_permission_policy".into(),
                    });
                }
            }
            reviewer = response
                .result
                .get("approvalsReviewer")
                .and_then(Value::as_str)
                .filter(|value| matches!(*value, "user" | "auto_review" | "guardian_subagent"))
                .map(str::to_owned);
            if reviewer.is_none() {
                connection.shutdown().await;
                return Err(ProviderError::UnsupportedWithReason {
                    capability: Capability::PermissionRequests,
                    reason: "unsupported_default_approval_reviewer".into(),
                });
            }
        }
        let params = ThreadResumeParams {
            thread_id: lease.id.0.clone(),
            exclude_turns: false,
            cwd: Some(ctx.cwd.to_string_lossy().into_owned()),
            approval_policy: permission.map(|p| p.0).or(self.config.approval_policy),
            approvals_reviewer: reviewer,
            sandbox: permission.map(|p| p.1).or(self.config.sandbox),
            model: ctx.model.clone().or_else(|| self.config.model.clone()),
        };
        let (response, incoming) = match request_routed(
            connection.clone(),
            incoming,
            &mut skipped,
            "thread/resume",
            &params,
            self.config.request_timeout,
            Some(lease.id.clone()),
        )
        .await
        {
            Ok(pair) => pair,
            Err(err) => {
                connection.shutdown().await;
                return Err(err);
            }
        };
        let thread = match parse_thread(&response.result, "thread/resume") {
            Ok(thread) => thread,
            Err(err) => {
                connection.shutdown().await;
                return Err(err);
            }
        };
        // 以服务端返回的 id 为准（正常应与请求一致）；不同时改持返回 id 的租约。
        let native_id = NativeSessionId(thread.id.clone());
        if native_id != lease.id {
            let Some(new_token) = acquire_lease(&native_id) else {
                connection.shutdown().await;
                return Err(ProviderError::SessionBusy {
                    native_session_id: native_id.0,
                });
            };
            let old = std::mem::replace(
                &mut lease,
                Lease {
                    id: native_id.clone(),
                    token: new_token,
                },
            );
            // 释放请求 id 的租约；`old` 在这里 drop。
            drop(old);
        }
        Ok(self.build_session(
            ctx,
            connection,
            incoming,
            skipped,
            native_id,
            lease,
            version,
            response.raw,
        ))
    }
}

impl CodexAdapter {
    /// 解析并缓存版本（配置显式给出时不覆盖）。
    fn note_version(&self, init_result: &Value) -> Option<Version> {
        let parsed = init_result
            .get("userAgent")
            .and_then(Value::as_str)
            .and_then(Version::parse);
        if let Some(version) = parsed {
            let mut slot = self.version.lock().expect("codex version poisoned");
            if slot.is_none() {
                *slot = Some(version);
            }
        }
        self.version()
    }

    fn connect(
        &self,
        ctx: &SessionContext,
    ) -> Result<(Arc<Connection>, mpsc::UnboundedReceiver<QueuedFrame>), ProviderError> {
        self.processes.spawn(|registration_token| {
            let (connection, incoming) = Connection::spawn(
                &self.config.program,
                &self.config.args,
                &ctx.cwd,
                &ctx.env,
                self.config.write_timeout,
                Arc::downgrade(&self.processes),
                registration_token,
            )?;
            let pid = connection.pid();
            let owned = connection.clone();
            let cleanup = Arc::new(move || {
                let connection = owned.clone();
                Box::pin(async move {
                    let _ = connection.force_terminate().await;
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            });
            Ok((pid, cleanup, (connection, incoming)))
        })
    }

    /// 握手：`initialize` 请求 + `initialized` 通知。返回 `initialize` 的结果帧。
    ///
    /// 期间收到的其它帧（例如配置警告）按到达顺序交给 `skipped`，随后作为会话缓冲帧的
    /// 前缀保留，不会丢失。
    async fn handshake(
        &self,
        connection: &Arc<Connection>,
        incoming: mpsc::UnboundedReceiver<QueuedFrame>,
        skipped: &mut Vec<QueuedFrame>,
    ) -> Result<(Value, mpsc::UnboundedReceiver<QueuedFrame>), ProviderError> {
        let params = InitializeParams {
            client_info: ClientInfo {
                name: CLIENT_NAME.to_owned(),
                version: CLIENT_VERSION.to_owned(),
                title: None,
            },
            capabilities: Some(InitializeCapabilities {
                experimental_api: false,
                opt_out_notification_methods: Some(opted_out_notifications()),
            }),
        };
        let (response, incoming) = request_routed(
            connection.clone(),
            incoming,
            skipped,
            "initialize",
            &params,
            self.config.request_timeout,
            None,
        )
        .await?;
        let frame = json!({"jsonrpc": "2.0", "method": "initialized", "params": null});
        connection.write_frame(frame).await?;
        Ok((response.result, incoming))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_session(
        &self,
        ctx: SessionContext,
        connection: Arc<Connection>,
        incoming: mpsc::UnboundedReceiver<QueuedFrame>,
        skipped: Vec<QueuedFrame>,
        native_id: NativeSessionId,
        lease: Lease,
        version: Option<Version>,
        thread_response: Value,
    ) -> Session {
        let (channel, stream) = EventChannel::pair();
        connection.attach_channel(channel.clone());
        let control = stream.control();
        let shared = Arc::new(Mutex::new(Shared {
            native_id: Some(native_id.clone()),
            stopped: false,
        }));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        // 会话建立时就已知原生线程 id：立即发出会话级事件。
        // `native` 就是服务端实际发出的 `thread/start` / `thread/resume` 响应帧（含 `id`
        // 与信封），不重建、不包装。
        let completed_native = thread_response
            .pointer("/result/thread/turns")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|turn| turn.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        channel.send(AdapterEvent::native_session_assigned(
            native_id.clone(),
            PROVIDER,
            thread_response,
        ));

        let buffer: VecDeque<QueuedFrame> = skipped.into();
        let pump = Pump {
            connection: connection.clone(),
            channel: channel.clone(),
            control: control.clone(),
            shared: shared.clone(),
            kill_after_first_delta: self.config.kill_after_first_delta,
            request_timeout: self.config.request_timeout,
            cancel_confirm_timeout: self.config.cancel_confirm_timeout,
            buffer,
            lease: Some(lease),
            turn: None,
            completed_native,
            pending: HashMap::new(),
            pending_requests: HashMap::new(),
            deadlines: Vec::new(),
            cancel_deadline: None,
            deferred_steers: Vec::new(),
            terminal: None,
        };
        let handle = tokio::spawn(async move { pump.run(incoming, cmd_rx).await });

        let driver = Arc::new(CodexSession {
            shared,
            connection,
            cmd_tx,
            control: control.clone(),
            handle: Mutex::new(Some(handle)),
            capabilities: capabilities_for(version),
        });
        Session::new(driver, stream.with_provider(PROVIDER), ctx.cwd)
    }
}

fn parse_thread(result: &Value, method: &str) -> Result<ThreadInfo, ProviderError> {
    serde_json::from_value::<crate::codex::types::ThreadStartResponse>(result.clone())
        .map(|r| r.thread)
        .map_err(|err| ProviderError::Internal {
            detail: format!("unexpected `{method}` response: {err}"),
        })
}

/// 发送一个请求并等待它的响应：中间的其它帧按到达顺序放进 `skipped`。
///
/// 只在 Pump 启动前使用（握手、`thread/start`、`thread/resume`）；Pump 启动后所有帧
/// 都由 Pump 按到达顺序处理。
///
/// **超时覆盖「写入 + 等待响应」全程**：写不出去（管道阻塞）同样是失败，不能让握手在
/// 没有上限的写回执上无限等待。
/// 队列终态的解释文本：握手/恢复阶段用它给出结构化错误（终态本身不驱动状态机）。
fn terminal_detail(frame: &CodexIncoming, method: &str) -> String {
    match frame {
        CodexIncoming::Broken { reason } => {
            format!("codex app-server failed before answering `{method}`: {reason}")
        }
        _ => format!("codex app-server exited before answering `{method}`"),
    }
}

/// 一个请求的响应：解析用的 `result` 与**收到的完整帧**（含 `id` 与信封）。
///
/// 统一事件的 `native` 必须是后者：`NativeSessionAssigned` 的来源就是服务端实际发出的
/// `thread/start` / `thread/resume` 响应，不重建、不包装。
#[derive(Debug, Clone)]
struct RoutedResponse {
    result: Value,
    raw: Value,
}

async fn request_routed<T: serde::Serialize>(
    connection: Arc<Connection>,
    mut incoming: mpsc::UnboundedReceiver<QueuedFrame>,
    skipped: &mut Vec<QueuedFrame>,
    method: &str,
    params: &T,
    timeout: Duration,
    resume_id: Option<NativeSessionId>,
) -> Result<(RoutedResponse, mpsc::UnboundedReceiver<QueuedFrame>), ProviderError> {
    let params = serde_json::to_value(params).map_err(ProviderError::internal)?;
    let id = connection.allocate_id();
    let frame = connection.request_frame(method, id, params);
    let deadline = Instant::now() + timeout;
    let expired = || ProviderError::Internal {
        detail: format!("codex `{method}` timed out after {timeout:?}"),
    };
    match tokio::time::timeout_at(deadline, connection.write_frame(frame)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err),
        Err(_) => return Err(expired()),
    }
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(expired());
        }
        let next = match tokio::time::timeout_at(deadline, incoming.recv()).await {
            // 进程在响应前退出，或写入已失败。
            Ok(None) => {
                return Err(ProviderError::Unavailable {
                    detail: format!("codex app-server exited before answering `{method}`"),
                });
            }
            Err(_) => return Err(expired()),
            // 队列终态：此后再没有帧，请求不可能有响应。
            Ok(Some(frame)) if frame.is_terminal() => {
                return Err(ProviderError::Unavailable {
                    detail: terminal_detail(&frame, method),
                });
            }
            Ok(Some(frame)) => frame,
        };
        if matches!(&*next, CodexIncoming::Response { id: got, .. } if got.as_i64() == Some(id)) {
            let next = next.into_frame();
            match next {
                CodexIncoming::Response {
                    id: got,
                    result,
                    error,
                    raw,
                } if got.as_i64() == Some(id) => {
                    if let Some(error) = error {
                        let rpc = RpcError::from_value(&error);
                        return Err(resume_error(method, rpc, resume_id.clone()));
                    }
                    return Ok((
                        RoutedResponse {
                            result: result.unwrap_or(Value::Null),
                            raw,
                        },
                        incoming,
                    ));
                }
                _ => unreachable!(),
            }
        } else {
            let other = next;
            if std::env::var_os("REGIA_CODEX_TRACE").is_some() {
                eprintln!("[codex pre-pump] {}", other.raw().cloned().unwrap_or(Value::Null));
            }
            skipped.push(other);
        }
    }
}

/// 把 RPC 错误映射为 Provider 错误。
///
/// 只有 `thread/resume` 明确回「找不到线程」才是 `UnknownSession`（并带上被请求的 id）；
/// 超时、进程退出等按来源报错（`Internal` / `Unavailable`），不能被误报成「会话不存在」。
fn resume_error(method: &str, rpc: RpcError, resume_id: Option<NativeSessionId>) -> ProviderError {
    if method == "thread/resume"
        && is_not_found(&rpc)
        && let Some(id) = resume_id
    {
        return ProviderError::UnknownSession {
            native_session_id: id.0,
        };
    }
    ProviderError::Internal {
        detail: rpc.to_string(),
    }
}

fn is_not_found(rpc: &RpcError) -> bool {
    let message = rpc.message.to_ascii_lowercase();
    message.contains("not found") || message.contains("no rollout") || message.contains("unknown thread")
}

/// 会话共享状态：只放驱动侧需要只读观察的字段。
///
/// 回合、审批、取消事务全部由 [`Pump`] 独占（单写者），因此这里没有可变状态需要协调。
#[derive(Debug)]
struct Shared {
    native_id: Option<NativeSessionId>,
    /// 子进程已退出或会话已关闭。
    stopped: bool,
}

#[derive(Debug)]
struct PendingPermission {
    native_turn: String,
    rpc_id: Value,
    approval: Approval,
}

/// 正在等待响应的 JSON-RPC 请求。
#[derive(Debug)]
enum PendingRequest {
    TurnStart {
        local: TurnId,
        reply: Option<oneshot::Sender<Result<(), ProviderError>>>,
    },
    /// `turn/interrupt`：回应只用于推进取消事务，不直接回复调用方。
    Interrupt,
    Steer {
        local: TurnId,
        reply: oneshot::Sender<Result<(), ProviderError>>,
    },
}

/// 驱动 → 后台任务的命令。所有跨临界区的动作都由 Pump 串行执行。
#[derive(Debug)]
enum Cmd {
    StartTurn {
        local: TurnId,
        input: TurnInput,
        reply: oneshot::Sender<Result<(), ProviderError>>,
    },
    /// 取消。目标校验、中断事务与终态裁决全部在 Pump 内完成。
    Cancel {
        target: Option<TurnId>,
        reply: oneshot::Sender<Result<(), ProviderError>>,
    },
    Steer {
        expected: TurnId,
        text: String,
        reply: oneshot::Sender<Result<(), ProviderError>>,
    },
    RespondPermission {
        request_id: PermissionRequestId,
        decision: PermissionDecision,
        reply: oneshot::Sender<Result<(), ProviderError>>,
    },
    Close,
}

/// 会话驱动。
#[derive(Debug)]
struct CodexSession {
    shared: Arc<Mutex<Shared>>,
    connection: Arc<Connection>,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    control: StreamControl,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    capabilities: Capabilities,
}

impl CodexSession {
    fn command(&self, cmd: Cmd) -> Result<(), ProviderError> {
        self.cmd_tx.send(cmd).map_err(|_| ProviderError::Unavailable {
            detail: "codex session task has stopped".to_owned(),
        })
    }

    /// 提交命令并等待它的结果；Pump 已退出时给出结构化错误。
    async fn ask(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<(), ProviderError>>) -> Cmd,
    ) -> Result<(), ProviderError> {
        let (tx, rx) = oneshot::channel();
        self.command(make(tx))?;
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(ProviderError::Unavailable {
                detail: "codex session task stopped before answering".to_owned(),
            }),
        }
    }
}

#[async_trait]
impl SessionDriver for CodexSession {
    fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    fn native_session_id(&self) -> Option<NativeSessionId> {
        self.shared.lock().expect("codex state poisoned").native_id.clone()
    }

    async fn send(&self, turn_id: TurnId, input: TurnInput) -> Result<(), ProviderError> {
        // 启动事务属于 Pump：即使调用方 drop 了这个 future，回合槽位不会泄漏。
        self.ask(|reply| Cmd::StartTurn {
            local: turn_id,
            input,
            reply,
        })
        .await
    }

    async fn cancel(&self, turn_id: Option<TurnId>) -> Result<(), ProviderError> {
        // 取消事务属于 Pump：调用方 drop 这个 future 不会撤销中断，也不会让并发取消分裂。
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Cmd::Cancel {
                target: turn_id,
                reply: tx,
            })
            .map_err(|_| ProviderError::CancelNotRegistered {
                detail: "codex session task has stopped".to_owned(),
            })?;
        rx.await.unwrap_or_else(|_| {
            Err(ProviderError::Unavailable {
                detail: "codex session task stopped before answering".to_owned(),
            })
        })
    }

    async fn steer(&self, expected_turn: TurnId, input: TurnInput) -> Result<(), ProviderError> {
        self.ask(|reply| Cmd::Steer {
            expected: expected_turn,
            text: input.text,
            reply,
        })
        .await
    }

    async fn respond_permission(
        &self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError> {
        self.ask(|reply| Cmd::RespondPermission {
            request_id,
            decision,
            reply,
        })
        .await
    }

    async fn force_terminate(&self) -> Result<(), ProviderError> {
        self.control.request_close();
        self.connection.force_terminate().await
    }

    async fn close(&self) -> Result<(), ProviderError> {
        {
            let mut state = self.shared.lock().expect("codex state poisoned");
            state.stopped = true;
        }
        let _ = self.cmd_tx.send(Cmd::Close);
        self.control.request_close();
        let handle = self.handle.lock().expect("codex handle poisoned").take();
        if let Some(handle) = handle {
            // Pump 会先发出终止事件再释放发送端；等待有上限，超时强杀。
            if tokio::time::timeout(CLOSE_TIMEOUT, handle).await.is_err() {
                self.connection.kill().await;
            }
        }
        self.connection.reap(true).await
    }
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        // 只请求关闭：Pump 先发出终止事件、回收子进程，再释放发送端。
        self.control.request_close();
        let _ = self.cmd_tx.send(Cmd::Close);
    }
}

/// 回合所处的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// 进行中。
    Running,
    /// 已有取消事务，等待终态。
    Unwinding,
}

/// 回合状态：槽位、原生 id、取消事务。
#[derive(Debug)]
struct TurnState {
    local: TurnId,
    /// Codex 的原生回合 id；`turn/start` 响应到达前为 `None`。
    native: Option<String>,
    phase: Phase,
    /// 唯一的取消事务；同一回合的所有等待者共享它。
    cancel: Option<CancelTx>,
    /// 已写过 `turn/interrupt`（避免与 `turn/start` 响应竞争时重复发送）。
    interrupt_sent: bool,
    /// 终态已到但还不能提交：`interrupted` 需要与「中断被服务端接受」的回执共同裁决。
    /// 回执到达才提交 `TurnEnd`；回执之前 EOF/关闭 → `Error + Failed`。
    deferred_end: Option<DeferredEnd>,
}

/// 等待中断回执后才能提交的终态。
#[derive(Debug)]
struct DeferredEnd {
    native: String,
    outcome: TurnOutcome,
    reason: Option<String>,
    raw: Value,
}

/// 原生回合 id 未就绪时暂存的 steer：`(本地回合, 文本, 回复通道)`。
type DeferredSteer = (TurnId, String, oneshot::Sender<Result<(), ProviderError>>);

/// 一次取消事务：一个回合最多一个，携带全部等待者。
#[derive(Debug)]
struct CancelTx {
    waiters: Vec<oneshot::Sender<Result<(), ProviderError>>>,
    /// 服务端对 `turn/interrupt` 的结论（`None` = 尚无结论）。
    rpc: Option<RpcVerdict>,
}

/// `turn/interrupt` 的服务端结论。
#[derive(Debug, Clone)]
enum RpcVerdict {
    Accepted,
    /// 回合已经结束（`no active turn`）：不是错误，等终态裁决。
    NotRunning,
    Rejected(ProviderError),
}

impl CancelTx {
    fn new(reply: oneshot::Sender<Result<(), ProviderError>>) -> Self {
        Self {
            waiters: vec![reply],
            rpc: None,
        }
    }

    fn add(&mut self, reply: oneshot::Sender<Result<(), ProviderError>>) {
        self.waiters.push(reply);
    }

    /// 把同一个结论交给全部等待者（等待者可能已被丢弃，忽略发送失败）。
    fn settle(self, outcome: Result<(), ProviderError>) {
        for waiter in self.waiters {
            let _ = waiter.send(outcome.clone());
        }
    }
}

/// 后台任务：唯一的统一事件写者，也是唯一的回合状态机。
struct Pump {
    connection: Arc<Connection>,
    channel: EventChannel,
    control: StreamControl,
    shared: Arc<Mutex<Shared>>,
    kill_after_first_delta: bool,
    request_timeout: Duration,
    cancel_confirm_timeout: Duration,
    /// 原生回合 id 未知时缓冲的帧（含握手 / 线程建立期间提前到达的帧）。
    buffer: VecDeque<QueuedFrame>,
    /// 会话租约；后台任务退出时释放。
    lease: Option<Lease>,
    /// 当前回合（至多一个）。
    turn: Option<TurnState>,
    /// 已提交终态的原生回合：其迟到帧被丢弃，不会串到后续回合。
    completed_native: HashSet<String>,
    /// 尚未决议的审批请求。
    pending: HashMap<PermissionRequestId, PendingPermission>,
    /// 等待响应的请求（按 JSON-RPC id）。
    pending_requests: HashMap<i64, PendingRequest>,
    /// 请求的超时时刻；到期仍未响应即按超时处理。
    deadlines: Vec<(Instant, i64)>,
    /// 取消事务的确认上限。
    cancel_deadline: Option<Instant>,
    /// 原生回合 id 未就绪时暂存的 steer（回合开始时按顺序发出）。
    deferred_steers: Vec<DeferredSteer>,
    /// 入站队列的终态（EOF / 写失败）。到达即意味着「此前的帧都已处理完」。
    terminal: Option<Terminal>,
}

/// 入站队列的终态。
#[derive(Debug, Clone)]
enum Terminal {
    /// stdout 结束（子进程退出）。
    Closed,
    /// 写入失败（含超时）。
    Broken(String),
}

impl Terminal {
    fn reason(&self) -> String {
        match self {
            Terminal::Closed => "codex app-server exited".to_owned(),
            Terminal::Broken(reason) => reason.clone(),
        }
    }
}

/// 单帧处理结果。
enum Step {
    Continue,
    Stop,
}

impl Pump {
    async fn run(mut self, mut incoming: mpsc::UnboundedReceiver<QueuedFrame>, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
        let mut limit_changes = self.channel.limit_changes();
        let limits = *limit_changes.borrow_and_update();
        self.connection.check_budget(limits);
        loop {
            // 先处理所有「原生回合 id 已知」的缓冲帧，再进入等待。
            if let Step::Stop = self.drain().await {
                break;
            }
            // 队首不可处理（等待原生 id）时，只有队列终态能让循环继续。
            if self.terminal.is_some() && self.buffer.is_empty() {
                break;
            }
            let next_deadline = self.next_deadline();
            tokio::select! {
                result = limit_changes.changed() => {
                    if result.is_ok() {
                        let limits = *limit_changes.borrow_and_update();
                        self.connection.check_budget(limits);
                    }
                },
                () = sleep_until_opt(next_deadline) => {
                    if let Some(deadline) = next_deadline
                        && self.expire(deadline).await.is_none() {
                        break;
                    }
                }
                cmd = cmds.recv() => match cmd {
                    None | Some(Cmd::Close) => break,
                    Some(cmd) => {
                        if !self.handle_cmd(cmd).await {
                            break;
                        }
                    }
                },
                frame = incoming.recv() => match frame {
                    // 队列被丢弃：等价于 EOF。
                    None => {
                        self.terminal.get_or_insert(Terminal::Closed);
                        break;
                    }
                    Some(frame) => {
                        self.enqueue(frame);
                        continue;
                    }
                },
                () = self.control.close_requested() => break,
                () = self.channel.wait_closed() => break,
            }
        }
        // 收尾：先把还能归属的帧处理完（终态之前的帧都已在本任务内），再提交唯一 TurnEnd。
        let _ = self.drain().await;
        self.buffer.clear();
        self.shutdown_turn();
        self.fail_pending_requests("session closed");
        // 回收子进程（有上限）后才释放租约与发送端。
        self.connection.shutdown().await;
        self.connection.detach_channel();
        self.lease = None;
        // `channel` 随 `self` 一起 drop：这是流结束的唯一来源。
    }

    /// 处理缓冲区里所有可处理的帧。返回 `Stop` 表示会话必须收尾。
    async fn drain(&mut self) -> Step {
        while let Some(frame) = self.take_ready() {
            if let Step::Stop = self.handle_frame(frame.into_frame()).await {
                return Step::Stop;
            }
        }
        Step::Continue
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.deadlines
            .iter()
            .map(|(deadline, _)| *deadline)
            .chain(self.cancel_deadline)
            .min()
    }

    /// 处理到期的请求。返回 `None` 表示会话必须收尾。
    async fn expire(&mut self, deadline: Instant) -> Option<()> {
        if self.cancel_deadline.is_some_and(|at| at <= deadline) {
            self.cancel_deadline = None;
            let detail = "cancellation was not confirmed within timeout";
            self.fail_cancel(ProviderError::Crashed {
                detail: Some(detail.to_owned()),
            });
            // 取消无法确认：不再猜测回合状态，结束会话（回合以 Failed 收尾）。
            self.mark_stopped();
            self.control.request_close();
            return Some(());
        }
        let mut expired = Vec::new();
        self.deadlines.retain(|(at, id)| {
            if *at <= deadline {
                expired.push(*id);
                false
            } else {
                true
            }
        });
        for id in expired {
            let Some(request) = self.pending_requests.remove(&id) else {
                continue;
            };
            match request {
                PendingRequest::TurnStart { local, reply } => {
                    // 启动结果不确定：不猜测，直接结束会话。
                    let detail = format!("codex `turn/start` timed out after {:?}", self.request_timeout);
                    self.fail_turn(
                        local,
                        "codex_turn_start_timeout",
                        &detail,
                        json!({"type": "codex_turn_start_timeout", "detail": detail}),
                    );
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                    self.mark_stopped();
                    return None;
                }
                // 中断与 steer 的截止时间由取消事务 / 请求自身上限控制。
                PendingRequest::Interrupt => {}
                PendingRequest::Steer { reply, .. } => {
                    let _ = reply.send(Err(ProviderError::Internal {
                        detail: "codex `turn/steer` timed out".to_owned(),
                    }));
                }
            }
        }
        Some(())
    }

    fn mark_stopped(&self) {
        let mut state = self.shared.lock().expect("codex state poisoned");
        state.stopped = true;
    }

    async fn handle_cmd(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Close => false,
            Cmd::StartTurn { local, input, reply } => {
                self.start_turn(local, input, reply);
                true
            }
            Cmd::Cancel { target, reply } => {
                self.cancel(target, reply);
                true
            }
            Cmd::Steer { expected, text, reply } => {
                self.steer(expected, text, reply);
                true
            }
            Cmd::RespondPermission {
                request_id,
                decision,
                reply,
            } => {
                self.respond_permission(request_id, decision, reply).await;
                true
            }
        }
    }

    fn thread_id(&self) -> Option<NativeSessionId> {
        self.shared.lock().expect("codex state poisoned").native_id.clone()
    }

    fn stopped(&self) -> bool {
        self.shared.lock().expect("codex state poisoned").stopped
    }

    /// `turn/start` 启动事务：登记回合、写请求、记 pending。响应到达前槽位属于 Pump。
    fn start_turn(&mut self, local: TurnId, input: TurnInput, reply: oneshot::Sender<Result<(), ProviderError>>) {
        if self.stopped() {
            let _ = reply.send(Err(ProviderError::Unavailable {
                detail: "codex app-server stopped".to_owned(),
            }));
            return;
        }
        if let Some(turn) = &self.turn {
            let active = turn.local;
            let _ = reply.send(Err(ProviderError::TurnInProgress { turn_id: active }));
            return;
        }
        let Some(thread) = self.thread_id() else {
            let _ = reply.send(Err(ProviderError::Internal {
                detail: "codex session has no native thread id".to_owned(),
            }));
            return;
        };
        let (approval_policy, sandbox_policy) = match input.permission_mode.as_deref() {
            None | Some("default") => (None, None),
            Some("read-only") => (
                Some(AskForApproval::Never),
                Some(SandboxPolicy::ReadOnly { network_access: false }),
            ),
            Some("ask") => (
                Some(AskForApproval::OnRequest),
                Some(SandboxPolicy::WorkspaceWrite {
                    writable_roots: vec![],
                    network_access: false,
                    exclude_tmpdir_env_var: false,
                    exclude_slash_tmp: false,
                }),
            ),
            Some("auto-edit") => (
                Some(AskForApproval::Never),
                Some(SandboxPolicy::WorkspaceWrite {
                    writable_roots: vec![],
                    network_access: false,
                    exclude_tmpdir_env_var: false,
                    exclude_slash_tmp: false,
                }),
            ),
            Some("full-access") => (Some(AskForApproval::Never), Some(SandboxPolicy::DangerFullAccess)),
            Some(_) => {
                let _ = reply.send(Err(ProviderError::UnsupportedWithReason {
                    capability: Capability::PermissionRequests,
                    reason: "unknown_permission_mode".into(),
                }));
                return;
            }
        };
        // 先占住槽位：调用方 drop future 也不会泄漏，且此后到达的帧有归属。
        self.turn = Some(TurnState {
            local,
            native: None,
            phase: Phase::Running,
            cancel: None,
            interrupt_sent: false,
            deferred_end: None,
        });
        let params = TurnStartParams {
            thread_id: thread.0,
            input: vec![UserInput::Text { text: input.text }],
            approval_policy,
            approvals_reviewer: input
                .permission_mode
                .as_ref()
                .filter(|mode| *mode != "default")
                .map(|_| "user".into()),
            sandbox_policy,
            model: input.model,
            effort: input.effort,
            cwd: None,
            client_user_message_id: Some(local.to_string()),
        };
        let Ok(value) = serde_json::to_value(&params) else {
            self.fail_turn(
                local,
                "codex_turn_start_error",
                "cannot serialize turn/start",
                json!({"type": "codex_turn_start_error"}),
            );
            let _ = reply.send(Ok(()));
            return;
        };
        let id = self.connection.allocate_id();
        self.pending_requests.insert(
            id,
            PendingRequest::TurnStart {
                local,
                reply: Some(reply),
            },
        );
        self.deadlines.push((Instant::now() + self.request_timeout, id));
        let frame = self.connection.request_frame("turn/start", id, value);
        self.connection.enqueue_frame(frame);
    }

    /// 取消：目标校验 + 加入/建立唯一的中断事务。
    fn cancel(&mut self, target: Option<TurnId>, reply: oneshot::Sender<Result<(), ProviderError>>) {
        if self.stopped() {
            let _ = reply.send(Err(ProviderError::CancelNotRegistered {
                detail: "codex app-server stopped".to_owned(),
            }));
            return;
        }
        let Some(turn) = self.turn.as_mut() else {
            let _ = reply.send(Err(match target {
                Some(expected) => ProviderError::TurnNotRunning { turn_id: expected },
                None => ProviderError::NoActiveTurn,
            }));
            return;
        };
        if let Some(expected) = target
            && expected != turn.local
        {
            let _ = reply.send(Err(ProviderError::TurnNotRunning { turn_id: expected }));
            return;
        }
        if let Some(tx) = turn.cancel.as_mut() {
            // 已有事务：只追加等待者，绝不写第二个 `turn/interrupt`。
            tx.add(reply);
            return;
        }
        let native_known = turn.native.is_some();
        turn.cancel = Some(CancelTx::new(reply));
        turn.phase = Phase::Unwinding;
        self.cancel_deadline = Some(Instant::now() + self.cancel_confirm_timeout);
        // 原生 id 已知时立刻发中断；否则等 `turn/start` 响应。
        if native_known {
            self.send_interrupt();
        }
    }

    /// 发出本回合唯一的 `turn/interrupt`。
    fn send_interrupt(&mut self) {
        let Some(thread) = self.thread_id() else {
            self.fail_cancel(ProviderError::Unavailable {
                detail: "codex session has no native thread id".to_owned(),
            });
            return;
        };
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        if turn.interrupt_sent {
            return;
        }
        let Some(native) = turn.native.clone() else {
            return;
        };
        turn.interrupt_sent = true;
        let params = TurnInterruptParams {
            thread_id: thread.0,
            turn_id: native,
        };
        let Ok(value) = serde_json::to_value(&params) else {
            self.fail_cancel(ProviderError::internal("turn/interrupt params"));
            return;
        };
        let id = self.connection.allocate_id();
        self.pending_requests.insert(id, PendingRequest::Interrupt);
        let frame = self.connection.request_frame("turn/interrupt", id, value);
        self.connection.enqueue_frame(frame);
    }

    /// 取消事务失败：全部等待者收到同一个错误，回合回到 `Running`（可重试）。
    fn fail_cancel(&mut self, error: ProviderError) {
        self.cancel_deadline = None;
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        turn.phase = Phase::Running;
        if let Some(tx) = turn.cancel.take() {
            tx.settle(Err(error));
        }
    }

    /// steer：原生回合 id 未就绪时排队，就绪后按顺序发出。
    fn steer(&mut self, expected: TurnId, text: String, reply: oneshot::Sender<Result<(), ProviderError>>) {
        let Some(turn) = self.turn.as_ref() else {
            let _ = reply.send(Err(ProviderError::TurnNotRunning { turn_id: expected }));
            return;
        };
        if turn.local != expected {
            let active = turn.local;
            let _ = reply.send(Err(ProviderError::TurnMismatch { expected, active }));
            return;
        }
        if turn.phase == Phase::Unwinding {
            // 正在收尾：输入不再交付，回合状态不变。
            let _ = reply.send(Err(ProviderError::TurnNotRunning { turn_id: expected }));
            return;
        }
        match turn.native.clone() {
            Some(native) => self.send_steer(expected, native, text, reply),
            None => self.deferred_steers.push((expected, text, reply)),
        }
    }

    fn send_steer(
        &mut self,
        expected: TurnId,
        native: String,
        text: String,
        reply: oneshot::Sender<Result<(), ProviderError>>,
    ) {
        let Some(thread) = self.thread_id() else {
            let _ = reply.send(Err(ProviderError::Unavailable {
                detail: "codex session has no native thread id".to_owned(),
            }));
            return;
        };
        let params = TurnSteerParams {
            thread_id: thread.0,
            expected_turn_id: native,
            input: vec![UserInput::Text { text }],
        };
        let Ok(value) = serde_json::to_value(&params) else {
            let _ = reply.send(Err(ProviderError::internal("turn/steer params")));
            return;
        };
        let id = self.connection.allocate_id();
        self.pending_requests
            .insert(id, PendingRequest::Steer { local: expected, reply });
        self.deadlines.push((Instant::now() + self.request_timeout, id));
        let frame = self.connection.request_frame("turn/steer", id, value);
        self.connection.enqueue_frame(frame);
    }

    /// 审批决议：校验 → 写响应 → **写入成功后**才发 `PermissionResolved` 并回复 `Ok`。
    async fn respond_permission(
        &mut self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
        reply: oneshot::Sender<Result<(), ProviderError>>,
    ) {
        let Some(pending) = self.pending.remove(&request_id) else {
            let _ = reply.send(Err(ProviderError::AlreadyDecided { request_id }));
            return;
        };
        let Some(local) = self.local_for_native(Some(&pending.native_turn)) else {
            // 回合已经结束：请求随回合失效，不发决议事件。
            let _ = reply.send(Err(ProviderError::AlreadyDecided { request_id }));
            return;
        };
        let result = match pending.approval.response(decision) {
            Ok(result) => result,
            Err(err) => {
                // 决策不被该请求支持（例如没有 acceptForSession）：请求保持未决，可重新选择。
                self.pending.insert(request_id, pending);
                let _ = reply.send(Err(err));
                return;
            }
        };
        let frame = json!({"jsonrpc": "2.0", "id": pending.rpc_id, "result": result});
        // 写入回执在 Pump 内等待：先写后提交，因此订阅者看到的 `PermissionResolved`
        // 一定已经送达服务端，随后的事件（工具结果、回合终态）顺序也不会倒置。
        let ack = self.connection.enqueue_frame_with_ack(frame.clone());
        let written = match ack.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(ProviderError::Unavailable { detail: message }),
            Err(_) => Err(ProviderError::Unavailable {
                detail: "codex app-server write task stopped".to_owned(),
            }),
        };
        match written {
            Ok(()) => {
                // 来源就是实际写出的 JSON-RPC 响应帧。
                self.emit(
                    Some(local),
                    EventPayload::PermissionResolved { request_id, decision },
                    frame,
                );
                let _ = reply.send(Ok(()));
            }
            Err(err) => {
                // 没送到服务端：请求已失效（理论上随后连接会进入失败收尾），不发布决议事件。
                let _ = reply.send(Err(err));
            }
        }
    }

    fn send(&self, event: AdapterEvent) -> bool {
        self.channel.send(event)
    }

    fn emit(&self, local: Option<TurnId>, payload: EventPayload, raw: Value) -> bool {
        self.send(AdapterEvent::new(local, payload, Some(NativeEvent::new(PROVIDER, raw))))
    }

    fn emit_error(&self, local: TurnId, code: &str, detail: Option<String>, raw: Value) {
        self.emit(
            Some(local),
            EventPayload::Error {
                code: code.to_owned(),
                detail,
            },
            raw,
        );
    }

    /// 入队一帧：响应按 id 关联后就地处理（不阻塞缓冲帧的放行），其余按归属入缓冲。
    fn enqueue(&mut self, frame: QueuedFrame) {
        match &*frame {
            CodexIncoming::Closed => {
                self.terminal.get_or_insert(Terminal::Closed);
                return;
            }
            CodexIncoming::Broken { reason } => {
                self.terminal.get_or_insert_with(|| Terminal::Broken(reason.clone()));
                return;
            }
            CodexIncoming::Response { id, result, error, raw } => {
                if let Some(id) = id.as_i64() {
                    self.handle_response(id, result.clone(), error.clone(), raw.clone());
                }
                return;
            }
            CodexIncoming::Notification { .. } | CodexIncoming::Request { .. } => {}
        }
        let native = frame_turn_id(&frame);
        if self.admit(native.as_deref()) == Admission::Drop {
            // 被丢弃的服务端请求必须回 JSON-RPC 错误，否则服务端会一直等下去。
            self.reject_dropped(&frame, "turn is no longer active");
            return;
        }
        self.buffer.push_back(frame);
    }

    /// 被丢弃的请求：回错误；通知只是不处理（其原始帧仍属于已结束回合，不再产出事件）。
    fn reject_dropped(&self, frame: &CodexIncoming, message: &str) {
        if let CodexIncoming::Request { id, .. } = frame {
            self.reject_rpc(id.clone(), message);
        }
    }

    fn reject_rpc(&self, id: Value, message: &str) {
        self.connection.enqueue_frame(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32000, "message": message},
        }));
    }

    /// 响应处理：`turn/start` 分配原生回合 id，`turn/interrupt` 推进取消事务，
    /// `turn/steer` 交回调用方。
    fn handle_response(&mut self, id: i64, result: Option<Value>, error: Option<Value>, raw: Value) {
        let Some(request) = self.pending_requests.remove(&id) else {
            // 超时后回收的 id、或已被终态清理的请求：忽略。
            return;
        };
        let rpc_error = error.as_ref().map(RpcError::from_value);
        match request {
            PendingRequest::TurnStart { local, reply } => {
                if let Some(err) = rpc_error {
                    // This exact server rejection says no new turn was started.
                    // Other RPC errors are ambiguous and keep the existing failure path.
                    if err.message == "turn already in progress"
                        && self
                            .turn
                            .as_ref()
                            .is_some_and(|turn| turn.local == local && turn.native.is_none())
                    {
                        self.reject_duplicate_start(local, reply);
                        return;
                    }
                    let detail = format!("codex `turn/start` failed: {err}");
                    self.fail_turn(
                        local,
                        "codex_turn_start_failed",
                        &detail,
                        json!({"type": "codex_turn_start_error", "error": err.message, "response": raw}),
                    );
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                    return;
                }
                let native = result
                    .as_ref()
                    .and_then(|value| value.get("turn"))
                    .and_then(|turn| turn.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let Some(native) = native else {
                    let detail = "codex `turn/start` response has no turn id";
                    self.fail_turn(
                        local,
                        "codex_turn_start_failed",
                        detail,
                        json!({"type": "codex_turn_start_error", "response": result, "raw": raw}),
                    );
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                    return;
                };
                if self.completed_native.contains(&native) {
                    self.reject_duplicate_start(local, reply);
                    return;
                }
                if let Some(turn) = self.turn.as_mut()
                    && turn.local == local
                    && turn.native.is_none()
                {
                    turn.native = Some(native.clone());
                }
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
                // 取消事务可能正在等这个 id：现在可以发中断了。
                if self.turn.as_ref().is_some_and(|turn| turn.phase == Phase::Unwinding) {
                    self.send_interrupt();
                }
                // 暂存的 steer 现在可以发出（回合已转入收尾时按未运行处理）。
                let deferred = std::mem::take(&mut self.deferred_steers);
                for (expected, text, reply) in deferred {
                    if expected == local && self.turn.as_ref().is_some_and(|turn| turn.phase == Phase::Running) {
                        self.send_steer(expected, native.clone(), text, reply);
                    } else {
                        let _ = reply.send(Err(ProviderError::TurnNotRunning { turn_id: expected }));
                    }
                }
            }
            PendingRequest::Interrupt => {
                let verdict = match rpc_error {
                    // 回合已结束：不是错误，由终态裁决。
                    Some(err) if err.is_no_active_turn() => RpcVerdict::NotRunning,
                    Some(err) => RpcVerdict::Rejected(ProviderError::Internal {
                        detail: err.to_string(),
                    }),
                    None => RpcVerdict::Accepted,
                };
                let accepted = matches!(verdict, RpcVerdict::Accepted | RpcVerdict::NotRunning);
                let rejected = matches!(verdict, RpcVerdict::Rejected(_));
                let native = self.turn.as_ref().and_then(|turn| turn.native.clone());
                if let Some(turn) = self.turn.as_mut()
                    && let Some(tx) = turn.cancel.as_mut()
                {
                    tx.rpc = Some(verdict);
                }
                if accepted {
                    // 服务端已接受中断：该回合所有尚未提交的审批一律失效
                    //（服务端会先发 `serverRequest/resolved`，但那是另一条路径，不能靠它）。
                    if let Some(native) = native.as_deref() {
                        self.withdraw_turn_approvals(native);
                    }
                    // 终态已到、只等这条回执的情形在此提交（唯一 `turn_end` 来源不变）。
                    self.settle_deferred_end();
                    // 回执已到但终态还没到：继续等 `turn/completed`（回执本身不终止回合）。
                }
                if rejected {
                    // 终端先到、回执后到的反向顺序：服务端已给出终态，回执拒绝不能把它改写。
                    if self.turn.as_ref().is_some_and(|turn| turn.deferred_end.is_some()) {
                        self.settle_deferred_end();
                    } else {
                        // 服务端明确拒绝：不猜测，事务失败且所有等待者得到同一个错误，回合
                        // 回到 `Running`（可重试），不会出现「一人成功、一人失败」的分裂。
                        let error = match self
                            .turn
                            .as_ref()
                            .and_then(|turn| turn.cancel.as_ref())
                            .and_then(|tx| tx.rpc.clone())
                        {
                            Some(RpcVerdict::Rejected(err)) => err,
                            _ => unreachable!("rejected verdict was just stored"),
                        };
                        self.fail_cancel(error);
                    }
                }
            }
            PendingRequest::Steer { local, reply } => match rpc_error {
                Some(err) if err.is_no_active_turn() => {
                    let _ = reply.send(Err(ProviderError::TurnNotRunning { turn_id: local }));
                }
                Some(err) => {
                    let _ = reply.send(Err(ProviderError::Internal {
                        detail: err.to_string(),
                    }));
                }
                None => {
                    let _ = reply.send(Ok(()));
                }
            },
        }
    }

    /// 取下一条可以处理的缓冲帧。
    ///
    /// 帧在入队时可能合法、在出队时却已不可归属（回合在原生 id 到达前就结束了）。
    /// 这类帧必须当场清掉，不能留在队首阻塞后续帧；被丢弃的请求仍要回错误。
    fn take_ready(&mut self) -> Option<QueuedFrame> {
        loop {
            let native = frame_turn_id(self.buffer.front()?);
            match self.admit(native.as_deref()) {
                Admission::Drop => {
                    let frame = self.buffer.pop_front().expect("front exists");
                    self.reject_dropped(&frame, "turn is no longer active");
                }
                Admission::Queue => {
                    if native.as_deref().is_some_and(|n| !self.knows_turn(n)) {
                        // 当前回合的原生 id 还没到，队首帧的归属暂时无法判定。
                        return None;
                    }
                    return self.buffer.pop_front();
                }
            }
        }
    }

    fn reject_duplicate_start(&mut self, local: TurnId, reply: Option<oneshot::Sender<Result<(), ProviderError>>>) {
        if let Some(turn) = self.turn.take()
            && let Some(cancel) = turn.cancel
        {
            cancel.settle(cancel_outcome(local, TurnOutcome::Failed, self.stopped()));
        }
        self.cancel_deadline = None;
        for (expected, _, deferred) in std::mem::take(&mut self.deferred_steers) {
            let _ = deferred.send(Err(ProviderError::TurnNotRunning { turn_id: expected }));
        }
        if let Some(reply) = reply {
            let _ = reply.send(Err(ProviderError::TurnInProgressUnknown));
        }
    }

    /// 提交回合终态：先把回合从状态机摘除、清空未决审批，再把结论交给取消等待者，
    /// 最后写出唯一 TurnEnd。
    fn commit_turn_end(
        &mut self,
        local: TurnId,
        native: Option<&str>,
        outcome: TurnOutcome,
        reason: Option<String>,
        raw: Value,
    ) {
        if let Some(native) = native {
            self.completed_native.insert(native.to_owned());
        }
        // 请求与审批随所属回合终止而失效。
        if let Some(native) = native {
            self.pending.retain(|_, pending| pending.native_turn != native);
        } else {
            self.pending.clear();
        }
        self.pending_requests.retain(|_, req| {
            // 只剩 steer 的回复需要显式失败；中断与启动由下面的分支处理。
            matches!(req, PendingRequest::Steer { .. })
        });
        self.cancel_deadline = None;
        let turn = self.turn.take().filter(|turn| turn.local == local);
        let stopped = self.stopped();
        if let Some(turn) = turn
            && let Some(tx) = turn.cancel
        {
            tx.settle(cancel_outcome(local, outcome, stopped));
        }
        // 迟到的 steer：回合已结束。
        let deferred = std::mem::take(&mut self.deferred_steers);
        for (expected, _, reply) in deferred {
            let _ = reply.send(Err(ProviderError::TurnNotRunning { turn_id: expected }));
        }
        self.emit_turn_end(local, outcome, reason, Some(raw));
    }

    fn emit_turn_end(&self, local: TurnId, outcome: TurnOutcome, reason: Option<String>, raw: Option<Value>) {
        let raw = raw.unwrap_or_else(|| json!({"type": "codex_turn_end", "outcome": outcome}));
        self.emit(Some(local), EventPayload::TurnEnd { outcome, reason }, raw);
    }

    /// `turn/start` 失败：Error + 唯一 TurnEnd{Failed}。
    fn fail_turn(&mut self, local: TurnId, code: &str, detail: &str, raw: Value) {
        self.emit_error(local, code, Some(detail.to_owned()), raw.clone());
        self.commit_turn_end(local, None, TurnOutcome::Failed, Some(detail.to_owned()), raw);
    }

    /// 处理一帧（永不修改缓冲区，避免递归）。
    async fn handle_frame(&mut self, frame: CodexIncoming) -> Step {
        let mapped = map_frame(frame);
        self.apply(mapped).await
    }

    async fn apply(&mut self, mapped: MappedFrame) -> Step {
        match mapped {
            MappedFrame::Ignore => Step::Continue,
            MappedFrame::Events(events) => {
                for event in events {
                    if event.event == "text_delta" && self.kill_after_first_delta {
                        let local = self.local_for_native(event.native_turn.as_deref());
                        self.send(event.into_adapter(local));
                        self.connection.kill().await;
                        return Step::Stop;
                    }
                    let local = self.local_for_native(event.native_turn.as_deref());
                    if !self.send(event.into_adapter(local)) {
                        return Step::Stop;
                    }
                }
                Step::Continue
            }
            MappedFrame::TurnStarted { native_turn } => {
                if let Some(turn) = self.turn.as_mut()
                    && turn.native.is_none()
                {
                    turn.native = Some(native_turn);
                }
                // 缓冲帧的归属在下一轮 `take_ready` 时即可判定。
                Step::Continue
            }
            MappedFrame::TurnCompleted {
                native_turn,
                outcome,
                reason,
                raw,
            } => {
                let local = self.local_for_native(Some(&native_turn));
                if let Some(local) = local
                    && !self.completed_native.contains(&native_turn)
                {
                    // 「取消确认」必须同时拿到成功的中断回执与 `interrupted` 终态（见 D6）。
                    // 终态先到时只记下来，回执到达后再提交；回执之前 EOF → Error + Failed。
                    // 自然完成（`completed`/`failed`）不等回执：它不是取消确认，直接提交。
                    let interrupted = matches!(outcome, TurnOutcome::Cancelled | TurnOutcome::Interrupted);
                    if interrupted && self.awaiting_interrupt_receipt(&native_turn) {
                        if let Some(turn) = self.turn.as_mut() {
                            // 只记第一条：重复的 `turn/completed` 不能改写已记下的终态。
                            if turn.deferred_end.is_none() {
                                turn.deferred_end = Some(DeferredEnd {
                                    native: native_turn,
                                    outcome,
                                    reason,
                                    raw,
                                });
                            }
                        }
                    } else {
                        self.commit_turn_end(local, Some(&native_turn), outcome, reason, raw);
                    }
                }
                Step::Continue
            }
            MappedFrame::Approval(approval) => {
                let Some(local) = self.local_for_native(Some(&approval.native_turn)) else {
                    // 回合已终止：直接拒绝这个迟到的审批请求。
                    self.reject_rpc(approval.rpc_id.clone(), "turn is no longer active");
                    return Step::Continue;
                };
                let request_id = PermissionRequestId::new();
                self.pending.insert(
                    request_id,
                    PendingPermission {
                        native_turn: approval.native_turn.clone(),
                        rpc_id: approval.rpc_id.clone(),
                        approval: approval.clone(),
                    },
                );
                // `native` 就是收到的完整 JSON-RPC 请求帧（含 id/method/params），不包一层
                // Adapter 元数据：`NativeEvent` 与入站帧严格相等。
                self.emit(
                    Some(local),
                    EventPayload::PermissionRequest {
                        request_id,
                        tool: approval.tool.clone(),
                        input: approval.input.clone(),
                    },
                    approval.raw,
                );
                Step::Continue
            }
            MappedFrame::UnsupportedRequest { id, native_turn, raw } => {
                // 被丢弃的服务端请求必须回 JSON-RPC 错误；入队在关键路径上，顺序确定。
                self.connection.enqueue_frame(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "method not supported by regia"},
                }));
                // 归属沿用 Pump 已确定的回合：先按帧自带的原生回合 id 映射到本地回合；
                // 映射不到时不猜，也不退化成「会话级」——`NativeEvent` 保留原帧，
                // 而归属仍然来自原生帧（若帧里没有 `turnId` 则确实无归属）。
                let local = self.local_for_native(native_turn.as_deref());
                self.send(AdapterEvent::unmapped(local, PROVIDER, raw));
                Step::Continue
            }
            MappedFrame::Withdrawn { request_id, raw } => {
                self.withdraw_request(&request_id, raw);
                Step::Continue
            }
        }
    }

    /// `serverRequest/resolved`：服务端撤回了尚未回应的请求。
    ///
    /// 0.169.0 在中断一个正等待审批的回合时先发它，再发中断回执与终态。撤回后审批**立即
    /// 失效**：此后 `respond_permission` 一律返回 `AlreadyDecided`，不写任何帧（服务端已
    /// 放弃该请求，写回批准会变成一个没有结果的幽灵事件）。协议没有「撤回/过期」枚举，
    /// 与 Claude 适配器一致用 `PermissionResolved{Deny}` 表示（见 design.md D5/D6）。
    ///
    /// 按**原生** `requestId` 精确定位：对外用的是我们自己的 `PermissionRequestId`。
    fn withdraw_request(&mut self, native_request_id: &Value, raw: Value) {
        let Some(request_id) = self
            .pending
            .iter()
            .find(|(_, pending)| pending.rpc_id == *native_request_id)
            .map(|(request_id, _)| *request_id)
        else {
            // 撤回的是别的服务端请求（或早已决议的审批）：不改变任何状态。
            // 原帧仍保留（信息不丢）。
            self.send(AdapterEvent::unmapped(None, PROVIDER, raw));
            return;
        };
        let pending = self.pending.remove(&request_id).expect("just located");
        let local = self.local_for_native(Some(&pending.native_turn));
        self.emit(
            local,
            EventPayload::PermissionResolved {
                request_id,
                decision: PermissionDecision::Deny,
            },
            raw,
        );
    }

    /// 中断被服务端接受后（`turn/interrupt` 回 `Accepted` 或 `no active turn`），该回合
    /// 所有尚未提交的审批一律失效。
    ///
    /// 服务端在中断流程里会先撤回该线程的未决请求；即使 `serverRequest/resolved` 晚到或
    /// 丢失，本地的待决审批也不得再被批准（批准一个已被放弃的请求是错误成功）。
    fn withdraw_turn_approvals(&mut self, native_turn: &str) {
        let withdrawn: Vec<PermissionRequestId> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.native_turn == native_turn)
            .map(|(request_id, _)| *request_id)
            .collect();
        for request_id in withdrawn {
            let pending = self.pending.remove(&request_id).expect("just collected");
            let local = self.local_for_native(Some(&pending.native_turn));
            self.emit(
                local,
                EventPayload::PermissionResolved {
                    request_id,
                    decision: PermissionDecision::Deny,
                },
                json!({
                    "type": "codex_approval_withdrawn",
                    "reason": "turn interrupted",
                    "request_id": pending.rpc_id,
                }),
            );
        }
    }

    fn knows_turn(&self, native: &str) -> bool {
        if self.completed_native.contains(native) {
            return true;
        }
        self.turn.as_ref().and_then(|turn| turn.native.as_deref()) == Some(native)
    }

    /// 该回合是否还在等中断回执（即：已有取消事务、回执未到）。
    ///
    /// 为 `true` 时 `turn/completed` 只能暂存，不能自行提交终态：没有回执的
    /// `interrupted` 不能证明服务端接受了取消（与 Claude 适配器同义，见 design.md D5/D6）。
    fn awaiting_interrupt_receipt(&self, native: &str) -> bool {
        let Some(turn) = self.turn.as_ref() else {
            return false;
        };
        turn.native.as_deref() == Some(native) && turn.cancel.as_ref().is_some_and(|tx| tx.rpc.is_none())
    }

    /// 中断回执到达后的裁决：回执 + 终态都齐了就提交。
    ///
    /// - 回执 `Accepted` / `NotRunning` + 终态 `interrupted` ⇒ `TurnEnd{Cancelled}`；
    /// - 回执已到但终态未到 ⇒ 继续等终态（回执本身不终止回合）；
    /// - 回执 `Rejected` 由 [`Pump::fail_cancel`] 处理，终态不可用。
    fn settle_deferred_end(&mut self) {
        let Some(turn) = self.turn.as_ref() else {
            return;
        };
        let Some(deferred) = turn.deferred_end.as_ref() else {
            return;
        };
        let verdict = turn.cancel.as_ref().and_then(|tx| tx.rpc.clone());
        if verdict.is_none() {
            return;
        }
        let local = turn.local;
        let native = deferred.native.clone();
        let outcome = deferred.outcome;
        let reason = deferred.reason.clone();
        let raw = deferred.raw.clone();
        self.commit_turn_end(local, Some(&native), outcome, reason, raw);
    }

    fn local_for_native(&self, native: Option<&str>) -> Option<TurnId> {
        let native = native?;
        self.turn
            .as_ref()
            .filter(|turn| turn.native.as_deref() == Some(native))
            .map(|turn| turn.local)
    }

    /// 会话关闭 / 崩溃：进行中的回合以 failed 收尾（未确认的取消也算失败）。
    fn shutdown_turn(&mut self) {
        self.mark_stopped();
        let Some(turn) = self.turn.take() else {
            self.cancel_deadline = None;
            return;
        };
        self.cancel_deadline = None;
        if let Some(tx) = turn.cancel {
            tx.settle(Err(ProviderError::Crashed {
                detail: Some("agent process exited before cancellation was confirmed".to_owned()),
            }));
        }
        let reason = self
            .terminal
            .as_ref()
            .map(Terminal::reason)
            .unwrap_or_else(|| "session closed".to_owned());
        let raw = json!({"type": "codex_process_exit", "outcome": "failed", "reason": reason});
        self.emit_error(turn.local, "provider_unavailable", Some(reason.clone()), raw.clone());
        self.commit_turn_end(
            turn.local,
            turn.native.as_deref(),
            TurnOutcome::Failed,
            Some(reason),
            raw,
        );
    }

    fn fail_pending_requests(&mut self, reason: &str) {
        for (_, request) in self.pending_requests.drain() {
            let reason = reason.to_owned();
            match request {
                PendingRequest::TurnStart { reply, .. } => {
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                }
                PendingRequest::Interrupt => {}
                PendingRequest::Steer { reply, .. } => {
                    let _ = reply.send(Err(ProviderError::Unavailable { detail: reason }));
                }
            }
        }
        for (expected, _, reply) in std::mem::take(&mut self.deferred_steers) {
            let _ = reply.send(Err(ProviderError::TurnNotRunning { turn_id: expected }));
        }
        for (_, pending) in self.pending.drain() {
            // 未决议的审批随会话失效；服务端连接已关闭，不需要回应。
            drop(pending);
        }
        self.deadlines.clear();
    }

    /// 入站帧的处置结论。
    fn admit(&self, native: Option<&str>) -> Admission {
        admit(
            native,
            self.turn.as_ref().map(|turn| turn.native.as_deref()),
            &self.completed_native,
        )
    }
}

/// 终态 → 取消等待者的结论。
///
/// 只有在终态已提交时才会走到这里，而提交 `Cancelled` 的前提是「成功的 `turn/interrupt`
/// 回执 + `interrupted` 终态」两者齐备（见 design.md D6），因此 `Cancelled` 给 `Ok(())`。
fn cancel_outcome(local: TurnId, outcome: TurnOutcome, stopped: bool) -> Result<(), ProviderError> {
    match outcome {
        TurnOutcome::Cancelled | TurnOutcome::Interrupted => Ok(()),
        // 自然结束：中断发出前/期间回合就已经跑完了，目标已不在运行。
        TurnOutcome::Completed => Err(ProviderError::TurnNotRunning { turn_id: local }),
        TurnOutcome::Failed => {
            if stopped {
                Err(ProviderError::Crashed {
                    detail: Some("agent process exited before cancellation was confirmed".to_owned()),
                })
            } else {
                Err(ProviderError::Internal {
                    detail: "turn failed while being cancelled".to_owned(),
                })
            }
        }
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// 帧携带的原生回合 id（通知与服务端请求都有）。
fn frame_turn_id(frame: &CodexIncoming) -> Option<String> {
    let params = match frame {
        CodexIncoming::Notification { params, .. } | CodexIncoming::Request { params, .. } => params,
        _ => return None,
    };
    params
        .get("turnId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            params
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

/// 入站帧的处置结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// 进入缓冲区，按到达顺序处理。
    Queue,
    /// 丢弃：不归属任何进行中的回合（例如恢复线程后补发的上一条已结束回合的帧）。
    Drop,
}

/// 决定一条入站帧是否进入缓冲区。纯函数，便于单元测试。
///
/// 规则：
/// - 没有原生回合 id：会话级帧，总是排队；
/// - 有原生回合 id 且等于当前活跃回合：排队；
/// - 已提交终态回合的迟到帧：丢弃，避免重复终止或串到后续回合；
/// - 当前回合已开始但原生 id 尚未就绪：先排队，等 id 到达后再判定归属；
/// - 其余（无活跃回合，或属于其它已结束回合）：丢弃。
///
/// 最后一条是实测必需的：恢复线程后服务端会补发上一条回合的
/// `thread/tokenUsage/updated`；若把它留在队首，后续当前回合的帧会被永久卡住。
fn admit(native: Option<&str>, active_native: Option<Option<&str>>, completed_native: &HashSet<String>) -> Admission {
    let Some(native) = native else {
        return Admission::Queue;
    };
    if active_native == Some(Some(native)) {
        return Admission::Queue;
    }
    if completed_native.contains(native) {
        return Admission::Drop;
    }
    if active_native.is_some_and(|active| active.is_none()) {
        return Admission::Queue;
    }
    Admission::Drop
}

#[cfg(test)]
mod tests {
    use super::{Admission, admit};
    use crate::codex::types::Version;
    use std::collections::HashSet;

    fn ended() -> HashSet<String> {
        ["turn-old".to_owned()].into_iter().collect()
    }

    #[test]
    fn session_level_frames_are_always_queued() {
        assert_eq!(admit(None, None, &ended()), Admission::Queue);
        assert_eq!(admit(None, Some(None), &ended()), Admission::Queue);
        assert_eq!(admit(None, Some(Some("turn-new")), &ended()), Admission::Queue);
    }

    #[test]
    fn frames_of_the_active_turn_are_queued() {
        assert_eq!(
            admit(Some("turn-new"), Some(Some("turn-new")), &ended()),
            Admission::Queue
        );
    }

    #[test]
    fn frames_of_a_finished_turn_are_dropped() {
        assert_eq!(admit(Some("turn-old"), None, &ended()), Admission::Drop);
        // 即使之后开始了新的回合，旧回合的迟到帧仍然丢弃。
        assert_eq!(
            admit(Some("turn-old"), Some(Some("turn-new")), &ended()),
            Admission::Drop
        );
    }

    #[test]
    fn frames_are_buffered_while_the_active_turn_id_is_unknown() {
        assert_eq!(admit(Some("turn-new"), Some(None), &ended()), Admission::Queue);
    }

    #[test]
    fn stale_frames_are_dropped_even_while_waiting_for_the_native_id() {
        // 回归：恢复线程后补发的上一条回合用量帧不得占住队首。
        assert_eq!(admit(Some("turn-old"), Some(None), &ended()), Admission::Drop);
    }

    #[test]
    fn frames_without_an_active_turn_are_dropped() {
        assert_eq!(admit(Some("turn-new"), None, &ended()), Admission::Drop);
    }

    // 版本 → 能力声明：只有已验证且 >= 0.169.0 才声明 steering。
    #[test]
    fn version_parses_cli_banner_and_user_agent() {
        assert_eq!(Version::parse("codex-cli 0.169.0"), Some(Version::new(0, 169, 0)));
        assert_eq!(
            Version::parse("regia/0.169.0 (Ubuntu 26.4.0; x86_64) unknown (regia; 0.0.0)"),
            Some(Version::new(0, 169, 0))
        );
        assert_eq!(Version::parse("no numbers here"), None);
        assert_eq!(Version::parse("0.169"), None);
    }

    #[test]
    fn steering_is_declared_only_for_verified_versions() {
        use crate::Capability;
        assert!(!super::capabilities_for(None).contains(Capability::Steering));
        assert!(!super::capabilities_for(Some(Version::new(0, 168, 9))).contains(Capability::Steering));
        assert!(super::capabilities_for(Some(Version::new(0, 169, 0))).contains(Capability::Steering));
        assert!(super::capabilities_for(Some(Version::new(0, 200, 3))).contains(Capability::Steering));
    }
}
